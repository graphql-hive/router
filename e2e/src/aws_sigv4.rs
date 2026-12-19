#[cfg(test)]
mod aws_sigv4_e2e_tests {
    use std::io::Read;
    use std::path::Path;
    use std::time::Duration;

    use flate2::read::GzDecoder;
    use futures::stream::{FuturesUnordered, StreamExt};
    use hive_router::config::traffic_shaping::AwsSigV4PayloadSigning;
    use hive_router::executor::executors::aws_sigv4::{verifier::verify, Credentials};
    use hive_router::plugins::hooks::on_subgraph_http_request::{
        OnSubgraphHttpRequestHookPayload, OnSubgraphHttpRequestHookResult,
    };
    use http::{HeaderValue, Method, Request, StatusCode};
    use sonic_rs::json;
    use subgraphs::HTTPStreamingSubscriptionProtocol;

    use hive_router::init_rustls_crypto_provider;

    use crate::testkit::{
        generate_tls_subgraph, get_available_port, some_header_map,
        supergraph_temp_file_with_subgraphs, ClientResponseExt, RequestLike, ResponseLike, Started,
        TestRouter, TestRouterBuilder, TestSubgraphs,
    };

    const ACCESS_KEY_ID: &str = "AKIDE2ETEST";
    const SECRET_ACCESS_KEY: &str = "e2e-secret-access-key";
    const SESSION_TOKEN: &str = "e2e-session-token";

    fn credentials() -> Credentials {
        Credentials::new(
            ACCESS_KEY_ID,
            SECRET_ACCESS_KEY,
            Some(SESSION_TOKEN.to_owned()),
            None,
            "e2e",
        )
    }

    /// A router with the test credentials, so it never looks for AWS credentials in the
    /// environment.
    fn router(subgraphs: &TestSubgraphs<Started>, config: &str) -> TestRouterBuilder {
        TestRouter::builder()
            .with_subgraphs(subgraphs)
            .with_aws_credentials(Some(credentials()))
            .inline_config(format!(
                r#"
            supergraph: {{ source: file, path: supergraph.graphql }}
{config}"#
            ))
    }

    async fn start_router(subgraphs: &TestSubgraphs<Started>, config: &str) -> TestRouter<Started> {
        router(subgraphs, config).build().start().await
    }

    fn received_request(
        subgraphs: &TestSubgraphs<Started>,
        received: &RequestLike,
    ) -> Request<bytes::Bytes> {
        let endpoint = subgraphs.url().parse::<http::Uri>().unwrap();
        let authority = if received.http_version == http::Version::HTTP_2 {
            received.uri.authority().unwrap().as_str()
        } else {
            header(received, "host").unwrap()
        };
        assert_eq!(authority, endpoint.authority().unwrap().as_str());
        let mut request = Request::builder()
            .method(received.method.clone())
            .uri(received.uri.clone())
            .body(received.body.clone().unwrap_or_default())
            .unwrap();
        *request.headers_mut() = received.headers.clone();
        request
    }

    fn verify_received(subgraphs: &TestSubgraphs<Started>, received: &RequestLike) {
        verify(
            &received_request(subgraphs, received),
            &credentials(),
            "eu-west-1",
            "execute-api",
            AwsSigV4PayloadSigning::Signed,
        )
        .unwrap();
    }

