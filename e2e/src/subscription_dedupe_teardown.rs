//! Reproducer: deduplicated subscriptions leak their upstream after every client is gone.
//!
//! With `traffic_shaping.router.dedupe.enabled: true`, the dedupe map keeps the
//! `Arc<SharedRouterResponse>` alive for as long as the subscription is live. That forces
//! `Arc::unwrap_or_clone` down the clone path, and the hand-written `Clone` for
//! `SharedRouterStreamResponse` hands the leader `receiver: None`. The leader's pre-subscribed
//! `broadcast::Receiver` is left inside the dedupe map, so the broadcast channel never reaches
//! zero receivers, `sender().closed()` in the pump never resolves, and the upstream
//! subscription (plus the dedupe entry) lives until a schema reload.
//!
//! Every test here is a scenario that should pass. On the affected versions the tests that
//! enable dedupe fail; `control_without_dedupe_*` passes and shows the expected behaviour.
#[cfg(test)]
mod subscription_dedupe_teardown_e2e_tests {
    use std::time::Duration;

    use futures::StreamExt;
    use hive_router::executor::executors::{
        graphql_transport_ws::SubscribePayload, websocket_client::WsClient,
    };
    use ntex::http;

    use crate::testkit::{some_header_map, Started, TestRouter, TestSubgraphs};

    /// Never completes on its own: the first event arrives right away, the next ones every 200ms.
    const QUERY: &str = r#"
        subscription {
            reviewAddedLooping(intervalInMs: 200) {
                id
            }
        }
    "#;

    const CONFIG_WITH_DEDUPE: &str = r#"
        supergraph:
            source: file
            path: supergraph.graphql
        subscriptions:
            enabled: true
        websocket:
            enabled: true
        traffic_shaping:
            router:
                dedupe:
                    enabled: true
    "#;

    const CONFIG_WITHOUT_DEDUPE: &str = r#"
        supergraph:
            source: file
            path: supergraph.graphql
        subscriptions:
            enabled: true
        websocket:
            enabled: true
    "#;

    /// How long the router gets to tear down the upstream after the last client leaves.
    /// Without dedupe this takes a few milliseconds.
    const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(3);

    async fn assert_upstream_count_reaches(
        subgraphs: &TestSubgraphs<Started>,
        expected: usize,
        why: &str,
    ) {
        let reached = tokio::time::timeout(TEARDOWN_TIMEOUT, async {
            while subgraphs.active_subscriptions() != expected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "{why}: expected {expected} active upstream subscription(s) within {TEARDOWN_TIMEOUT:?}, \
             still {}",
            subgraphs.active_subscriptions()
        );
    }

    fn sse_headers() -> Option<::http::HeaderMap> {
        some_header_map! {
            http::header::ACCEPT => "text/event-stream"
        }
    }

    /// Control: without dedupe, dropping the only client closes the upstream.
    #[ntex::test]
    async fn control_without_dedupe_sse_disconnect_closes_upstream() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(CONFIG_WITHOUT_DEDUPE)
            .build()
            .start()
            .await;

        let mut client = router
            .send_graphql_request(QUERY, None, sse_headers())
            .await;
        assert!(client.status().is_success());
        client
            .next()
            .await
            .expect("expected a first event")
            .expect("stream returned an error");
        assert_eq!(subgraphs.active_subscriptions(), 1);

        drop(client);

        assert_upstream_count_reaches(&subgraphs, 0, "after the only SSE client disconnected")
            .await;
    }

    /// Scenario 1 (SSE): one client subscribes, gets an event and disconnects.
    #[ntex::test]
    async fn dedupe_sse_disconnect_closes_upstream() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(CONFIG_WITH_DEDUPE)
            .build()
            .start()
            .await;

        let mut client = router
            .send_graphql_request(QUERY, None, sse_headers())
            .await;
        assert!(client.status().is_success());
        client
            .next()
            .await
            .expect("expected a first event")
            .expect("stream returned an error");
        assert_eq!(subgraphs.active_subscriptions(), 1);

