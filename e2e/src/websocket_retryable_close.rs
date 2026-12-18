#[cfg(test)]
mod websocket_retryable_close_e2e_tests {
    use std::{fs, time::Duration};

    use serde::Deserialize;
    use tempfile::NamedTempFile;

    use crate::testkit::{
        supergraph_with_subgraphs,
        websocket::{RawFrame, RawWebSocketClient},
        websocket_subgraph::{InitReply, MockWebSocketSubgraph, StreamEnd},
        Started, TestRouter, TestSubgraphs,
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

    const SUBSCRIBE: &str = r#"{"type":"subscribe","id":"1","payload":{"query":"subscription { reviewAdded { id } }"}}"#;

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
        TestRouter::builder()
            .with_subgraphs_url(subgraph_url)
            .inline_config(config(close_on_retryable_error, "supergraph.graphql"))
            .build()
            .start()
            .await
    }

    /// Subscribes to `reviewAdded` and reads the router's frames until it ends the operation or
    /// the connection. The pings in between are left out.
    async fn subscribe(router: &TestRouter<Started>) -> Vec<RawFrame> {
        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql").await;
        client.init().await;
        client.send_text(SUBSCRIBE).await;
        read_until_end(&mut client).await
    }

    async fn read_until_end(client: &mut RawWebSocketClient) -> Vec<RawFrame> {
        let mut frames = Vec::new();
        while let Some(frame) = client.next_frame().await {
            let ends = match &frame {
                RawFrame::Ping | RawFrame::Pong => continue,
                RawFrame::Close { .. } => true,
                RawFrame::Text(text) => {
                    text.contains(r#""type":"complete""#) || text.contains(r#""type":"error""#)
                }
            };
            // the reasons are not part of what these tests compare
            let frame = match frame {
                RawFrame::Close { code, .. } => RawFrame::Close { code, reason: None },
                frame => frame,
            };
            frames.push(frame);
            if ends {
                break;
            }
        }
        frames
    }

    /// A close frame with this code, whatever its reason.
    fn close(code: u16) -> RawFrame {
        RawFrame::Close {
            code: Some(code),
            reason: None,
        }
    }

    fn next_with_id(id: u32) -> RawFrame {
        RawFrame::Text(format!(
            r#"{{"type":"next","id":"1","payload":{{"data":{{"reviewAdded":{{"id":"{id}"}}}}}}}}"#
        ))
    }

    fn assert_text_contains(frame: &RawFrame, expected: &str) {
        let RawFrame::Text(text) = frame else {
            panic!("expected a text frame containing {expected}, got {frame:?}");
        };
        assert!(text.contains(expected), "expected {expected} in {text}");
    }

    #[ntex::test]
    async fn closes_with_4403_when_the_subgraph_refuses_the_credentials() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4403))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(subscribe(&router).await, [close(4403)]);
    }

    #[ntex::test]
    async fn closes_with_4403_when_the_subgraph_refuses_with_unauthorized() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4401))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(subscribe(&router).await, [close(4403)]);
    }

    #[ntex::test]
    async fn closes_with_4503_when_the_subgraph_refuses_for_another_reason() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4400))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(subscribe(&router).await, [close(4503)]);
    }

    #[ntex::test]
    async fn closes_with_4503_after_the_events_when_the_subgraph_connection_drops() {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(2, StreamEnd::Close(1011))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(
            subscribe(&router).await,
            [next_with_id(1), next_with_id(2), close(4503)]
        );
    }

    #[ntex::test]
    async fn closes_with_1001_when_the_subgraph_goes_away() {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Close(1001))
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        assert_eq!(subscribe(&router).await, [next_with_id(1), close(1001)]);
    }

    #[ntex::test]
    async fn closes_with_4503_when_the_subgraph_cannot_be_reached() {
        // a port nothing listens on once the listener is dropped
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("failed to bind");
        let url = format!("http://{}", listener.local_addr().expect("local address"));
        drop(listener);
        let router = router_for(url, true).await;

        assert_eq!(subscribe(&router).await, [close(4503)]);
    }

    /// A router with the subgraph circuit breaker on, opening after three failed setups.
    async fn router_with_circuit_breaker(
        subgraph_url: String,
        error_status_codes: Option<&str>,
    ) -> TestRouter<Started> {
        let error_status_codes = error_status_codes
            .map(|codes| format!("error_status_codes: {codes}"))
            .unwrap_or_default();
        TestRouter::builder()
            .with_subgraphs_url(subgraph_url)
            .inline_config(format!(
                r#"{}
            traffic_shaping:
                all:
                    circuit_breaker:
                        enabled: true
                        error_threshold: 50%
                        volume_threshold: 2
                        reset_timeout: 30s
                        {error_status_codes}
            "#,
                config(true, "supergraph.graphql").trim_end()
            ))
            .build()
            .start()
            .await
    }

    async fn close_codes(router: &TestRouter<Started>, attempts: usize) -> Vec<Vec<RawFrame>> {
        let mut closes = Vec::with_capacity(attempts);
        for _ in 0..attempts {
            closes.push(subscribe(router).await);
        }
        closes
    }

    #[ntex::test]
    async fn refused_credentials_do_not_open_the_circuit_breaker() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4403))
            .start()
            .await;
        let router = router_with_circuit_breaker(subgraph.url(), None).await;

        for frames in close_codes(&router, 6).await {
            assert_eq!(frames, [close(4403)]);
        }
        assert_eq!(
            subgraph.inits(),
            6,
            "every attempt should reach the subgraph"
        );
    }

    #[ntex::test]
    async fn an_unavailable_subgraph_opens_the_circuit_breaker() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4503))
            .start()
            .await;
        let router = router_with_circuit_breaker(subgraph.url(), None).await;

        for frames in close_codes(&router, 6).await {
            assert_eq!(frames, [close(4503)]);
        }
        assert!(
            subgraph.inits() < 6,
            "the open breaker should stop attempts, the subgraph got {}",
            subgraph.inits()
        );
    }

    #[ntex::test]
    async fn refused_credentials_open_the_circuit_breaker_when_listed() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4403))
            .start()
            .await;
        let router = router_with_circuit_breaker(subgraph.url(), Some("[403]")).await;

        let closes = close_codes(&router, 6).await;

        assert_eq!(closes[0], [close(4403)]);
        assert_eq!(closes[5], [close(4503)], "{closes:?}");
        assert!(
            subgraph.inits() < 6,
            "the subgraph got {}",
            subgraph.inits()
        );
    }

    #[ntex::test]
    async fn keeps_the_operation_open_after_a_subgraph_completes() {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Complete)
            .start()
            .await;
        let router = router_for(subgraph.url(), true).await;

        let frames = subscribe(&router).await;

        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[0], next_with_id(1));
        assert_text_contains(&frames[1], r#""type":"complete""#);
    }

    #[ntex::test]
    async fn sends_the_failure_as_the_result_by_default() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Close(4403))
            .start()
            .await;
        let router = router_for(subgraph.url(), false).await;

        let frames = subscribe(&router).await;

        // an `error` message ends the operation, the connection stays open
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_text_contains(&frames[0], r#""type":"error""#);
        assert_text_contains(&frames[0], "SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE");
    }

    #[ntex::test]
    async fn sends_the_dropped_connection_as_the_result_by_default() {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Close(1011))
            .start()
            .await;
        let router = router_for(subgraph.url(), false).await;

        let frames = subscribe(&router).await;

        assert_eq!(
            frames.len(),
            3,
            "the connection should stay open: {frames:?}"
        );
        assert_eq!(frames[0], next_with_id(1));
        assert_text_contains(&frames[1], r#""errors""#);
        assert_text_contains(&frames[2], r#""type":"complete""#);
    }

    async fn subscribe_through_a_reload(close_on_retryable_error: bool) -> Vec<RawFrame> {
        let subgraph = MockWebSocketSubgraph::builder()
            .events(1, StreamEnd::Hold)
            .start()
            .await;
        let supergraph =
            supergraph_with_subgraphs(include_str!("../supergraph.graphql"), &subgraph.url());
        let file = NamedTempFile::with_suffix(".graphql").expect("failed to create a temp file");
        fs::write(file.path(), &supergraph).expect("failed to write the supergraph");
        let path = file.path().to_str().expect("the path is utf-8");
        let router = TestRouter::builder()
            .inline_config(config(close_on_retryable_error, path))
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql").await;
        client.init().await;
        client.send_text(SUBSCRIBE).await;
        assert_eq!(client.next_frame().await, Some(next_with_id(1)));

        let changed = supergraph.replacen("first: Int = 5", "first: Int = 6", 1);
        assert_ne!(supergraph, changed);
        fs::write(file.path(), changed).expect("failed to write the changed supergraph");

        tokio::time::timeout(Duration::from_secs(5), read_until_end(&mut client))
            .await
            .expect("the reload should end the subscription")
    }

    #[ntex::test]
    async fn closes_with_4503_when_a_reload_ends_the_subscription() {
        assert_eq!(subscribe_through_a_reload(true).await, [close(4503)]);
    }

    #[ntex::test]
    async fn sends_the_reload_as_an_error_by_default() {
        let frames = subscribe_through_a_reload(false).await;

        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_text_contains(&frames[0], "SUBSCRIPTION_SCHEMA_RELOAD");
    }

    #[derive(Deserialize)]
    struct EndWithStatusConfig {
        status: u16,
    }

    /// Ends every operation with an error and the configured status, like an authentication
    /// plugin or an overloaded dependency would.
    struct EndWithStatusPlugin {
        status: StatusCode,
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
            payload.initialize_plugin(Self { status })
        }

        async fn on_graphql_params<'exec>(
            &'exec self,
            payload: OnGraphQLParamsStartHookPayload<'exec>,
        ) -> OnGraphQLParamsStartHookResult<'exec> {
            payload.end_with_graphql_error(
                GraphQLError::from_message_and_code("Ended by the plugin", "ENDED_BY_PLUGIN"),
                self.status,
            )
        }
    }

    async fn subscribe_with_plugin_status(
        status: u16,
        close_on_retryable_error: bool,
    ) -> Vec<RawFrame> {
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
                    close_on_retryable_error: {close_on_retryable_error}
                plugins:
                    test_end_with_status:
                        enabled: true
                        config:
                            status: {status}
                "#
            ))
            .register_plugin::<EndWithStatusPlugin>()
            .build()
            .start()
            .await;
        subscribe(&router).await
    }

    #[ntex::test]
    async fn closes_with_4403_when_a_plugin_ends_the_operation_with_401_or_403() {
        for status in [401, 403] {
            assert_eq!(
                subscribe_with_plugin_status(status, true).await,
                [close(4403)],
                "status {status}"
            );
        }
    }

    #[ntex::test]
    async fn closes_with_4503_when_a_plugin_ends_the_operation_with_429_or_5xx() {
        for status in [429, 500, 503] {
            assert_eq!(
                subscribe_with_plugin_status(status, true).await,
                [close(4503)],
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
    async fn sends_the_plugin_result_by_default() {
        let frames = subscribe_with_plugin_status(401, false).await;

        assert_eq!(
            frames.len(),
            2,
            "the connection should stay open: {frames:?}"
        );
        assert_text_contains(&frames[0], "ENDED_BY_PLUGIN");
        assert_text_contains(&frames[1], r#""type":"complete""#);
    }
}
