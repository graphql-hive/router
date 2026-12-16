#[cfg(test)]
mod websocket_e2e_tests {
    use futures::StreamExt;
    use sonic_rs::json;
    use std::collections::HashMap;

    use crate::testkit::{TestRouter, TestSubgraphs};
    use hive_router::executor::executors::{
        graphql_transport_ws::{ConnectionInitPayload, SubscribePayload, WS_SUBPROTOCOL},
        websocket_client::WsClient,
    };
    use hive_router::{
        async_trait,
        http::StatusCode,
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
            plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload},
        },
        GraphQLError,
    };

    #[derive(Default)]
    struct TestWebSocketGraphqlParamsPlugin;

    #[async_trait]
    impl RouterPlugin for TestWebSocketGraphqlParamsPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_websocket_graphql_params"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_params<'exec>(
            &'exec self,
            mut payload: OnGraphQLParamsStartHookPayload<'exec>,
        ) -> OnGraphQLParamsStartHookResult<'exec> {
            assert_eq!(payload.router_http_request.method, http::Method::POST);
            assert_eq!(payload.router_http_request.path, "/graphql");
            let graphql_params = payload
                .graphql_params
                .as_mut()
                .expect("Expected decoded WebSocket GraphQL parameters");
            graphql_params.query = Some(
                "query SelectedByHook { topProducts { name } } query Other { __typename }"
                    .to_string(),
            );
            payload.on_end(|mut payload| {
                payload.graphql_params.operation_name = Some("SelectedByHook".to_string());
                payload.proceed()
            })
        }
    }

    #[derive(Default)]
    struct TestWebSocketGraphqlParamsEarlyResponsePlugin;

    #[async_trait]
    impl RouterPlugin for TestWebSocketGraphqlParamsEarlyResponsePlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_websocket_graphql_params_early_response"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_params<'exec>(
            &'exec self,
            payload: OnGraphQLParamsStartHookPayload<'exec>,
        ) -> OnGraphQLParamsStartHookResult<'exec> {
            payload.end_with_graphql_error(
                GraphQLError::from_message_and_code(
                    "Rejected by GraphQL parameters hook",
                    "GRAPHQL_PARAMS_REJECTED",
                ),
                StatusCode::BAD_REQUEST,
            )
        }
    }

    #[derive(Default)]
    struct TestWebSocketValidationEarlyResponsePlugin;

    #[async_trait]
    impl RouterPlugin for TestWebSocketValidationEarlyResponsePlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_websocket_validation_early_response"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_validation<'exec>(
            &'exec self,
            payload: OnGraphQLValidationStartHookPayload<'exec>,
        ) -> OnGraphQLValidationStartHookResult<'exec> {
            payload.end_with_graphql_error(
                GraphQLError::from_message_and_code(
                    "Rejected by GraphQL validation hook",
                    "GRAPHQL_VALIDATION_REJECTED",
                ),
                StatusCode::BAD_REQUEST,
            )
        }
    }

    #[ntex::test]
    async fn query_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;

        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");

        let execution_request = SubscribePayload {
            query: r#"
                query {
                    topProducts {
                        name
                        upc
                    }
                }
                "#
            .into(),
            ..Default::default()
        };

        let mut stream = client
            .subscribe(execution_request, None)
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        let response = stream.next().await.expect("Expected a response");

        assert!(response.errors.is_none(), "Expected no errors");
        assert!(!response.data.is_null(), "Expected data");

        let next = stream.next().await;
        assert!(next.is_none(), "Expected stream to complete after query");
    }

    #[ntex::test]
    async fn query_over_websocket_with_permessage_deflate() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    permessage_deflate: true
                "#,
            )
            .build()
            .start()
            .await;

        let ws_uri = router
            .serv()
            .url("/graphql")
            .as_str()
            .replace("http://", "ws://")
            .parse::<hive_router::http::Uri>()
            .expect("failed to parse ws url");
        let wsconn =
            hive_router::executor::executors::websocket_client::connect_with_permessage_deflate(
                &ws_uri, None, true,
            )
            .await
            .expect("failed to connect to websocket");

        assert_eq!(
            wsconn
                .response()
                .headers()
                .get(ntex::http::header::SEC_WEBSOCKET_EXTENSIONS)
                .expect("expected the extension to be accepted"),
            "permessage-deflate"
        );
        assert!(wsconn.codec().deflate().is_some());

        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");

        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "{ topProducts { name upc } }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        let response = stream.next().await.expect("Expected a response");
        assert!(response.errors.is_none(), "Expected no errors");
        assert!(!response.data.is_null(), "Expected data");
    }

    #[ntex::test]
    async fn permessage_deflate_is_not_accepted_by_default() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let ws_uri = router
            .serv()
            .url("/graphql")
            .as_str()
            .replace("http://", "ws://")
            .parse::<hive_router::http::Uri>()
            .expect("failed to parse ws url");
        let wsconn =
            hive_router::executor::executors::websocket_client::connect_with_permessage_deflate(
                &ws_uri, None, true,
            )
            .await
            .expect("failed to connect to websocket");

        assert!(wsconn
            .response()
            .headers()
            .get(ntex::http::header::SEC_WEBSOCKET_EXTENSIONS)
            .is_none());
        assert!(wsconn.codec().deflate().is_none());
    }

    #[ntex::test]
    async fn persisted_document_over_websocket() {
        let document_id = "sha256:abc123";
        let manifest =
            tempfile::NamedTempFile::new().expect("Failed to create persisted document manifest");
        std::fs::write(
            manifest.path(),
            sonic_rs::to_string(&json!({
                document_id: "{ topProducts { name } }",
            }))
            .expect("Failed to serialize persisted document manifest"),
        )
        .expect("Failed to write persisted document manifest");

        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                persisted_documents:
                    enabled: true
                    require_id: true
                    storage:
                        type: file
                        path: "{}"
                "#,
                manifest.path().display(),
            ))
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;
        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: String::new(),
                    extensions: Some(HashMap::from([(
                        "persistedQuery".to_string(),
                        json!({ "sha256Hash": document_id }),
                    )])),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("Failed to subscribe");

        let response = stream
            .next()
            .await
            .map(|response| response.expect("WebSocket response failed"))
            .expect("Expected a response");
        assert!(response.errors.is_none(), "Expected no errors");
        assert!(!response.data.is_null(), "Expected data");
        assert!(stream.next().await.is_none(), "Expected stream to complete");
    }

    #[ntex::test]
    async fn graphql_params_hooks_prepare_websocket_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                plugins:
                    test_websocket_graphql_params:
                        enabled: true
                "#,
            )
            .register_plugin::<TestWebSocketGraphqlParamsPlugin>()
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;
        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "not valid GraphQL".to_string(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("failed to subscribe");

        let response = stream
            .next()
            .await
            .map(|response| response.expect("WebSocket response failed"))
            .expect("Expected a response");
        assert!(response.errors.is_none(), "Expected no errors");
        assert!(!response.data.is_null(), "Expected data");
        assert!(stream.next().await.is_none(), "Expected stream to complete");
    }

    #[ntex::test]
    async fn graphql_params_hook_early_response_completes_websocket_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                plugins:
                    test_websocket_graphql_params_early_response:
                        enabled: true
                "#,
            )
            .register_plugin::<TestWebSocketGraphqlParamsEarlyResponsePlugin>()
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;
        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "{ __typename }".to_string(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("failed to subscribe");

        let response = stream
            .next()
            .await
            .map(|response| response.expect("WebSocket response failed"))
            .expect("Expected a response");
        let errors = response.errors.expect("Expected GraphQL errors");
        assert_eq!(
            errors[0].extensions.code.as_deref(),
            Some("GRAPHQL_PARAMS_REJECTED")
        );
        assert!(stream.next().await.is_none(), "Expected stream to complete");
    }

    #[ntex::test]
    async fn validation_hook_early_response_completes_websocket_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                plugins:
                    test_websocket_validation_early_response:
                        enabled: true
                "#,
            )
            .register_plugin::<TestWebSocketValidationEarlyResponsePlugin>()
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;
        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "{ __typename }".to_string(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("failed to subscribe");

        let response = stream
            .next()
            .await
            .map(|response| response.expect("WebSocket response failed"))
            .expect("Expected a response");
        let errors = response.errors.expect("Expected GraphQL errors");
        assert_eq!(
            errors[0].extensions.code.as_deref(),
            Some("GRAPHQL_VALIDATION_REJECTED")
        );
        assert!(stream.next().await.is_none(), "Expected stream to complete");
    }

    #[ntex::test]
    async fn subscription_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                subscriptions:
                    enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;

        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");

        let subscribe_payload = SubscribePayload {
            query: r#"
                subscription {
                    reviewAdded(step: 1, intervalInMs: 0) {
                        id
                        body
                    }
                }
                "#
            .into(),
            ..Default::default()
        };

        let mut stream = client
            .subscribe(subscribe_payload, None)
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        let mut received_count = 0;
        while let Some(response) = stream.next().await {
            assert!(response.errors.is_none(), "Expected no errors");
            assert!(!response.data.is_null(), "Expected data");
            received_count += 1;
        }

        assert_eq!(
            received_count, 11,
            "Expected to receive 11 subscription events"
        );
    }

    #[ntex::test]
    async fn multiple_subscriptions_in_parallel() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                subscriptions:
                    enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;

        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");

        let subscribe_payload1 = SubscribePayload {
            query: r#"
                subscription {
                    reviewAdded(step: 1, intervalInMs: 0) {
                        id
                    }
                }
                "#
            .into(),
            ..Default::default()
        };

        let mut stream1 = client
            .subscribe(subscribe_payload1, None)
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        let subscribe_payload = SubscribePayload {
            query: r#"
                subscription {
                    reviewAdded(step: 2, intervalInMs: 0) {
                        id
                    }
                }
                "#
            .into(),
            ..Default::default()
        };

        let mut stream2 = client
            .subscribe(subscribe_payload, None)
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        let mut count1 = 0;
        let mut count2 = 0;
        let mut done1 = false;
        let mut done2 = false;

        loop {
            if done1 && done2 {
                break;
            }

            tokio::select! {
                maybe_response = stream1.next(), if !done1 => {
                    match maybe_response {
                        Some(response) => {
                            assert!(response.errors.is_none(), "Expected no errors in stream1");
                            count1 += 1;
                        }
                        None => {
                            done1 = true;
                        }
                    }
                }
                maybe_response = stream2.next(), if !done2 => {
                    match maybe_response {
                        Some(response) => {
                            assert!(response.errors.is_none(), "Expected no errors in stream2");
                            count2 += 1;
                        }
                        None => {
                            done2 = true;
                        }
                    }
                }
            }

            if count1 > 0 && count2 > 0 {
                break;
            }
        }

        assert!(
            count1 > 0,
            "Expected to receive at least one event from stream1"
        );
        assert!(
            count2 > 0,
            "Expected to receive at least one event from stream2"
        );
    }

    #[ntex::test]
    async fn header_propagation_from_connection_init_payload() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                headers:
                    all:
                        request:
                            - propagate:
                                named: x-context
                websocket:
                    enabled: true
                    # default headers.source: connection
                "#,
            )
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;

        let mut client = WsClient::new(wsconn)
            .init(Some(ConnectionInitPayload::new(HashMap::from([(
                "x-context".to_string(),
                json!("my-init_payload-value"),
            )]))))
            .await
            .expect("Failed to init WsClient");

        let subscribe_payload = SubscribePayload {
            query: r#"
                query {
                    topProducts {
                        name
                        upc
                    }
                }
                "#
            .into(),
            ..Default::default()
        };

        let mut stream = client
            .subscribe(subscribe_payload, None)
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        stream.next().await.expect("Expected a response");

        let products_requests = subgraphs
            .get_requests_log("products")
            .expect("expected requests sent to products subgraph");
        let last_products_request = products_requests
            .last()
            .expect("expected at least one request to products subgraph");
        assert_eq!(
            last_products_request
                .headers
                .get("x-context")
                .expect("expected x-context header to be present"),
            "my-init_payload-value",
        )
    }

    #[ntex::test]
    async fn header_propagation_from_operation_extensions() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                headers:
                    all:
                        request:
                            - propagate:
                                named: x-context
                websocket:
                    enabled: true
                    headers:
                        source: operation
                "#,
            )
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;

        let mut client = WsClient::new(wsconn)
            .init(None)
            .await
            .expect("Failed to init WsClient");

        let subscribe_payload = SubscribePayload {
            query: r#"
                query {
                    topProducts {
                        name
                        upc
                    }
                }
                "#
            .into(),
            extensions: Some(HashMap::from([(
                "headers".to_string(),
                json!({"x-context": "my-extensions-value"}),
            )])),
            ..Default::default()
        };

        let mut stream = client
            .subscribe(subscribe_payload, None)
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        stream.next().await.expect("Expected a response");

        let products_requests = subgraphs
            .get_requests_log("products")
            .expect("expected requests sent to products subgraph");
        let last_products_request = products_requests
            .last()
            .expect("expected at least one request to products subgraph");
        assert_eq!(
            last_products_request
                .headers
                .get("x-context")
                .expect("expected x-context header to be present"),
            "my-extensions-value",
        )
    }

    #[ntex::test]
    async fn merged_header_propagation_from_both_connection_init_payload_and_operation_extensions()
    {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                headers:
                    all:
                        request:
                            - propagate:
                                named: x-context
                websocket:
                    enabled: true
                    headers:
                        source: both
                        persist: true
                "#,
            )
            .build()
            .start()
            .await;

        let wsconn = router.ws().await;

        let mut client = WsClient::new(wsconn)
            .init(Some(ConnectionInitPayload::new(HashMap::from([(
                "x-context".to_string(),
                json!("my-init_payload-value"),
            )]))))
            .await
            .expect("Failed to init WsClient");

        let subscribe_payload = SubscribePayload {
            query: r#"
                query {
                    topProducts {
                        name
                        upc
                    }
                }
            "#
            .into(),
            extensions: Some(HashMap::from([(
                "headers".to_string(),
                json!({"x-context": "my-extensions-value"}),
            )])),
            ..Default::default()
        };

        // merging headers
        let mut stream = client
            .subscribe(subscribe_payload, None)
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));
        stream.next().await.expect("Expected a response");

        let subscribe_payload = SubscribePayload {
            query: r#"
                query {
                    topProducts {
                        name
                        upc
                    }
                }
            "#
            .into(),
            ..Default::default()
        };

        // missing headers in extensions, should've been merged
        let mut stream = client
            .subscribe(subscribe_payload, None)
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));
        stream.next().await.expect("Expected a response");

        let products_requests = subgraphs
            .get_requests_log("products")
            .expect("expected requests sent to products subgraph");
        let last_products_request = products_requests
            .last()
            .expect("expected at least one request to products subgraph");
        assert_eq!(
            last_products_request
                .headers
                .get("x-context")
                .expect("expected x-context header to be present"),
            "my-extensions-value",
        )
    }

    #[ntex::test]
    async fn should_not_steal_non_upgrade_get_requests_on_same_graphql_path() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let req = router
            .serv()
            .get(router.graphql_path()) // same path as the websocket upgrade endpoint
            .header(http::header::ACCEPT, "application/graphql-response+json")
            .query(&[("query", "{ __typename }")]);

        let res = req.send().await.unwrap();

        assert_eq!(res.status(), http::StatusCode::OK);
        assert_eq!(
            res.header(http::header::CONTENT_TYPE)
                .expect("expected content-type header to be present"),
            "application/graphql-response+json"
        );
    }

    #[ntex::test]
    async fn max_long_lived_clients_holds_a_slot_for_the_websocket_connection_lifetime() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                traffic_shaping:
                    router:
                        max_long_lived_clients: 2
                "#,
            )
            .build()
            .start()
            .await;

        let ws_uri = router
            .serv()
            .url("/graphql")
            .as_str()
            .replace("http://", "ws://")
            .parse::<hive_router::http::Uri>()
            .expect("failed to parse ws url");

        // both open connections hold a slot for as long as they stay connected
        let conn1 = router.ws().await;
        let _conn2 = router.ws().await;

        let rejected =
            hive_router::executor::executors::websocket_client::connect(&ws_uri, None).await;
        assert!(
            rejected.is_err(),
            "third websocket connection should be rejected while two are open"
        );

        // closing a connection frees its slot
        drop(conn1);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        hive_router::executor::executors::websocket_client::connect(&ws_uri, None)
            .await
            .expect("websocket connection should be accepted after a slot was freed");
    }

    #[ntex::test]
    async fn upgrade_headers_take_precedence_over_client_sent_headers() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                headers:
                    all:
                        request:
                            - propagate:
                                named: x-real-ip
                websocket:
                    enabled: true
                    headers:
                        source: both
                        upgrade:
                            - x-real-ip
                "#,
            )
            .build()
            .start()
            .await;

        let ws_url = router
            .serv()
            .url("/graphql")
            .as_str()
            .replace("http://", "ws://");
        let cfg = hive_router::ntex::ws::WsClientConfig::new()
            .set_protocols([WS_SUBPROTOCOL])
            .expect("failed to set protocols")
            .set_header("x-real-ip", "1.2.3.4")
            .expect("failed to set header");
        let wsconn = hive_router::ntex::ws::WsClient::new(ws_url.as_str(), cfg)
            .connect()
            .await
            .expect("failed to connect to websocket")
            .seal();

        let mut client = WsClient::new(wsconn)
            .init(Some(ConnectionInitPayload::new(HashMap::from([(
                "x-real-ip".to_string(),
                json!("6.6.6.6"),
            )]))))
            .await
            .expect("Failed to init WsClient");

        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "{ topProducts { name } }".into(),
                    extensions: Some(HashMap::from([(
                        "headers".to_string(),
                        json!({"x-real-ip": "7.7.7.7"}),
                    )])),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));
        stream.next().await.expect("Expected a response");

        let products_requests = subgraphs
            .get_requests_log("products")
            .expect("expected requests sent to products subgraph");
        let last_products_request = products_requests
            .last()
            .expect("expected at least one request to products subgraph");
        assert_eq!(
            last_products_request
                .headers
                .get("x-real-ip")
                .expect("expected x-real-ip header to be present"),
            "1.2.3.4",
        );

        // an upgrade without the header must not let the client sent value through
        let mut client = WsClient::new(router.ws().await)
            .init(Some(ConnectionInitPayload::new(HashMap::from([(
                "x-real-ip".to_string(),
                json!("6.6.6.6"),
            )]))))
            .await
            .expect("Failed to init WsClient");
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "{ topProducts { name } }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));
        stream.next().await.expect("Expected a response");

        let products_requests = subgraphs
            .get_requests_log("products")
            .expect("expected requests sent to products subgraph");
        let last_products_request = products_requests
            .last()
            .expect("expected at least one request to products subgraph");
        assert!(last_products_request.headers.get("x-real-ip").is_none());
    }

    mod connection_init_hook {
        use super::*;
        use hive_router::{
            ntex::ws,
            plugins::hooks::{
                on_subgraph_execute::{
                    OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
                },
                on_websocket_connection_init::{
                    OnWebSocketConnectionInitHookPayload, OnWebSocketConnectionInitHookResult,
                },
            },
        };
        use sonic_rs::JsonValueTrait;
        use std::time::{Duration, Instant};

        /// Closes connections whose `connection_init` payload has no `token` with `4403`.
        #[derive(Default)]
        struct RequireTokenPlugin;

        #[async_trait]
        impl RouterPlugin for RequireTokenPlugin {
            type Config = ();

            fn plugin_name() -> &'static str {
                "test_require_token"
            }

            fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                payload.initialize_plugin_with_defaults()
            }

            async fn on_websocket_connection_init<'exec>(
                &'exec self,
                payload: &mut OnWebSocketConnectionInitHookPayload<'exec>,
            ) -> OnWebSocketConnectionInitHookResult {
                let has_token = payload
                    .connection_init_payload
                    .as_ref()
                    .is_some_and(|init| init.fields.contains_key("token"));
                if !has_token {
                    return OnWebSocketConnectionInitHookResult::close(4403, "Forbidden");
                }
                OnWebSocketConnectionInitHookResult::Proceed
            }
        }

        /// The user a connection authenticated as in `connection_init`.
        struct ConnectionUser(String);

        /// Authenticates a connection from the `user` field of its `connection_init` payload,
        /// and sends the user to subgraphs in `x-connection-user`.
        #[derive(Default)]
        struct ConnectionUserPlugin;

        #[async_trait]
        impl RouterPlugin for ConnectionUserPlugin {
            type Config = ();

            fn plugin_name() -> &'static str {
                "test_connection_user"
            }

            fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                payload.initialize_plugin_with_defaults()
            }

            async fn on_websocket_connection_init<'exec>(
                &'exec self,
                payload: &mut OnWebSocketConnectionInitHookPayload<'exec>,
            ) -> OnWebSocketConnectionInitHookResult {
                let user = payload
                    .connection_init_payload
                    .as_ref()
                    .and_then(|init| init.fields.get("user"))
                    .and_then(|user| user.as_str())
                    .map(str::to_string);
                let Some(user) = user else {
                    return OnWebSocketConnectionInitHookResult::Proceed;
                };
                payload
                    .request_context
                    .write()
                    .expect("request context lock")
                    .authentication()
                    .set_authenticated(["read:price"]);
                payload.context.insert(ConnectionUser(user));
                OnWebSocketConnectionInitHookResult::Proceed
            }

            async fn on_subgraph_execute<'exec>(
                &'exec self,
                mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
            ) -> OnSubgraphExecuteStartHookResult<'exec> {
                let user = payload
                    .context
                    .get_ref::<ConnectionUser>()
                    .map(|user| http::HeaderValue::from_str(&user.0).expect("valid header"));
                if let Some(user) = user {
                    payload
                        .execution_request
                        .headers
                        .insert("x-connection-user", user);
                }
                payload.proceed()
            }
        }

        /// Takes longer than the connection init timeout before it lets the connection through.
        #[derive(Default)]
        struct SlowPlugin;

        #[async_trait]
        impl RouterPlugin for SlowPlugin {
            type Config = ();

            fn plugin_name() -> &'static str {
                "test_slow"
            }

            fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                payload.initialize_plugin_with_defaults()
            }

            async fn on_websocket_connection_init<'exec>(
                &'exec self,
                _payload: &mut OnWebSocketConnectionInitHookPayload<'exec>,
            ) -> OnWebSocketConnectionInitHookResult {
                tokio::time::sleep(Duration::from_secs(30)).await;
                OnWebSocketConnectionInitHookResult::Proceed
            }
        }

        /// Replaces the `x-context` field of the `connection_init` payload.
        #[derive(Default)]
        struct RewritePayloadPlugin;

        #[async_trait]
        impl RouterPlugin for RewritePayloadPlugin {
            type Config = ();

            fn plugin_name() -> &'static str {
                "test_rewrite_payload"
            }

            fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                payload.initialize_plugin_with_defaults()
            }

            async fn on_websocket_connection_init<'exec>(
                &'exec self,
                payload: &mut OnWebSocketConnectionInitHookPayload<'exec>,
            ) -> OnWebSocketConnectionInitHookResult {
                if let Some(init) = payload.connection_init_payload.as_mut() {
                    init.fields
                        .insert("x-context".to_string(), json!("set-by-plugin"));
                }
                OnWebSocketConnectionInitHookResult::Proceed
            }
        }

        fn config(plugin: &str) -> String {
            format!(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                plugins:
                    {plugin}:
                        enabled: true
                "#
            )
        }

        /// What the router sent after `connection_init`, up to its `connection_ack` or close.
        #[derive(Debug)]
        struct InitOutcome {
            /// Every text frame, `connection_ack` included.
            texts: Vec<String>,
            close: Option<ws::CloseReason>,
        }

        /// Sends `connection_init` with `payload`, then `then` if given, and reads what the
        /// router sends until it acknowledges or closes the connection. The ntex client answers
        /// the router's pings, so only the router's own decision ends the wait.
        async fn connection_init(
            router: &crate::testkit::TestRouter<crate::testkit::Started>,
            payload: &str,
            then: Option<&str>,
        ) -> InitOutcome {
            let conn = router.ws().await;
            let sink = conn.sink();
            let mut receiver = conn.receiver();
            let init = format!(r#"{{"type":"connection_init","payload":{payload}}}"#);
            sink.send(ws::Message::Text(init.into()))
                .await
                .expect("failed to send connection_init");
            if let Some(then) = then {
                sink.send(ws::Message::Text(then.to_string().into()))
                    .await
                    .expect("failed to send a message");
            }

            let mut texts = Vec::new();
            loop {
                match receiver.next().await {
                    Some(Ok(ws::Frame::Text(text))) => {
                        let text = String::from_utf8(text.to_vec()).expect("utf-8 text frame");
                        let acknowledged = text.contains("connection_ack");
                        texts.push(text);
                        if acknowledged {
                            return InitOutcome { texts, close: None };
                        }
                    }
                    Some(Ok(ws::Frame::Close(close))) => return InitOutcome { texts, close },
                    Some(Ok(_)) => {}
                    other => panic!("the connection ended without a close frame: {other:?}"),
                }
            }
        }

        fn close_code(outcome: &InitOutcome) -> Option<u16> {
            outcome.close.as_ref().map(|close| u16::from(close.code))
        }

        async fn first_response(
            client: &mut WsClient<hive_router::executor::executors::websocket_client::Initialized>,
            query: &str,
        ) -> hive_router::executor::response::subgraph_response::SubgraphResponse<'static> {
            client
                .subscribe(
                    SubscribePayload {
                        query: query.to_string(),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .expect("failed to subscribe")
                .next()
                .await
                .expect("expected a response")
                .expect("websocket response failed")
        }

        #[ntex::test]
        async fn acknowledges_a_connection_the_hook_lets_through() {
            let subgraphs = TestSubgraphs::builder().build().start().await;
            let router = TestRouter::builder()
                .with_subgraphs(&subgraphs)
                .inline_config(config("test_require_token"))
                .register_plugin::<RequireTokenPlugin>()
                .build()
                .start()
                .await;

            let mut client = WsClient::new(router.ws().await)
                .init(Some(ConnectionInitPayload::new(HashMap::from([(
                    "token".to_string(),
                    json!("anything"),
                )]))))
                .await
                .expect("the connection should be acknowledged");

            let response = first_response(&mut client, "{ topProducts { name } }").await;
            assert!(response.errors.is_none(), "{:?}", response.errors);
            assert!(!response.data.is_null());
        }

        #[ntex::test]
        async fn closes_with_the_hook_code_and_reason_without_acknowledging() {
            let router = TestRouter::builder()
                .inline_config(config("test_require_token"))
                .register_plugin::<RequireTokenPlugin>()
                .build()
                .start()
                .await;

            let outcome = connection_init(&router, "{}", None).await;

            assert!(
                outcome.texts.is_empty(),
                "nothing before the close: {outcome:?}"
            );
            assert_eq!(
                outcome.close,
                Some(ws::CloseReason {
                    code: ws::CloseCode::from(4403),
                    description: Some("Forbidden".to_string()),
                })
            );
        }

        #[ntex::test]
        async fn state_set_by_the_hook_reaches_every_operation_of_its_connection_only() {
            let subgraphs = TestSubgraphs::builder().build().start().await;
            let router = TestRouter::builder()
                .with_subgraphs(&subgraphs)
                .inline_config(
                    r#"
                    supergraph:
                        source: file
                        path: supergraph-authz.graphql
                    websocket:
                        enabled: true
                    plugins:
                        test_connection_user:
                            enabled: true
                    "#,
                )
                .register_plugin::<ConnectionUserPlugin>()
                .build()
                .start()
                .await;
            const QUERY: &str = "{ me { id } topProducts(first: 1) { upc price } }";
            let accounts_requests = || subgraphs.get_requests_log("accounts").unwrap_or_default();

            let mut authenticated = WsClient::new(router.ws().await)
                .init(Some(ConnectionInitPayload::new(HashMap::from([(
                    "user".to_string(),
                    json!("user-1"),
                )]))))
                .await
                .expect("the connection should be acknowledged");
            // every operation of the connection, not only the first one
            for _ in 0..2 {
                let response = first_response(&mut authenticated, QUERY).await;
                assert!(response.errors.is_none(), "{:?}", response.errors);
            }
            let requests = accounts_requests();
            assert_eq!(requests.len(), 2);
            for request in &requests {
                assert_eq!(
                    request
                        .headers
                        .get("x-connection-user")
                        .expect("the user from connection_init"),
                    "user-1"
                );
            }

            // a connection the hook didn't authenticate sees none of it
            let mut anonymous = WsClient::new(router.ws().await)
                .init(None)
                .await
                .expect("the connection should be acknowledged");
            let response = first_response(&mut anonymous, QUERY).await;
            let errors = response.errors.expect("me and price are denied");
            assert_eq!(errors.len(), 2, "{errors:?}");
            assert_eq!(accounts_requests().len(), 2, "a denied field isn't fetched");
            let response =
                first_response(&mut anonymous, "{ topProducts(first: 1) { upc } }").await;
            assert!(response.errors.is_none(), "{:?}", response.errors);
            let products_requests = subgraphs
                .get_requests_log("products")
                .expect("products was requested");
            assert!(products_requests
                .last()
                .expect("a products request")
                .headers
                .get("x-connection-user")
                .is_none());
        }

        #[ntex::test]
        async fn the_connection_init_timeout_covers_a_slow_hook() {
            let router = TestRouter::builder()
                .inline_config(config("test_slow"))
                .register_plugin::<SlowPlugin>()
                .build()
                .start()
                .await;

            let started = Instant::now();
            let outcome = connection_init(&router, "{}", None).await;

            assert!(
                outcome.texts.is_empty(),
                "nothing before the close: {outcome:?}"
            );
            assert_eq!(close_code(&outcome), Some(4408));
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "closed by the timeout, not after the hook, took {:?}",
                started.elapsed()
            );
        }

        #[ntex::test]
        async fn an_operation_before_the_hook_acknowledges_closes_with_4401() {
            let router = TestRouter::builder()
                .inline_config(config("test_slow"))
                .register_plugin::<SlowPlugin>()
                .build()
                .start()
                .await;

            let outcome = connection_init(
                &router,
                "{}",
                Some(r#"{"type":"subscribe","id":"1","payload":{"query":"{ __typename }"}}"#),
            )
            .await;

            assert!(
                outcome.texts.is_empty(),
                "nothing before the close: {outcome:?}"
            );
            assert_eq!(close_code(&outcome), Some(4401));
        }

        #[ntex::test]
        async fn the_hook_can_change_the_connection_init_payload() {
            let subgraphs = TestSubgraphs::builder().build().start().await;
            let router = TestRouter::builder()
                .with_subgraphs(&subgraphs)
                .inline_config(
                    r#"
                    supergraph:
                        source: file
                        path: supergraph.graphql
                    headers:
                        all:
                            request:
                                - propagate:
                                    named: x-context
                    websocket:
                        enabled: true
                    plugins:
                        test_rewrite_payload:
                            enabled: true
                    "#,
                )
                .register_plugin::<RewritePayloadPlugin>()
                .build()
                .start()
                .await;

            let mut client = WsClient::new(router.ws().await)
                .init(Some(ConnectionInitPayload::new(HashMap::from([(
                    "x-context".to_string(),
                    json!("sent-by-client"),
                )]))))
                .await
                .expect("the connection should be acknowledged");
            first_response(&mut client, "{ topProducts { name } }").await;

            let products_requests = subgraphs
                .get_requests_log("products")
                .expect("products was requested");
            assert_eq!(
                products_requests
                    .last()
                    .expect("a products request")
                    .headers
                    .get("x-context")
                    .expect("the header from connection_init"),
                "set-by-plugin"
            );
        }

        #[ntex::test]
        async fn the_acknowledgement_is_unchanged_without_the_hook() {
            let without_plugins = TestRouter::builder()
                .inline_config(
                    r#"
                    supergraph:
                        source: file
                        path: supergraph.graphql
                    websocket:
                        enabled: true
                    "#,
                )
                .build()
                .start()
                .await;
            // a plugin that only implements other hooks
            let with_other_hooks = TestRouter::builder()
                .inline_config(config("test_websocket_graphql_params"))
                .register_plugin::<TestWebSocketGraphqlParamsPlugin>()
                .build()
                .start()
                .await;

            for router in [&without_plugins, &with_other_hooks] {
                let outcome = connection_init(router, r#"{"token":"anything"}"#, None).await;
                assert_eq!(
                    outcome.texts,
                    vec![r#"{"type":"connection_ack"}"#.to_string()]
                );
                assert!(outcome.close.is_none());
            }
        }
    }
}
