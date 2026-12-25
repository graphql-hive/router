#[cfg(test)]
mod http_callback_e2e_tests {
    use std::time::Duration;

    use futures::StreamExt;
    use ntex::http;
    use sonic_rs::{json, JsonValueTrait};

    use crate::testkit::{
        some_header_map, websocket::RawWebSocketClient, ClientResponseExt, EnvVarsGuard,
        ResponseLike, TestRouter, TestSubgraphs, REVIEW_ADDED_QUERY,
    };

    #[ntex::test]
    async fn listen_on_different_port() {
        let subgraphs = TestSubgraphs::builder().build().start().await;

        // on slow systems when running tests concurrently, the available
        // port might become unavailable by the time the router starts and binds
        // the callback handler to it, causing the test to fail. in order to avoid
        // we use a fixed high port that is unlikely to be used by other processes
        // and cause conflicts, or get allocated (OS starts with 50000)
        let callback_port = 61000;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            // .with_port() router is on a different port than the callback listener anyways
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    callback:
                        listen: 0.0.0.0:{callback_port}
                        public_url: http://0.0.0.0:{callback_port}/callback
                        subgraphs:
                            - reviews
                "#
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
                subscription {
                    reviewAdded(intervalInMs: 0) {
                        id
                        product {
                            name
                        }
                    }
                }
                "#,
                None,
                some_header_map!(
                    http::header::ACCEPT => "text/event-stream",
                ),
            )
            .await;

        assert_eq!(res.status(), 200, "Expected 200 OK");

        let body = res.string_body().await;

