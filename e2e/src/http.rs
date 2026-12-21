#[cfg(test)]
mod http_tests {
    use std::time::{Duration, Instant};

    use futures::{stream::FuturesUnordered, StreamExt};
    use hive_router::pipeline::execution::EXPOSE_QUERY_PLAN_HEADER;
    use ntex::time;
    use sonic_rs::JsonValueTrait;

    use crate::testkit::{
        some_header_map, wait_until_mock_matched, ClientResponseExt, TestRouter, TestSubgraphs,
    };
    use hive_router::{
        async_trait,
        plugins::{
            hooks::{
                on_graphql_params::{
                    OnGraphQLParamsStartHookPayload, OnGraphQLParamsStartHookResult,
                },
                on_graphql_validation::{
                    OnGraphQLValidationStartHookPayload, OnGraphQLValidationStartHookResult,
                },
                on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            },
            plugin_trait::{RouterPlugin, StartHookPayload},
        },
    };
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    #[derive(Default)]
    struct DedupePartitionTestPlugin;

    #[async_trait]
    impl RouterPlugin for DedupePartitionTestPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_dedupe_partition"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_params<'exec>(
            &'exec self,
            payload: OnGraphQLParamsStartHookPayload<'exec>,
        ) -> OnGraphQLParamsStartHookResult<'exec> {
            if let Some(value) = payload
                .router_http_request
                .headers
                .get("x-partition")
                .and_then(|v| v.to_str().ok())
            {
                let mut hasher = DefaultHasher::new();
                value.hash(&mut hasher);
                payload.add_inbound_dedupe_partition(hasher.finish());
            }
            payload.proceed()
        }
    }

    /// Skips the router's validation: says there are no errors before it runs
    #[derive(Default)]
    struct SkipValidationTestPlugin;

    #[async_trait]
    impl RouterPlugin for SkipValidationTestPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_skip_validation"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_validation<'exec>(
            &'exec self,
            mut payload: OnGraphQLValidationStartHookPayload<'exec>,
        ) -> OnGraphQLValidationStartHookResult<'exec> {
            payload.errors = Some(std::sync::Arc::new(Vec::new()));
            payload.proceed()
        }
    }

    /// With validation skipped by a plugin, a document the planner can't take (an unknown
    /// fragment) is still the client's mistake: a validation error, no subgraph call
    #[ntex::test]
    async fn invalid_document_past_skipped_validation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_skip_validation:
                        enabled: true
                "#,
            )
            .register_plugin::<SkipValidationTestPlugin>()
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ topProducts { ...Missing } }", None, None)
            .await;
        assert_eq!(res.status(), 400);
        let body = res.string_body().await;
        assert!(body.contains(r#"Unknown fragment \"Missing\"."#), "{body}");
        assert!(body.contains(r#""code":"KnownFragmentNames""#), "{body}");
        assert!(subgraphs
            .get_requests_log("products")
            .is_none_or(|r| r.is_empty()));
    }

    /// With validation skipped by a plugin, an operation with a bad default still goes to the
    /// subgraph when the request sends the variable, and fails as bad user input when the
    /// default is used. The subgraph gets the default as written in its query and may reject
    /// it itself, that part isn't the router's.
    #[ntex::test]
    async fn invalid_default_past_skipped_validation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_skip_validation:
                        enabled: true
                "#,
            )
            .register_plugin::<SkipValidationTestPlugin>()
            .build()
            .start()
            .await;
        let query = r#"query ($first: Int = "x") { topProducts(first: $first) { upc } }"#;

        let res = router
            .send_graphql_request(query, Some(sonic_rs::json!({ "first": 1 })), None)
            .await;
        assert_eq!(res.status(), 200);
        let body = res.string_body().await;
        assert!(!body.contains("invalid default value"), "{body}");
        assert!(!body.contains("BAD_USER_INPUT"), "{body}");
        assert_eq!(
            subgraphs
                .get_requests_log("products")
                .map_or(0, |requests| requests.len()),
            1
        );

        let res = router.send_graphql_request(query, None, None).await;
        assert_eq!(res.status(), 400);
        let body = res.string_body().await;
        assert!(
            body.contains(
                r#"Variable \"$first\" has invalid default value: Int cannot represent non-integer value: \"x\""#
            ),
            "{body}"
        );
        assert!(body.contains(r#""code":"BAD_USER_INPUT""#), "{body}");
        assert_eq!(
            subgraphs
                .get_requests_log("products")
                .map_or(0, |requests| requests.len()),
            1
        );
    }

    /// Contributes a dedupe partition from the `on_graphql_validation` hook, deriving it from the
    /// number of root fields in the parsed operation. This exercises the validation-hook setter,
    /// which runs after the query is parsed but before the dedupe fingerprint is computed.
    #[derive(Default)]
    struct ValidationDedupePartitionTestPlugin;

    #[async_trait]
    impl RouterPlugin for ValidationDedupePartitionTestPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_validation_dedupe_partition"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_validation<'exec>(
            &'exec self,
            payload: OnGraphQLValidationStartHookPayload<'exec>,
        ) -> OnGraphQLValidationStartHookResult<'exec> {
            let root_fields = payload.operation().map_or(0, |op| op.fields().count());

            payload.add_inbound_dedupe_partition(root_fields as u64);
            payload.proceed()
        }
    }

    #[ntex::test]
    async fn should_allow_to_customize_graphql_endpoint() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                http:
                    graphql_endpoint: /custom
                "#,
            )
            .build()
            .start()
            .await;

        let json_body = sonic_rs::json!({
          "query": "{ __schema { types { name } } }",
        });

        let res = router
            .serv()
            // even though testrouter will pick up the changed graphql route
            // we use a custom post anyways just to be extra sure
            .post("/custom")
            .content_type("application/json")
            .send_json(&json_body)
            .await
            .expect("failed to send graphql request");

        assert_eq!(res.status(), 200, "Expected 200 OK");

        let res = router
            .serv()
            // we changed and dont use the default
            .post("/graphql")
            .content_type("application/json")
            .send_json(&json_body)
            .await
            .expect("failed to send graphql request");

        assert_eq!(res.status(), 404);
    }

    /// A plan that takes longer than `query_planner.timeout` fails, like a planner error
    #[ntex::test]
    async fn should_fail_planning_past_the_timeout() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                query_planner:
                    timeout: 0s
                "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ topProducts { name } }", None, None)
            .await;
        assert_eq!(res.status(), 500);
        let body = res.string_body().await;
        assert!(body.contains("QUERY_PLAN_BUILD_FAILED"), "{body}");
        assert_eq!(
            subgraphs
                .get_requests_log("products")
                .unwrap_or_default()
                .len(),
            0
        );

        // nothing to plan: introspection is answered
        let res = router
            .send_graphql_request("{ __schema { queryType { name } } }", None, None)
            .await;
        assert_eq!(res.status(), 200, "{}", res.string_body().await);
    }

    #[ntex::test]
    async fn should_not_expose_query_plan_when_disabled() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                # default is false
                # query_planner:
                #     allow_expose: false
                "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
                {
                    topProducts {
                        name
                        price
                        reviews {
                            author {
                                name
                            }
                        }
                    }
                }
                "#,
                None,
                some_header_map! {
                    http::header::HeaderName::from_static(EXPOSE_QUERY_PLAN_HEADER.as_str()) => "true"
                },
            )
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        let json_body = res.json_body().await;

        assert!(json_body["data"].is_object());
        assert!(json_body["errors"].is_null());
        assert!(json_body["extensions"].is_null());
    }

    #[ntex::test]
    async fn should_execute_and_expose_query_plan() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                query_planner:
                    allow_expose: true
                "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
                {
                    topProducts {
                        name
                        price
                        reviews {
                            author {
                                name
                            }
                        }
                    }
                }
                "#,
                None,
                some_header_map! {
                    http::header::HeaderName::from_static(EXPOSE_QUERY_PLAN_HEADER.as_str()) => "true"
                },
            )
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        let json_body = res.json_body().await;

        assert!(json_body["data"].is_object());
        assert!(json_body["errors"].is_null());
        assert!(json_body["extensions"].is_object());
        assert!(json_body["extensions"]["queryPlan"].is_object());
    }

    /// An operation the router answers on its own goes through the same stages: its plan
    /// shows, and a dry run gives no data
    #[ntex::test]
    async fn should_expose_the_plan_of_introspection() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                query_planner:
                    allow_expose: true
                "#,
            )
            .build()
            .start()
            .await;
        for (mode, has_data) in [("true", true), ("dry-run", false)] {
            let body = router
                .send_graphql_request(
                    "{ __typename __schema { queryType { name } } }",
                    None,
                    some_header_map! {
                        http::header::HeaderName::from_static(EXPOSE_QUERY_PLAN_HEADER.as_str()) => mode
                    },
                )
                .await
                .json_body()
                .await;
            assert!(body["extensions"]["queryPlan"].is_object(), "{body}");
            assert_eq!(body["data"]["__schema"].is_object(), has_data, "{body}");
        }
    }

    #[ntex::test]
    async fn should_dry_run_and_expose_query_plan() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                query_planner:
                    allow_expose: true
                "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
                {
                    topProducts {
                        name
                        price
                        reviews {
                            author {
                                name
                            }
                        }
                    }
                }
                "#,
                None,
                some_header_map! {
                    http::header::HeaderName::from_static(EXPOSE_QUERY_PLAN_HEADER.as_str()) => "dry-run"
                },
            )
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        let body = res.json_body_string_pretty_stable().await;
        let json_body: sonic_rs::Value = sonic_rs::from_str(&body).expect("valid JSON");

        assert!(json_body["data"].is_null());
        assert!(json_body["errors"].is_null());
        assert!(json_body["extensions"].is_object());
        assert!(json_body["extensions"]["queryPlan"].is_object());

        assert!(
            subgraphs.get_requests_log("products").is_none(),
            "expected no requests to products subgraph"
        );

        insta::assert_snapshot!(body, @r#"
        {
          "extensions": {
            "queryPlan": {
              "fetches": [
                {
                  "after": [],
                  "id": 0,
                  "kind": "Root",
                  "operation": "{topProducts{name price __typename upc}}",
                  "operationKind": "query",
                  "subgraph": "products",
                  "variables": []
                },
                {
                  "after": [
                    0
                  ],
                  "calls": [
                    {
                      "merge": [
                        "topProducts.@"
                      ],
                      "representations": "{...on Product{__typename upc}}",
                      "selection": "{...on Product{reviews{author{__typename id}}}}"
                    }
                  ],
                  "id": 1,
                  "kind": "Entities",
                  "operation": "query($representations:[_Any!]!){_entities(representations:$representations){...on Product{reviews{author{__typename id}}}}}",
                  "subgraph": "reviews",
                  "variables": []
                },
                {
                  "after": [
                    1
                  ],
                  "calls": [
                    {
                      "merge": [
                        "topProducts.@.reviews.@.author"
                      ],
                      "representations": "{...on User{__typename id}}",
                      "selection": "{...on User{name}}"
                    }
                  ],
                  "id": 2,
                  "kind": "Entities",
                  "operation": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                  "subgraph": "accounts",
                  "variables": []
                }
              ],
              "kind": "FetchPlan",
              "variables": [],
              "version": 1
            }
          }
        }
        "#);
    }

    #[ntex::test]
    async fn should_not_dedupe_inflight_router_requests_by_default() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                "#,
            )
            .build()
            .start()
            .await;

        let request_count = 12;
        let mut requests = FuturesUnordered::new();

        for _ in 0..request_count {
            requests.push(router.send_graphql_request(
                r#"
                {
                    topProducts {
                        name
                        price
                    }
                }
                "#,
                None,
                None,
            ));
        }

        while let Some(response) = requests.next().await {
            assert!(response.status().is_success(), "Expected 200 OK");
            let json_body = response.json_body().await;
            assert!(json_body["data"]["topProducts"].is_array());
            assert!(json_body["errors"].is_null());
        }

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert!(
            products_requests >= request_count,
            "expected at least one products subgraph request per incoming request when router inflight dedupe is disabled by default; got {products_requests} for {request_count} incoming requests"
        );
    }

    #[ntex::test]
    async fn should_dedupe_inflight_router_requests_when_enabled() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let request_count = 12;
        let mut requests = FuturesUnordered::new();

        for _ in 0..request_count {
            requests.push(router.send_graphql_request(
                r#"
                {
                    topProducts {
                        name
                        price
                    }
                }
                "#,
                None,
                None,
            ));
        }

        while let Some(response) = requests.next().await {
            assert!(response.status().is_success(), "Expected 200 OK");
            let json_body = response.json_body().await;
            assert!(json_body["data"]["topProducts"].is_array());
            assert!(json_body["errors"].is_null());
        }

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert!(
            products_requests < request_count,
            "expected fewer products subgraph requests than incoming requests when router inflight dedupe is enabled; got {products_requests} for {request_count} incoming requests"
        );
    }

    #[ntex::test]
    async fn should_not_dedupe_inflight_router_mutation_requests() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let request_count = 8;
        let mut requests = FuturesUnordered::new();

        for _ in 0..request_count {
            requests.push(router.send_graphql_request(
                r#"
                mutation {
                    oneofTest(input: { string: "router-dedupe" }) {
                        string
                    }
                }
                "#,
                None,
                None,
            ));
        }

        while let Some(response) = requests.next().await {
            assert!(response.status().is_success(), "Expected 200 OK");
        }

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert!(
            products_requests >= request_count,
            "expected no mutation dedupe at router level; got {products_requests} products requests for {request_count} incoming mutation requests"
        );
    }

    #[ntex::test]
    async fn should_not_share_inflight_dedupe_entry_across_schema_reload() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let initial_supergraph = subgraphs.supergraph(include_str!("../supergraph.graphql"));
        let changed_supergraph = initial_supergraph.replacen("first: Int = 5", "first: Int = 6", 1);
        assert_ne!(initial_supergraph, changed_supergraph);

        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let mock_initial = server
            .mock("GET", "/supergraph")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "text/plain")
            .with_header("etag", "v1")
            .with_body(initial_supergraph)
            .create();

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                supergraph:
                    source: hive
                    endpoint: http://{host}/supergraph
                    key: dummy_key
                    poll_interval: 500ms
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                "#,
            ))
            .build()
            .start()
            .await;

        let query = r#"
            {
                topProducts {
                    name
                    price
                }
            }
        "#;

        let first_request = async { router.send_graphql_request(query, None, None).await };
        let second_request = async {
            let started = Instant::now();
            while subgraphs
                .get_requests_log("products")
                .unwrap_or_default()
                .is_empty()
            {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "first request did not reach products subgraph in time"
                );
                time::sleep(Duration::from_millis(100)).await;
            }

            mock_initial.remove();

            let mock_changed = server
                .mock("GET", "/supergraph")
                .expect_at_least(1)
                .with_status(200)
                .with_header("content-type", "text/plain")
                .with_header("etag", "v2")
                .with_body(changed_supergraph)
                .create();

            wait_until_mock_matched(&mock_changed)
                .await
                .expect("expected schema reload poll to fetch changed supergraph");

            router.send_graphql_request(query, None, None).await
        };

        let (first_response, second_response) = futures::join!(first_request, second_request);

        assert!(
            first_response.status().is_success(),
            "expected first request 200 OK"
        );
        assert!(
            second_response.status().is_success(),
            "expected second request 200 OK"
        );

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert!(
            products_requests >= 2,
            "expected at least two products subgraph requests across schema reload to avoid sharing old in-flight dedupe entry; got {products_requests}"
        );
    }

    #[ntex::test]
    async fn should_use_all_headers_in_router_dedupe_key_by_default() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let query = r#"
            {
                topProducts {
                    name
                    price
                }
            }
        "#;

        let (response_a, response_b) = futures::join!(
            router.send_graphql_request(
                query,
                None,
                some_header_map! {
                    "x-user" => "a"
                },
            ),
            router.send_graphql_request(
                query,
                None,
                some_header_map! {
                    "x-user" => "b"
                },
            )
        );

        assert!(
            response_a.status().is_success(),
            "Expected first request 200 OK"
        );
        assert!(
            response_b.status().is_success(),
            "Expected second request 200 OK"
        );

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert!(
            products_requests >= 2,
            "expected at least two products subgraph requests when all headers are part of dedupe key; got {products_requests}"
        );
    }

    #[ntex::test]
    async fn should_ignore_headers_in_router_dedupe_key_when_headers_is_empty() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                            headers: none
                "#,
            )
            .build()
            .start()
            .await;

        let query = r#"
            {
                topProducts {
                    name
                    price
                }
            }
        "#;

        let (response_a, response_b) = futures::join!(
            router.send_graphql_request(
                query,
                None,
                some_header_map! {
                    "x-user" => "a"
                },
            ),
            router.send_graphql_request(
                query,
                None,
                some_header_map! {
                    "x-user" => "b"
                },
            )
        );

        assert!(
            response_a.status().is_success(),
            "Expected first request 200 OK"
        );
        assert!(
            response_b.status().is_success(),
            "Expected second request 200 OK"
        );

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert_eq!(
            products_requests, 1,
            "expected exactly one products subgraph request when router dedupe ignores headers"
        );
    }

    #[ntex::test]
    async fn should_use_case_insensitive_header_allowlist_in_router_dedupe_key() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                            headers:
                                include: ["X-Tenant"]
                "#,
            )
            .build()
            .start()
            .await;

        let query = r#"
            {
                topProducts {
                    name
                    price
                }
            }
        "#;

        let (response_a, response_b) = futures::join!(
            router.send_graphql_request(
                query,
                None,
                some_header_map! {
                    "x-tenant" => "acme",
                    "authorization" => "Bearer token-a"
                },
            ),
            router.send_graphql_request(
                query,
                None,
                some_header_map! {
                    "X-TENANT" => "acme",
                    "authorization" => "Bearer token-b"
                },
            )
        );

        assert!(
            response_a.status().is_success(),
            "Expected first request 200 OK"
        );
        assert!(
            response_b.status().is_success(),
            "Expected second request 200 OK"
        );

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert_eq!(
            products_requests, 1,
            "expected exactly one products subgraph request when allowlisted header matches case-insensitively"
        );
    }

    #[ntex::test]
    async fn should_partition_router_dedupe_via_plugin_context() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                            headers: none
                plugins:
                    test_dedupe_partition:
                        enabled: true
                "#,
            )
            .register_plugin::<DedupePartitionTestPlugin>()
            .build()
            .start()
            .await;

        let query = r#"
            {
                topProducts {
                    name
                    price
                }
            }
        "#;

        let (response_a, response_b) = futures::join!(
            router
                .send_graphql_request(query, None, some_header_map! { "x-partition" => "alice" },),
            router.send_graphql_request(query, None, some_header_map! { "x-partition" => "bob" },)
        );

        assert!(response_a.status().is_success());
        assert!(response_b.status().is_success());

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert_eq!(
            products_requests, 2,
            "expected requests with different plugin-contributed partitions to never share a dedupe entry"
        );
    }

    #[ntex::test]
    async fn should_share_router_dedupe_partition_via_plugin_context() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                            headers: none
                plugins:
                    test_dedupe_partition:
                        enabled: true
                "#,
            )
            .register_plugin::<DedupePartitionTestPlugin>()
            .build()
            .start()
            .await;

        let query = r#"
            {
                topProducts {
                    name
                    price
                }
            }
        "#;

        let (response_a, response_b) = futures::join!(
            router
                .send_graphql_request(query, None, some_header_map! { "x-partition" => "alice" },),
            router
                .send_graphql_request(query, None, some_header_map! { "x-partition" => "alice" },)
        );

        assert!(response_a.status().is_success());
        assert!(response_b.status().is_success());

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert_eq!(
            products_requests, 1,
            "expected requests with the same plugin-contributed partition to share a dedupe entry"
        );
    }

    #[ntex::test]
    async fn should_partition_router_dedupe_via_validation_hook() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                            headers: none
                plugins:
                    test_validation_dedupe_partition:
                        enabled: true
                "#,
            )
            .register_plugin::<ValidationDedupePartitionTestPlugin>()
            .build()
            .start()
            .await;

        // Two distinct operations that normalize to a request against the same subgraph field,
        // but differ in root-field count so the validation hook contributes different partitions.
        let query_single = r#"
            {
                topProducts {
                    name
                }
            }
        "#;
        let query_double = r#"
            {
                topProducts {
                    name
                }
                topProducts {
                    price
                }
            }
        "#;

        let (response_a, response_b) = futures::join!(
            router.send_graphql_request(query_single, None, None),
            router.send_graphql_request(query_double, None, None)
        );

        assert!(response_a.status().is_success());
        assert!(response_b.status().is_success());

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert_eq!(
            products_requests, 2,
            "expected requests with different validation-hook partitions to never share a dedupe entry"
        );
    }

    #[ntex::test]
    async fn should_share_router_dedupe_partition_via_validation_hook() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                traffic_shaping:
                    all:
                        dedupe_enabled: false
                    router:
                        dedupe:
                            enabled: true
                            headers: none
                plugins:
                    test_validation_dedupe_partition:
                        enabled: true
                "#,
            )
            .register_plugin::<ValidationDedupePartitionTestPlugin>()
            .build()
            .start()
            .await;

        let query = r#"
            {
                topProducts {
                    name
                    price
                }
            }
        "#;

        let (response_a, response_b) = futures::join!(
            router.send_graphql_request(query, None, None),
            router.send_graphql_request(query, None, None)
        );

        assert!(response_a.status().is_success());
        assert!(response_b.status().is_success());

        let products_requests = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .len();

        assert_eq!(
            products_requests, 1,
            "expected requests with the same validation-hook partition to share a dedupe entry"
        );
    }
}
