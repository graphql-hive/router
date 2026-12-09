//! The invalidation endpoint: a separate listener that removes entries by tag.

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tracing::{debug, warn, Instrument};

use crate::{
    background_tasks::{BackgroundTask, CancellationToken},
    executor::introspection::schema::SchemaMetadata,
    telemetry::{
        logging::targets, metrics::catalog::values::ResponseCacheInvalidation,
        traces::spans::response_cache::ResponseCacheInvalidationSpan,
    },
};

use super::{
    key::ScopeId,
    tags::{key_entity_tags, key_text, Tag},
    ResponseCache,
};

/// Bodies larger than this are refused.
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// How long a client gets to send the headers, and then the body, before the connection is
/// closed or the request refused, so a stalled client doesn't hold a connection forever.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum InvalidationRequest {
    Subgraph {
        subgraph: String,
    },
    Type {
        subgraph: String,
        #[serde(rename = "type")]
        type_name: String,
    },
    CacheTag {
        subgraphs: Vec<String>,
        cache_tag: String,
    },
    Entity {
        #[serde(rename = "type")]
        type_name: String,
        key: serde_json::Map<String, serde_json::Value>,
    },
    /// The id a scope expression returned, like a user id. Not tied to a subgraph.
    Scope {
        scope: String,
    },
}

#[derive(Debug, Serialize, PartialEq)]
pub struct InvalidationError {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub message: String,
}

/// Parses the body and checks every element. Returns every error or every tag, never a mix,
/// so a bad element removes nothing. Names are checked against `metadata` unless it's empty: a
/// router can serve several supergraphs, and a name in any of them is known.
pub fn validate(
    body: &[u8],
    metadata: &[Arc<SchemaMetadata>],
    cache: &ResponseCache,
) -> Result<Vec<Tag>, Vec<InvalidationError>> {
    let elements: Vec<serde_json::Value> = match serde_json::from_slice(body) {
        Ok(serde_json::Value::Array(elements)) => elements,
        Ok(_) => {
            return Err(vec![InvalidationError {
                index: 0,
                kind: None,
                message: "the body must be a JSON array".into(),
            }])
        }
        Err(error) => {
            return Err(vec![InvalidationError {
                index: 0,
                kind: None,
                message: format!("invalid JSON: {error}"),
            }])
        }
    };

    if elements.is_empty() {
        return Err(vec![InvalidationError {
            index: 0,
            kind: None,
            message: "the body must hold at least one request".into(),
        }]);
    }

    let unchecked = metadata.is_empty();
    let subgraph_known = |name: &str| {
        unchecked
            || metadata
                .iter()
                .any(|m| m.subgraph_schema_hashes.get(name).is_some())
    };
    let type_known =
        |name: &str| unchecked || metadata.iter().any(|m| m.type_fields.contains_key(name));
    // every subgraph name across the loaded supergraphs
    let subgraph_names = || {
        metadata
            .iter()
            .flat_map(|m| m.subgraph_schema_hashes.names())
    };

    let mut tags = Vec::new();
    let mut errors = Vec::new();
    for (index, element) in elements.into_iter().enumerate() {
        let kind = element
            .get("kind")
            .and_then(|kind| kind.as_str())
            .map(str::to_string);
        let mut fail = |message: String| {
            errors.push(InvalidationError {
                index,
                kind: kind.clone(),
                message,
            })
        };
        let request: InvalidationRequest = match serde_json::from_value(element) {
            Ok(request) => request,
            Err(error) => {
                fail(error.to_string());
                continue;
            }
        };
        match request {
            InvalidationRequest::Subgraph { subgraph } => {
                if !subgraph_known(&subgraph) {
                    fail(format!("unknown subgraph '{subgraph}'"));
                } else if !cache.indexes(&subgraph).subgraph {
                    fail(format!("the subgraph index is off for '{subgraph}'"));
                } else {
                    tags.push(Tag::Subgraph(subgraph.into()));
                }
            }
            InvalidationRequest::Type {
                subgraph,
                type_name,
            } => {
                if !subgraph_known(&subgraph) {
                    fail(format!("unknown subgraph '{subgraph}'"));
                } else if !type_known(&type_name) {
                    fail(format!("unknown type '{type_name}'"));
                } else if !cache.indexes(&subgraph).type_ {
                    fail(format!("the type index is off for '{subgraph}'"));
                } else {
                    tags.push(Tag::Type {
                        subgraph: subgraph.into(),
                        type_name: type_name.into(),
                    });
                }
            }
            InvalidationRequest::CacheTag {
                subgraphs,
                cache_tag,
            } => {
                if let Some(unknown) = subgraphs.iter().find(|name| !subgraph_known(name)) {
                    fail(format!("unknown subgraph '{unknown}'"));
                    continue;
                }
                if subgraphs.is_empty() {
                    fail("subgraphs is empty".into());
                    continue;
                }
                if cache_tag.is_empty() {
                    fail("cache_tag is empty".into());
                    continue;
                }
                // every subgraph named must index cache tags, so a 202 means all were purged
                if let Some(off) = subgraphs.iter().find(|name| !cache.indexes(name).cache_tag) {
                    fail(format!("the cache_tag index is off for '{off}'"));
                    continue;
                }
                tags.extend(subgraphs.iter().map(|subgraph| Tag::CacheTag {
                    subgraph: subgraph.as_str().into(),
                    tag: cache_tag.as_str().into(),
                }));
            }
            InvalidationRequest::Entity { type_name, key } => {
                if !type_known(&type_name) {
                    fail(format!("unknown type '{type_name}'"));
                    continue;
                }
                if key.is_empty() {
                    fail("key is empty".into());
                    continue;
                }
                // an entity is indexed in every subgraph, so it's an error only when no
                // subgraph indexes entities
                let any_indexed =
                    unchecked || subgraph_names().any(|name| cache.indexes(name).entity);
                if !any_indexed {
                    fail("the entity index is off for every subgraph".into());
                    continue;
                }
                let Some(key) = serde_json::to_string(&key)
                    .ok()
                    .and_then(|key| sonic_rs::from_str::<sonic_rs::Value>(&key).ok())
                else {
                    fail("key isn't a valid object".into());
                    continue;
                };
                if unchecked {
                    tags.push(Tag::entity(&type_name, &key));
                    continue;
                }
                let shapes = || metadata.iter().flat_map(|m| m.entity_keys.all_shapes());
                let key_tags = key_entity_tags(&type_name, &key, shapes());
                if !key_tags.is_empty() {
                    tags.extend(key_tags);
                    continue;
                }
                // a key that's no `@key` would match nothing, so say which ones would
                let mut known: Vec<String> = shapes()
                    .filter_map(|keys| keys.get(type_name.as_str()))
                    .flatten()
                    .map(|fields| key_text(fields))
                    .collect();
                known.sort_unstable();
                known.dedup();
                if known.is_empty() {
                    fail(format!("'{type_name}' has no @key"));
                } else {
                    fail(format!(
                        "key holds no complete @key of '{type_name}', which has: {}",
                        known.join(", ")
                    ));
                }
            }
            InvalidationRequest::Scope { scope } => {
                let Some(scope_id) = ScopeId::new(&scope) else {
                    fail("scope is empty".into());
                    continue;
                };
                let any_indexed =
                    unchecked || subgraph_names().any(|name| cache.indexes_scopes(name));
                if !any_indexed {
                    fail("no subgraph has a scope with the scope index on".into());
                    continue;
                }
                tags.push(Tag::Scope(scope_id.0));
            }
        }
    }
    if errors.is_empty() {
        tags.sort_unstable();
        tags.dedup();
        Ok(tags)
    } else {
        Err(errors)
    }
}

