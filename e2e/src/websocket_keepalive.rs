#[cfg(test)]
mod websocket_keepalive_e2e_tests {
    use std::time::{Duration, Instant};

    use crate::testkit::{
        some_header_map,
        websocket::{RawFrame, RawWebSocketClient},
        websocket_subgraph::{InitReply, MockWebSocketSubgraph, StreamEnd},
        TestRouter, TestSubgraphs,
    };
    use futures::StreamExt;
    use hive_router::executor::executors::{
        graphql_transport_ws::SubscribePayload, websocket_client::WsClient,
    };

    fn config(websocket: &str) -> String {
        format!(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            websocket:
                enabled: true
            {websocket}
            subscriptions:
                enabled: true
            "#
        )
    }

    #[ntex::test]
    async fn closes_with_4408_when_connection_init_does_not_arrive_in_time() {
        let router = TestRouter::builder()
            .inline_config(config(
                r#"
                connection_init_timeout: 200ms
                "#,
            ))
            .build()
            .start()
            .await;

        let started = Instant::now();
        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql").await;

        assert_eq!(client.close_code().await, Some(4408));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the configured 200ms should be used instead of the 10s default, took {:?}",
            started.elapsed()
        );
    }

    #[ntex::test]
    async fn closes_a_silent_client_with_1002_by_default() {
        let router = TestRouter::builder()
            .inline_config(config(
                r#"
                heartbeat:
                    interval: 100ms
                    timeout: 300ms
                "#,
            ))
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql").await;
        client.init().await;

        // the raw client never answers the router's pings
        let started = Instant::now();
        assert_eq!(client.close_code().await, Some(1002));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[ntex::test]
    async fn terminates_a_silent_client_without_a_close_frame() {
        let router = TestRouter::builder()
            .inline_config(config(
                r#"
                heartbeat:
                    interval: 100ms
                    timeout: 300ms
                    on_timeout: terminate
                "#,
            ))
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql").await;
        client.init().await;

        let started = Instant::now();
        assert_eq!(
            client.close_code().await,
            None,
            "the connection should end without a close frame"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[ntex::test]
    async fn pings_at_the_configured_interval() {
        let router = TestRouter::builder()
            .inline_config(config(
                r#"
                heartbeat:
                    interval: 100ms
                    timeout: 5s
                "#,
            ))
            .build()
            .start()
            .await;

        let mut client = RawWebSocketClient::connect(router.serv().addr(), "/graphql").await;
        client.init().await;

        let started = Instant::now();
        let mut pings = 0;
        while pings < 3 {
            if client.next_frame().await == Some(RawFrame::Ping) {
                pings += 1;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "3 pings at a 100ms interval should not take {:?}",
            started.elapsed()
        );
    }

    #[ntex::test]
    async fn keeps_a_client_that_answers_pings_past_the_heartbeat_timeout() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(config(
                r#"
                heartbeat:
                    interval: 50ms
                    timeout: 150ms
                "#,
            ))
            .build()
            .start()
            .await;

        let mut client = WsClient::new(router.ws().await)
            .init(None)
            .await
            .expect("failed to init the client");
        // 11 events 100ms apart outlive the 150ms timeout several times over
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "subscription { reviewAdded(step: 1, intervalInMs: 100) { id } }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("failed to subscribe");

        let mut received = 0;
        while let Some(response) = stream.next().await {
            let response = response.expect("the connection should stay open");
            assert!(response.errors.is_none(), "{:?}", response.errors);
            received += 1;
        }
        assert_eq!(received, 11);
    }

    #[ntex::test]
    async fn sends_going_away_to_open_connections_when_the_router_stops() {
        let router = TestRouter::builder()
            .with_real_http_server()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                http:
                    shutdown_timeout: 10s
                "#,
            )
            .build()
            .start_without_healthcheck()
            .await;

        let mut client = RawWebSocketClient::connect(router.real_serv().addr(), "/graphql").await;
        client.init().await;

        let started = Instant::now();
        let (code, ()) = tokio::join!(client.close_code(), router.real_serv().stop());

        assert_eq!(
            code,
            Some(1001),
            "clients should be told the router is going away"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the open websocket should not hold the shutdown for the whole 10s \
             shutdown_timeout, took {:?}",
            started.elapsed()
        );
    }

    async fn subscribe_through_slow_ack_subgraph(traffic_shaping: &str) -> String {
        let subgraph = MockWebSocketSubgraph::builder()
            .init_reply(InitReply::Ack(Duration::from_millis(500)))
            .events(1, StreamEnd::Complete)
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs_url(subgraph.url())
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    websocket:
                        all: {{}}
                error_masking:
                    enabled: false
                {traffic_shaping}
                "#
            ))
            .build()
            .start()
            .await;

        let response = router
            .send_graphql_request(
                "subscription { reviewAdded { id } }",
                None,
                some_header_map! {
                    http::header::ACCEPT => "text/event-stream"
                },
            )
            .await;
        let body = response.body().await.expect("failed to read the body");
        String::from_utf8(body.to_vec()).expect("the body is utf-8")
    }

    #[ntex::test]
    async fn fails_the_subscription_when_the_subgraph_acks_after_connection_ack_timeout() {
        let body = subscribe_through_slow_ack_subgraph(
            r#"
                traffic_shaping:
                    all:
                        websocket:
                            connection_ack_timeout: 100ms
            "#,
        )
        .await;

        assert!(
            body.contains("SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE") && !body.contains("reviewAdded"),
            "{body}"
        );
    }

    #[ntex::test]
    async fn waits_for_a_slow_subgraph_ack_within_connection_ack_timeout() {
        let body = subscribe_through_slow_ack_subgraph(
            r#"
                traffic_shaping:
                    all:
                        websocket:
                            connection_ack_timeout: 100ms
                    subgraphs:
                        reviews:
                            websocket:
                                connection_ack_timeout: 5s
            "#,
        )
        .await;

        assert!(
            body.contains(r#"{"data":{"reviewAdded":{"id":"1"}}}"#),
            "the per-subgraph timeout should override the one in all: {body}"
        );
    }
}
