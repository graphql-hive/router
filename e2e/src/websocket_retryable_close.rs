#[cfg(test)]
mod websocket_retryable_close_e2e_tests {
    use std::{fs, sync::Arc, time::Duration};

    use serde::Deserialize;
    use sonic_rs::json;
    use tempfile::NamedTempFile;

    use crate::testkit::{
        non_listening_socket,
        otel::OtlpCollector,
        some_header_map, subscribe_over_sse, supergraph_with_subgraphs,
        websocket::{RawFrame, RawWebSocketClient},
        websocket_subgraph::{InitReply, MockWebSocketSubgraph, StreamEnd},
        ClientResponseExt, ResponseLike, Started, TestRouter, TestSubgraphs,
        REVIEW_ADDED_QUERY as QUERY,
    };
    use hive_router::{
        async_trait,
        http::StatusCode,
        plugins::{
            hooks::{
                on_graphql_params::{
                    OnGraphQLParamsStartHookPayload, OnGraphQLParamsStartHookResult,
                },
                on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            },
            plugin_trait::{RouterPlugin, StartHookPayload},
        },
        GraphQLError,
    };

    fn config(close_on_retryable_error: bool, supergraph_path: &str) -> String {
        format!(
            r#"
            supergraph:
                source: file
                path: {supergraph_path}
                poll_interval: 100ms
            websocket:
                enabled: true
                close_on_retryable_error: {close_on_retryable_error}
            subscriptions:
                enabled: true
                websocket:
                    all: {{}}
            "#
        )
    }

    async fn router_for(
        subgraph_url: String,
        close_on_retryable_error: bool,
    ) -> TestRouter<Started> {
        router_with_config(
            subgraph_url,
            config(close_on_retryable_error, "supergraph.graphql"),
        )
        .await
    }

    async fn router_with_config(subgraph_url: String, config: String) -> TestRouter<Started> {
        TestRouter::builder()
            .with_subgraphs_url(subgraph_url)
            .inline_config(config)
            .build()
            .start()
            .await
    }

    /// Subscribes to `reviewAdded` and reads the router's frames until it ends the operation or
    /// the connection. The pings in between are left out.
    async fn subscribe(router: &TestRouter<Started>) -> Vec<RawFrame> {
        let mut client = RawWebSocketClient::connect(router).await;
        client.subscribe("1", QUERY).await;
        read_until_end(&mut client).await
    }

    async fn read_until_end(client: &mut RawWebSocketClient) -> Vec<RawFrame> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut frames = Vec::new();
            while let Some(frame) = client.next_frame().await {
                let ends = match &frame {
                    RawFrame::Ping | RawFrame::Pong => continue,
                    RawFrame::Close { .. } => true,
                    RawFrame::Text(text) if text.contains(r#""type":"error""#) => {
                        // a trailing complete would arrive before the pong
                        client.send_text(r#"{"type":"ping"}"#).await;
                        assert_eq!(client.next_text().await, r#"{"type":"pong"}"#);
                        true
                    }
                    RawFrame::Text(text) => text.contains(r#""type":"complete""#),
                };
                frames.push(frame);
                if ends {
                    break;
                }
            }
            frames
        })
        .await
        .expect("the operation did not end in time")
    }

    /// The frames with the close reasons left out, for the tests about the close code.
    fn without_reasons(frames: Vec<RawFrame>) -> Vec<RawFrame> {
        frames
            .into_iter()
            .map(|frame| match frame {
                RawFrame::Close { code, .. } => RawFrame::Close { code, reason: None },
                frame => frame,
            })
            .collect()
    }

    /// A close frame with this code, as [`without_reasons`] leaves it.
    fn close(code: u16) -> RawFrame {
        RawFrame::Close {
            code: Some(code),
            reason: None,
        }
    }

    fn close_with(code: u16, reason: &str) -> RawFrame {
        RawFrame::Close {
            code: Some(code),
            reason: Some(reason.to_string()),
        }
    }

    fn next_with_id(id: u32) -> RawFrame {
        RawFrame::Text(format!(
            r#"{{"type":"next","id":"1","payload":{{"data":{{"reviewAdded":{{"id":"{id}"}}}}}}}}"#
        ))
    }