    fn header<'a>(received: &'a RequestLike, name: &str) -> Option<&'a str> {
        received
            .headers
            .get(name)
            .map(|value| value.to_str().unwrap())
    }

    #[ntex::test]
    async fn signs_subgraph_requests() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = start_router(
            &subgraphs,
            r#"
            headers: { all: { request: [{ propagate: { named: authorization } }] } }
            traffic_shaping:
              all:
                aws_sigv4: { region: eu-west-1, service: vpc-lattice-svcs, payload: unsigned, allow_http: true }
              subgraphs:
                products:
                  aws_sigv4: { enabled: false }
            "#,
        )
        .await;

        let res = router
            .send_graphql_request(
                "{ users { id } topProducts { upc } }",
                None,
                some_header_map! { http::header::AUTHORIZATION => "Bearer client-token" },
            )
            .await;

        assert_eq!(res.status(), StatusCode::OK);
        let body = res.json_body_string_pretty().await;
        assert!(!body.contains("errors"), "{body}");

        let accounts = subgraphs.get_requests_log("accounts").unwrap();
        assert_eq!(accounts.len(), 1);
        let signed = &accounts[0];
        assert_eq!(signed.http_version, http::Version::HTTP_11);
        verify(
            &received_request(&subgraphs, signed),
            &credentials(),
            "eu-west-1",
            "vpc-lattice-svcs",
            AwsSigV4PayloadSigning::Unsigned,
        )
        .unwrap();

        let products = subgraphs.get_requests_log("products").unwrap();
        assert_eq!(
            header(&products[0], "authorization"),
            Some("Bearer client-token")
        );
        assert_eq!(header(&products[0], "x-amz-date"), None);
    }

    #[ntex::test]
    async fn signs_the_host_sent_for_a_zero_padded_port() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let url = subgraphs.url();
        let (base, port) = url.rsplit_once(':').unwrap();
        let router = start_router(
            &subgraphs,
            &format!(
                r#"
            override_subgraph_urls:
              subgraphs:
                accounts:
                  url: "{base}:0{port}/accounts?z=2&a=1&a=0"
            traffic_shaping:
              all:
                aws_sigv4: {{ region: eu-west-1, service: execute-api, payload: signed, allow_http: true }}
            "#,
            ),
        )
        .await;

        let res = router
            .send_graphql_request("{ users { id } }", None, None)
            .await;
        let body = res.json_body_string_pretty().await;
        assert!(body.contains("users") && !body.contains("errors"), "{body}");
        let accounts = subgraphs.get_requests_log("accounts").unwrap();
        assert_eq!(accounts.len(), 1);
        let received = &accounts[0];
        assert_eq!(received.http_version, http::Version::HTTP_11);
        assert_eq!(received.method, Method::POST);
        assert_eq!(received.uri, "/accounts?z=2&a=1&a=0");
        verify_received(&subgraphs, received);
    }

    #[ntex::test]
    async fn signs_the_compressed_body_over_http2() {
        // the test subgraphs can't read a compressed body, so this answers in their place
        let subgraphs = TestSubgraphs::builder()
            .with_http2_only()
            .with_on_request(|request| {
                (request.path == "/accounts").then(|| {
                    ResponseLike::new(
                        StatusCode::OK,
                        Some(json!({ "data": { "users": [{ "id": "1" }] } }).to_string()),
                        Some(
                            some_header_map! { http::header::CONTENT_TYPE => "application/json" }
                                .unwrap(),
                        ),
                    )
                })
            })
            .build()
            .start()
            .await;
        let router = start_router(
            &subgraphs,
            r#"
            traffic_shaping:
              all:
                allow_only_http2: true
                compression: { request: { enabled: true, algorithm: { kind: gzip } } }
                aws_sigv4: { region: eu-west-1, service: execute-api, payload: signed, allow_http: true }
            "#,
        )
        .await;

        let res = router
            .send_graphql_request("{ users { id } }", None, None)
            .await;

        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_str(&res.json_body_string_pretty().await).unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "data": { "users": [{ "id": "1" }] } })
        );
        let accounts = subgraphs.get_requests_log("accounts").unwrap();
        let signed = &accounts[0];
        assert_eq!(signed.http_version, http::Version::HTTP_2);
        assert_eq!(header(signed, "content-encoding"), Some("gzip"));
        let mut query = String::new();
        GzDecoder::new(signed.body.as_deref().unwrap())
            .read_to_string(&mut query)
            .unwrap();
        assert!(query.contains("users"), "{query}");
        assert_eq!(header(signed, "x-amz-content-sha256"), None);
        let signed_headers = header(signed, "authorization")
            .unwrap()
            .split_once("SignedHeaders=")
            .and_then(|(_, rest)| rest.split_once(','))
            .unwrap()
            .0;
        assert!(signed_headers
            .split(';')
            .any(|name| name == "content-encoding"));
        verify_received(&subgraphs, signed);
    }

    #[ntex::test]
    async fn signs_every_request_of_an_apq_fallback() {
        // the hash alone is never known, so the router sends the query in full
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|request| {
                let body: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default()).ok()?;
                (request.path == "/accounts" && body.get("query").is_none()).then(|| {
                    ResponseLike::new(
                        StatusCode::OK,
                        Some(
                            json!({ "errors": [{ "message": "x", "extensions": { "code": "PERSISTED_QUERY_NOT_FOUND" } }] })
                                .to_string(),
                        ),
                        Some(some_header_map! { http::header::CONTENT_TYPE => "application/json" }.unwrap()),
                    )
                })
            })
            .build()
            .start()
            .await;
        let router = start_router(
            &subgraphs,
            r#"
            traffic_shaping:
              all:
                automatic_persisted_queries: true
                aws_sigv4: { region: eu-west-1, service: execute-api, payload: signed, allow_http: true }
            "#,
        )
        .await;

        let res = router
            .send_graphql_request("{ users { id } }", None, None)
            .await;

        let body = res.json_body_string_pretty().await;
        assert!(!body.contains("errors"), "{body}");
        let accounts = subgraphs.get_requests_log("accounts").unwrap();
        assert_eq!(accounts.len(), 2);
        for received in &accounts {
            verify_received(&subgraphs, received);
        }
    }

    #[ntex::test]
    async fn signs_deduplicated_subgraph_requests() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_millis(100))
            .build()
            .start()
            .await;
        let router = start_router(
            &subgraphs,
            r#"
            traffic_shaping:
              all:
                aws_sigv4: { region: eu-west-1, service: execute-api, payload: signed, allow_http: true }
            "#,
        )
        .await;

        let request_count = 12;
        let mut requests = FuturesUnordered::new();
        for _ in 0..request_count {
            requests.push(router.send_graphql_request(
                "{ topProducts(first: 1) { upc } }",
                None,
                None,
            ));
        }
        while let Some(res) = requests.next().await {
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(
                res.json_body().await,
                json!({ "data": { "topProducts": [{ "upc": "1" }] } })
            );
        }

        let products = subgraphs.get_requests_log("products").unwrap();
        assert!(
            (1..request_count).contains(&products.len()),
            "{} requests",
            products.len()
        );
        for received in &products {
            verify_received(&subgraphs, received);
        }
    }

    #[ntex::test]
    async fn signs_sse_and_multipart_subscription_requests() {
        for protocol in [
            HTTPStreamingSubscriptionProtocol::SseOnly,
            HTTPStreamingSubscriptionProtocol::MultipartOnly,
        ] {
            let subgraphs = TestSubgraphs::builder()
                .with_http_streaming_subscriptions_protocol(protocol)
                .build()
                .start()
                .await;
            let router = start_router(
                &subgraphs,
                r#"
            subscriptions: { enabled: true }
            traffic_shaping:
              all:
                aws_sigv4: { region: eu-west-1, service: execute-api, payload: signed, allow_http: true }
            "#,
            )
            .await;

            let res = router
                .send_graphql_request(
                    "subscription { reviewAdded(intervalInMs: 0) { product { upc } } }",
                    None,
                    some_header_map! { http::header::ACCEPT => "text/event-stream" },
                )
                .await;

            assert_eq!(res.status(), StatusCode::OK);
            let body = res.string_body().await;
            assert!(body.contains("reviewAdded"), "{body}");
            assert!(!body.contains("errors"), "{body}");
            let reviews = subgraphs.get_requests_log("reviews").unwrap();
            verify_received(&subgraphs, &reviews[0]);
        }
    }

    #[ntex::test]
    async fn signs_callback_subscription_requests() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let router_port = router_listener.local_addr().unwrap().port();
        let router = router(
            &subgraphs,
            &format!(
                r#"
            subscriptions:
              enabled: true
              callback:
                public_url: http://127.0.0.1:{router_port}/callback
                subgraphs: [reviews]
            traffic_shaping:
              all:
                aws_sigv4: {{ region: eu-west-1, service: execute-api, payload: signed, allow_http: true }}
            "#
            ),
        )
        .with_listener(router_listener)
        .build()
        .start()
        .await;

        let res = router
            .send_graphql_request(
                "subscription { reviewAdded(intervalInMs: 0) { product { upc } } }",
                None,
                some_header_map! { http::header::ACCEPT => "text/event-stream" },
            )
            .await;

        assert_eq!(res.status(), StatusCode::OK);
        let body = res.string_body().await;
        assert!(body.contains("reviewAdded"), "{body}");
        assert!(body.contains("event: complete"), "{body}");
        let reviews = subgraphs.get_requests_log("reviews").unwrap();
        let registration = &reviews[0];
        assert!(
            String::from_utf8_lossy(registration.body.as_deref().unwrap()).contains("callbackUrl")
        );
        verify_received(&subgraphs, registration);
    }

    #[ntex::test]
    async fn signs_requests_over_https() {
        init_rustls_crypto_provider();
        let (subgraphs, key_pair) = generate_tls_subgraph().await;
        let router = start_router(
            &subgraphs,
            &format!(
                r#"
            traffic_shaping:
              all:
                tls: {{ cert_file: "{}" }}
                aws_sigv4: {{ region: eu-west-1, service: execute-api, payload: signed }}
            "#,
                key_pair.cert_file_path
            ),
        )
        .await;

        let res = router
            .send_graphql_request("{ users { id } }", None, None)
            .await;

        let body = res.json_body_string_pretty().await;
        assert!(body.contains("users") && !body.contains("errors"), "{body}");
        let accounts = subgraphs.get_requests_log("accounts").unwrap();
        verify_received(&subgraphs, &accounts[0]);
    }

    #[derive(Default)]
    struct AddHeaderPlugin;

    #[hive_router::async_trait]
    impl hive_router::plugins::plugin_trait::RouterPlugin for AddHeaderPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "add_header"
        }

        fn on_plugin_init(
            payload: hive_router::plugins::hooks::on_plugin_init::OnPluginInitPayload<Self>,
        ) -> hive_router::plugins::hooks::on_plugin_init::OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_http_request<'exec>(
            &'exec self,
            mut payload: OnSubgraphHttpRequestHookPayload<'exec>,
        ) -> OnSubgraphHttpRequestHookResult<'exec> {
            use hive_router::plugins::plugin_trait::StartHookPayload;
            payload
                .execution_request
                .headers
                .insert("x-from-plugin", HeaderValue::from_static("yes"));
            payload.proceed()
        }
    }

    #[ntex::test]
    async fn signs_the_headers_a_plugin_adds() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            &subgraphs,
            r#"
            plugins: { add_header: { enabled: true } }
            traffic_shaping:
              all:
                aws_sigv4: { region: eu-west-1, service: execute-api, payload: signed, allow_http: true }
            "#,
        )
        .register_plugin::<AddHeaderPlugin>()
        .build()
        .start()
        .await;

        let res = router
            .send_graphql_request("{ users { id } }", None, None)
            .await;

        let body = res.json_body_string_pretty().await;
        assert!(!body.contains("errors"), "{body}");
        let accounts = subgraphs.get_requests_log("accounts").unwrap();
        let signed = &accounts[0];
        assert_eq!(header(signed, "x-from-plugin"), Some("yes"));
        let signed_headers = header(signed, "authorization")
            .unwrap()
            .split_once("SignedHeaders=")
            .and_then(|(_, rest)| rest.split_once(','))
            .unwrap()
            .0;
        assert!(signed_headers
            .split(';')
            .any(|name| name == "x-from-plugin"));
        verify_received(&subgraphs, signed);
    }

    #[ntex::test]
    async fn does_not_send_requests_that_could_not_be_signed() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            &subgraphs,
            r#"
            error_masking: { enabled: false }
            traffic_shaping:
              all:
                aws_sigv4: { region: eu-west-1, service: execute-api, payload: signed, allow_http: true }
            "#,
        )
        .with_aws_credentials(None)
        .build()
        .start()
        .await;

        let res = router
            .send_graphql_request("{ users { id } }", None, None)
            .await;

        let body: serde_json::Value =
            serde_json::from_str(&res.json_body_string_pretty().await).unwrap();
        let error = &body["errors"][0];
        assert_eq!(
            error["message"],
            "Failed to sign the subgraph request with AWS SigV4"
        );
        assert_eq!(error["extensions"]["code"], "SUBGRAPH_AWS_SIGV4_FAILURE");
        assert!(subgraphs.get_requests_log("accounts").is_none());
    }

    #[ntex::test]
    async fn signs_requests_over_https_only_by_default() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = start_router(
            &subgraphs,
            r#"
            traffic_shaping:
              all:
                aws_sigv4: { region: eu-west-1, service: execute-api, payload: signed }
            "#,
        )
        .await;

        let res = router
            .send_graphql_request("{ users { id } }", None, None)
            .await;

        let body = res.json_body_string_pretty().await;
        assert!(body.contains("SUBGRAPH_AWS_SIGV4_FAILURE"), "{body}");
        assert!(subgraphs.get_requests_log("accounts").is_none());
    }

    /// Runs the router binary with an environment of its own, so the AWS default chain finds the
    /// test credentials there and nowhere else. CI builds the binary first, like for
    /// `graceful_shutdown`: `cargo build -p hive-router --bin hive_router --features testing`.
    #[ntex::test]
    #[ignore = "needs the hive_router binary"]
    async fn signs_with_credentials_from_the_environment() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let binary_path = workspace_root.join("target/debug/hive_router");
        assert!(
            binary_path.exists(),
            "hive_router binary not found at {binary_path:?}"
        );

        let subgraphs = TestSubgraphs::builder().build().start().await;
        let supergraph = supergraph_temp_file_with_subgraphs(
            concat!(env!("CARGO_MANIFEST_DIR"), "/supergraph.graphql"),
            &subgraphs.url(),
        );
        let config = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        std::fs::write(
            config.path(),
            r#"
            traffic_shaping:
              all:
                aws_sigv4: { region: eu-west-1, service: execute-api, payload: signed, allow_http: true }
            "#,
        )
        .unwrap();
        let port = get_available_port();

        let _router = tokio::process::Command::new(&binary_path)
            .env_clear()
            .env("ROUTER_CONFIG_FILE_PATH", config.path())
            .env("SUPERGRAPH_FILE_PATH", &supergraph)
            .env("PORT", port.to_string())
            .env("AWS_ACCESS_KEY_ID", ACCESS_KEY_ID)
            .env("AWS_SECRET_ACCESS_KEY", SECRET_ACCESS_KEY)
            .env("AWS_SESSION_TOKEN", SESSION_TOKEN)
            .env("AWS_CONFIG_FILE", "/nonexistent/aws/config")
            .env(
                "AWS_SHARED_CREDENTIALS_FILE",
                "/nonexistent/aws/credentials",
            )
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let client = reqwest::Client::new();
        tokio::time::timeout(Duration::from_secs(15), async {
            let readiness = format!("http://127.0.0.1:{port}/readiness");
            while !client
                .get(&readiness)
                .send()
                .await
                .is_ok_and(|res| res.status().is_success())
            {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("hive_router subprocess did not become ready in time");

        let body = client
            .post(format!("http://127.0.0.1:{port}/graphql"))
            .json(&serde_json::json!({ "query": "{ users { id } }" }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();

        assert!(body.contains("users") && !body.contains("errors"), "{body}");
        let accounts = subgraphs.get_requests_log("accounts").unwrap();
        verify_received(&subgraphs, &accounts[0]);
    }
}