        drop(client);

        // FAILS on affected versions: the upstream count stays at 1.
        assert_upstream_count_reaches(&subgraphs, 0, "after the only SSE client disconnected")
            .await;
    }

    /// Scenario 1 (WebSocket): one client subscribes, gets an event and sends `complete`.
    /// The WebSocket connection itself stays open. This is the setup from the original report.
    #[ntex::test]
    async fn dedupe_ws_complete_closes_upstream() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(CONFIG_WITH_DEDUPE)
            .build()
            .start()
            .await;

        let mut ws_client = WsClient::new(router.ws().await)
            .init(None)
            .await
            .expect("failed to init WsClient");
        let mut stream = ws_client
            .subscribe(
                SubscribePayload {
                    query: QUERY.into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("failed to subscribe");
        stream
            .next()
            .await
            .expect("expected a first event")
            .expect("first event was an error");
        assert_eq!(subgraphs.active_subscriptions(), 1);

        // dropping the stream sends `complete` for this subscription
        drop(stream);

        // FAILS on affected versions: the upstream count stays at 1.
        assert_upstream_count_reaches(&subgraphs, 0, "after the only WS client sent complete")
            .await;

        drop(ws_client);
    }

    /// Scenario 2: two deduped clients share one upstream. When the first leaves, the second
    /// keeps receiving. When the second leaves, the upstream must close.
    #[ntex::test]
    async fn dedupe_two_clients_last_disconnect_closes_upstream() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(CONFIG_WITH_DEDUPE)
            .build()
            .start()
            .await;

        let mut first = router
            .send_graphql_request(QUERY, None, sse_headers())
            .await;
        assert!(first.status().is_success());
        first
            .next()
            .await
            .expect("first client: expected an event")
            .expect("stream returned an error");

        let mut second = router
            .send_graphql_request(QUERY, None, sse_headers())
            .await;
        assert!(second.status().is_success());
        second
            .next()
            .await
            .expect("second client: expected an event")
            .expect("stream returned an error");

        assert_eq!(
            subgraphs
                .get_requests_log("reviews")
                .unwrap_or_default()
                .len(),
            1,
            "both clients should share one upstream subscription"
        );
        assert_eq!(subgraphs.active_subscriptions(), 1);

        // partial disconnect: works as expected on affected versions
        drop(first);
        second
            .next()
            .await
            .expect("second client: expected an event after the first client left")
            .expect("stream returned an error");
        assert_eq!(subgraphs.active_subscriptions(), 1);

        // full disconnect
        drop(second);

        // FAILS on affected versions: the upstream count stays at 1.
        assert_upstream_count_reaches(&subgraphs, 0, "after both deduped clients disconnected")
            .await;
    }

    /// Scenario 3: after the only client disconnects, the dedupe entry must be gone, so the
    /// next identical subscription starts a fresh upstream instead of joining the old one.
    #[ntex::test]
    async fn dedupe_entry_is_removed_after_last_disconnect() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(CONFIG_WITH_DEDUPE)
            .build()
            .start()
            .await;

        let mut client = router
            .send_graphql_request(QUERY, None, sse_headers())
            .await;
        assert!(client.status().is_success());
        client
            .next()
            .await
            .expect("expected a first event")
            .expect("stream returned an error");
        drop(client);

        // give a working router time to tear down
        tokio::time::sleep(Duration::from_millis(500)).await;

        let mut next_client = router
            .send_graphql_request(QUERY, None, sse_headers())
            .await;
        assert!(next_client.status().is_success());
        next_client
            .next()
            .await
            .expect("expected an event")
            .expect("stream returned an error");

        // FAILS on affected versions: the new client silently joins the leaked upstream,
        // so only one upstream request is ever made.
        assert_eq!(
            subgraphs
                .get_requests_log("reviews")
                .unwrap_or_default()
                .len(),
            2,
            "the second subscription should have started a fresh upstream"
        );
    }
}
