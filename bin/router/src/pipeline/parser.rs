use crate::executor::introspection::schema::SchemaMetadata;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::executor::hooks::on_graphql_params::GraphQLParams;
use crate::executor::hooks::on_graphql_parse::{
    OnGraphQLParseEndHookPayload, OnGraphQLParseStartHookPayload,
};
use crate::executor::plugin_context::PluginRequestState;
use crate::executor::plugin_trait::{CacheHint, EndControlFlow, StartControlFlow};
use crate::executor::plugins::hooks;
use crate::pipeline::validation::fast::to_graphql_tools;
use crate::query_planner::planner::doc::{OpKind, Parsed};
use crate::query_planner::planner::lex::{Lex, Tk};
use crate::query_planner::state::supergraph_state::OperationKind;
use crate::query_planner::utils::parsing::{
    safe_parse_operation, safe_parse_operation_with_token_limit, shrink_parsed_operation,
};
use crate::telemetry::logging::targets;
use crate::telemetry::traces::spans::graphql::{GraphQLParseSpan, GraphQLSpanOperationIdentity};
use combine::easy::Info;
use graphql_tools::parser::minify_query;
use graphql_tools::parser::query::Document;
use graphql_tools::validation::utils::ValidationError;
use hive_console_sdk::agent::utils::normalize_operation as hive_sdk_normalize_operation;
use xxhash_rust::xxh3::Xxh3;

use crate::cache_state::{CacheHitMiss, EntryResultHitMissExt};
use crate::pipeline::error::{InternalPipelineError, ParserCacheError, PipelineError};
use crate::pipeline::execution_request::GetQueryStr;
use crate::shared_state::RouterSharedState;
use tracing::{debug, error, warn, Instrument};

#[derive(Clone)]
pub struct ParseCacheEntry {
    parsed: Arc<Parsed>,
    /// graphql-tools' document, only when plugins are registered: their parse and validation
    /// hooks take it
    document: Option<Arc<Document<'static, String>>>,
    document_minified_string: Arc<String>,
    hive_operation_hash: Arc<String>,
}

#[derive(Debug)]
pub struct GraphQLParserPayload {
    /// The client's text parsed, what every later stage reads the operation from
    pub parsed: Arc<Parsed>,
    /// graphql-tools' document, only when plugins are registered (see `ParseCacheEntry`)
    pub document: Option<Arc<Document<'static, String>>>,
    pub minified_document: Arc<String>,
    pub operation_name: Option<String>,
    pub operation_type: OperationKind,
    pub cache_key: u64,
    pub cache_key_string: String,
    pub hive_operation_hash: Arc<String>,
}

impl<'a> From<&'a GraphQLParserPayload> for GraphQLSpanOperationIdentity<'a> {
    fn from(op_id: &'a GraphQLParserPayload) -> Self {
        GraphQLSpanOperationIdentity {
            name: op_id.operation_name.as_deref(),
            operation_type: op_id.operation_type.as_str(),
            client_document_hash: &op_id.cache_key_string,
        }
    }
}
pub enum ParseResult {
    Payload(GraphQLParserPayload),
    EarlyResponse(ntex::http::Response),
}

