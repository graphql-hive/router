//! Supergraphs whose interfaces lack the authorization rules of the objects behind them: a
//! field through the interface needs what the object's field needs, in both modes.
#[cfg(test)]
mod authorization_interface_implementations_e2e_tests {
    use jsonwebtoken::{encode, EncodingKey};
    use serde_json::{json, Value};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::testkit::{
        mock_subgraphs::mock_subgraphs, some_header_map, ClientResponseExt, RequestLike,
        ResponseLike, Started, TestRouter, TestSubgraphs,
    };

    const REJECT: &str = "authorization:\n  directives:\n    unauthorized:\n      mode: reject\n";

    struct Setup {
        subgraphs: TestSubgraphs<Started>,
        router: TestRouter<Started>,
    }

    /// `popular` comes from the `@interfaceObject` subgraph, which only knows it has `Node`s:
    /// what they are and their other fields come from `main`
    fn popular(request: &RequestLike) -> Option<ResponseLike> {
        let body: Value = serde_json::from_slice(request.body.as_deref()?).ok()?;
        let query = body["query"].as_str()?;
        let data = if request.path == "/stats" {
            json!({ "popular": [{ "__typename": "Node", "id": "1", "views": 7 }] })
        } else if query.contains("_entities") {
            json!({ "_entities": [
                { "__typename": "Doc", "id": "1", "title": "doc", "secret": "leaked" }
            ] })
        } else {
            return None;
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        Some(ResponseLike {
            status: axum::http::StatusCode::OK,
            headers,
            body: Some(json!({ "data": data }).to_string().into()),
        })
    }

    async fn start(extra_config: &str) -> Setup {
        let doc = json!({
            "__typename": "Doc", "id": "1", "title": "doc",
            "secret": "leaked", "scoped": "leaked", "ruled": "leaked"
        });
        let img = json!({
            "__typename": "Img", "id": "2", "title": "img",
            "secret": "open", "scoped": "leaked", "ruled": "open"
        });
        let mocks = mock_subgraphs(json!({ "main": { "query": {
            "node": doc,
            "nodes": [[doc, img], [doc]],
            "search": [doc, img],
            "entry": { "__typename": "Post", "title": "leaked" }
        } } }));
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |request| popular(&request).or_else(|| mocks(request)))
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                "supergraph:\n  source: file\n  path: supergraph-authz-implementations.graphql\n\
                 defer:\n  enabled: true\n\
                 jwt:\n  enabled: true\n  require_authentication: false\n  jwks_providers:\n    \
                 - source: file\n      path: ./jwks.rsa512.json\n{extra_config}"
            ))
            .build()
            .start()
            .await;
        Setup { subgraphs, router }
    }

    fn token(scopes: &str) -> Option<http::HeaderMap> {
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let token = encode(
            &jsonwebtoken::Header {
                alg: jsonwebtoken::Algorithm::RS512,
                kid: Some("test_id".to_string()),
                ..Default::default()
            },
            &json!({ "sub": "user", "exp": expires, "scope": scopes }),
            &EncodingKey::from_rsa_pem(include_bytes!("../jwks.rsa512.pem")).unwrap(),
        )
        .unwrap();
        some_header_map! { http::header::AUTHORIZATION => format!("Bearer {token}") }
    }

    impl Setup {
        async fn send(&self, query: &str, headers: Option<http::HeaderMap>) -> (u16, Value) {
            let response = self.router.send_graphql_request(query, None, headers).await;
            let status = response.status().as_u16();
            let body = response.string_body().await;
            (status, serde_json::from_str(&body).expect(&body))
        }

        fn asked_for(&self, field: &str) -> bool {
            self.subgraphs.requests_log().iter().any(|(_, requests)| {
                requests.iter().any(|request| {
                    let body = request.body.as_deref().unwrap_or_default();
                    String::from_utf8_lossy(body).contains(field)
                })
            })
        }
    }

    /// Everything asked for through the interface, with what a client without a token gets
    fn protected() -> Vec<(&'static str, Value, &'static str)> {
        vec![
            (
                "{ node { id secret } }",
                json!({ "node": { "id": "1", "secret": null } }),
                "node.secret",
            ),
            (
                "{ nodes { title secret } }",
                json!({ "nodes": [
                    [{ "title": "doc", "secret": null }, { "title": "img", "secret": null }],
                    [{ "title": "doc", "secret": null }]
                ] }),
                "nodes.secret",
            ),
            (
                "{ node { __typename ...F } } fragment F on Node { hidden: secret }",
                json!({ "node": { "__typename": "Doc", "hidden": null } }),
                "node.hidden",
            ),
            (
                "{ node { id scoped } }",
                json!({ "node": { "id": "1", "scoped": null } }),
                "node.scoped",
            ),
            (
                "{ node { id ruled } }",
                json!({ "node": { "id": "1", "ruled": null } }),
                "node.ruled",
            ),
            // the rule is on `Post`, not on its field
            (
                "{ entry { __typename title } }",
                json!({ "entry": { "__typename": "Post", "title": null } }),
                "entry.title",
            ),
            // from the subgraph that has `Node` as an `@interfaceObject`
            (
                "{ popular { views title secret } }",
                json!({ "popular": [{ "views": 7, "title": "doc", "secret": null }] }),
                "popular.secret",
            ),
        ]
    }

    #[ntex::test]
    async fn filter_mode_nulls_the_field_and_does_not_fetch_it() {
        for (query, data, path) in protected() {
            let setup = start("").await;
            let (status, body) = setup.send(query, None).await;
            assert_eq!(status, 200, "{query}: {body}");
            assert_eq!(body["data"], data, "{query}: {body}");
            let errors = body["errors"].as_array().unwrap();
            assert_eq!(errors.len(), 1, "{query}: {body}");
            assert_eq!(
                errors[0]["extensions"]["code"],
                "UNAUTHORIZED_FIELD_OR_TYPE"
            );
            assert_eq!(errors[0]["extensions"]["affectedPath"], path, "{query}");
            for field in ["secret", "scoped", "ruled"] {
                assert!(!setup.asked_for(field), "{query} fetched {field}");
            }
        }
    }

    #[ntex::test]
    async fn reject_mode_refuses_the_request() {
        let setup = start(REJECT).await;
        for (query, _, _) in protected() {
            let (status, body) = setup.send(query, None).await;
            assert_eq!(status, 403, "{query}: {body}");
            assert!(!body.to_string().contains("leaked"), "{query}: {body}");
        }
        assert!(setup.subgraphs.requests_log().is_empty());
        // nothing protected in it
        let (status, body) = setup.send("{ node { __typename id title } }", None).await;
        assert_eq!(status, 200, "{body}");
    }

    /// By object type the fields were checked before too: `Img.secret` is open
    #[ntex::test]
    async fn a_union_and_an_object_fragment_still_go_by_the_object() {
        let setup = start("").await;
        for query in [
            "{ search { ... on Node { secret } } }",
            "{ search { ... on Doc { secret } ... on Img { secret } } }",
        ] {
            let (_, body) = setup.send(query, None).await;
            let data = json!({ "search": [{ "secret": null }, { "secret": "open" }] });
            assert_eq!(body["data"], data, "{query}: {body}");
        }
    }

    #[ntex::test]
    async fn a_client_with_the_rights_gets_the_fields() {
        for config in ["", REJECT] {
            let setup = start(config).await;
            let query = "{ node { secret scoped } entry { title } popular { secret } }";
            let (status, body) = setup.send(query, token("doc img post")).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(
                body,
                json!({ "data": {
                    "node": { "secret": "leaked", "scoped": "leaked" },
                    "entry": { "title": "leaked" },
                    "popular": [{ "secret": "leaked" }]
                } })
            );
            // a token without `Img`'s scope: any `Node` could be one
            let (_, body) = setup.send("{ node { scoped } }", token("doc")).await;
            assert!(!body.to_string().contains("leaked"), "{body}");
        }
    }

    #[ntex::test]
    async fn a_deferred_part_goes_without_the_field() {
        let setup = start("").await;
        let mut accept = http::HeaderMap::new();
        accept.insert(
            http::header::ACCEPT,
            http::HeaderValue::from_static("multipart/mixed"),
        );
        let query =
            "{ node { id ... @defer { title secret } } popular { views ... @defer { secret } } }";
        let response = setup
            .router
            .send_graphql_request(query, None, Some(accept))
            .await;
        let body = response.string_body().await;
        assert!(body.contains(r#""hasNext":true"#), "{body}");
        assert!(body.contains(r#""secret":null"#), "{body}");
        assert!(!body.contains("leaked"), "{body}");
        assert!(!setup.asked_for("secret"));
    }

    /// Rules decide what a request may read, not what the schema shows
    #[ntex::test]
    async fn introspection_shows_the_same_schema() {
        for config in ["", REJECT] {
            let setup = start(config).await;
            let query = r#"{ __type(name: "Node") { fields { name } possibleTypes { name } } }"#;
            let (status, body) = setup.send(query, None).await;
            assert_eq!(status, 200, "{body}");
            let node = &body["data"]["__type"];
            assert_eq!(node["fields"].as_array().unwrap().len(), 6, "{body}");
            assert_eq!(node["possibleTypes"].as_array().unwrap().len(), 2, "{body}");
        }
    }
}
