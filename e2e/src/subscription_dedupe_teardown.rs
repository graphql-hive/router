//! Deduplicated subscriptions must close their upstream when the last client leaves.
//!
//! With `traffic_shaping.router.dedupe.enabled: true`, identical subscriptions share one
//! upstream subgraph subscription through the dedupe map. Once every client has disconnected
//! or sent `complete`, the upstream has to close and the dedupe entry has to be removed, the
//! same as without deduplication.
#[cfg(test)]
mod subscription_dedupe_teardown_e2e_tests {
    use std::time::Duration;

    use futures::StreamExt;
    use hive_router::config::traffic_shaping::DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT;
    use hive_router::executor::executors::{
        graphql_transport_ws::SubscribePayload, websocket_client::WsClient,
    };
    use ntex::{client::ClientResponse, http};

    use crate::testkit::{
        some_header_map, supergraph_temp_file_with_subgraphs, ClientResponseExt, Started,
        TestRouter, TestSubgraphs, DEFAULT_SUBGRAPH_ORIGIN,
    };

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

    /// Waits until the subgraph has `expected` active subscriptions. When `expected` is 0, also
    /// waits for the router's dedupe map to be empty.
    async fn assert_teardown_reaches(
        router: &TestRouter<Started>,
        subgraphs: &TestSubgraphs<Started>,
        expected: usize,
        why: &str,
    ) {
        let in_flight = &router.shared_state().in_flight_requests;
        let done = || {
            subgraphs.active_subscriptions() == expected && (expected > 0 || in_flight.is_empty())
        };
        let reached = tokio::time::timeout(TEARDOWN_TIMEOUT, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "{why}: expected {expected} active upstream subscription(s) and an empty dedupe map \
             within {TEARDOWN_TIMEOUT:?}, still {} upstream(s), dedupe map empty: {}",
            subgraphs.active_subscriptions(),
            in_flight.is_empty()
        );
    }

    fn sse_headers() -> Option<::http::HeaderMap> {
        some_header_map! {
            http::header::ACCEPT => "text/event-stream"
        }
    }

    /// Reads the next SSE chunk and asserts it is a `next` event with subscription data, not a
    /// `complete` event or a heartbeat.
    async fn expect_next_event(client: &mut ClientResponse, who: &str) {
        let chunk = client
            .next()
            .await
            .unwrap_or_else(|| panic!("{who}: stream ended, expected an event"))
            .unwrap_or_else(|err| panic!("{who}: stream returned an error: {err}"));
        let chunk = String::from_utf8_lossy(&chunk);
        assert!(
            chunk.starts_with("event: next\n") && chunk.contains("reviewAddedLooping"),
            "{who}: expected a next event with data, got {chunk:?}"
        );
    }

    /// Without dedupe, dropping the only client closes the upstream.
    #[ntex::test]
    async fn without_dedupe_sse_disconnect_closes_upstream() {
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
        expect_next_event(&mut client, "client").await;
        assert_eq!(subgraphs.active_subscriptions(), 1);

        drop(client);

        assert_teardown_reaches(
            &router,
            &subgraphs,
            0,
            "after the only SSE client disconnected",
        )
        .await;
    }

    /// One SSE client subscribes, gets an event and disconnects.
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
        expect_next_event(&mut client, "client").await;
        assert_eq!(subgraphs.active_subscriptions(), 1);
        assert!(!router.shared_state().in_flight_requests.is_empty());

        drop(client);

        assert_teardown_reaches(
            &router,
            &subgraphs,
            0,
            "after the only SSE client disconnected",
        )
        .await;
    }

    /// One WebSocket client subscribes, gets an event and sends `complete`. The WebSocket
    /// connection itself stays open.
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
            .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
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

        assert_teardown_reaches(
            &router,
            &subgraphs,
            0,
            "after the only WS client sent complete",
        )
        .await;

        drop(ws_client);
    }

    /// Two deduped clients share one upstream. When the first leaves, the second keeps
    /// receiving. When the second leaves, the upstream closes.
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
        expect_next_event(&mut first, "first client").await;

        let mut second = router
            .send_graphql_request(QUERY, None, sse_headers())
            .await;
        assert!(second.status().is_success());
        expect_next_event(&mut second, "second client").await;

        assert_eq!(
            subgraphs
                .get_requests_log("reviews")
                .unwrap_or_default()
                .len(),
            1,
            "both clients should share one upstream subscription"
        );
        assert_eq!(subgraphs.active_subscriptions(), 1);

        drop(first);
        expect_next_event(&mut second, "second client after the first client left").await;
        assert_eq!(subgraphs.active_subscriptions(), 1);

        drop(second);

        assert_teardown_reaches(
            &router,
            &subgraphs,
            0,
            "after both deduped clients disconnected",
        )
        .await;
    }

    /// After the only client disconnects, the next identical subscription starts a fresh
    /// upstream instead of joining the old one.
    #[ntex::test]
    async fn dedupe_resubscribe_after_last_disconnect_starts_fresh_upstream() {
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
        expect_next_event(&mut client, "first client").await;
        drop(client);

        assert_teardown_reaches(
            &router,
            &subgraphs,
            0,
            "after the only SSE client disconnected",
        )
        .await;

        let mut next_client = router
            .send_graphql_request(QUERY, None, sse_headers())
            .await;
        assert!(next_client.status().is_success());
        expect_next_event(&mut next_client, "next client").await;

        assert_eq!(
            subgraphs
                .get_requests_log("reviews")
                .unwrap_or_default()
                .len(),
            2,
            "the second subscription should have started a fresh upstream"
        );
    }

    /// Clients with different identities get their own upstreams. A schema reload ends every
    /// deduped subscription and leaves the dedupe map empty.
    #[ntex::test]
    async fn dedupe_isolates_identities_and_closes_on_schema_reload() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let file = supergraph_temp_file_with_subgraphs(
            concat!(env!("CARGO_MANIFEST_DIR"), "/supergraph.graphql"),
            &subgraphs.url(),
            &[DEFAULT_SUBGRAPH_ORIGIN],
        );
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {}
                    poll_interval: 100ms
                subscriptions:
                    enabled: true
                traffic_shaping:
                    router:
                        dedupe:
                            enabled: true
                "#,
                file.display()
            ))
            .build()
            .start()
            .await;

        let mut clients = Vec::new();
        for user in ["alice", "alice", "bob"] {
            let mut headers = sse_headers().unwrap();
            headers.insert(
                ::http::header::AUTHORIZATION,
                format!("Bearer {user}").parse().unwrap(),
            );
            let mut client = router
                .send_graphql_request(QUERY, None, Some(headers))
                .await;
            assert!(client.status().is_success());
            expect_next_event(&mut client, user).await;
            clients.push(client);
        }
        assert_eq!(
            subgraphs.active_subscriptions(),
            2,
            "alice's clients should share one upstream and bob should get his own"
        );

        std::fs::write(&file, "type Query { changed: String }").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            for client in clients {
                let body = client.string_body().await;
                assert!(body.contains("SUBSCRIPTION_SCHEMA_RELOAD"), "{body}");
                assert!(body.contains("event: complete"), "{body}");
            }
        })
        .await
        .expect("subscriptions did not close on schema reload");
        assert_teardown_reaches(&router, &subgraphs, 0, "after the schema reload").await;
    }
}