        assert!(
            body.contains(
                r#"data: {"data":{"reviewAdded":{"id":"1","product":{"name":"Table"}}}}"#
            ),
            "Expected at least one emitted event, got: {}",
            body
        );
        assert!(body.contains("event: complete"));
    }

    #[ntex::test]
    async fn complete_active_subscription_on_heartbeat_timeout() {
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
                    headers:
                        all:
                            request:
                                - propagate:
                                    named: x-disable-http-callback-heartbeats
                    subscriptions:
                        enabled: true
                        callback:
                            heartbeat_interval: 500ms
                            public_url: http://0.0.0.0:{router_port}/callback
                            subgraphs:
                                - reviews
                    "#
            ))
            .build()
            .start()
            .await;

        let res = router
                .send_graphql_request(
                    r#"
                    subscription {
                        reviewAddedLooping(
                            # emitted messages do not count as heartbeats. looping (rather than the
                            # finite `reviewAdded`) keeps events coming past the heartbeat deadline,
                            # so the stream only ends via the timeout, never by running out of data.
                            intervalInMs: 300
                        ) {
                            id
                            product {
                                name
                            }
                        }
                    }
                    "#,
                    None,
                    some_header_map!(
                        http::header::ACCEPT => "text/event-stream",
                        http::header::HeaderName::from_static("x-disable-http-callback-heartbeats") => "true"
                    ),
                )
                .await;

        assert_eq!(res.status(), 200, "Expected 200 OK");

        let body = res.string_body().await;

        // emitted at least one event
        assert!(
            body.contains(
                r#"data: {"data":{"reviewAddedLooping":{"id":"1","product":{"name":"Table"}}}}"#
            ),
            "Expected at least one emitted event, got: {}",
            body
        );

        // kicked off client, eventually
        assert!(body.contains(r#"{"errors":[{"message":"Subgraph gone due to heartbeat timeout","extensions":{"code":"SUBGRAPH_GONE"}}]}"#));

        // completed stream
        assert!(body.contains("event: complete"));
    }

    #[ntex::test]
    async fn websocket_callback_errors_end_the_operation_but_missing_heartbeats_close_the_connection(
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |req| {
                tx.send(req.body.unwrap()).unwrap();
                Some(ResponseLike::new(
                    hive_router::http::StatusCode::OK,
                    Some(String::new()),
                    None,
                ))
            })
            .build()
            .start()
            .await;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .with_listener(listener)
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: supergraph-authz.graphql
                websocket:
                    enabled: true
                    close_on_retryable_error: true
                subscriptions:
                    enabled: true
                    callback:
                        heartbeat_interval: 500ms
                        public_url: http://{addr}/callback
                        subgraphs: [reviews]
            "#
            ))
            .build()
            .start()
            .await;

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut client = RawWebSocketClient::connect(&router).await;
            client.subscribe("1", REVIEW_ADDED_QUERY).await;
            let request: sonic_rs::Value = sonic_rs::from_slice(&rx.recv().await.unwrap()).unwrap();
            let subscription = &request["extensions"]["subscription"];
            let id = subscription["subscriptionId"].as_str().unwrap();
            let response = router.serv().post(format!("/callback/{id}"))
                .set_header("subscription-protocol", "callback/1.0")
                .send_json(&json!({
                    "kind": "subscription",
                    "action": "complete",
                    "id": id,
                    "verifier": subscription["verifier"],
                    "errors": [{"message":"failed","extensions":{"code":"SUBGRAPH_GONE"}}],
                }))
                .await.unwrap();
            assert_eq!(response.status(), 204);
            assert_eq!(client.next_text().await, r#"{"type":"error","id":"1","payload":[{"message":"failed","extensions":{"code":"SUBGRAPH_GONE"}}]}"#);

            // the second subscription gets no callbacks, not even a heartbeat
            // the authorization error for body precedes the heartbeat failure
            client.subscribe("2", "subscription { reviewAdded { id body } }").await;
            let close = client.until_close().await;
            assert!(close.texts.is_empty(), "{close:?}");
            assert_eq!(close.code, Some(4503));
            assert_eq!(close.reason.as_deref(), Some("Service unavailable: SUBGRAPH_GONE"));
        }).await.expect("callback subscriptions did not end in time");
    }

    #[ntex::test]
    async fn client_disconnect_removes_subscription() {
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
                "#
            ))
            .build()
            .start()
            .await;

        // Use a longer interval so we have time to cancel before the stream completes
        let mut res = router
            .send_graphql_request(
                r#"
                subscription {
                    reviewAdded(intervalInMs: 100) {
                        id
                    }
                }
                "#,
                None,
                some_header_map!(
                    http::header::ACCEPT => "text/event-stream"
                ),
            )
            .await;

        assert_eq!(res.status(), 200, "Expected 200 OK");

        // Read first chunk to ensure the subscription is active
        let chunk_bytes = res.next().await.unwrap().unwrap();
        let chunk_str = std::str::from_utf8(&chunk_bytes).unwrap();
        assert!(
            chunk_str.contains(r#"{"data":{"reviewAdded":{"id":"1"}}}"#),
            "Expected first emission, got: {}",
            chunk_str
        );

        // Extract subscriptionId and verifier from the request the router sent to the subgraph
        let subgraph_requests = subgraphs
            .get_requests_log("reviews")
            .expect("expected requests sent to reviews subgraph");
        let body_bytes = subgraph_requests[0]
            .body
            .as_ref()
            .expect("expected request body");
        let body_json: sonic_rs::Value =
            sonic_rs::from_slice(body_bytes).expect("expected valid JSON body");
        let subscription_id = body_json["extensions"]["subscription"]["subscriptionId"]
            .as_str()
            .expect("expected subscriptionId in request extensions")
            .to_string();
        let verifier = body_json["extensions"]["subscription"]["verifier"]
            .as_str()
            .expect("expected verifier in request extensions")
            .to_string();

        // Disconnect the client — this should propagate to the router and remove the subscription
        drop(res);

        // Give the router a moment to process the disconnect and clean up
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // A check for the now-removed subscription should return 404
        let check_res = router
            .serv()
            .post(format!("/callback/{subscription_id}"))
            .set_header("subscription-protocol", "callback/1.0")
            .send_json(&json!({
                "kind": "subscription",
                "action": "check",
                "id": subscription_id,
                "verifier": verifier,
            }))
            .await
            .expect("failed to send callback check request");

        assert_eq!(
            check_res.status(),
            404,
            "Expected 404 after client disconnect removed the subscription"
        );
    }

    #[ntex::test]
    async fn invalid_verifier_is_rejected() {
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
                "#
            ))
            .build()
            .start()
            .await;

        let mut res = router
            .send_graphql_request(
                r#"
                subscription {
                    reviewAdded(intervalInMs: 100) {
                        id
                    }
                }
                "#,
                None,
                some_header_map!(
                    http::header::ACCEPT => "text/event-stream"
                ),
            )
            .await;

        assert_eq!(res.status(), 200, "Expected 200 OK");

        let chunk_bytes = res.next().await.unwrap().unwrap();
        let chunk_str = std::str::from_utf8(&chunk_bytes).unwrap();
        assert!(
            chunk_str.contains(r#"{"data":{"reviewAdded":{"id":"1"}}}"#),
            "Expected first emission, got: {}",
            chunk_str
        );

        let subgraph_requests = subgraphs
            .get_requests_log("reviews")
            .expect("expected requests sent to reviews subgraph");
        let body_bytes = subgraph_requests[0]
            .body
            .as_ref()
            .expect("expected request body");
        let body_json: sonic_rs::Value =
            sonic_rs::from_slice(body_bytes).expect("expected valid JSON body");
        let subscription_id = body_json["extensions"]["subscription"]["subscriptionId"]
            .as_str()
            .expect("expected subscriptionId in request extensions")
            .to_string();

        // Send a check with a verifier that doesn't match the subscription's verifier
        let wrong_verifier = "this-is-not-the-correct-verifier";
        let check_res = router
            .serv()
            .post(format!("/callback/{subscription_id}"))
            .set_header("subscription-protocol", "callback/1.0")
            .send_json(&json!({
                "kind": "subscription",
                "action": "check",
                "id": subscription_id,
                "verifier": wrong_verifier,
            }))
            .await
            .expect("failed to send callback check request");

        assert_eq!(
            check_res.status(),
            400,
            "Expected 400 when using an invalid verifier"
        );

        // keep alive until the end of the test so the subscription stays active
        drop(res);
    }

    #[ntex::test]
    async fn public_url_from_env_expression() {
        let subgraphs = TestSubgraphs::builder().build().start().await;

        let router_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let router_port = router_listener.local_addr().unwrap().port();

        let _env_guard = EnvVarsGuard::new()
            .set(
                "ROUTER_CALLBACK_PUBLIC_URL",
                &format!("http://0.0.0.0:{router_port}/callback"),
            )
            .apply()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .with_listener(router_listener)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                subscriptions:
                    enabled: true
                    callback:
                        public_url:
                            expression: 'env("ROUTER_CALLBACK_PUBLIC_URL")'
                        subgraphs:
                            - reviews
                "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
                subscription {
                    reviewAdded(intervalInMs: 0) {
                        id
                        product {
                            name
                        }
                    }
                }
                "#,
                None,
                some_header_map!(
                    http::header::ACCEPT => "text/event-stream",
                ),
            )
            .await;

        assert_eq!(res.status(), 200, "Expected 200 OK");

        let body = res.string_body().await;

        assert!(
            body.contains(
                r#"data: {"data":{"reviewAdded":{"id":"1","product":{"name":"Table"}}}}"#
            ),
            "Expected at least one emitted event, got: {}",
            body
        );
        assert!(body.contains("event: complete"));
    }
}
