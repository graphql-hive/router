#[cfg(test)]
mod authorization_plugin_authentication_e2e_tests {
    use hive_router::{
        async_trait,
        plugins::hooks::on_http_request::{OnHttpRequestHookFuture, OnHttpRequestHookPayload},
        plugins::hooks::on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
        plugins::plugin_trait::{RouterPlugin, StartHookPayload},
    };
    use jsonwebtoken::{encode, EncodingKey};
    use sonic_rs::{json, JsonContainerTrait, JsonValueTrait, Value};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::testkit::{some_header_map, ClientResponseExt, Started, TestRouter, TestSubgraphs};

    /// Authenticates requests from an `x-session` header, the way a plugin would from a session
    /// cookie it decrypts: `x-session: price` is a user with the `read:price` scope,
    /// `x-session: anonymous` marks the request as not authenticated, no header leaves it alone.
    #[derive(Default)]
    struct SessionPlugin;

    #[async_trait]
    impl RouterPlugin for SessionPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_session"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        fn on_http_request<'req>(
            &'req self,
            payload: OnHttpRequestHookPayload<'req>,
        ) -> OnHttpRequestHookFuture<'req> {
            Box::pin(async move {
                let session = payload
                    .router_http_request
                    .headers()
                    .get("x-session")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                let Some(session) = session else {
                    return payload.proceed();
                };
                let mut write = payload.request_context.write().unwrap();
                let mut authentication = write.authentication();
                match session.as_str() {
                    "anonymous" => authentication.set_unauthenticated(),
                    "price" => authentication.set_authenticated(["read:price"]),
                    _ => authentication.set_authenticated(Vec::<String>::new()),
                };
                drop(write);
                payload.proceed()
            })
        }
    }

    const QUERY: &str = "{ me { id } topProducts(first: 1) { upc price shippingEstimate } }";

    fn session(value: &str) -> http::HeaderMap {
        some_header_map! {
            http::header::HeaderName::from_static("x-session") => value.to_string()
        }
        .unwrap()
    }

    fn jwt_with_scopes(scopes: &str) -> String {
        let payload = json!({
            "sub": "user2",
            "iat": 1516239022,
            "exp": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600,
            "scope": scopes,
        });
        encode::<Value>(
            &jsonwebtoken::Header {
                alg: jsonwebtoken::Algorithm::RS512,
                kid: Some("test_id".to_string()),
                ..Default::default()
            },
            &payload,
            &EncodingKey::from_rsa_pem(include_str!("../jwks.rsa512.pem").as_bytes())
                .expect("failed to read pem"),
        )
        .expect("failed to create token")
    }

    /// The data, and the sorted paths the errors say were denied
    fn summary(body: &Value) -> (String, Vec<String>) {
        let data = sonic_rs::to_string(&body["data"]).unwrap();
        let mut denied: Vec<String> = body["errors"]
            .as_array()
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(|error| error["extensions"]["affectedPath"].as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        denied.sort();
        (data, denied)
    }

    async fn router(subgraphs: &TestSubgraphs<Started>, extra_config: &str) -> TestRouter<Started> {
        TestRouter::builder()
            .with_subgraphs(subgraphs)
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: supergraph-authz.graphql
                plugins:
                    test_session:
                        enabled: true
                {extra_config}
                "#
            ))
            .register_plugin::<SessionPlugin>()
            .build()
            .start()
            .await
    }

    #[ntex::test]
    async fn plugin_authenticates_without_jwt() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(&subgraphs, "").await;

        let body = router
            .send_graphql_request(QUERY, None, Some(session("price")))
            .await
            .json_body()
            .await;
        assert_eq!(
            summary(&body),
            (
                r#"{"me":{"id":"1"},"topProducts":[{"upc":"1","price":899,"shippingEstimate":null}]}"#
                    .to_string(),
                vec!["topProducts.shippingEstimate".to_string()]
            ),
            "{body}"
        );
    }

    #[ntex::test]
    async fn request_nothing_authenticated_is_anonymous() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(&subgraphs, "").await;

        let body = router
            .send_graphql_request(QUERY, None, None)
            .await
            .json_body()
            .await;
        assert_eq!(
            summary(&body),
            (
                r#"{"me":null,"topProducts":null}"#.to_string(),
                vec![
                    "me".to_string(),
                    "topProducts.price".to_string(),
                    "topProducts.shippingEstimate".to_string()
                ]
            ),
            "{body}"
        );
        assert_eq!(
            subgraphs
                .get_requests_log("accounts")
                .map_or(0, |requests| requests.len()),
            0,
            "a denied field isn't fetched"
        );
    }

    #[ntex::test]
    async fn opting_out_skips_authentication_rules_without_jwt() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            &subgraphs,
            r#"
                authorization:
                    directives:
                        skip_authentication_rules_without_jwt: true
                "#,
        )
        .await;

        let body = router
            .send_graphql_request(QUERY, None, None)
            .await
            .json_body()
            .await;
        let (data, denied) = summary(&body);
        assert!(data.contains(r#""me":{"id":"1"}"#), "{body}");
        assert!(data.contains(r#""shippingEstimate":"#), "{body}");
        assert!(!data.contains("null"), "{body}");
        assert!(denied.is_empty(), "{body}");
    }

    #[ntex::test]
    async fn plugin_wins_over_jwt() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            &subgraphs,
            r#"
                jwt:
                    enabled: true
                    require_authentication: false
                    jwks_providers:
                        - source: file
                          path: jwks.rsa512.json
                "#,
        )
        .await;
        let token = format!("Bearer {}", jwt_with_scopes("read:shipping"));

        // the token alone: `read:shipping`
        let headers = some_header_map! { http::header::AUTHORIZATION => token.clone() }.unwrap();
        let body = router
            .send_graphql_request(QUERY, None, Some(headers))
            .await
            .json_body()
            .await;
        let (_, denied) = summary(&body);
        assert_eq!(denied, ["topProducts.price"], "{body}");

        // the plugin's session replaces it: `read:price`
        let headers = some_header_map! {
            http::header::AUTHORIZATION => token.clone(),
            http::header::HeaderName::from_static("x-session") => "price".to_string()
        }
        .unwrap();
        let body = router
            .send_graphql_request(QUERY, None, Some(headers))
            .await
            .json_body()
            .await;
        let (_, denied) = summary(&body);
        assert_eq!(denied, ["topProducts.shippingEstimate"], "{body}");

        // and the plugin can sign the request out
        let headers = some_header_map! {
            http::header::AUTHORIZATION => token,
            http::header::HeaderName::from_static("x-session") => "anonymous".to_string()
        }
        .unwrap();
        let body = router
            .send_graphql_request(QUERY, None, Some(headers))
            .await
            .json_body()
            .await;
        let (data, _) = summary(&body);
        assert!(data.contains(r#""me":null"#), "{body}");
    }
}