#[inline]
pub async fn parse_operation_with_cache(
    app_state: &RouterSharedState,
    graphql_params: &GraphQLParams,
    plugin_req_state: &Option<PluginRequestState<'_>>,
    // the schema the parse end hooks' operation view reads types from
    metadata: &Arc<SchemaMetadata>,
) -> Result<ParseResult, PipelineError> {
    let parse_span = GraphQLParseSpan::new();

    async {
        let mut on_end_callbacks = vec![];
        if let Some(plugin_req_state) = plugin_req_state {
            let mut start_payload = OnGraphQLParseStartHookPayload {
                router_http_request: &plugin_req_state.router_http_request,
                context: &plugin_req_state.context,
                request_context: plugin_req_state
                    .request_context
                    .for_plugin::<hooks::OnGraphqlParse>(),
                graphql_params,
            };
            for plugin in plugin_req_state.plugins.as_ref() {
                let result = plugin.on_graphql_parse(start_payload).await;
                start_payload = result.payload;
                match result.control_flow {
                    StartControlFlow::Proceed => {
                        // continue to next plugin
                    }
                    StartControlFlow::EndWithResponse(response) => {
                        debug!(target: targets::GRAPHQL_PARSING, "plugin returned early response during parsing phase");

                        return Ok(ParseResult::EarlyResponse(response));
                    }
                    StartControlFlow::OnEnd(callback) => {
                        // store the callback to be called later
                        on_end_callbacks.push(callback);
                    }
                }
            }
        }

        let metrics = &app_state.telemetry_context.metrics;
        let parse_cache_capture = metrics.cache.parse.capture_request();
        let cache_key = {
            let mut hasher = Xxh3::new();
            graphql_params.query.hash(&mut hasher);
            hasher.finish()
        };

        let mut cache_hint = CacheHint::Hit;

        let query_str = graphql_params.get_query()?;

        let parse_cache_item = app_state
            .parse_cache
            .entry(cache_key)
            .or_try_insert_with::<_, ParserCacheError>(async {
                let parsed = parse_text(app_state, query_str)?;
                let document = app_state
                    .plugins
                    .is_some()
                    .then(|| Arc::new(to_graphql_tools(parsed.doc())));
                let minified_arc = Arc::new(minify_query(query_str).map_err(|err| {
                    error!(target: targets::GRAPHQL_PARSING, error = ?err, "failed to minify parsed GraphQL operation");

                    ParserCacheError::MinifyError(err.to_string())
                })?);
                // the Hive hash is worked out on graphql-tools' document, built just for it
                // when no plugin needs it kept
                let hive_operation_hash = match &document {
                    Some(document) => hive_hash(document)?,
                    None => hive_hash(&to_graphql_tools(parsed.doc()))?,
                };

                Ok(ParseCacheEntry {
                    parsed,
                    document,
                    document_minified_string: minified_arc,
                    hive_operation_hash: Arc::new(hive_operation_hash),
                })
            })
            .await
            .map_err(PipelineError::from)
            .into_result_with_hit_miss(|hit_miss| match hit_miss {
                CacheHitMiss::Hit => {
                    parse_span.record_cache_hit(true);
                    parse_cache_capture.finish_hit();
                }
                CacheHitMiss::Miss | CacheHitMiss::Error => {
                    cache_hint = CacheHint::Miss;
                    parse_span.record_cache_hit(false);
                    parse_cache_capture.finish_miss();
                }
            })?;

        let mut parsed = parse_cache_item.parsed;
        let mut document = parse_cache_item.document;

        if let (false, Some(original)) = (on_end_callbacks.is_empty(), document.clone()) {
            let mut end_payload = OnGraphQLParseEndHookPayload {
                document: original.clone(),
                cache_hint,
                request_context: plugin_req_state
                    .as_ref()
                    .map(|state| state.request_context.for_plugin::<hooks::OnGraphqlParse>())
                    .unwrap(),
                metadata: Arc::clone(metadata),
                operation_name: graphql_params.operation_name.clone(),
                variables: graphql_params.variables.clone(),
            };
            for callback in on_end_callbacks {
                let result = callback(end_payload);
                end_payload = result.payload;
                match result.control_flow {
                    EndControlFlow::Proceed => {
                        // continue to next callback
                    }
                    EndControlFlow::EndWithResponse(response) => {
                      debug!(target: targets::GRAPHQL_PARSING, "plugin returned early response during parsing phase (on-end)");

                        return Ok(ParseResult::EarlyResponse(response));
                    }
                }
            }
            // a plugin put in a document of its own: the later stages read its parse
            if !Arc::ptr_eq(&original, &end_payload.document) {
                parsed = Parsed::new(end_payload.document.to_string().into())
                    .map(Arc::new)
                    .map_err(|_| {
                        PipelineError::from(InternalPipelineError::NotPortedYet(
                            "a document from a parse hook the router's parser doesn't take",
                        ))
                    })?;
            }
            document = Some(end_payload.document);
        }

        let cache_key_string = cache_key.to_string();

        let first = parsed.doc().ops.first();
        let operation_type = match first.map(|op| op.kind) {
            Some(OpKind::Mutation) => OperationKind::Mutation,
            Some(OpKind::Subscription) => OperationKind::Subscription,
            _ => OperationKind::Query,
        };
        let operation_name = first.and_then(|op| op.name).map(str::to_string);

        let payload = GraphQLParserPayload {
            parsed,
            document,
            minified_document: parse_cache_item.document_minified_string,
            operation_name,
            operation_type,
            cache_key,
            cache_key_string,
            hive_operation_hash: parse_cache_item.hive_operation_hash.clone(),
        };

        parse_span.record_operation_identity((&payload).into());

        Ok(ParseResult::Payload(payload))
    }
    .instrument(parse_span.clone())
    .await
}

