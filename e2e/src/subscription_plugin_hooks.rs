//! `on_subgraph_execute` on the subscribe path: it runs once when the router subscribes to the
//! subgraph, a plugin can change the request, replace the executor the events come from, or
//! answer itself.

#[cfg(test)]
mod subscription_plugin_hooks_e2e_tests {
    use std::{
        collections::{hash_map::DefaultHasher, HashMap},
        hash::{Hash, Hasher},
        marker::PhantomData,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            LazyLock, Mutex,
        },
        time::Duration,
    };

    use bytes::Bytes;
    use futures::{stream, StreamExt};
    use hive_router::{
        async_trait,
        background_tasks::CancellationToken,
        config::traffic_shaping::DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT,
        executor::{
            executors::{
                common::{
                    ConnectionFingerprint, SubgraphExecutionRequest, SubgraphExecutor,
                    SubgraphExecutorBoxedArc,
                },
                error::SubgraphExecutorError,
                graphql_transport_ws::{ClientMessage, ConnectionInitPayload, SubscribePayload},
                websocket_client::WsClient,
            },
            plugin_context::PluginRequestState,
            response::{subgraph_response::SubgraphResponse, value::Value},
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
                    OnSubgraphExecuteEndHookPayload, OnSubgraphExecuteStartHookPayload,
                    OnSubgraphExecuteStartHookResult,
                },
            },
            plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload},
        },
        telemetry::logging::targets,
        GraphQLError,
    };
    use insta::assert_snapshot;
    use ntex::{client::ClientResponse, http};
    use tokio::sync::Notify;

    use crate::testkit::{
        connection_init_log::ConnectionInitLog,
        metric_sum, scrape_metrics, some_header_map,
        stdout::CaptureStdoutExt,
        websocket::{RawFrame, RawWebSocketClient},
        ClientResponseExt, Started, TestRouter, TestSubgraphs,
    };

    const WAIT: Duration = Duration::from_secs(5);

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

    /// Runs until the client leaves.
    const LOOPING_SUBSCRIPTION: &str = r#"
        subscription {
            reviewAddedLooping(intervalInMs: 20) {
                id
            }
        }
    "#;

    const MULTIPART: &str = "multipart/mixed;subscriptionSpec=1.0";

    /// A router with the test subgraphs, subscriptions and client WebSockets on, and one plugin.
    fn config(plugin: &str) -> String {
        format!(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            subscriptions:
                enabled: true
            websocket:
                enabled: true
            plugins:
                {plugin}:
                    enabled: true
            "#
        )
    }

    async fn router_with<P: RouterPlugin>(
        subgraphs: &TestSubgraphs<Started>,
    ) -> TestRouter<Started> {
        TestRouter::builder()
            .with_subgraphs(subgraphs)
            .inline_config(config(P::plugin_name()))
            .register_plugin::<P>()
            .build()
            .start()
            .await
    }

    fn sse() -> Option<::http::HeaderMap> {
        some_header_map! {
            http::header::ACCEPT => "text/event-stream"
        }
    }

    /// Waits for the first complete SSE event, which can span multiple response chunks.
    async fn first_event(
        router: &TestRouter<Started>,
        query: &str,
        headers: Option<::http::HeaderMap>,
    ) -> (ClientResponse, String) {
        tokio::time::timeout(WAIT, async {
            let mut response = router.send_graphql_request(query, None, headers).await;
            assert_eq!(response.status(), 200);

            let mut body = Vec::new();
            loop {
                let chunk = response
                    .next()
                    .await
                    .expect("the subscription should not end before its first event")
                    .expect("the subscription's first event should be readable");
                body.extend_from_slice(&chunk);
                if let Some(end) = body.windows(2).position(|pair| pair == b"\n\n") {
                    body.truncate(end);
                    return (
                        response,
                        String::from_utf8(body).expect("the event should be UTF-8"),
                    );
                }
            }
        })
        .await
        .expect("the subscription should send an event within 5s")
    }

    async fn body(
        router: &TestRouter<Started>,
        query: &str,
        headers: Option<::http::HeaderMap>,
    ) -> String {
        tokio::time::timeout(WAIT, async {
            let response = router.send_graphql_request(query, None, headers).await;
            assert_eq!(response.status(), 200);
            response.string_body().await
        })
        .await
        .expect("the subscription should complete within 5s")
    }

    /// Sends the subscription over WebSocket, and collects its events.
    async fn ws_events(
        router: &TestRouter<Started>,
        init_payload: Option<ConnectionInitPayload>,
    ) -> Vec<SubgraphResponse<'static>> {
        tokio::time::timeout(WAIT, async {
            let mut client = WsClient::new(router.ws().await)
                .init(init_payload, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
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
            stream
                .map(|response| response.expect("WebSocket response failed"))
                .collect()
                .await
        })
        .await
        .expect("the subscription should complete within 5s")
    }

    fn data(responses: &[SubgraphResponse<'static>]) -> Vec<String> {
        responses
            .iter()
            .map(|response| sonic_rs::to_string(&response.data).unwrap())
            .collect()
    }

    /// Waits until `flag` is set.
    async fn wait_for(flag: &AtomicBool, what: &str) {
        tokio::time::timeout(WAIT, async {
            while !flag.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} within 5s"));
    }

    // the plugins of #2060's tests: a header with an end callback, and a second plugin that reads
    // it or answers with the client's `x-review` header

    #[derive(Default)]
    struct AddHeader;

    #[async_trait]
    impl RouterPlugin for AddHeader {
        type Config = ();

        fn plugin_name() -> &'static str {
            "add_header"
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
                .insert("x-first", "injected".parse().unwrap());
            payload.on_end(|mut end: OnSubgraphExecuteEndHookPayload<'exec>| {
                end.execution_result.data =
                    Value::Object(vec![("reviewAdded", end.execution_result.data)]);
                end.proceed()
            })
        }
    }

    #[derive(Default)]
    struct SecondPlugin;

    #[async_trait]
    impl RouterPlugin for SecondPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "second"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            if let Some(review) = payload.router_http_request.headers.get("x-review") {
                return payload.end_with_response(SubgraphResponse {
                    data: sonic_rs::from_slice(review.as_bytes()).unwrap(),
                    ..Default::default()
                });
            }
            let headers = &mut payload.execution_request.headers;
            headers.insert("x-second", headers["x-first"].clone());
            payload.proceed()
        }
    }

    /// Subscribes over SSE with `add_header`, and `second` when asked, and reads the whole body.
    async fn subscribe(
        second: bool,
        query: &str,
        review: Option<&str>,
    ) -> (TestSubgraphs<Started>, String) {
        let subgraphs = TestSubgraphs::builder()
            .with_http_streaming_subscriptions_protocol(
                subgraphs::HTTPStreamingSubscriptionProtocol::SseOnly,
            )
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                supergraph: {{ source: file, path: supergraph.graphql }}
                subscriptions: {{ enabled: true }}
                plugins:
                  add_header: {{ enabled: true }}
                  second: {{ enabled: {second} }}
                "#,
            ))
            .register_plugin::<AddHeader>()
            .register_plugin::<SecondPlugin>()
            .build()
            .start()
            .await;
        let mut headers = ::http::HeaderMap::new();
        headers.insert(http::header::ACCEPT, "text/event-stream".parse().unwrap());
        if let Some(review) = review {
            headers.insert("x-review", review.parse().unwrap());
        }
        let body = body(&router, query, Some(headers)).await;
        (subgraphs, body)
    }

    #[ntex::test]
    async fn chains_plugins_on_subscription_setup() {
        let (subgraphs, _) = subscribe(true, SUBSCRIPTION, None).await;
        let requests = subgraphs.get_requests_log("reviews").unwrap();
        assert_eq!(requests[0].headers["x-first"], "injected");
        assert_eq!(requests[0].headers["x-second"], "injected");
    }

    #[ntex::test]
    async fn plugin_response_is_resolved_with_the_rest_of_the_plan() {
        let (subgraphs, body) = subscribe(
            true,
            SUBSCRIPTION_WITH_ENTITIES,
            Some(r#"{"product":{"__typename":"Product","upc":"1"}}"#),
        )
        .await;

        insta::assert_snapshot!(body, @r#"
        event: next
        data: {"data":{"reviewAdded":{"product":{"upc":"1","name":"Table"}}}}

        event: complete
        "#);
        assert!(subgraphs.get_requests_log("reviews").is_none());
        assert_eq!(subgraphs.get_requests_log("products").unwrap().len(), 1);
    }

    #[ntex::test]
    async fn fetches_that_resolve_the_events_dont_run_the_hook() {
        let (subgraphs, body) = subscribe(false, SUBSCRIPTION_WITH_ENTITIES, None).await;
        assert!(body.contains(r#""name":"Table""#), "{body}");

        let reviews = subgraphs.get_requests_log("reviews").unwrap();
        assert_eq!(reviews[0].headers["x-first"], "injected");
        // the hook runs once, for the subscription. The products fetches of each event don't
        // run it, so they don't get the header
        let products = subgraphs.get_requests_log("products").unwrap();
        assert!(!products.is_empty());
        assert!(products
            .iter()
            .all(|request| request.headers.get("x-first").is_none()));
    }

    type SubgraphResponseStream = futures::stream::BoxStream<
        'static,
        Result<SubgraphResponse<'static>, SubgraphExecutorError>,
    >;

    fn review_event(upc: u8) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        let body = format!(
            r#"{{"data":{{"reviewAdded":{{"product":{{"__typename":"Product","upc":"{upc}"}}}}}}}}"#
        );
        SubgraphResponse::deserialize_from_bytes(Bytes::from(body), None)
    }

    /// The events a plugin's own executor serves for `reviewAdded`.
    trait ReviewEvents: Send + Sync + 'static {
        /// The name of the plugin that sets the executor.
        const PLUGIN: &'static str;

        fn subscribe() -> Result<SubgraphResponseStream, SubgraphExecutorError>;
    }

    /// Serves `reviewAdded` events from `E`.
    struct EventsExecutor<E> {
        endpoint: Uri,
        _events: PhantomData<E>,
    }

    #[async_trait]
    impl<E: ReviewEvents> SubgraphExecutor for EventsExecutor<E> {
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
        ) -> Result<SubgraphResponseStream, SubgraphExecutorError> {
            E::subscribe()
        }
    }

    /// Replaces the executor of the reviews subgraph with one that serves `E`.
    struct ReplaceExecutorPlugin<E> {
        executor: SubgraphExecutorBoxedArc,
        _events: PhantomData<E>,
    }

    impl<E: ReviewEvents> Default for ReplaceExecutorPlugin<E> {
        fn default() -> Self {
            Self {
                executor: EventsExecutor::<E> {
                    endpoint: Uri::from_static("http://review-events"),
                    _events: PhantomData,
                }
                .to_boxed_arc(),
                _events: PhantomData,
            }
        }
    }

    #[async_trait]
    impl<E: ReviewEvents> RouterPlugin for ReplaceExecutorPlugin<E> {
        type Config = ();

        fn plugin_name() -> &'static str {
            E::PLUGIN
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            // only the subscription's own subgraph, the others keep their executors
            if payload.subgraph_name != "reviews" {
                return payload.proceed();
            }
            payload.executor = self.executor.clone();
            payload.proceed()
        }
    }

    /// Two events, then the subscription completes.
    struct TwoEvents;

    impl ReviewEvents for TwoEvents {
        const PLUGIN: &'static str = "test_two_events";

        fn subscribe() -> Result<SubgraphResponseStream, SubgraphExecutorError> {
            Ok(stream::iter([review_event(1), review_event(2)]).boxed())
        }
    }

    #[ntex::test]
    async fn replaced_executor_streams_its_events() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<ReplaceExecutorPlugin<TwoEvents>>(&subgraphs).await;

        let body = body(&router, SUBSCRIPTION_WITH_ENTITIES, sse()).await;
        assert_snapshot!(body, @r#"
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
        // the rest of the plan ran for each event: one products fetch per event, as the two
        // events are resolved one after the other and don't share an entity
        assert_eq!(subgraphs.get_requests_log("products").unwrap().len(), 2);
    }

    #[ntex::test]
    async fn replaced_executor_streams_its_events_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<ReplaceExecutorPlugin<TwoEvents>>(&subgraphs).await;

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

    /// One event, then an error.
    struct EventThenError;

    impl ReviewEvents for EventThenError {
        const PLUGIN: &'static str = "test_event_then_error";

        fn subscribe() -> Result<SubgraphResponseStream, SubgraphExecutorError> {
            let events = [
                review_event(1),
                Err(SubgraphExecutorError::MalformedResponse(None)),
                review_event(2),
            ];
            Ok(stream::iter(events).boxed())
        }
    }

    #[ntex::test]
    async fn replaced_executors_error_event_ends_the_subscription() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<ReplaceExecutorPlugin<EventThenError>>(&subgraphs).await;

        let body = body(&router, SUBSCRIPTION, sse()).await;
        // the event, the masked error, and nothing after it
        assert_snapshot!(body, @r#"
        event: next
        data: {"data":{"reviewAdded":{"product":{"upc":"1"}}}}

        event: next
        data: {"errors":[{"message":"Unexpected error","extensions":{"code":"SUBREQUEST_MALFORMED_RESPONSE","service":"reviews"}}]}

        event: complete
        "#);
    }

    static DROPPED_OVER_WEBSOCKET: AtomicBool = AtomicBool::new(false);
    static DROPPED_OVER_SSE: AtomicBool = AtomicBool::new(false);

    /// Sets the flag when the stream that holds it is dropped.
    struct SetOnDrop(&'static AtomicBool);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// An event every 20ms until the stream is dropped, which sets `dropped`.
    fn endless(dropped: &'static AtomicBool) -> SubgraphResponseStream {
        stream::unfold(SetOnDrop(dropped), |on_drop| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Some((review_event(1), on_drop))
        })
        .boxed()
    }

    struct EndlessOverWebSocket;

    impl ReviewEvents for EndlessOverWebSocket {
        const PLUGIN: &'static str = "test_endless_over_websocket";

        fn subscribe() -> Result<SubgraphResponseStream, SubgraphExecutorError> {
            Ok(endless(&DROPPED_OVER_WEBSOCKET))
        }
    }

    struct EndlessOverSse;

    impl ReviewEvents for EndlessOverSse {
        const PLUGIN: &'static str = "test_endless_over_sse";

        fn subscribe() -> Result<SubgraphResponseStream, SubgraphExecutorError> {
            Ok(endless(&DROPPED_OVER_SSE))
        }
    }

    #[ntex::test]
    async fn completing_drops_the_replaced_executors_stream() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<ReplaceExecutorPlugin<EndlessOverWebSocket>>(&subgraphs).await;
        tokio::time::timeout(WAIT, async {
            let mut client = WsClient::new(router.ws().await)
                .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
                .await
                .expect("Failed to init WsClient");
            let mut stream = client
                .subscribe(
                    SubscribePayload {
                        query: SUBSCRIPTION.to_string(),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .expect("Failed to subscribe");
            let event = stream
                .next()
                .await
                .expect("the subscription should not end")
                .expect("the event should be a response");

            assert_eq!(
                data(&[event]),
                [r#"{"reviewAdded":{"product":{"upc":"1"}}}"#]
            );
            assert!(!DROPPED_OVER_WEBSOCKET.load(Ordering::SeqCst));

            // dropping the stream sends `complete`, the connection stays open
            drop(stream);

            wait_for(
                &DROPPED_OVER_WEBSOCKET,
                "the executor's stream should be dropped",
            )
            .await;
            drop(client);
        })
        .await
        .expect("the client should receive an event and complete within 5s");
    }

    #[ntex::test]
    async fn disconnecting_drops_the_replaced_executors_stream() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<ReplaceExecutorPlugin<EndlessOverSse>>(&subgraphs).await;
        let (res, event) = first_event(&router, SUBSCRIPTION, sse()).await;
        assert!(
            event.contains(r#"data: {"data":{"reviewAdded":{"product":{"upc":"1"}}}}"#),
            "{event}"
        );

        assert!(!DROPPED_OVER_SSE.load(Ordering::SeqCst));
        drop(res);

        wait_for(&DROPPED_OVER_SSE, "the executor's stream should be dropped").await;
    }

    static SETUP_STARTED: Notify = Notify::const_new();
    static SETUP_DROPPED: AtomicBool = AtomicBool::new(false);
    static MUTATION_READY: Notify = Notify::const_new();
    static MUTATION_DROPPED: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);
    static RELEASE_MUTATION: Notify = Notify::const_new();
    static QUERY_STARTED: Notify = Notify::const_new();
    static QUERY_DROPPED: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);
    static RELEASE_QUERY: Notify = Notify::const_new();

    #[derive(Default)]
    struct HoldFetchPlugin;

    #[async_trait]
    impl RouterPlugin for HoldFetchPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_hold_fetch"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            if payload.is_subscription {
                if !SETUP_DROPPED.load(Ordering::SeqCst) {
                    let _guard = SetOnDrop(&SETUP_DROPPED);
                    SETUP_STARTED.notify_one();
                    std::future::pending::<()>().await;
                }
            } else if payload.subgraph_name != "products" {
                return payload.proceed();
            } else if payload.execution_request.is_query {
                let _guard = QUERY_DROPPED.clone().drop_guard();
                QUERY_STARTED.notify_one();
                RELEASE_QUERY.notified().await;
            } else {
                // hold the products response before the plan can fetch from accounts
                let response = payload
                    .executor
                    .execute(payload.execution_request.clone(), None, None)
                    .await
                    .unwrap();
                let guard = MUTATION_DROPPED.clone().drop_guard();
                MUTATION_READY.notify_one();
                RELEASE_MUTATION.notified().await;
                guard.disarm();
                return payload.end_with_response(response);
            }
            payload.proceed()
        }
    }

    #[ntex::test]
    async fn websocket_complete_drops_setup_and_a_deduplicated_client_takes_over() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph: { source: file, path: supergraph.graphql }
                subscriptions: { enabled: true }
                websocket: { enabled: true }
                traffic_shaping:
                    router:
                        max_long_lived_clients: 2
                        dedupe: { enabled: true, headers: none }
                plugins:
                    test_hold_fetch: { enabled: true }
            "#,
            )
            .register_plugin::<HoldFetchPlugin>()
            .build()
            .start()
            .await;

        tokio::time::timeout(WAIT, async {
            let mut client = RawWebSocketClient::connect(&router).await;
            client.subscribe("1", SUBSCRIPTION).await;
            SETUP_STARTED.notified().await;
            let (events, ()) = tokio::join!(body(&router, SUBSCRIPTION, sse()), async {
                // the websocket holds one slot, the sse client claims its entry just after taking the second
                while router
                    .shared_state()
                    .long_lived_client_count
                    .load(Ordering::Acquire)
                    < 2
                {
                    tokio::task::yield_now().await;
                }
                client
                    .send_batch([ClientMessage::complete("1".into()), ClientMessage::ping()])
                    .await;
                assert!(client.next_text().await.contains("pong"));
            });
            assert!(SETUP_DROPPED.load(Ordering::SeqCst));
            assert!(
                events.contains(r#""reviewAdded":{"product":{"upc":"1"}}"#),
                "{events}"
            );
            assert!(events.contains("event: complete"), "{events}");
        })
        .await
        .expect("the waiting subscriber should finish after the leader completes");
    }

    #[ntex::test]
    async fn websocket_complete_stops_a_mutation_between_fetches() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<HoldFetchPlugin>(&subgraphs).await;
        tokio::time::timeout(WAIT, async {
            let mut client = RawWebSocketClient::connect(&router).await;
            client
                .subscribe("1", "mutation { reentryTest { ok query { me { id } } } }")
                .await;
            MUTATION_READY.notified().await;
            client
                .send_batch([ClientMessage::complete("1".into()), ClientMessage::ping()])
                .await;
            assert!(client.next_text().await.contains("pong"));
            RELEASE_MUTATION.notify_one();
            tokio::select! {
                _ = MUTATION_DROPPED.cancelled() => {}
                text = client.next_text() => panic!("unexpected mutation result: {text}"),
            }
            assert!(subgraphs.get_requests_log("accounts").is_none());
        })
        .await
        .expect("complete should drop the mutation without sending a result");
    }

    #[ntex::test]
    async fn websocket_complete_allows_immediate_id_reuse_but_a_running_query_rejects_duplicates() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<HoldFetchPlugin>(&subgraphs).await;
        tokio::time::timeout(WAIT, async {
            let mut client = RawWebSocketClient::connect(&router).await;
            let query = || {
                ClientMessage::subscribe(
                    "1".into(),
                    SubscribePayload {
                        query: "{ topProducts { upc } }".into(),
                        ..Default::default()
                    },
                )
            };
            client.send(query()).await;
            QUERY_STARTED.notified().await;
            // let the dispatcher register the second query before the first gets polled again
            client
                .send_batch([ClientMessage::complete("1".into()), query()])
                .await;
            QUERY_STARTED.notified().await;
            QUERY_DROPPED.cancelled().await;
            client.subscribe("1", "{ __typename }").await;
            let frame = client.next_frame().await;
            // the first query's guard must leave the reused id taken by the second query
            let Some(RawFrame::Close {
                code: Some(4409), ..
            }) = frame
            else {
                panic!("expected a duplicate id close, got {frame:?}");
            };
            RELEASE_QUERY.notify_one();
        })
        .await
        .expect("the second query should still own the id");
    }

    #[derive(Default)]
    struct RespondPlugin<const STATUS: u16 = 403>;

    #[async_trait]
    impl<const STATUS: u16> RouterPlugin for RespondPlugin<STATUS> {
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
            let status = StatusCode::from_u16(STATUS).unwrap();
            let error = GraphQLError::from_message_and_code("Not allowed", "SUBSCRIBE_REJECTED");
            match status {
                // even a response with data can refuse subscription setup
                StatusCode::SERVICE_UNAVAILABLE if payload.is_subscription => payload
                    .end_with_response(SubgraphResponse {
                        status: Some(status),
                        ..review_event(1).unwrap()
                    }),
                StatusCode::FORBIDDEN => payload.end_with_graphql_errors([error], status),
                _ => payload.end_with_graphql_error(error, status),
            }
        }
    }

    static REFUSAL_CALLS: AtomicUsize = AtomicUsize::new(0);
    static RELEASE_REFUSAL: tokio::sync::Notify = tokio::sync::Notify::const_new();

    #[derive(Default)]
    struct DelayedRespondPlugin;

    #[async_trait]
    impl RouterPlugin for DelayedRespondPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_delayed_response"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            REFUSAL_CALLS.fetch_add(1, Ordering::SeqCst);
            // give the other clients time to join before the leader gets its answer
            RELEASE_REFUSAL.notified().await;
            RespondPlugin::<403>.on_subgraph_execute(payload).await
        }
    }

    #[ntex::test]
    async fn inbound_dedupe_closes_the_websocket_and_delivers_the_plugin_response_over_sse() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph: { source: file, path: supergraph.graphql }
                subscriptions: { enabled: true }
                websocket: { enabled: true }
                traffic_shaping:
                    router:
                        max_long_lived_clients: 3
                        dedupe: { enabled: true, headers: none }
                plugins:
                    test_delayed_response: { enabled: true }
                log: { level: info, format: json }
                telemetry:
                    metrics:
                        exporters:
                            - kind: prometheus
                "#,
            )
            .register_plugin::<DelayedRespondPlugin>()
            .build()
            .start()
            .await;

        let subscribe = || async {
            let res = router.send_graphql_request(SUBSCRIPTION, None, sse()).await;
            assert_eq!(res.status(), 200, "Expected 200 OK");
            res.string_body().await
        };
        let mut client = RawWebSocketClient::connect(&router).await;
        let (logs, results) = tokio::time::timeout(WAIT, async {
            client.subscribe("1", SUBSCRIPTION).await;
            // the websocket reserves its slot on upgrade, so wait for its hook before joining
            while REFUSAL_CALLS.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            tokio::join!(subscribe(), subscribe(), client.until_close(), async {
                // the single worker claims the in-flight entry before yielding after reserving a slot
                while router
                    .shared_state()
                    .long_lived_client_count
                    .load(Ordering::Acquire)
                    < 3
                {
                    tokio::task::yield_now().await;
                }
                RELEASE_REFUSAL.notify_one();
            })
        })
        .capture_stdout_json_and_result()
        .await;
        let (first, second, closed, ()) =
            results.expect("all three subscriptions should end within 5s");

        assert!(closed.texts.is_empty(), "{closed:?}");
        assert_eq!(closed.code, Some(4403));
        assert_eq!(closed.reason.as_deref(), Some("Forbidden: 403"));
        assert_eq!(first, second);
        assert_snapshot!(first, @r#"
        event: next
        data: {"data":null,"errors":[{"message":"Unexpected error","extensions":{"code":"SUBSCRIBE_REJECTED","service":"reviews"}}]}

        event: complete
        "#);
        assert_eq!(REFUSAL_CALLS.load(Ordering::SeqCst), 1);
        assert!(subgraphs.get_requests_log("reviews").is_none());
        assert!(router.shared_state().in_flight_requests.is_empty());

        let error_counts: Vec<_> = logs
            .lines_json
            .iter()
            .filter(|line| {
                line.get("target")
                    .is_some_and(|target| target == targets::SUMMARY)
            })
            .map(|line| line["error_count"].as_u64().unwrap())
            .collect();
        assert_eq!(error_counts, [1, 1, 1]);

        let metrics = scrape_metrics(&router).await;
        assert_eq!(
            metric_sum(
                &metrics,
                "hive_router_subscriptions_clients_ended_total",
                &[
                    r#"subscription_transport="websocket""#,
                    r#"subscription_end_reason="error""#
                ],
            ),
            1.0,
            "{metrics}"
        );
        assert_eq!(
            metric_sum(
                &metrics,
                "hive_router_graphql_errors_total",
                &[r#"code="SUBSCRIBE_REJECTED""#],
            ),
            1.0,
            "expected one SUBSCRIBE_REJECTED error, got:\n{metrics}"
        );
    }

    #[ntex::test]
    async fn plugin_response_is_the_only_event_over_multipart_with_masking_disabled() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph: { source: file, path: supergraph.graphql }
                subscriptions: { enabled: true }
                error_masking: { enabled: false }
                plugins:
                    test_respond_to_subscription: { enabled: true }
                "#,
            )
            .register_plugin::<RespondPlugin>()
            .build()
            .start()
            .await;

        let body = body(
            &router,
            SUBSCRIPTION,
            some_header_map! {
                http::header::ACCEPT => MULTIPART
            },
        )
        .await;
        assert_snapshot!(body, @r#"
        --graphql
        Content-Type: application/json

        {"payload":{"data":null,"errors":[{"message":"Not allowed","extensions":{"code":"SUBSCRIBE_REJECTED","service":"reviews"}}]}}
        --graphql--
        "#);
        assert!(subgraphs.get_requests_log("reviews").is_none());
    }

    #[ntex::test]
    async fn plugin_503_to_a_query_is_masked_once_and_keeps_the_websocket_open() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RespondPlugin<503>>(&subgraphs).await;
        let query = "{ topProducts { upc } }";
        let response = body(&router, query, None).await;
        assert_snapshot!(response, @r#"{"data":{"topProducts":null},"errors":[{"message":"Unexpected error","extensions":{"code":"SUBSCRIBE_REJECTED","service":"products"}}]}"#);

        let mut client = RawWebSocketClient::connect(&router).await;
        client.subscribe("1", query).await;
        assert_eq!(
            client.next_text().await,
            format!(r#"{{"type":"next","id":"1","payload":{response}}}"#)
        );
        assert_eq!(client.next_text().await, r#"{"type":"complete","id":"1"}"#);
        client.send_text(r#"{"type":"ping"}"#).await;
        assert_eq!(client.next_text().await, r#"{"type":"pong"}"#);
    }

    #[ntex::test]
    async fn plugin_401_on_subscription_setup_closes_with_4403() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RespondPlugin<401>>(&subgraphs).await;
        let mut client = RawWebSocketClient::connect(&router).await;
        client.subscribe("1", SUBSCRIPTION).await;
        assert_eq!(
            client.next_frame().await,
            Some(RawFrame::Close {
                code: Some(4403),
                reason: Some("Forbidden: 401".into()),
            })
        );
    }

    #[ntex::test]
    async fn plugin_503_with_data_on_subscription_setup_closes_with_4503() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RespondPlugin<503>>(&subgraphs).await;
        let mut client = RawWebSocketClient::connect(&router).await;
        client.subscribe("1", SUBSCRIPTION).await;
        assert_eq!(
            client.next_frame().await,
            Some(RawFrame::Close {
                code: Some(4503),
                reason: Some("Service unavailable: 503".into()),
            })
        );
    }

    #[ntex::test]
    async fn plugin_400_is_the_only_event_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RespondPlugin<400>>(&subgraphs).await;
        assert_only_plugin_event(&router).await;
        assert!(subgraphs.get_requests_log("reviews").is_none());
    }

    #[ntex::test]
    async fn plugin_403_is_the_only_event_when_retryable_close_is_off() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph: { source: file, path: supergraph.graphql }
                subscriptions: { enabled: true }
                websocket: { enabled: true, close_on_retryable_error: false }
                plugins:
                    test_respond_to_subscription: { enabled: true }
            "#,
            )
            .register_plugin::<RespondPlugin>()
            .build()
            .start()
            .await;
        assert_only_plugin_event(&router).await;
    }

    async fn assert_only_plugin_event(router: &TestRouter<Started>) {
        let events = ws_events(router, None).await;

        assert_eq!(events.len(), 1);
        let payload = events[0].bytes.as_deref().expect("expected a next frame");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(payload).unwrap(),
            serde_json::json!({
                "data": null,
                "errors": [{"message": "Unexpected error", "extensions": {"code": "SUBSCRIBE_REJECTED", "service": "reviews"}}]
            })
        );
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
            let is_subscription = if payload.is_subscription {
                "true"
            } else {
                "false"
            };

            let headers = &mut payload.execution_request.headers;
            headers.insert(
                "x-from-http-request",
                HeaderValue::from_str(&from_http_request).unwrap(),
            );
            headers.insert("x-client", HeaderValue::from_bytes(&client).unwrap());
            headers.insert(
                "x-is-subscription",
                HeaderValue::from_static(is_subscription),
            );
            payload.proceed()
        }
    }

    /// The headers the request state plugin set on the subscription to the subgraph.
    fn request_state_headers(subgraphs: &TestSubgraphs<Started>) -> [String; 3] {
        let requests = subgraphs
            .get_requests_log("reviews")
            .expect("expected the subscription to reach the reviews subgraph");
        assert_eq!(requests.len(), 1);
        ["x-from-http-request", "x-client", "x-is-subscription"].map(|name| {
            requests[0]
                .headers
                .get(name)
                .unwrap_or_else(|| panic!("expected the {name} header"))
                .to_str()
                .unwrap()
                .to_string()
        })
    }

    #[ntex::test]
    async fn hook_reads_the_request_state_over_sse() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RequestStatePlugin>(&subgraphs).await;

        body(
            &router,
            SUBSCRIPTION,
            some_header_map! {
                http::header::ACCEPT => "text/event-stream",
                "x-client" => "http-client"
            },
        )
        .await;

        assert_eq!(
            request_state_headers(&subgraphs),
            ["/graphql", "http-client", "true"]
        );
    }

    #[ntex::test]
    async fn hook_reads_the_request_state_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RequestStatePlugin>(&subgraphs).await;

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
            ["/graphql", "ws-client", "true"]
        );
    }

    /// The subgraph and `is_subscription` of every hook call.
    static HOOK_CALLS: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

    #[derive(Default)]
    struct RecordCallsPlugin;

    #[async_trait]
    impl RouterPlugin for RecordCallsPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_record_calls"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            HOOK_CALLS
                .lock()
                .unwrap()
                .push((payload.subgraph_name.to_string(), payload.is_subscription));
            payload.proceed()
        }
    }

    #[ntex::test]
    async fn query_mutation_and_subscription_on_one_websocket_each_see_their_kind() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with::<RecordCallsPlugin>(&subgraphs).await;
        tokio::time::timeout(WAIT, async {
            let mut client = WsClient::new(router.ws().await)
                .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
                .await
                .expect("Failed to init WsClient");
            let mut subscription = client
                .subscribe(
                    SubscribePayload {
                        query: LOOPING_SUBSCRIPTION.to_string(),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .expect("Failed to subscribe");
            subscription
                .next()
                .await
                .expect("the subscription should not end")
                .expect("the event should be a response");

            // a query and a mutation on the same connection while the subscription runs
            for (query, expected) in [
                (
                    "{ topProducts(first: 1) { upc } }",
                    r#"{"topProducts":[{"upc":"1"}]}"#,
                ),
                (
                    "mutation { reentryTest { ok } }",
                    r#"{"reentryTest":{"ok":true}}"#,
                ),
            ] {
                let operation = client
                    .subscribe(
                        SubscribePayload {
                            query: query.to_string(),
                            ..Default::default()
                        },
                        None,
                    )
                    .await
                    .expect("Failed to send the operation");
                let responses: Vec<_> = operation.collect().await;
                let response = responses[0].as_ref().expect("the operation should succeed");
                assert_eq!(sonic_rs::to_string(&response.data).unwrap(), expected);
            }
            drop(subscription);
        })
        .await
        .expect("the WebSocket operations should finish within 5s");

        assert_eq!(
            *HOOK_CALLS.lock().unwrap(),
            [
                ("reviews".to_string(), true),
                ("products".to_string(), false),
                ("products".to_string(), false)
            ]
        );
    }

    #[ntex::test]
    async fn hook_headers_reach_a_callback_subscription() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let router_port = router_listener.local_addr().unwrap().port();
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .with_listener(router_listener)
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    callback:
                        public_url: http://0.0.0.0:{router_port}/callback
                        subgraphs:
                            - reviews
                plugins:
                    add_header:
                        enabled: true
                "#
            ))
            .register_plugin::<AddHeader>()
            .build()
            .start()
            .await;

        let body = body(&router, SUBSCRIPTION, sse()).await;
        assert!(body.contains(r#""upc":"1""#), "{body}");

        let requests = subgraphs.get_requests_log("reviews").unwrap();
        let body = std::str::from_utf8(requests[0].body.as_ref().unwrap()).unwrap();
        assert!(body.contains("subscriptionId"), "{body}");
        assert_eq!(requests[0].headers["x-first"], "injected");
    }

    /// Calls of the hook, counted per plugin type, so the tests don't share a count.
    trait HookCount: Send + Sync + 'static {
        const PLUGIN: &'static str;

        fn calls() -> &'static AtomicUsize;
    }

    /// Counts its calls, and sends the count in `x-hook-call`.
    struct CountCallsPlugin<C>(PhantomData<C>);

    impl<C> Default for CountCallsPlugin<C> {
        fn default() -> Self {
            Self(PhantomData)
        }
    }

    #[async_trait]
    impl<C: HookCount> RouterPlugin for CountCallsPlugin<C> {
        type Config = ();

        fn plugin_name() -> &'static str {
            C::PLUGIN
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            let call = C::calls().fetch_add(1, Ordering::SeqCst) + 1;
            payload
                .execution_request
                .headers
                .insert("x-hook-call", HeaderValue::from(call));
            payload.proceed()
        }
    }

    macro_rules! hook_count {
        ($count:ident, $plugin:literal) => {
            struct $count;

            impl HookCount for $count {
                const PLUGIN: &'static str = $plugin;

                fn calls() -> &'static AtomicUsize {
                    static CALLS: AtomicUsize = AtomicUsize::new(0);
                    &CALLS
                }
            }
        };
    }

    hook_count!(PooledCalls, "test_pooled_calls");
    hook_count!(UnpooledCalls, "test_unpooled_calls");
    hook_count!(DedupeCalls, "test_dedupe_calls");
    hook_count!(PartitionedDedupeCalls, "test_partitioned_dedupe_calls");

    /// Starts a looping subscription over SSE, and waits for its first event.
    async fn start_looping(
        router: &TestRouter<Started>,
        headers: Option<::http::HeaderMap>,
    ) -> ClientResponse {
        let (res, event) = first_event(router, LOOPING_SUBSCRIPTION, headers).await;
        assert!(
            event.contains(r#"data: {"data":{"reviewAddedLooping":{"id":""#),
            "{event}"
        );
        res
    }

    /// A router whose reviews subscriptions go over WebSocket to `log`, with `traffic_shaping` as
    /// the traffic shaping config.
    async fn websocket_router<P: RouterPlugin>(
        log: &ConnectionInitLog,
        traffic_shaping: &str,
    ) -> TestRouter<Started> {
        let plugin = P::plugin_name();
        TestRouter::builder()
            .with_subgraphs_url(log.url())
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    websocket:
                        subgraphs:
                            reviews:
                                path: /reviews/ws
                traffic_shaping:
                    {traffic_shaping}
                plugins:
                    {plugin}:
                        enabled: true
                "#
            ))
            .register_plugin::<P>()
            .build()
            .start()
            .await
    }

    async fn reviews_over_websocket() -> ConnectionInitLog {
        ConnectionInitLog::start("/reviews/ws", subgraphs::reviews::get_subgraph().0).await
    }

    fn init_values(log: &ConnectionInitLog, field: &str) -> Vec<String> {
        log.inits()
            .iter()
            .map(|init| init[field].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[ntex::test]
    async fn pooled_subgraph_websocket_keeps_the_headers_it_was_opened_with() {
        let log = reviews_over_websocket().await;
        let router = websocket_router::<CountCallsPlugin<PooledCalls>>(
            &log,
            "all: { pool_idle_timeout: 5s }",
        )
        .await;

        let _first = start_looping(&router, sse()).await;
        let _second = start_looping(&router, sse()).await;

        assert_eq!(PooledCalls::calls().load(Ordering::SeqCst), 2);
        // the same client headers share one connection, the second hook's header doesn't reach it
        assert_eq!(init_values(&log, "x-hook-call"), ["1"]);
    }

    #[ntex::test]
    async fn unpooled_subgraph_websocket_sends_each_subscriptions_headers() {
        let log = reviews_over_websocket().await;
        let router = websocket_router::<CountCallsPlugin<UnpooledCalls>>(
            &log,
            "subgraphs: { reviews: { websocket: { reuse_connections: false } } }",
        )
        .await;

        let _first = start_looping(&router, sse()).await;
        let _second = start_looping(&router, sse()).await;

        assert_eq!(init_values(&log, "x-hook-call"), ["1", "2"]);
    }

    /// Gives each client identity its own subgraph WebSocket connections.
    #[derive(Default)]
    struct PartitionPoolPlugin;

    #[async_trait]
    impl RouterPlugin for PartitionPoolPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_partition_pool"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            let Some(identity) = payload
                .router_http_request
                .headers
                .get("x-identity")
                .cloned()
            else {
                return payload.proceed();
            };
            let request = &mut payload.execution_request;
            request.connection_fingerprint = request.connection_fingerprint.map(|fingerprint| {
                let mut hasher = DefaultHasher::new();
                fingerprint.hash(&mut hasher);
                identity.as_bytes().hash(&mut hasher);
                ConnectionFingerprint::from_hash(hasher.finish())
            });
            request.headers.insert(
                "x-identity",
                HeaderValue::from_bytes(identity.as_bytes()).unwrap(),
            );
            payload.proceed()
        }
    }

    fn identity(value: &str) -> Option<::http::HeaderMap> {
        some_header_map! {
            http::header::ACCEPT => "text/event-stream",
            "x-identity" => value
        }
    }

    #[ntex::test]
    async fn plugin_partitions_the_subgraph_websocket_pool() {
        let log = reviews_over_websocket().await;
        // without the plugin, every client would share one connection
        let router =
            websocket_router::<PartitionPoolPlugin>(&log, "router: { dedupe: { headers: none } }")
                .await;

        let _first = start_looping(&router, identity("one")).await;
        let _second = start_looping(&router, identity("two")).await;
        let _third = start_looping(&router, identity("one")).await;

        assert_eq!(init_values(&log, "x-identity"), ["one", "two"]);
    }

    #[ntex::test]
    async fn inbound_dedupe_runs_the_hook_once_for_the_leader() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                traffic_shaping:
                    router:
                        dedupe:
                            enabled: true
                plugins:
                    test_dedupe_calls:
                        enabled: true
                "#,
            )
            .register_plugin::<CountCallsPlugin<DedupeCalls>>()
            .build()
            .start()
            .await;

        let _leader = start_looping(&router, sse()).await;
        let _joiner = start_looping(&router, sse()).await;

        // the joiner shares the leader's subscription, and what its hook decided
        assert_eq!(DedupeCalls::calls().load(Ordering::SeqCst), 1);
        let requests = subgraphs.get_requests_log("reviews").unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].headers["x-hook-call"], "1");
    }

    /// Partitions inbound deduplication by the client's `x-partition` header.
    #[derive(Default)]
    struct DedupePartitionPlugin;

    #[async_trait]
    impl RouterPlugin for DedupePartitionPlugin {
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
            if let Some(partition) = payload.router_http_request.headers.get("x-partition") {
                let mut hasher = DefaultHasher::new();
                partition.as_bytes().hash(&mut hasher);
                payload.add_inbound_dedupe_partition(hasher.finish());
            }
            payload.proceed()
        }
    }

    #[ntex::test]
    async fn inbound_dedupe_partitions_run_the_hook_for_each_leader() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                traffic_shaping:
                    router:
                        dedupe:
                            enabled: true
                            headers: none
                plugins:
                    test_dedupe_partition:
                        enabled: true
                    test_partitioned_dedupe_calls:
                        enabled: true
                "#,
            )
            .register_plugin::<DedupePartitionPlugin>()
            .register_plugin::<CountCallsPlugin<PartitionedDedupeCalls>>()
            .build()
            .start()
            .await;
        let partition = |value: &str| {
            some_header_map! {
                http::header::ACCEPT => "text/event-stream",
                "x-partition" => value
            }
        };

        let _first = start_looping(&router, partition("one")).await;
        let _second = start_looping(&router, partition("two")).await;
        assert_eq!(PartitionedDedupeCalls::calls().load(Ordering::SeqCst), 2);
        assert_eq!(subgraphs.get_requests_log("reviews").unwrap().len(), 2);

        let _joiner = start_looping(&router, partition("one")).await;

        assert_eq!(PartitionedDedupeCalls::calls().load(Ordering::SeqCst), 2);
        assert_eq!(subgraphs.get_requests_log("reviews").unwrap().len(), 2);
    }
}