/// Compares in constant time for keys of the same length. An empty key never matches.
fn key_matches(expected: &[u8], given: &[u8]) -> bool {
    if expected.is_empty() || expected.len() != given.len() {
        return false;
    }
    expected
        .iter()
        .zip(given)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

/// The metadata of every loaded supergraph, to check names against. A name is known when any
/// of them has it. Empty before the first one loads, then names aren't checked.
pub type MetadataSource = Arc<dyn Fn() -> Vec<Arc<SchemaMetadata>> + Send + Sync>;

/// The endpoint, as a background task. Bound at startup, so a taken port fails it.
pub struct InvalidationServer {
    listener: std::sync::Mutex<Option<TcpListener>>,
    state: Arc<ServerState>,
}

struct ServerState {
    path: String,
    shared_key: String,
    cache: Arc<ResponseCache>,
    metadata: MetadataSource,
}

impl InvalidationServer {
    pub async fn bind(
        listen: SocketAddr,
        path: String,
        shared_key: String,
        cache: Arc<ResponseCache>,
        metadata: MetadataSource,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(listen).await?;
        Ok(Self {
            listener: std::sync::Mutex::new(Some(listener)),
            state: Arc::new(ServerState {
                path,
                shared_key,
                cache,
                metadata,
            }),
        })
    }
}

#[async_trait]
impl BackgroundTask for InvalidationServer {
    fn id(&self) -> &str {
        "response_cache_invalidation"
    }

    async fn run(&self, token: CancellationToken) {
        let Some(listener) = self.listener.lock().ok().and_then(|mut l| l.take()) else {
            return;
        };
        loop {
            let stream = tokio::select! {
                _ = token.cancelled() => return,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        warn!(target: targets::CORE, %error, "invalidation endpoint failed to accept");
                        continue;
                    }
                },
            };
            let state = Arc::clone(&self.state);
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, std::convert::Infallible>(handle(&state, request).await) }
                });
                if let Err(error) = http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(READ_TIMEOUT)
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                {
                    debug!(target: targets::CORE, %error, "invalidation endpoint connection failed");
                }
            });
        }
    }
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("a valid response")
}

