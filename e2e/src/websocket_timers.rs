#[cfg(test)]
mod websocket_timers_e2e_tests {
    use std::time::{Duration, Instant};

    use crate::testkit::{
        some_header_map,
        websocket::{RawFrame, RawWebSocketClient},
        websocket_subgraph::{InitReply, MockWebSocketSubgraph},
        Started, TestRouter, TestSubgraphs,
    };
    use futures::StreamExt;
    use hive_router::config::traffic_shaping::DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT;
    use hive_router::executor::executors::{
        graphql_transport_ws::SubscribePayload,
        websocket_client::{self, WsClient, WsInitError},
    };
    use ntex::{util::Bytes, ws};

    /// Long enough for a 100ms router timer on a busy runner, short enough to tell it from the
    /// 5s and 10s defaults.
    const WAIT: Duration = Duration::from_secs(2);

    #[ntex::test]
    async fn closes_with_4408_when_connection_init_does_not_arrive_in_time() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    connection_init_timeout: 200ms
                "#,
            )
            .build()
            .start()
            .await;

        // with the 10s default, the read would give up first
        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql")
            .await
            .with_wait(WAIT);

        assert_eq!(client.close_code().await, Some(4408));
    }

    #[ntex::test]
    async fn keeps_a_client_that_sends_connection_init_in_time() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    connection_init_timeout: 200ms
                    heartbeat:
                        interval: 100ms
                        timeout: 5s
                "#,
            )
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql")
            .await
            .with_wait(WAIT);
        client.init().await;

        // well past the init timeout, the connection only gets pings
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(600) {
            assert_eq!(client.next_frame().await, Some(RawFrame::Ping));
        }
    }

    #[ntex::test]
    async fn closes_a_silent_client_with_1002_by_default() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    heartbeat:
                        interval: 100ms
                        timeout: 300ms
                "#,
            )
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql")
            .await
            .with_wait(WAIT);
        client.init().await;

        // the raw client never answers the router's pings
        assert_eq!(client.close_code().await, Some(1002));
    }

    #[ntex::test]
    async fn closes_a_silent_client_before_connection_init() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    connection_init_timeout: 10s
                    heartbeat:
                        interval: 100ms
                        timeout: 300ms
                "#,
            )
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql")
            .await
            .with_wait(WAIT);

        assert_eq!(
            client.close_code().await,
            Some(1002),
            "the heartbeat runs before connection_init, so it closes first"
        );
    }

    #[ntex::test]
    async fn terminates_a_silent_client_without_a_close_frame() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    heartbeat:
                        interval: 100ms
                        timeout: 300ms
                        on_timeout: terminate
                "#,
            )
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql")
            .await
            .with_wait(WAIT);
        client.init().await;

        tokio::time::timeout(WAIT, async {
            while let Some(frame) = client.next_frame().await {
                assert_eq!(frame, RawFrame::Ping, "expected no close frame");
            }
        })
        .await
        .expect("the router never terminated the connection");
    }

    #[ntex::test]
    async fn pings_at_the_configured_interval() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    heartbeat:
                        interval: 100ms
                        timeout: 5s
                "#,
            )
            .build()
            .start()
            .await;

        // the 5s default interval would leave each read without a frame
        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql")
            .await
            .with_wait(WAIT);
        client.init().await;

        for _ in 0..3 {
            assert_eq!(client.next_frame().await, Some(RawFrame::Ping));
        }
    }

    #[ntex::test]
    async fn sends_no_pings_when_the_heartbeat_is_off() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    heartbeat: null
                "#,
            )
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql").await;
        client.init().await;

        // the default heartbeat would ping after 5s and close a silent client after 10s
        assert_eq!(
            client.next_frame_within(Duration::from_secs(6)).await,
            None,
            "the router should stay silent"
        );
        client.send(ws::Message::Ping(Bytes::new())).await;
        assert_eq!(
            client.next_frame().await,
            Some(RawFrame::Pong),
            "the connection should still be open"
        );
    }

    #[ntex::test]
    async fn keeps_a_client_that_answers_pings_past_the_heartbeat_timeout() {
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
                    heartbeat:
                        interval: 100ms
                        timeout: 1s
                subscriptions:
                    enabled: true
                "#,
            )
            .build()
            .start()
            .await;

        let mut client = WsClient::new(router.ws().await)
            .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
            .await
            .expect("failed to init the client");
        // 11 events 250ms apart outlive the 1s timeout more than twice
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "subscription { reviewAdded(step: 1, intervalInMs: 250) { id } }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("failed to subscribe");

        let received = tokio::time::timeout(Duration::from_secs(15), async {
            let mut received = 0;
            while let Some(response) = stream.next().await {
                let response = response.expect("the connection should stay open");
                assert!(response.errors.is_none(), "{:?}", response.errors);
                received += 1;
            }
            received
        })
        .await
        .expect("the subscription did not complete in time");
        assert_eq!(received, 11);
    }

    #[ntex::test]
    async fn keeps_a_client_that_only_pings() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    heartbeat:
                        interval: 100ms
                        timeout: 300ms
                "#,
            )
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql")
            .await
            .with_wait(WAIT);
        client.init().await;

        // the client never answers a ping, but its own pings count as signs of life
        let started = Instant::now();
        let mut pings = tokio::time::interval(Duration::from_millis(50));
        while started.elapsed() < Duration::from_secs(1) {
            tokio::select! {
                _ = pings.tick() => client.send(ws::Message::Ping(Bytes::new())).await,
                frame = client.next_frame() => assert!(
                    matches!(frame, Some(RawFrame::Ping | RawFrame::Pong)),
                    "the connection should stay open, got {frame:?}"
                ),
            }
        }
    }

    /// Starts a router with `config` whose subgraphs are all `subgraph`.
    async fn router_with(subgraph: &MockWebSocketSubgraph, config: &str) -> TestRouter<Started> {
        TestRouter::builder()
            .with_subgraphs_url(subgraph.url())
            .inline_config(config)
            .build()
            .start()
            .await
    }

    async fn subscribe_over_sse(router: &TestRouter<Started>) -> String {
        let response = router
            .send_graphql_request(
                "subscription { reviewAdded { id } }",
                None,
                some_header_map! {
                    http::header::ACCEPT => "text/event-stream"
                },
            )
            .await;
        let body = tokio::time::timeout(Duration::from_secs(25), response.body())
            .await
            .expect("the subscription did not end in time")
            .expect("failed to read the body");
        String::from_utf8(body.to_vec()).expect("the body is utf-8")
    }

    fn failed_on_the_ack(body: &str) -> bool {
        body.contains("SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE") && !body.contains("reviewAdded")
    }

    #[ntex::test]
    async fn fails_the_subscription_when_the_subgraph_acks_after_connection_ack_timeout() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Ack(Duration::from_millis(500)))
            .start()
            .await;
        let router = router_with(
            &subgraph,
            r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    websocket:
                        all: {}
                error_masking:
                    enabled: false
                traffic_shaping:
                    all:
                        websocket:
                            connection_ack_timeout: 100ms
            "#,
        )
        .await;

        let body = subscribe_over_sse(&router).await;

        assert!(failed_on_the_ack(&body), "{body}");
    }

    #[ntex::test]
    async fn waits_for_a_slow_subgraph_ack_within_connection_ack_timeout() {
        // a heartbeat running during the handshake would close the silent subgraph at the 15s
        // ping (checked every 5s, closes after more than 10s), so ack after that
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Ack(Duration::from_secs(16)))
            .start()
            .await;
        let router = router_with(
            &subgraph,
            r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    websocket:
                        all: {}
                error_masking:
                    enabled: false
                traffic_shaping:
                    all:
                        websocket:
                            connection_ack_timeout: 100ms
                    subgraphs:
                        reviews:
                            websocket:
                                connection_ack_timeout: 20s
            "#,
        )
        .await;

        let body = subscribe_over_sse(&router).await;

        assert!(
            body.contains(r#"{"data":{"reviewAdded":{"id":"1"}}}"#),
            "the per-subgraph timeout should override the one in all: {body}"
        );
    }

    #[ntex::test]
    async fn fails_the_subscription_on_ack_timeout_without_connection_reuse() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Ack(Duration::from_millis(500)))
            .start()
            .await;
        let router = router_with(
            &subgraph,
            r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    websocket:
                        all: {}
                error_masking:
                    enabled: false
                traffic_shaping:
                    all:
                        websocket:
                            reuse_connections: false
                            connection_ack_timeout: 100ms
            "#,
        )
        .await;

        let body = subscribe_over_sse(&router).await;

        assert!(failed_on_the_ack(&body), "{body}");
    }

    #[ntex::test]
    async fn fails_the_query_on_ack_timeout_in_websocket_execute_mode() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Ack(Duration::from_millis(500)))
            .start()
            .await;
        let router = router_with(
            &subgraph,
            r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    websocket:
                        all: {}
                error_masking:
                    enabled: false
                traffic_shaping:
                    all:
                        websocket:
                            execute_mode: websocket
                            reuse_connections: false
                            connection_ack_timeout: 100ms
            "#,
        )
        .await;

        let response = router
            .send_graphql_request("{ topProducts { upc } }", None, None)
            .await;
        let body = tokio::time::timeout(Duration::from_secs(10), response.body())
            .await
            .expect("the query did not end in time")
            .expect("failed to read the body");
        let body = String::from_utf8(body.to_vec()).expect("the body is utf-8");

        assert!(
            body.contains("SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE"),
            "{body}"
        );
    }

    #[ntex::test]
    async fn reconnects_after_an_ack_timeout() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_replies([
                InitReply::Ack(Duration::from_millis(500)),
                InitReply::Ack(Duration::ZERO),
            ])
            .start()
            .await;
        let router = router_with(
            &subgraph,
            r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    websocket:
                        all: {}
                error_masking:
                    enabled: false
                traffic_shaping:
                    all:
                        websocket:
                            connection_ack_timeout: 100ms
            "#,
        )
        .await;

        let first = subscribe_over_sse(&router).await;
        assert!(failed_on_the_ack(&first), "{first}");

        let second = subscribe_over_sse(&router).await;
        assert!(
            second.contains(r#"{"data":{"reviewAdded":{"id":"1"}}}"#),
            "the failed connection should not be reused: {second}"
        );
        assert_eq!(subgraph.inits(), 2);
    }

    #[ntex::test]
    async fn sends_4504_to_a_subgraph_that_acks_too_late() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Silent)
            .start()
            .await;
        let router = router_with(
            &subgraph,
            r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    websocket:
                        all: {}
                error_masking:
                    enabled: false
                traffic_shaping:
                    all:
                        websocket:
                            connection_ack_timeout: 100ms
            "#,
        )
        .await;

        let body = subscribe_over_sse(&router).await;
        assert!(failed_on_the_ack(&body), "{body}");

        tokio::time::timeout(WAIT, async {
            while subgraph.received_closes().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the subgraph never got a close frame");
        assert_eq!(subgraph.received_closes(), vec![Some(4504)]);
    }

    #[ntex::test]
    async fn client_init_fails_with_connection_ack_timeout() {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Silent)
            .start()
            .await;
        let uri = subgraph
            .url()
            .replace("http://", "ws://")
            .parse()
            .expect("a valid websocket url");
        let connection = websocket_client::connect(&uri, None)
            .await
            .expect("failed to connect to the subgraph");

        let result = tokio::time::timeout(
            WAIT,
            WsClient::new(connection).init(None, Duration::from_millis(100)),
        )
        .await
        .expect("init should give up at the ack timeout");

        assert!(
            matches!(result, Err(WsInitError::ConnectionAckTimeout)),
            "{:?}",
            result.err()
        );
        tokio::time::timeout(WAIT, async {
            while subgraph.received_closes().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the subgraph never got a close frame");
        assert_eq!(subgraph.received_closes(), vec![Some(4504)]);
    }
}