    fn text(text: &str) -> RawFrame {
        RawFrame::Text(text.to_string())
    }

    fn assert_text_contains(frame: &RawFrame, expected: &str) {
        let RawFrame::Text(text) = frame else {
            panic!("expected a text frame containing {expected}, got {frame:?}");
        };
        assert!(text.contains(expected), "expected {expected} in {text}");
    }

    /// Waits until `condition` holds, failing the test after five seconds.
    async fn wait_until(what: &str, condition: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    #[ntex::test]
    async fn closes_with_4403_when_the_subgraph_refuses_the_websocket_upgrade_with_401() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                (req.path == "/reviews")
                    .then(|| ResponseLike::new(StatusCode::UNAUTHORIZED, None, None))
            })
            .build()
            .start()
            .await;
        let router = router_for(subgraphs.url(), true).await;

        assert_eq!(
            subscribe(&router).await,
            [close_with(
                4403,
                "Forbidden: SUBGRAPH_WEBSOCKET_CONNECT_FAILURE"
            )]
        );
    }

    // subgraph refusals at connection_init

    #[ntex::test]
    async fn closes_with_4403_when_the_subgraph_refuses_the_credentials() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4403))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(
            subscribe(&router).await,
            [close_with(
                4403,
                "Forbidden: SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE"
            )]
        );
    }

    #[ntex::test]
    async fn closes_with_4503_when_the_subgraph_says_the_router_broke_the_protocol() {
        // 4401 in graphql-transport-ws: subscribed before connection_ack, the router's fault
        // 4429: sent connection_init twice
        for code in [4401, 4429] {
            let subgraph = MockWebSocketSubgraph::builder()
                .init_reply(InitReply::Close(code))
                .start()
                .await;
            let router = router_for(subgraph.url(), true).await;

            assert_eq!(
                subscribe(&router).await,
                [close_with(
                    4503,
                    "Service unavailable: SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE"
                )]
            );
        }
    }

    #[ntex::test]
    async fn closes_with_4503_when_the_subgraph_is_unavailable() {
        for code in [4500, 4503] {
            let subgraph = MockWebSocketSubgraph::builder()
                .init_reply(InitReply::Close(code))
                .start()
                .await;
            let router = router_for(subgraph.url(), true).await;

            assert_eq!(
                without_reasons(subscribe(&router).await),
                [close(4503)],
                "{code}"
            );
        }
    }

    #[ntex::test]
    async fn sends_the_failure_as_the_result_when_the_subgraph_rejects_the_request() {
        // a new connection would send the same request and get the same 4400
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4400))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        let frames = subscribe(&router).await;

        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_text_contains(&frames[0], r#""type":"error""#);
        assert_text_contains(&frames[0], "SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE");
    }

    #[ntex::test]
    async fn closes_with_4503_when_the_subgraph_cannot_be_reached() {
        let (socket, _listener) = non_listening_socket();
        let router = router_for(format!("http://{}", socket.local_addr().unwrap()), true).await;

        assert_eq!(
            subscribe(&router).await,
            [close_with(
                4503,
                "Service unavailable: SUBGRAPH_WEBSOCKET_CONNECT_FAILURE"
            )]
        );
    }

    #[ntex::test]
    async fn subgraph_error_ends_only_the_operation_even_when_retryable_close_is_on() {
        let errors = r#"[{"message":"invalid input","path":["reviewAdded","_internal_qp_alias_0"]},{"message":"private","extensions":{"code":"DENIED","service":"reviews"}}]"#;
        let masked = r#"[{"message":"invalid input","path":["reviewAdded"]},{"message":"Unexpected error","extensions":{"code":"DENIED","service":"reviews"}}]"#;
        for reuse_connections in [true, false] {
            let subgraph = MockWebSocketSubgraph::builder()
                .events(1, StreamEnd::Error(errors))
                .start()
                .await;
            let config = format!(
                r#"{}
                subgraph_buffer_capacity: 1
            traffic_shaping:
                all:
                    websocket:
                        reuse_connections: {reuse_connections}
                "#,
                config(true, "supergraph.graphql").trim_end()
            );
            let router = router_with_config(subgraph.url(), config).await;

            assert_eq!(
                subscribe(&router).await,
                [
                    next_with_id(1),
                    text(&format!(
                        r#"{{"type":"error","id":"1","payload":{masked}}}"#
                    ))
                ]
            );
            let body = subscribe_over_sse(&router).await;
            assert!(
                body.contains(&format!(r#"{{"errors":{masked}}}"#)),
                "{body}"
            );
        }
    }

    // subgraph connections lost mid-stream

    #[ntex::test]
    async fn closes_with_4503_after_the_events_when_the_subgraph_connection_drops() {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(2, StreamEnd::Close(1011))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(
            subscribe(&router).await,
            [
                next_with_id(1),
                next_with_id(2),
                close_with(
                    4503,
                    "Service unavailable: SUBGRAPH_WEBSOCKET_CLIENT_FAILURE"
                )
            ]
        );
    }

    #[ntex::test]
    async fn records_a_dropped_subscription_on_the_operation_span() {
        let collector = OtlpCollector::start().await.unwrap();
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Close(1011))
            .start()
            .await;
        let config = format!(
            r#"{}
            telemetry:
                tracing:
                    exporters:
                        - kind: otlp
                          endpoint: {}
                          protocol: http
                          batch_processor:
                              scheduled_delay: 50ms
                              max_export_timeout: 2s
            "#,
            config(true, "supergraph.graphql").trim_end(),
            collector.http_traces_endpoint()
        );
        let router = router_with_config(subgraph.url(), config).await;
        assert_eq!(
            without_reasons(subscribe(&router).await),
            [next_with_id(1), close(4503)]
        );

        let span = collector
            .wait_for_span_by_hive_kind_one("graphql.operation")
            .await;
        assert_eq!(span.status.as_ref().map(|status| status.code), Some(2));
        assert!(
            span.events.iter().any(|event| {
                event.attributes.get("hive.kind").map(String::as_str) == Some("graphql.error")
                    && event.attributes.get("error.type").map(String::as_str)
                        == Some("SUBGRAPH_WEBSOCKET_CLIENT_FAILURE")
            }),
            "{span:?}"
        );
    }

    #[ntex::test]
    async fn closes_with_4503_when_a_non_pooled_subgraph_connection_drops() {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Close(1011))
            .start()
            .await;
        let config = format!(
            r#"{}
            traffic_shaping:
                all:
                    websocket:
                        reuse_connections: false
            "#,
            config(true, "supergraph.graphql").trim_end()
        );
        let router = router_with_config(subgraph.url(), config).await;

        assert_eq!(
            without_reasons(subscribe(&router).await),
            [next_with_id(1), close(4503)]
        );
    }

    #[ntex::test]
    async fn closes_with_4503_when_the_subgraph_goes_away() {
        // the router's own 1001 means the router is going away, not a subgraph
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Close(1001))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(
            without_reasons(subscribe(&router).await),
            [next_with_id(1), close(4503)]
        );
    }

    #[ntex::test]
    async fn closes_with_4403_when_the_subgraph_refuses_mid_stream() {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Close(4403))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(
            without_reasons(subscribe(&router).await),
            [next_with_id(1), close(4403)]
        );
    }

    // reconnecting

    #[ntex::test]
    async fn client_resubscribes_after_4503() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_replies([InitReply::Close(4503), InitReply::Ack])
            .events(1, StreamEnd::Complete)
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(without_reasons(subscribe(&router).await), [close(4503)]);
        // what a client does after 4503: a new connection, and the same subscription again
        assert_eq!(
            subscribe(&router).await,
            [next_with_id(1), text(r#"{"type":"complete","id":"1"}"#)]
        );
        assert_eq!(subgraph.inits(), 2);
    }

    #[ntex::test]
    async fn closes_every_operation_on_the_connection() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with_plugin(
            &subgraphs.url(),
            true,
            r#"{ status: 503, only_operations_containing: "__typename" }"#,
        )
        .await;
        let mut client = RawWebSocketClient::connect(&router).await;

        client
            .subscribe(
                "1",
                "subscription { reviewAdded: reviewAddedLooping(intervalInMs: 60000) { id } }",
            )
            .await;
        assert_eq!(client.next_text().await, text_of(&next_with_id(1)));
        assert_eq!(subgraphs.active_subscriptions(), 1);

        // the option covers queries and mutations too, every operation on the connection ends
        // a query a plugin ends with 503 closes the connection, and the subscription with it
        client.subscribe("2", "{ __typename }").await;
        let closed = client.until_close().await;
        assert_eq!(closed.texts, Vec::<String>::new());
        assert_eq!(closed.code, Some(4503));
        // answer the close, as every client does, so the router lets the connection go
        client.send(ntex::ws::Message::Close(None)).await;
        wait_until("the subscription is gone from the subgraph", || {
            subgraphs.active_subscriptions() == 0
        })
        .await;
    }

    fn text_of(frame: &RawFrame) -> &str {
        let RawFrame::Text(text) = frame else {
            panic!("expected a text frame, got {frame:?}");
        };
        text
    }

    // HTTP subscription subgraphs

    const HTTP_CONFIG: &str = r#"
        supergraph:
            source: file
            path: supergraph.graphql
        websocket:
            enabled: true
            close_on_retryable_error: true
        subscriptions:
            enabled: true
        "#;

    #[ntex::test]
    async fn broken_http_subscription_body_closes_with_4503() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let config = format!(
            r#"{HTTP_CONFIG}
        headers:
            all:
                request:
                    - insert:
                        name: x-break-after
                        value: "1"
        "#
        );
        let router = router_with_config(subgraphs.url(), config).await;
        assert_eq!(
            subscribe(&router).await,
            [
                next_with_id(1),
                close_with(
                    4503,
                    "Service unavailable: SUBGRAPH_SUBSCRIPTION_SSE_STREAM_ERROR"
                ),
            ]
        );
    }

    #[ntex::test]
    async fn malformed_http_subscription_events_end_only_the_operation() {
        for (content_type, body, code) in [
            (
                "text/event-stream",
                "event: next\ndata: not-json\n\n",
                "SUBGRAPH_SUBSCRIPTION_SSE_STREAM_ERROR",
            ),
            (
                "multipart/mixed; boundary=graphql",
                "--graphql\r\nContent-Type: application/json\r\n\r\nnot-json\r\n--graphql--\r\n",
                "SUBGRAPH_SUBSCRIPTION_MULTIPART_STREAM_ERROR",
            ),
        ] {
            let subgraphs = TestSubgraphs::builder()
                .with_on_request(move |_| Some(ResponseLike::new(
                    StatusCode::OK,
                    Some(body.into()),
                    some_header_map! { hive_router::http::header::CONTENT_TYPE => content_type },
                )))
                .build()
                .start()
                .await;
            let router = router_with_config(subgraphs.url(), HTTP_CONFIG.into()).await;
            let frames = subscribe(&router).await;
            assert_eq!(frames.len(), 1, "{frames:?}");
            assert_text_contains(&frames[0], r#""type":"error""#);
            assert_text_contains(&frames[0], code);
        }
    }

    async fn subscribe_to_http_subgraph(status: StatusCode) -> Vec<RawFrame> {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |req| {
                (req.path == "/reviews").then(|| ResponseLike::new(status, None, None))
            })
            .build()
            .start()
            .await;
        let router = router_with_config(subgraphs.url(), HTTP_CONFIG.into()).await;
        subscribe(&router).await
    }

    #[ntex::test]
    async fn closes_with_4503_when_an_http_subscription_subgraph_answers_503() {
        assert_eq!(
            subscribe_to_http_subgraph(StatusCode::SERVICE_UNAVAILABLE).await,
            [close_with(
                4503,
                "Service unavailable: SUBGRAPH_STREAM_STATUS_CODE_NOT_OK"
            )]
        );
    }

    #[ntex::test]
    async fn closes_with_4403_when_an_http_subscription_subgraph_answers_401() {
        assert_eq!(
            subscribe_to_http_subgraph(StatusCode::UNAUTHORIZED).await,
            [close_with(
                4403,
                "Forbidden: SUBGRAPH_STREAM_STATUS_CODE_NOT_OK"
            )]
        );
    }

    #[ntex::test]
    async fn sends_the_http_subgraph_400_as_the_result() {
        let frames = subscribe_to_http_subgraph(StatusCode::BAD_REQUEST).await;

        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_text_contains(&frames[0], r#""type":"error""#);
        assert_text_contains(&frames[0], "SUBGRAPH_STREAM_STATUS_CODE_NOT_OK");
    }

    #[ntex::test]
    async fn entity_resolution_failure_mid_stream_does_not_close() {
        // the subscription itself is fine, only the entity fetch for each event fails
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                req.path.contains("products").then(|| {
                    ResponseLike::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some(json!({"errors": [{"message": "products is down"}]}).to_string()),
                        some_header_map! {
                            hive_router::http::header::CONTENT_TYPE => "application/json"
                        },
                    )
                })
            })
            .build()
            .start()
            .await;
        let router = router_with_config(subgraphs.url(), HTTP_CONFIG.into()).await;
        let mut client = RawWebSocketClient::connect(&router).await;

        client
            .subscribe(
                "1",
                r#"subscription { reviewAddedForProduct(productUpc: "2", intervalInMs: 0) { product { name } } }"#,
            )
            .await;
        for _ in 0..2 {
            let event = client.next_text().await;
            assert!(event.contains(r#""type":"next""#), "{event}");
            assert!(event.contains(r#""errors""#), "{event}");
        }
        client.complete("1").await;
        // the operation ends normally: no close, and the connection stays usable
        client.send_text(r#"{"type":"ping"}"#).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = client.next_text().await;
                if frame.contains(r#""type":"pong""#) {
                    break;
                }
                assert!(!frame.contains(r#""type":"error""#), "{frame}");
            }
        })
        .await
        .expect("the router did not send a pong in time")
    }

    // supergraph reloads

    /// A router whose supergraph points at `subgraph_url` and is reloaded from a file the
    /// test can change.
    async fn reloadable_router(
        subgraph_url: &str,
        close_on_retryable_error: bool,
    ) -> (TestRouter<Started>, NamedTempFile, String) {
        let supergraph =
            supergraph_with_subgraphs(include_str!("../supergraph.graphql"), subgraph_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("failed to create a temp file");
        fs::write(file.path(), &supergraph).expect("failed to write the supergraph");
        let path = file.path().to_str().expect("the path is utf-8");
        let router = TestRouter::builder()
            .inline_config(config(close_on_retryable_error, path))
            .build()
            .start()
            .await;
        (router, file, supergraph)
    }

    fn reload(file: &NamedTempFile, supergraph: &str) {
        let changed = supergraph.replacen("first: Int = 5", "first: Int = 6", 1);
        assert_ne!(supergraph, changed);
        fs::write(file.path(), changed).expect("failed to write the changed supergraph");
    }

    async fn subscribe_through_a_reload(close_on_retryable_error: bool) -> Vec<RawFrame> {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Hold)
            .start()
            .await;
        let (router, file, supergraph) =
            reloadable_router(&subgraph.url(), close_on_retryable_error).await;

        let mut client = RawWebSocketClient::connect(&router).await;
        client.subscribe("1", QUERY).await;
        assert_eq!(client.next_frame().await, Some(next_with_id(1)));

        reload(&file, &supergraph);

        read_until_end(&mut client).await
    }

    #[ntex::test]
    async fn closes_with_4503_when_a_reload_ends_the_subscription() {
        assert_eq!(
            subscribe_through_a_reload(true).await,
            [close_with(
                4503,
                "Service unavailable: SUBSCRIPTION_SCHEMA_RELOAD"
            )]
        );
    }

    /// Opens a connection, reloads the supergraph, and subscribes on that connection, whose
    /// supergraph is now retired. A second connection's subscription tells when the reload
    /// happened.
    async fn subscribe_on_a_retired_supergraph(close_on_retryable_error: bool) -> Vec<RawFrame> {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Hold)
            .start()
            .await;
        let (router, file, supergraph) =
            reloadable_router(&subgraph.url(), close_on_retryable_error).await;
        let mut retired = RawWebSocketClient::connect(&router).await;
        let mut witness = RawWebSocketClient::connect(&router).await;
        witness.subscribe("1", QUERY).await;
        assert_eq!(witness.next_frame().await, Some(next_with_id(1)));

        reload(&file, &supergraph);
        read_until_end(&mut witness).await;

        retired.subscribe("1", QUERY).await;
        read_until_end(&mut retired).await
    }

    #[ntex::test]
    async fn closes_new_operations_on_a_connection_with_a_retired_supergraph() {
        assert_eq!(
            subscribe_on_a_retired_supergraph(true).await,
            [close_with(4503, "Service unavailable: SERVICE_UNAVAILABLE")]
        );
    }

    #[ntex::test]
    async fn sends_the_retired_supergraph_as_an_error_by_default() {
        assert_eq!(
            subscribe_on_a_retired_supergraph(false).await,
            [text(
                r#"{"type":"error","id":"1","payload":[{"message":"Supergraph used by this connection has been retired","extensions":{"code":"SERVICE_UNAVAILABLE"}}]}"#
            )]
        );
    }

    // plugins and coprocessors ending the operation

    #[derive(Deserialize)]
    struct EndWithStatusConfig {
        status: u16,
        /// Ends only the operations whose request contains this, when given.
        only_operations_containing: Option<String>,
    }

    /// Ends operations with an error and the configured status, like an authentication plugin
    /// or an overloaded dependency would.
    struct EndWithStatusPlugin {
        status: StatusCode,
        only_operations_containing: Option<String>,
    }

    #[async_trait]
    impl RouterPlugin for EndWithStatusPlugin {
        type Config = EndWithStatusConfig;

        fn plugin_name() -> &'static str {
            "test_end_with_status"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            let config = payload.config()?;
            let status = StatusCode::from_u16(config.status).expect("a valid status");
            payload.initialize_plugin(Self {
                status,
                only_operations_containing: config.only_operations_containing,
            })
        }

        async fn on_graphql_params<'exec>(
            &'exec self,
            payload: OnGraphQLParamsStartHookPayload<'exec>,
        ) -> OnGraphQLParamsStartHookResult<'exec> {
            let ends = self
                .only_operations_containing
                .as_ref()
                .is_none_or(|marker| {
                    let query = payload
                        .graphql_params
                        .as_ref()
                        .and_then(|params| params.query.as_deref());
                    query.is_some_and(|query| query.contains(marker.as_str()))
                        || String::from_utf8_lossy(&payload.body).contains(marker.as_str())
                });
            if !ends {
                return payload.proceed();
            }
            payload.end_with_graphql_error(
                GraphQLError::from_message_and_code("Ended by the plugin", "ENDED_BY_PLUGIN"),
                self.status,
            )
        }
    }

    async fn router_with_plugin(
        subgraph_url: &str,
        close_on_retryable_error: bool,
        plugin_config: &str,
    ) -> TestRouter<Started> {
        TestRouter::builder()
            .with_subgraphs_url(subgraph_url.to_string())
            .inline_config(format!(
                r#"{}
                    subgraphs:
                        reviews:
                            path: /reviews/ws
            plugins:
                test_end_with_status:
                    enabled: true
                    config: {plugin_config}
            "#,
                config(close_on_retryable_error, "supergraph.graphql").trim_end()
            ))
            .register_plugin::<EndWithStatusPlugin>()
            .build()
            .start()
            .await
    }

    async fn subscribe_with_plugin_status(
        status: u16,
        close_on_retryable_error: bool,
    ) -> Vec<RawFrame> {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router_with_plugin(
            &subgraphs.url(),
            close_on_retryable_error,
            &format!("{{ status: {status} }}"),
        )
        .await;
        subscribe(&router).await
    }

    #[ntex::test]
    async fn closes_with_4403_when_a_plugin_ends_the_operation_with_401_or_403() {
        for status in [401, 403] {
            assert_eq!(
                subscribe_with_plugin_status(status, true).await,
                [close_with(4403, &format!("Forbidden: {status}"))],
                "status {status}"
            );
        }
    }

    #[ntex::test]
    async fn closes_with_4503_when_a_plugin_ends_the_operation_with_429_or_5xx() {
        for status in [429, 500, 503] {
            assert_eq!(
                subscribe_with_plugin_status(status, true).await,
                [close_with(4503, &format!("Service unavailable: {status}"))],
                "status {status}"
            );
        }
    }

    #[ntex::test]
    async fn sends_the_plugin_result_when_reconnecting_cannot_help() {
        let frames = subscribe_with_plugin_status(400, true).await;

        assert_eq!(
            frames.len(),
            2,
            "the connection should stay open: {frames:?}"
        );
        assert_text_contains(&frames[0], "ENDED_BY_PLUGIN");
        assert_text_contains(&frames[1], r#""type":"complete""#);
    }

    #[ntex::test]
    async fn ignores_a_mutation_sent_before_the_client_reads_the_close() {
        let mutation = Arc::new(tokio::sync::Notify::new());
        let received = mutation.clone();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |req| {
                if req.path == "/products" {
                    received.notify_one();
                }
                None
            })
            .build()
            .start()
            .await;
        let router = router_with_plugin(
            &subgraphs.url(),
            true,
            r#"{ status: 503, only_operations_containing: "__typename" }"#,
        )
        .await;
        let mut client = RawWebSocketClient::connect(&router).await;

        client.subscribe("1", "{ __typename }").await;
        client
            .subscribe("2", "mutation { reentryTest { ok } }")
            .await;
        assert_eq!(client.until_close().await.code, Some(4503));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), mutation.notified())
                .await
                .is_err(),
            "the mutation reached products after the close"
        );
        client.send(ntex::ws::Message::Close(None)).await;
    }

    #[ntex::test]
    async fn sends_the_executed_mutation_result_even_when_a_plugin_sets_500() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|_| {
                Some(ResponseLike::new(
                    StatusCode::OK,
                    Some(
                        json!({
                            "data": { "reentryTest": { "ok": true } },
                            "errors": [{ "message": "partial failure" }]
                        })
                        .to_string(),
                    ),
                    some_header_map! { http::header::CONTENT_TYPE => "application/json" },
                ))
            })
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"{}
            plugins:
                test_error_status:
                    enabled: true
            "#,
                config(true, "supergraph.graphql").trim_end()
            ))
            .register_plugin::<crate::defer::plugins::ErrorStatusPlugin>()
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(&router).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            client
                .subscribe("1", "mutation { reentryTest { ok } }")
                .await;
            let next: sonic_rs::Value = sonic_rs::from_str(&client.next_text().await).unwrap();
            assert_eq!(next["type"], "next");
            assert_eq!(next["id"], "1");
            assert_eq!(
                next["payload"]["data"],
                json!({"reentryTest": {"ok": true}})
            );
            assert_eq!(next["payload"]["errors"][0]["message"], "Unexpected error");
            assert_eq!(client.next_text().await, r#"{"type":"complete","id":"1"}"#);
            client.send_text(r#"{"type":"ping"}"#).await;
            assert_eq!(client.next_text().await, r#"{"type":"pong"}"#);
        })
        .await
        .expect("the operation did not end in time");
    }

    // transports other than WebSocket

    #[ntex::test]
    async fn sse_client_is_unaffected_by_close_on_retryable_error() {
        let mut bodies = Vec::new();
        for close_on_retryable_error in [false, true] {
            let subgraph = MockWebSocketSubgraph::builder()
                .events(1, StreamEnd::Close(1011))
                .start()
                .await;
            let router = router_for(subgraph.url(), close_on_retryable_error).await;
            bodies.push(subscribe_over_sse(&router).await);
        }

        assert!(
            bodies[0].contains("SUBGRAPH_WEBSOCKET_CLIENT_FAILURE"),
            "{}",
            bodies[0]
        );
        assert_eq!(bodies[0], bodies[1]);
    }

    #[ntex::test]
    async fn websocket_and_sse_share_a_failing_upstream() {
        let emit = Arc::new(tokio::sync::Notify::new());
        let subgraph = MockWebSocketSubgraph::builder()
            .wait_before_events(emit.clone())
            .events(1, StreamEnd::Close(1011))
            .start()
            .await;
        let config = format!(
            r#"{}
            traffic_shaping:
                router:
                    dedupe:
                        enabled: true
                        headers: none
            "#,
            config(true, "supergraph.graphql").trim_end()
        );
        let router = router_with_config(subgraph.url(), config).await;
        let mut client = RawWebSocketClient::connect(&router).await;

        let (closed, sse_body) = tokio::time::timeout(Duration::from_secs(10), async {
            client.subscribe("1", QUERY).await;
            wait_until("the WebSocket subscription reached the subgraph", || {
                subgraph.subscribes() == 1
            })
            .await;

            // the router subscribes the sse receiver before sending response headers
            let response = router
                .send_graphql_request(
                    QUERY,
                    None,
                    some_header_map! { ntex::http::header::ACCEPT => "text/event-stream" },
                )
                .await;
            assert_eq!(response.status(), 200);
            emit.notify_one();
            tokio::join!(client.until_close(), response.string_body())
        })
        .await
        .expect("the shared subscription did not end in time");

        assert_eq!(closed.texts, [text_of(&next_with_id(1))]);
        assert_eq!(closed.code, Some(4503));
        assert!(
            sse_body.contains(r#"{"data":{"reviewAdded":{"id":"1"}}}"#),
            "{sse_body}"
        );
        assert!(
            sse_body.contains("SUBGRAPH_WEBSOCKET_CLIENT_FAILURE"),
            "{sse_body}"
        );
        assert_eq!(
            subgraph.subscribes(),
            1,
            "the two clients should share the upstream"
        );
    }

    // with the option off, operation failures go out as the operation's result

    #[ntex::test]
    async fn sends_the_failure_as_the_result_by_default() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4403))
            .start()
            .await;
        let router = router_for(subgraph.url(), false).await;

        assert_eq!(
            subscribe(&router).await,
            [text(
                r#"{"type":"error","id":"1","payload":[{"message":"Internal server error","extensions":{"code":"SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE"}}]}"#
            )]
        );
    }

    #[ntex::test]
    async fn sends_the_dropped_connection_as_the_result_by_default() {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Close(1011))
            .start()
            .await;
        let router = router_for(subgraph.url(), false).await;

        assert_eq!(
            subscribe(&router).await,
            [
                next_with_id(1),
                text(
                    r#"{"type":"error","id":"1","payload":[{"message":"Unexpected error","extensions":{"code":"SUBGRAPH_WEBSOCKET_CLIENT_FAILURE","service":"reviews"}}]}"#
                )
            ]
        );
    }

    #[ntex::test]
    async fn sends_the_reload_as_an_error_by_default() {
        assert_eq!(
            subscribe_through_a_reload(false).await,
            [text(
                r#"{"type":"error","id":"1","payload":[{"message":"subscription has been closed due to a schema reload","extensions":{"code":"SUBSCRIPTION_SCHEMA_RELOAD"}}]}"#
            )]
        );
    }

    #[ntex::test]
    async fn sends_the_plugin_result_by_default() {
        let frames = subscribe_with_plugin_status(401, false).await;

        assert_eq!(frames.len(), 2, "{frames:?}");
        // the plugin's body keeps no particular key order, so compare it as JSON
        let next: sonic_rs::Value =
            sonic_rs::from_str(text_of(&frames[0])).expect("the next message is JSON");
        assert_eq!(
            next,
            json!({
                "type": "next",
                "id": "1",
                "payload": {
                    "errors": [{
                        "message": "Ended by the plugin",
                        "extensions": { "code": "ENDED_BY_PLUGIN" }
                    }]
                }
            })
        );
        assert_eq!(frames[1], text(r#"{"type":"complete","id":"1"}"#));
    }
}
