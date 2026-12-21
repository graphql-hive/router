#[cfg(test)]
mod graceful_shutdown_tests {
    use std::{
        future::Future,
        path::Path,
        time::{Duration, Instant},
    };

    use ntex::ws;

    use sonic_rs::{json, JsonValueTrait};
    use tokio::net::TcpStream;

    use crate::testkit::{
        get_available_port, supergraph_temp_file_with_subgraphs,
        websocket::{RawClose, RawWebSocketClient},
        ClientResponseExt, Started, TestRouter, TestSubgraphs,
    };

    /// Graceful shutdown (`ntex`'s `Server::stop(true)`, triggered on `SIGTERM` in
    /// production) must let in-flight requests finish rather than dropping them.
    #[ntex::test]
    async fn should_complete_an_in_flight_request_during_graceful_shutdown() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_secs(2))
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
                "#,
            )
            .build()
            .start()
            .await;

        let request = router.send_graphql_request("{ topProducts { name price } }", None, None);
        let shutdown = router.serv().stop();

        // Kick off the slow request first so shutdown starts while it is in flight.
        let (res, ()) = tokio::join!(request, async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            shutdown.await;
        });

        assert!(
            res.status().is_success(),
            "expected the in-flight request to complete despite a graceful shutdown \
             starting mid-flight, got status {}",
            res.status()
        );
        let json_body = res.json_body().await;
        assert!(
            json_body["data"]["topProducts"].is_array(),
            "expected a full GraphQL response, got: {json_body:?}"
        );
    }

    /// Once graceful shutdown has completed, the listener must be gone: new connection
    /// attempts should fail rather than hang or be silently accepted.
    #[ntex::test]
    async fn should_stop_accepting_new_connections_after_graceful_shutdown_completes() {
        let router = TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                "#,
            )
            .build()
            .start()
            .await;

        let addr = router.serv().addr();
        router.serv().stop().await;

        let connect_result =
            tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(addr)).await;
        assert!(
            matches!(connect_result, Ok(Err(_))) || connect_result.is_err(),
            "expected the router to refuse new connections after graceful shutdown completed, \
             got: {connect_result:?}"
        );
    }

    /// The `test::TestServer` used by the tests above always drains with ntex's internal
    /// default timeout and ignores `http.shutdown_timeout` entirely, so it can't prove the
    /// configured value is what actually governs the drain. This test binds the router with
    /// the real `web::HttpServer` (via `with_real_http_server`) and configures a
    /// `shutdown_timeout` far shorter than the in-flight request: if the configured value is
    /// honored, the request must be force-dropped around that short timeout rather than
    /// after the request's own 3s delay, and shutdown itself must complete around that same
    /// short timeout instead of ntex's 30s default.
    #[ntex::test]
    async fn should_honor_the_configured_shutdown_timeout() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_secs(3))
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .with_real_http_server()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                http:
                    shutdown_timeout: 500ms
                "#,
            )
            .build()
            .start_without_healthcheck()
            .await;

        let client = reqwest::Client::new();
        let url = router.real_serv().url("/graphql");
        // Spawned so it actually starts executing concurrently: an un-awaited reqwest
        // future does nothing on its own.
        let request_handle = tokio::spawn(async move {
            client
                .post(url)
                .header("content-type", "application/json")
                .header("accept", "application/graphql-response+json")
                .json(&json!({ "query": "{ topProducts { name price } }" }))
                .send()
                .await
        });

        // Give the request a moment to actually reach the slow subgraph call before
        // shutdown starts draining.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let shutdown_started = Instant::now();
        router.real_serv().stop().await;
        let shutdown_elapsed = shutdown_started.elapsed();

        assert!(
            shutdown_elapsed < Duration::from_secs(2),
            "expected graceful shutdown to force-drop the connection around the configured \
             500ms http.shutdown_timeout, not wait out the request's 3s subgraph delay or \
             ntex's 30s default, but shutdown took {shutdown_elapsed:?}"
        );

        // Bounded independently of `stop()`: if the connection was left dangling instead of
        // force-dropped, this fails the test instead of hanging it.
        if let Ok(Ok(Ok(res))) = tokio::time::timeout(Duration::from_secs(2), request_handle).await
        {
            assert!(
                !res.status().is_success(),
                "expected the in-flight request to be force-dropped once the configured \
                 500ms shutdown_timeout elapsed, well before the subgraph's 3s delayed \
                 response, but it completed successfully"
            );
        }
    }

    /// Answers the router's close frame, so the connection ends now instead of at ntex's 5s
    /// close timeout, and checks the router sent nothing after its close frame.
    async fn answer_close(client: &mut RawWebSocketClient) {
        client.send(ws::Message::Close(None)).await;
        assert_eq!(
            client.next_frame().await,
            None,
            "the router sent a frame after its close frame"
        );
    }

    /// Reads up to the router's close frame and answers it.
    async fn until_going_away(client: &mut RawWebSocketClient) -> RawClose {
        let close = client.until_close().await;
        answer_close(client).await;
        close
    }

    /// Stops `router` while `client_side` runs, and fails the test when both don't finish within
    /// `bound`.
    async fn stop_within<T>(
        router: &TestRouter<Started>,
        bound: Duration,
        client_side: impl Future<Output = T>,
    ) -> T {
        let (result, ()) = tokio::time::timeout(bound, async {
            tokio::join!(client_side, router.real_serv().stop())
        })
        .await
        .unwrap_or_else(|_| panic!("the router and its websockets did not stop within {bound:?}"));
        result
    }

    fn assert_going_away(close: &RawClose) {
        assert_eq!(
            (close.code, close.reason.as_deref()),
            (Some(1001), Some("Going away")),
            "clients should be told the router is going away, got {close:?}"
        );
    }

    async fn start_real_router(
        subgraphs: Option<&TestSubgraphs<Started>>,
        config: &str,
    ) -> TestRouter<Started> {
        let builder = TestRouter::builder()
            .with_real_http_server()
            .inline_config(config);
        let builder = match subgraphs {
            Some(subgraphs) => builder.with_subgraphs(subgraphs),
            None => builder,
        };
        builder.build().start_without_healthcheck().await
    }

    /// An open WebSocket doesn't hold the stop for the whole `shutdown_timeout`: it is closed
    /// with `1001` (going away) right away, so its client reconnects to another instance.
    #[ntex::test]
    async fn sends_going_away_to_open_connections_when_the_router_stops() {
        let router = start_real_router(
            None,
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
        .await;

        let mut client = RawWebSocketClient::connect(router.real_serv().addr(), "/graphql").await;
        client.init().await;

        let close = stop_within(
            &router,
            Duration::from_secs(3),
            until_going_away(&mut client),
        )
        .await;

        assert_going_away(&close);
        assert!(close.texts.is_empty(), "{close:?}");
    }

    #[ntex::test]
    async fn sends_going_away_to_a_connection_before_connection_init() {
        let router = start_real_router(
            None,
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
        .await;

        let mut client = RawWebSocketClient::connect(router.real_serv().addr(), "/graphql").await;

        let close = stop_within(
            &router,
            Duration::from_secs(3),
            until_going_away(&mut client),
        )
        .await;

        assert_going_away(&close);
    }

    #[ntex::test]
    async fn sends_going_away_with_the_heartbeat_off() {
        let router = start_real_router(
            None,
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            websocket:
                enabled: true
                heartbeat: null
            http:
                shutdown_timeout: 10s
            "#,
        )
        .await;

        let mut client = RawWebSocketClient::connect(router.real_serv().addr(), "/graphql").await;
        client.init().await;

        let close = stop_within(
            &router,
            Duration::from_secs(3),
            until_going_away(&mut client),
        )
        .await;

        assert_going_away(&close);
    }

    #[ntex::test]
    async fn sends_going_away_to_every_open_connection() {
        let router = start_real_router(
            None,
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
        .await;

        let mut clients = Vec::new();
        for initialized in [true, false, true, false, true] {
            let mut client =
                RawWebSocketClient::connect(router.real_serv().addr(), "/graphql").await;
            if initialized {
                client.init().await;
            }
            clients.push(client);
        }

        let closes = stop_within(
            &router,
            Duration::from_secs(3),
            futures::future::join_all(clients.iter_mut().map(until_going_away)),
        )
        .await;

        for close in &closes {
            assert_going_away(close);
        }
    }

    /// A subscription ends when the router starts to stop, without `complete`, so clients like
    /// `graphql-ws` resubscribe once they reconnect after the `1001`.
    #[ntex::test]
    async fn sends_going_away_to_a_connection_with_an_active_subscription() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = start_real_router(
            Some(&subgraphs),
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            websocket:
                enabled: true
            subscriptions:
                enabled: true
            http:
                shutdown_timeout: 10s
            "#,
        )
        .await;

        let mut client = RawWebSocketClient::connect(router.real_serv().addr(), "/graphql").await;
        client.init().await;
        client
            .subscribe(
                "1",
                "subscription { reviewAddedLooping(intervalInMs: 50) { id } }",
            )
            .await;
        let first = client.next_text().await;
        assert!(first.contains(r#""type":"next""#), "{first}");

        let close = stop_within(
            &router,
            Duration::from_secs(3),
            until_going_away(&mut client),
        )
        .await;

        assert_going_away(&close);
        assert!(
            close
                .texts
                .iter()
                .all(|text| text.contains(r#""type":"next""#)),
            "the subscription should end without complete or error: {close:?}"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while subgraphs.active_subscriptions() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the subgraph subscription was not cleaned up");
    }

    /// Sends `{ topProducts { upc } }` as `id` and waits until it reached the products
    /// subgraph.
    async fn query_in_flight(
        client: &mut RawWebSocketClient,
        subgraphs: &TestSubgraphs<Started>,
        id: &str,
    ) {
        client.subscribe(id, "{ topProducts { upc } }").await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while subgraphs.get_requests_log("products").is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the query never reached the products subgraph");
    }

    /// Graceful shutdown waits for the WebSocket close handshake, not for in-flight operations.
    /// The router must ignore new operations while waiting for the client's close frame.
    #[ntex::test]
    async fn sends_going_away_to_a_connection_with_a_query_in_flight() {
        let subgraphs = TestSubgraphs::builder()
            .with_path_delay("/products", Duration::from_secs(1))
            .build()
            .start()
            .await;
        let router = start_real_router(
            Some(&subgraphs),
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
        .await;

        let mut client = RawWebSocketClient::connect(router.real_serv().addr(), "/graphql").await;
        client.init().await;
        query_in_flight(&mut client, &subgraphs, "1").await;

        stop_within(&router, Duration::from_secs(3), async {
            let close = client.until_close().await;
            assert_going_away(&close);
            assert!(close.texts.is_empty(), "{close:?}");
            client.subscribe("2", "{ topProducts { name } }").await;
            assert_eq!(
                client.next_frame_within(Duration::from_millis(250)).await,
                None,
                "the router should wait for the client's close frame"
            );
            answer_close(&mut client).await;
        })
        .await;

        assert_eq!(subgraphs.get_requests_log("products").unwrap().len(), 1);
    }

    /// Regression test for the class of bug fixed in #1445: `ntex-server` made graceful
    /// signal handling opt-in (default off), but `ntex::web::HttpServer` has no way to opt
    /// in, so a real `SIGTERM` silently force-drops in-flight requests and ignores
    /// `http.shutdown_timeout`. The tests above all call `Server::stop(true)` directly,
    /// which always requests a graceful stop regardless of that flag and so cannot catch
    /// this — they exercise the drain mechanism, not the SIGTERM-to-graceful-flag wiring
    /// that actually broke. This test spawns the real compiled router binary and sends it
    /// an actual `SIGTERM`, exercising the same signal-handling path production relies on.
    ///
    /// Ignored by default: it requires the `hive_router` binary to be pre-built (see the
    /// panic message below), which local `cargo test_e2e` runs don't do. CI's `e2e` job
    /// builds it and runs with `--include-ignored` so this still runs there.
    #[ntex::test]
    #[ignore = "painful to run locally, but that's the only real way to test a real shutdown through SIGTERM"]
    async fn should_gracefully_drain_in_flight_requests_on_real_sigterm() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_secs(2))
            .build()
            .start()
            .await;

        let supergraph_path = concat!(env!("CARGO_MANIFEST_DIR"), "/supergraph.graphql");
        let supergraph_temp_path =
            supergraph_temp_file_with_subgraphs(supergraph_path, &subgraphs.url());

        let (mut child, port) = spawn_router_binary(&[(
            "SUPERGRAPH_FILE_PATH",
            supergraph_temp_path.to_str().unwrap(),
        )])
        .await;

        let graphql_url = format!("http://127.0.0.1:{port}/graphql");
        // Spawned so it actually starts executing concurrently: an un-awaited reqwest
        // future does nothing on its own.
        let request_handle = tokio::spawn(async move {
            reqwest::Client::new()
                .post(graphql_url)
                .header("content-type", "application/json")
                .header("accept", "application/graphql-response+json")
                .json(&json!({ "query": "{ topProducts { name price } }" }))
                .send()
                .await
        });

        // wait until the router actually forwarded the request to the slow subgraph, a fixed
        // sleep races on slow ci runners where sigterm lands before the request is in flight
        // and the graceful stop has nothing to drain
        tokio::time::timeout(Duration::from_secs(10), async {
            while subgraphs.get_requests_log("products").is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the in-flight request never reached the products subgraph");

        let sigterm_sent = Instant::now();
        send_sigterm(&child);

        let exit_status = tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await
            .expect("hive_router subprocess did not exit after SIGTERM")
            .expect("failed to wait on hive_router subprocess");
        let exit_elapsed = sigterm_sent.elapsed();

        // The clearest signal of the regression from #1445's own measurements: on the
        // broken ntex-server, the process exits well under a second after SIGTERM
        // (a forced, non-graceful stop). A graceful stop stays alive until the 2s
        // in-flight request finishes draining.
        assert!(
            exit_elapsed >= Duration::from_millis(1500),
            "expected the process to stay alive until the 2s in-flight request finished \
             draining, but it exited only {exit_elapsed:?} after SIGTERM \
             (a near-instant exit means SIGTERM force-dropped the connection instead of \
             gracefully draining it)"
        );
        assert!(
            exit_status.success(),
            "expected hive_router to exit cleanly after a graceful SIGTERM shutdown, got {exit_status:?}"
        );

        let res = tokio::time::timeout(Duration::from_secs(5), request_handle)
            .await
            .expect("timed out waiting for the in-flight request")
            .expect("request task panicked")
            .expect("request errored instead of completing");

        assert!(
            res.status().is_success(),
            "expected the in-flight request to complete successfully despite SIGTERM \
             arriving mid-flight, got status {}",
            res.status()
        );
        let body: sonic_rs::Value =
            sonic_rs::from_str(&res.text().await.expect("failed to read response body"))
                .expect("failed to parse response body as JSON");
        assert!(
            body["data"]["topProducts"].is_array(),
            "expected a full GraphQL response, got: {body:?}"
        );
    }

    /// The test router wires the server's stop to the open WebSockets itself, so this checks the
    /// wiring of the real binary: on `SIGTERM`, a client WebSocket is closed with `1001` (going
    /// away) instead of being dropped.
    ///
    /// Ignored by default for the same reason as the test above, CI runs it.
    #[ntex::test]
    #[ignore = "painful to run locally, but that's the only real way to test a real shutdown through SIGTERM"]
    async fn should_send_going_away_to_websockets_on_real_sigterm() {
        let supergraph_path = concat!(env!("CARGO_MANIFEST_DIR"), "/supergraph.graphql");
        let (mut child, port) = spawn_router_binary(&[
            ("SUPERGRAPH_FILE_PATH", supergraph_path),
            ("WEBSOCKET_ENABLED", "true"),
        ])
        .await;

        let addr = format!("127.0.0.1:{port}")
            .parse()
            .expect("valid socket address");
        let mut websocket = RawWebSocketClient::connect(addr, "/graphql").await;
        websocket.init().await;

        send_sigterm(&child);

        let close = tokio::time::timeout(Duration::from_secs(10), until_going_away(&mut websocket))
            .await
            .expect("the websocket stayed open after SIGTERM");
        assert_going_away(&close);

        let exit_status = tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await
            .expect("hive_router subprocess did not exit after SIGTERM")
            .expect("failed to wait on hive_router subprocess");
        assert!(
            exit_status.success(),
            "expected hive_router to exit cleanly after a graceful SIGTERM shutdown, got {exit_status:?}"
        );
    }

    /// Starts the prebuilt `hive_router` binary with `envs` on a free port, and waits until it's
    /// ready.
    ///
    /// This deliberately does NOT build the binary itself: invoking `cargo build` from inside a
    /// test spawned by `cargo nextest run` fights nextest's own build/process management (nested
    /// cargo invocations, and nextest's default 30s slow-test kill routinely fires before a cold
    /// build finishes). CI builds this binary as a separate step (see `.github/workflows/ci.yaml`);
    /// locally, build it once with:
    ///   cargo build -p hive-router --bin hive_router --features testing
    async fn spawn_router_binary(envs: &[(&str, &str)]) -> (tokio::process::Child, u16) {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("e2e crate must be a workspace member");
        let binary_path = workspace_root.join("target/debug/hive_router");
        assert!(
            binary_path.exists(),
            "hive_router binary not found at {binary_path:?}, build it first with: \
             cargo build -p hive-router --bin hive_router --features testing"
        );

        let port = get_available_port();
        let child = tokio::process::Command::new(&binary_path)
            .envs(envs.iter().copied())
            .env("PORT", port.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("failed to spawn hive_router subprocess");

        let client = reqwest::Client::new();
        // /health is ok as soon as the listener is up, but the supergraph loads in the
        // background. /readiness waits for the schema, otherwise graphql requests on slow ci
        // runners get an instant error without ever reaching the subgraph
        let readiness_url = format!("http://127.0.0.1:{port}/readiness");
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Ok(res) = client.get(&readiness_url).send().await {
                    if res.status().is_success() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("hive_router subprocess did not become ready in time");

        (child, port)
    }

    fn send_sigterm(child: &tokio::process::Child) {
        let pid = child.id().expect("spawned child must have a pid");
        let kill_status = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .expect("failed to send SIGTERM to the hive_router subprocess");
        assert!(kill_status.success(), "kill -TERM failed");
    }
}
