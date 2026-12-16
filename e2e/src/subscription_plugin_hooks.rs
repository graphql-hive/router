//! `on_subgraph_execute` on the subscribe path: it runs once when the router subscribes to the
//! subgraph, a plugin can replace the executor the events come from, or answer itself.

#[cfg(test)]
mod subscription_plugin_hooks_e2e_tests {
    use std::{collections::HashMap, sync::Arc, time::Duration};

    use bytes::Bytes;
    use futures::{stream, StreamExt};
    use hive_router::{
        async_trait,
        executor::{
            executors::{
                common::{SubgraphExecutionRequest, SubgraphExecutor, SubgraphExecutorBoxedArc},
                error::SubgraphExecutorError,
                graphql_transport_ws::{ConnectionInitPayload, SubscribePayload},
                websocket_client::WsClient,
            },
            plugin_context::PluginRequestState,
            response::subgraph_response::SubgraphResponse,
        },
        http::{HeaderValue, StatusCode, Uri},
        plugins::{
            hooks::{
                on_graphql_params::{
                    OnGraphQLParamsStartHookPayload, OnGraphQLParamsStartHookResult,
                },
                on_http_request::{OnHttpRequestHookFuture, OnHttpRequestHookPayload},
                on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
                on_subgraph_execute::{
                    OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
                },
            },
            plugin_trait::{RouterPlugin, StartHookPayload},
        },
        query_planner::state::supergraph_state::OperationKind,
        GraphQLError,
    };
    use insta::assert_snapshot;
    use ntex::http;

    use crate::testkit::{
        some_header_map, ClientResponseExt, Started, TestRouter, TestRouterBuilder, TestSubgraphs,
    };

    const SUBSCRIPTION: &str = r#"
        subscription {
            reviewAdded(intervalInMs: 0) {
                product {
                    upc
                }
            }
        }
    "#;

    /// Needs the products subgraph for the products' names.
    const SUBSCRIPTION_WITH_ENTITIES: &str = r#"
        subscription {
            reviewAdded(intervalInMs: 0) {
                product {
                    upc
                    name
                }
            }
        }
    "#;

    fn router_config(plugins: &[&str]) -> String {
        let mut config = String::from(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            subscriptions:
                enabled: true
            websocket:
                enabled: true
            "#,
        );
        if !plugins.is_empty() {
            config.push_str("\n            plugins:");
        }
        for plugin in plugins {
            config.push_str(&format!(
                "\n                {plugin}:\n                    enabled: true"
            ));
        }
        config
    }

    fn sse() -> Option<::http::HeaderMap> {
        some_header_map! {
            http::header::ACCEPT => "text/event-stream"
        }
    }