/// The text parsed by the router's parser. graphql-tools' parser still has the last word on a
/// text it turns down, or one near the token limit: it gives the same errors as before.
fn parse_text(app_state: &RouterSharedState, query: &str) -> Result<Arc<Parsed>, ParserCacheError> {
    let near_limit = app_state
        .router_config
        .limits
        .max_tokens
        .as_ref()
        .is_some_and(|cfg| token_count(query) + 2 >= cfg.n);
    match Parsed::new(query.into()) {
        Ok(parsed) if !near_limit => Ok(Arc::new(parsed)),
        parsed => {
            graphql_tools_parse(app_state, query)?;
            parsed.map(Arc::new).map_err(ParserCacheError::Unsupported)
        }
    }
}

fn token_count(query: &str) -> usize {
    let mut lexer = Lex::new(query);
    let mut count = 0;
    while lexer.tk != Tk::Eof {
        count += 1;
        lexer.bump();
    }
    count
}

fn hive_hash(document: &Document<'static, String>) -> Result<String, ParserCacheError> {
    let normalized = hive_sdk_normalize_operation(document);
    let minified = minify_query(normalized.to_string().as_ref()).map_err(|err| {
        error!(target: targets::GRAPHQL_PARSING, error = ?err, "failed to minify GraphQL operation normalized for Hive SDK");

        ParserCacheError::MinifyError(err.to_string())
    })?;
    Ok(format!("{:x}", md5::compute(minified)))
}

fn graphql_tools_parse(
    app_state: &RouterSharedState,
    query_str: &str,
) -> Result<Document<'static, String>, ParserCacheError> {
    let mut parsed = match app_state.router_config.limits.max_tokens.as_ref() {
        Some(cfg) => safe_parse_operation_with_token_limit(query_str, cfg.n),
        _ => safe_parse_operation(query_str),
    }
    .map_err(|err| {
        if let Some(combine::stream::easy::Error::Message(Info::Static(msg))) = err.0.errors.first()
        {
            if *msg == "Token limit exceeded" {
                warn!(target: targets::GRAPHQL_PARSING, "token limit exceeded");

                return ParserCacheError::ValidationErrors(
                    vec![ValidationError {
                        locations: vec![err.0.position],
                        message: "Token limit exceeded.".to_string(),
                        error_code: "TOKEN_LIMIT_EXCEEDED",
                    }]
                    .into(),
                );
            }
        }

        debug!(target: targets::GRAPHQL_PARSING, error = ?err, "failed to parse GraphQL operation");

        ParserCacheError::ParseError(Arc::new(err))
    })?;
    shrink_parsed_operation(&mut parsed);
    Ok(parsed)
}