async fn handle(state: &ServerState, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let started = Instant::now();
    let span = ResponseCacheInvalidationSpan::new();
    let response = respond(state, request, &span)
        .instrument(span.span.clone())
        .await;
    let result = match response.status() {
        StatusCode::ACCEPTED => ResponseCacheInvalidation::Removed,
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE | StatusCode::REQUEST_TIMEOUT => {
            ResponseCacheInvalidation::Invalid
        }
        StatusCode::UNAUTHORIZED => ResponseCacheInvalidation::Unauthorized,
        StatusCode::INTERNAL_SERVER_ERROR => ResponseCacheInvalidation::Failed,
        // a wrong path or method isn't an invalidation
        _ => return response,
    };
    state
        .cache
        .metrics
        .record_invalidation(result, started.elapsed().as_secs_f64());
    span.record_result(result.as_str());
    response
}

async fn respond(
    state: &ServerState,
    request: Request<Incoming>,
    span: &ResponseCacheInvalidationSpan,
) -> Response<Full<Bytes>> {
    if request.uri().path() != state.path {
        return json_response(
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": "not found"}),
        );
    }
    let authorized = request
        .headers()
        .get(http::header::AUTHORIZATION)
        .is_some_and(|value| key_matches(state.shared_key.as_bytes(), value.as_bytes()));
    if !authorized {
        return json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "unauthorized"}),
        );
    }
    if request.method() != Method::POST {
        return json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            serde_json::json!({"error": "use POST"}),
        );
    }
    let read = Limited::new(request.into_body(), MAX_BODY_BYTES).collect();
    let body = match tokio::time::timeout(READ_TIMEOUT, read).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(_)) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                serde_json::json!({"error": "body too large"}),
            )
        }
        Err(_) => {
            return json_response(
                StatusCode::REQUEST_TIMEOUT,
                serde_json::json!({"error": "body not sent in time"}),
            )
        }
    };
    let metadata = (state.metadata)();
    let tags = match validate(&body, &metadata, &state.cache) {
        Ok(tags) => tags,
        Err(errors) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "errors": errors }),
            )
        }
    };
    match state.cache.store().invalidate(&tags).await {
        Ok(count) => {
            state.cache.metrics.record_invalidation_removed(count);
            span.record_removed(count);
            json_response(StatusCode::ACCEPTED, serde_json::json!({ "count": count }))
        }
        Err(error) => {
            warn!(target: targets::CORE, %error, "response cache invalidation failed");
            // the store error can name hosts, so it stays in the log
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "invalidation failed"}),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        config::response_cache::ResponseCacheConfig,
        executor::plugins::hooks::on_supergraph_load::{Supergraph, SupergraphOptions},
        telemetry::metrics::response_cache_metrics::ResponseCacheMetrics,
    };

    async fn cache() -> Arc<ResponseCache> {
        let config: ResponseCacheConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "invalidation": { "enabled": true },
            "subgraphs": {
                "products": { "scope": { "expression": ".request.headers.\"x-user\"" } },
                "reviews": { "indexes": { "subgraph": false, "cache_tag": false } },
                "accounts": { "indexes": { "cache_tag": false } }
            }
        }))
        .unwrap();
        ResponseCache::from_config(&config, ResponseCacheMetrics::default())
            .await
            .unwrap()
            .unwrap()
    }

    fn supergraph() -> Supergraph {
        Supergraph::from_sdl(
            "test",
            include_str!("../../../../e2e/supergraph.graphql"),
            SupergraphOptions::with_response_cache(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn valid_elements_become_tags() {
        let cache = cache().await;
        let supergraph = supergraph();
        let body = br#"[
            { "kind": "subgraph", "subgraph": "products" },
            { "kind": "type", "subgraph": "products", "type": "Product" },
            { "kind": "cache_tag", "subgraphs": ["products"], "cache_tag": "product-1" },
            { "kind": "entity", "type": "Product", "key": { "upc": "1" } },
            { "kind": "scope", "scope": "user-1" }
        ]"#;
        let tags = validate(body, std::slice::from_ref(&supergraph.metadata), &cache).unwrap();
        assert_eq!(tags.len(), 5);
        assert!(tags.contains(&Tag::Scope(ScopeId::new("user-1").unwrap().0)));
        assert!(tags.contains(&Tag::CacheTag {
            subgraph: "products".into(),
            tag: "product-1".into()
        }));
        assert!(tags.contains(&Tag::entity(
            "Product",
            &sonic_rs::from_str(r#"{"upc":"1"}"#).unwrap()
        )));
    }

    #[tokio::test]
    async fn one_bad_element_fails_everything_with_every_error() {
        let cache = cache().await;
        let supergraph = supergraph();
        let body = br#"[
            { "kind": "subgraph", "subgraph": "products" },
            { "kind": "subgraph", "subgraph": "nope" },
            { "kind": "subgraph" },
            { "kind": "subgraph", "subgraph": "products", "type": "Product" },
            { "kind": "what" },
            { "kind": "subgraph", "subgraph": "reviews" },
            { "kind": "cache_tag", "subgraphs": ["reviews", "accounts"], "cache_tag": "x" },
            { "kind": "type", "subgraph": "products", "type": "Nope" },
            { "kind": "cache_tag", "subgraphs": ["products"], "cache_tag": "" },
            { "kind": "cache_tag", "subgraphs": ["products", "reviews"], "cache_tag": "x" },
            { "kind": "scope", "scope": "" }
        ]"#;
        let errors =
            validate(body, std::slice::from_ref(&supergraph.metadata), &cache).unwrap_err();
        let indexes: Vec<usize> = errors.iter().map(|e| e.index).collect();
        // reviews doesn't index cache tags, so the last cache_tag fails although products does
        assert_eq!(indexes, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert!(validate(b"[]", &[], &cache).is_err());
        assert_eq!(errors[0].kind.as_deref(), Some("subgraph"));
        assert!(validate(b"{}", &[], &cache).is_err());
        assert!(validate(b"nope", &[], &cache).is_err());
    }

    #[tokio::test]
    async fn names_from_any_loaded_supergraph_are_known() {
        let cache = cache().await;
        let e2e = Arc::clone(&supergraph().metadata);
        let other = Supergraph::from_sdl(
            "other",
            include_str!("../../fixture/tests/simple-include-skip.supergraph.graphql"),
            SupergraphOptions::with_response_cache(),
        )
        .unwrap();
        let other = Arc::clone(&other.metadata);
        let body = br#"[{ "kind": "subgraph", "subgraph": "a" }]"#;
        // `a` is only in the other supergraph
        assert!(validate(body, std::slice::from_ref(&e2e), &cache).is_err());
        assert!(validate(body, &[e2e, other], &cache).is_ok());
    }

    #[tokio::test]
    async fn entity_keys_are_matched_to_the_types_keys() {
        let cache = cache().await;
        let supergraph = supergraph();
        let metadata = std::slice::from_ref(&supergraph.metadata);
        let product = |key: &str| {
            validate(
                format!(r#"[{{ "kind": "entity", "type": "Product", "key": {key} }}]"#).as_bytes(),
                metadata,
                &cache,
            )
        };
        // fields outside the key are dropped, like they are from a representation
        assert_eq!(
            product(r#"{ "upc": "1", "name": "Table" }"#).unwrap(),
            product(r#"{ "upc": "1" }"#).unwrap()
        );
        let errors = product(r#"{ "name": "Table" }"#).unwrap_err();
        assert!(errors[0].message.contains("which has: upc"), "{errors:?}");
        let body = br#"[{ "kind": "entity", "type": "Query", "key": { "id": "1" } }]"#;
        let errors = validate(body, metadata, &cache).unwrap_err();
        assert!(errors[0].message.contains("has no @key"), "{errors:?}");
    }

    #[tokio::test]
    async fn scope_needs_a_subgraph_with_a_scope() {
        let config: ResponseCacheConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "invalidation": { "enabled": true },
        }))
        .unwrap();
        let cache = ResponseCache::from_config(&config, ResponseCacheMetrics::default())
            .await
            .unwrap()
            .unwrap();
        let body = br#"[{ "kind": "scope", "scope": "user-1" }]"#;
        assert!(validate(body, &[Arc::clone(&supergraph().metadata)], &cache).is_err());
    }

    #[test]
    fn keys_match_in_full_only() {
        assert!(key_matches(b"secret", b"secret"));
        assert!(!key_matches(b"secret", b"secreT"));
        assert!(!key_matches(b"secret", b"secret!"));
        assert!(!key_matches(b"", b""));
    }
}