    /// Sends the subscription over WebSocket, and collects its events.
    async fn ws_events(
        router: &TestRouter<Started>,
        init_payload: Option<ConnectionInitPayload>,
    ) -> Vec<SubgraphResponse<'static>> {
        let mut client = WsClient::new(router.ws().await)
            .init(init_payload)
            .await
            .expect("Failed to init WsClient");
        let stream = client
            .subscribe(
                SubscribePayload {
                    query: SUBSCRIPTION.to_string(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("Failed to subscribe");
        ntex::time::timeout(Duration::from_secs(5), stream.collect::<Vec<_>>())
            .await
            .expect("the subscription should complete within 5s")
            .into_iter()
            .map(|response| response.expect("WebSocket response failed"))
            .collect()
    }

    fn data(responses: &[SubgraphResponse<'static>]) -> Vec<String> {
        responses
            .iter()
            .map(|response| sonic_rs::to_string(&response.data).unwrap())
            .collect()
    }

    macro_rules! header_plugin {
        ($plugin:ident, $name:literal, $header:literal) => {
            #[derive(Default)]
            struct $plugin;

            #[async_trait]
            impl RouterPlugin for $plugin {
                type Config = ();

                fn plugin_name() -> &'static str {
                    $name
                }

                fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                    payload.initialize_plugin_with_defaults()
                }

                async fn on_subgraph_execute<'exec>(
                    &'exec self,
                    mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
                ) -> OnSubgraphExecuteStartHookResult<'exec> {
                    payload
                        .execution_request
                        .headers
                        .insert($header, HeaderValue::from_static($name));
                    payload.proceed()
                }
            }
        };
    }

    header_plugin!(FirstHeaderPlugin, "test_first_header", "x-first");
    header_plugin!(SecondHeaderPlugin, "test_second_header", "x-second");

    #[ntex::test]
    async fn hook_changes_reach_the_subgraph_subscription() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(router_config(&["test_first_header", "test_second_header"]))
            .register_plugin::<FirstHeaderPlugin>()
            .register_plugin::<SecondHeaderPlugin>()
            .build()
            .start()
            .await;

        let res = router.send_graphql_request(SUBSCRIPTION, None, sse()).await;
        assert_eq!(res.status(), 200, "Expected 200 OK");
        let body = res.string_body().await;
        assert!(body.contains("event: complete"), "{body}");

        let requests = subgraphs
            .get_requests_log("reviews")
            .expect("expected the subscription to reach the reviews subgraph");
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].headers.get("x-first").unwrap(),
            "test_first_header"
        );
        assert_eq!(
            requests[0].headers.get("x-second").unwrap(),
            "test_second_header"
        );
    }

    /// Serves `reviewAdded` events from memory.
    struct ReviewEventsExecutor {
        endpoint: Uri,
    }

    #[async_trait]
    impl SubgraphExecutor for ReviewEventsExecutor {
        fn executor_name(&self) -> &str {
            "review_events"
        }

        fn endpoint(&self) -> &Uri {
            &self.endpoint
        }

        async fn execute<'a>(
            &self,
            _execution_request: SubgraphExecutionRequest<'a>,
            _timeout: Option<Duration>,
            _plugin_req_state: Option<&'a PluginRequestState<'a>>,
        ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
            Err(SubgraphExecutorError::MalformedResponse(None))
        }

        async fn subscribe<'a>(
            &self,
            _execution_request: SubgraphExecutionRequest<'a>,
            _timeout: Option<Duration>,
        ) -> Result<
            futures::stream::BoxStream<
                'static,
                Result<SubgraphResponse<'static>, SubgraphExecutorError>,
            >,
            SubgraphExecutorError,
        > {
            let events = [
                r#"{"data":{"reviewAdded":{"product":{"__typename":"Product","upc":"1"}}}}"#,
                r#"{"data":{"reviewAdded":{"product":{"__typename":"Product","upc":"2"}}}}"#,
            ]
            .map(|event| {
                SubgraphResponse::deserialize_from_bytes(Bytes::from_static(event.as_bytes()), None)
            });
            Ok(stream::iter(events).boxed())
        }
    }

    struct ReplaceExecutorPlugin {
        executor: SubgraphExecutorBoxedArc,
    }

    impl Default for ReplaceExecutorPlugin {
        fn default() -> Self {
            Self {
                executor: Arc::new(Box::new(ReviewEventsExecutor {
                    endpoint: Uri::from_static("http://review-events"),
                })),
            }
        }
    }

    #[async_trait]
    impl RouterPlugin for ReplaceExecutorPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_replace_subscription_executor"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            payload.executor = self.executor.clone();
            payload.proceed()
        }
    }

    async fn router_with<P: RouterPlugin>(
        subgraphs: &TestSubgraphs<Started>,
        plugin: &str,
    ) -> TestRouter<Started> {
        router_builder(subgraphs, &[plugin])
            .register_plugin::<P>()
            .build()
            .start()
            .await
    }

    fn router_builder(subgraphs: &TestSubgraphs<Started>, plugins: &[&str]) -> TestRouterBuilder {
        TestRouter::builder()
            .with_subgraphs(subgraphs)
            .inline_config(router_config(plugins))
    }

    #[ntex::test]
    async fn replaced_executor_streams_its_events() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router =
            router_with::<ReplaceExecutorPlugin>(&subgraphs, "test_replace_subscription_executor")
                .await;

        let res = router
            .send_graphql_request(SUBSCRIPTION_WITH_ENTITIES, None, sse())
            .await;
        assert_eq!(res.status(), 200, "Expected 200 OK");

        assert_snapshot!(res.string_body().await, @r#"
        event: next
        data: {"data":{"reviewAdded":{"product":{"upc":"1","name":"Table"}}}}

        event: next
        data: {"data":{"reviewAdded":{"product":{"upc":"2","name":"Couch"}}}}

        event: complete
        "#);
        assert!(
            subgraphs.get_requests_log("reviews").is_none(),
            "the reviews subgraph should not be subscribed to"
        );
        // the rest of the plan ran for each event
        assert_eq!(subgraphs.get_requests_log("products").unwrap().len(), 2);
    }

    #[ntex::test]
    async fn replaced_executor_streams_its_events_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router =
            router_with::<ReplaceExecutorPlugin>(&subgraphs, "test_replace_subscription_executor")
                .await;

        let events = ws_events(&router, None).await;

        assert_eq!(
            data(&events),
            [
                r#"{"reviewAdded":{"product":{"upc":"1"}}}"#,
                r#"{"reviewAdded":{"product":{"upc":"2"}}}"#
            ]
        );
        assert!(subgraphs.get_requests_log("reviews").is_none());
    }

    #[derive(Default)]
    struct RespondPlugin;

    #[async_trait]
    impl RouterPlugin for RespondPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_respond_to_subscription"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            payload.end_with_graphql_error(
                GraphQLError::from_message_and_code("Not allowed", "SUBSCRIBE_REJECTED"),
                StatusCode::FORBIDDEN,
            )
        }
    }

    #[ntex::test]
    async fn plugin_response_is_the_only_event() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RespondPlugin>(&subgraphs, "test_respond_to_subscription").await;

        let res = router.send_graphql_request(SUBSCRIPTION, None, sse()).await;
        assert_eq!(res.status(), 200, "Expected 200 OK");

        assert_snapshot!(res.string_body().await, @r#"
        event: next
        data: {"data":null,"errors":[{"message":"Not allowed","extensions":{"code":"SUBSCRIBE_REJECTED"}}]}

        event: complete
        "#);
        assert!(subgraphs.get_requests_log("reviews").is_none());
    }

    #[ntex::test]
    async fn plugin_response_is_the_only_event_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RespondPlugin>(&subgraphs, "test_respond_to_subscription").await;

        let events = ws_events(&router, None).await;

        assert_eq!(events.len(), 1);
        let errors = events[0].errors.as_ref().expect("Expected GraphQL errors");
        assert_eq!(
            errors[0].extensions.code.as_deref(),
            Some("SUBSCRIBE_REJECTED")
        );
        assert!(subgraphs.get_requests_log("reviews").is_none());
    }

    /// What `on_http_request` stored, on the WebSocket connection for a subscription over
    /// WebSocket.
    struct HttpRequestData(String);

    /// Copies the state of the request to the subgraph request's headers.
    #[derive(Default)]
    struct RequestStatePlugin;

    #[async_trait]
    impl RouterPlugin for RequestStatePlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_request_state"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        fn on_http_request<'req>(
            &'req self,
            payload: OnHttpRequestHookPayload<'req>,
        ) -> OnHttpRequestHookFuture<'req> {
            Box::pin(async move {
                let path = payload.router_http_request.path().to_string();
                payload.context.insert(HttpRequestData(path));
                payload.proceed()
            })
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            let from_http_request = payload
                .context
                .get_ref::<HttpRequestData>()
                .map(|data| data.0.clone())
                .unwrap_or_default();
            let client = payload
                .router_http_request
                .headers
                .get("x-client")
                .map(|value| value.as_bytes().to_vec())
                .unwrap_or_default();
            let kind = payload
                .request_context
                .read()
                .ok()
                .and_then(|read| read.operation().kind().cloned());
            let kind = match kind {
                Some(OperationKind::Subscription) => "subscription",
                Some(_) => "other",
                None => "unknown",
            };

            let headers = &mut payload.execution_request.headers;
            headers.insert(
                "x-from-http-request",
                HeaderValue::from_str(&from_http_request).unwrap(),
            );
            headers.insert("x-client", HeaderValue::from_bytes(&client).unwrap());
            headers.insert("x-operation-kind", HeaderValue::from_static(kind));
            payload.proceed()
        }
    }

    /// The headers the request state plugin set on the subscription to the subgraph.
    fn request_state_headers(subgraphs: &TestSubgraphs<Started>) -> [String; 3] {
        let requests = subgraphs
            .get_requests_log("reviews")
            .expect("expected the subscription to reach the reviews subgraph");
        assert_eq!(requests.len(), 1);
        ["x-from-http-request", "x-client", "x-operation-kind"].map(|name| {
            requests[0]
                .headers
                .get(name)
                .unwrap_or_else(|| panic!("expected the {name} header"))
                .to_str()
                .unwrap()
                .to_string()
        })
    }

    async fn assert_request_state_over_http(accept: &'static str) {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RequestStatePlugin>(&subgraphs, "test_request_state").await;

        let res = router
            .send_graphql_request(
                SUBSCRIPTION,
                None,
                some_header_map! {
                    http::header::ACCEPT => accept,
                    "x-client" => "http-client"
                },
            )
            .await;
        assert_eq!(res.status(), 200, "Expected 200 OK");
        res.string_body().await;

        assert_eq!(
            request_state_headers(&subgraphs),
            ["/graphql", "http-client", "subscription"]
        );
    }

    #[ntex::test]
    async fn hook_reads_the_request_state_over_sse() {
        assert_request_state_over_http("text/event-stream").await;
    }

    #[ntex::test]
    async fn hook_reads_the_request_state_over_multipart() {
        assert_request_state_over_http("multipart/mixed;subscriptionSpec=1.0").await;
    }

    #[ntex::test]
    async fn hook_reads_the_request_state_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RequestStatePlugin>(&subgraphs, "test_request_state").await;

        // the upgrade request stored the path, the init payload carries the headers
        let events = ws_events(
            &router,
            Some(ConnectionInitPayload {
                fields: HashMap::from([("x-client".to_string(), "ws-client".into())]),
            }),
        )
        .await;
        assert!(!events.is_empty());

        assert_eq!(
            request_state_headers(&subgraphs),
            ["/graphql", "ws-client", "subscription"]
        );
    }

    /// Implements every hook but `on_subgraph_execute`.
    #[derive(Default)]
    struct OtherHooksPlugin;

    #[async_trait]
    impl RouterPlugin for OtherHooksPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_other_hooks"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_params<'exec>(
            &'exec self,
            payload: OnGraphQLParamsStartHookPayload<'exec>,
        ) -> OnGraphQLParamsStartHookResult<'exec> {
            payload.proceed()
        }
    }

    #[ntex::test]
    async fn plugins_without_the_hook_change_nothing() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let without_plugins = router_builder(&subgraphs, &[]).build().start().await;
        let with_plugin = router_with::<OtherHooksPlugin>(&subgraphs, "test_other_hooks").await;

        let expected = without_plugins
            .send_graphql_request(SUBSCRIPTION, None, sse())
            .await
            .string_body()
            .await;
        let body = with_plugin
            .send_graphql_request(SUBSCRIPTION, None, sse())
            .await
            .string_body()
            .await;

        assert_eq!(body, expected);
        assert!(body.matches("event: next").count() > 1, "{body}");
        assert_eq!(subgraphs.get_requests_log("reviews").unwrap().len(), 2);
    }
}
