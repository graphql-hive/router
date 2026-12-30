#[cfg(test)]
mod response_cache_e2e_tests {
    use std::time::Duration;

    use ntex::http;
    use reqwest::StatusCode;
    use sonic_rs::JsonContainerTrait;

    use crate::testkit::{
        some_header_map, ClientResponseExt, ResponseLike, TestRouter, TestRouterBuilder,
        TestSubgraphs,
    };

    /// A router config with the cache on. `response_cache` and `request_headers` are extra
    /// YAML lines, already indented for their sections.
    fn config(response_cache: &str, request_headers: &str) -> String {
        format!(
            r#"
supergraph:
  source: file
  path: supergraph.graphql
traffic_shaping:
  all:
    dedupe_enabled: false
headers:
  all:
{request_headers}
    response:
      - propagate:
          named: cache-control
          algorithm: append
response_cache:
  enabled: true
{response_cache}
"#
        )
    }

    /// Every subgraph answers with this `Cache-Control`.
    async fn subgraphs_with(cache_control: &'static str) -> TestSubgraphs<crate::testkit::Started> {
        TestSubgraphs::builder()
            .with_on_request(move |_| {
                Some(ResponseLike::new(
                    StatusCode::OK,
                    None,
                    some_header_map! { http::header::CACHE_CONTROL => cache_control },
                ))
            })
            .build()
            .start()
            .await
    }

    fn requests(subgraphs: &TestSubgraphs<crate::testkit::Started>, name: &str) -> usize {
        subgraphs.get_requests_log(name).map_or(0, |r| r.len())
    }

    /// Representations in the last request to `name`.
    fn last_representations(
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        name: &str,
    ) -> usize {
        let log = subgraphs.get_requests_log(name).expect("no requests");
        let body = log.last().unwrap().body.clone().expect("no body");
        let body: sonic_rs::Value = sonic_rs::from_slice(&body).unwrap();
        body["variables"]["representations"]
            .as_array()
            .map_or(0, |r| r.len())
    }

    /// Waits for the writes the router spawned, which run after it responds.
    async fn settle(router: &TestRouter<crate::testkit::Started>) {
        let Some(cache) = router.shared_state().response_cache.clone() else {
            return;
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while cache.pending_writes() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "response cache writes still running after 5s"
            );
            ntex::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn router(
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        config: &str,
    ) -> TestRouterBuilder {
        TestRouter::builder()
            .with_subgraphs(subgraphs)
            .inline_config(config.to_string())
    }

    #[ntex::test]
    async fn root_hit_skips_the_subgraph() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let router = router(&subgraphs, &config("", "")).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;

        let first = router.send_graphql_request(query, None, None).await;
        assert_eq!(first.status(), 200);
        let first = first.json_body_string_pretty_stable().await;
        settle(&router).await;
        let second = router.send_graphql_request(query, None, None).await;
        assert_eq!(second.status(), 200);
        let cache_control = second
            .header("cache-control")
            .map(|v| v.to_str().unwrap().to_string())
            .expect("cache-control on a hit");
        let second = second.json_body_string_pretty_stable().await;

        assert_eq!(first, second);
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert!(
            cache_control.starts_with("public, max-age="),
            "unexpected header on a hit: {cache_control}"
        );

        // other arguments are another key
        router
            .send_graphql_request(r#"{ topProducts(first: 1) { upc name } }"#, None, None)
            .await;
        assert_eq!(requests(&subgraphs, "products"), 2);
    }

    #[ntex::test]
    async fn deferred_fetches_use_the_cache() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = format!("{}defer:\n  enabled: true\n", config("", ""));
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc ... @defer { inStock } } }"#;
        let multipart = || some_header_map! { ::http::header::ACCEPT => "multipart/mixed" };

        let first = router.send_graphql_request(query, None, multipart()).await;
        assert_eq!(first.status(), 200);
        let first = first.string_body().await;
        assert!(
            first.contains("inStock"),
            "the deferred part is missing: {first}"
        );
        settle(&router).await;
        let second = router.send_graphql_request(query, None, multipart()).await;
        assert_eq!(second.status(), 200);
        let second = second.string_body().await;

        assert_eq!(first, second);
        // both the primary root fetch and the deferred entity fetch were hits
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert_eq!(requests(&subgraphs, "inventory"), 1);
    }

    #[ntex::test]
    async fn partial_entity_hit_sends_only_the_misses() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let cached = router(&subgraphs, &config("", "")).build().start().await;

        cached
            .send_graphql_request(r#"{ topProducts(first: 2) { upc inStock } }"#, None, None)
            .await;
        assert_eq!(last_representations(&subgraphs, "inventory"), 2);
        settle(&cached).await;

        let res = cached
            .send_graphql_request(r#"{ topProducts(first: 4) { upc inStock } }"#, None, None)
            .await;
        assert_eq!(res.status(), 200);
        let with_cache = res.json_body_string_pretty_stable().await;
        assert_eq!(requests(&subgraphs, "inventory"), 2);
        assert_eq!(last_representations(&subgraphs, "inventory"), 2);

        // the merged response is the same as without the cache
        let uncached = router(
            &subgraphs,
            &config("", "").replace("enabled: true", "enabled: false"),
        )
        .build()
        .start()
        .await;
        let without_cache = uncached
            .send_graphql_request(r#"{ topProducts(first: 4) { upc inStock } }"#, None, None)
            .await
            .json_body_string_pretty_stable()
            .await;
        assert_eq!(with_cache, without_cache);

        settle(&uncached).await;
        // everything cached now, inventory isn't called
        cached
            .send_graphql_request(r#"{ topProducts(first: 3) { upc inStock } }"#, None, None)
            .await;
        assert_eq!(requests(&subgraphs, "inventory"), 3);
    }

    /// Representations in the last request to `name`, over every variable that holds a list:
    /// a batch sends one per alias.
    fn last_batch_representations(
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        name: &str,
    ) -> usize {
        let log = subgraphs.get_requests_log(name).expect("no requests");
        let body = log.last().unwrap().body.clone().expect("no body");
        let body: sonic_rs::Value = sonic_rs::from_slice(&body).unwrap();
        body["variables"].as_object().map_or(0, |variables| {
            variables
                .iter()
                .filter_map(|(_, value)| value.as_array())
                .map(|list| list.len())
                .sum()
        })
    }

    // the router's `Cache-Status` entries
    const HIT: &str = "hive-router; hit";
    const MISS: &str = "hive-router; fwd=uri-miss";
    const PARTIAL_HIT: &str = "hive-router; fwd=uri-miss; detail=partial";

    fn cache_status(response: &ntex::client::ClientResponse) -> Option<String> {
        response
            .header("cache-status")
            .map(|value| value.to_str().unwrap().to_string())
    }

    /// Entity entries are per entity, whichever fetch wrote them: a Flatten and each alias of
    /// a BatchFetch read and write the same ones, and an alias only sends its own misses.
    #[ntex::test]
    async fn batch_and_flatten_share_entries_per_entity() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = config("  cache_status_header: true", "");
        let cached = router(&subgraphs, &config).build().start().await;
        let uncached = router(
            &subgraphs,
            &config.replace("enabled: true", "enabled: false"),
        )
        .build()
        .start()
        .await;
        let without_cache = async |query: &str| {
            uncached
                .send_graphql_request(query, None, None)
                .await
                .json_body_string_pretty_stable()
                .await
        };
        // the planner merges both `reviews` fetches into one BatchFetch with two aliases
        let batch = |first: u32| {
            format!("{{ users {{ reviews {{ body }} }} topProducts(first: {first}) {{ reviews {{ body }} }} }}")
        };

        // a Flatten to reviews stores the products' reviews
        let res = cached
            .send_graphql_request(
                r#"{ topProducts(first: 2) { reviews { body } } }"#,
                None,
                None,
            )
            .await;
        assert_eq!(cache_status(&res).as_deref(), Some(MISS));
        assert_eq!(requests(&subgraphs, "reviews"), 1);
        let products = last_representations(&subgraphs, "reviews");
        assert_eq!(products, 2);
        settle(&cached).await;

        // the same selection as one alias of a batch hits them, only the users go out
        let res = cached.send_graphql_request(&batch(2), None, None).await;
        assert_eq!(res.status(), 200);
        assert_eq!(cache_status(&res).as_deref(), Some(PARTIAL_HIT));
        let with_cache = res.json_body_string_pretty_stable().await;
        assert_eq!(requests(&subgraphs, "reviews"), 2);
        let users = last_batch_representations(&subgraphs, "reviews");
        assert!(users > 0, "the users went out");
        settle(&cached).await;
        assert_eq!(with_cache, without_cache(&batch(2)).await);
        // the uncached batch sent users and products, the cached one only the users
        assert_eq!(
            users + products,
            last_batch_representations(&subgraphs, "reviews")
        );

        // two more products: only they go out, the users alias sends none
        let res = cached.send_graphql_request(&batch(4), None, None).await;
        assert_eq!(res.status(), 200);
        assert_eq!(cache_status(&res).as_deref(), Some(PARTIAL_HIT));
        let with_cache = res.json_body_string_pretty_stable().await;
        assert_eq!(requests(&subgraphs, "reviews"), 4);
        assert_eq!(last_batch_representations(&subgraphs, "reviews"), 2);
        settle(&cached).await;
        let without_cache = without_cache(&batch(4)).await;
        assert_eq!(with_cache, without_cache);
        let reviews_calls = requests(&subgraphs, "reviews");

        // everything cached, reviews isn't called
        let res = cached.send_graphql_request(&batch(4), None, None).await;
        assert_eq!(cache_status(&res).as_deref(), Some(HIT));
        assert_eq!(res.json_body_string_pretty_stable().await, without_cache);
        assert_eq!(requests(&subgraphs, "reviews"), reviews_calls);

        // and a Flatten hits what the batch stored
        let res = cached
            .send_graphql_request(r#"{ users { reviews { body } } }"#, None, None)
            .await;
        assert_eq!(cache_status(&res).as_deref(), Some(HIT));
        assert_eq!(requests(&subgraphs, "reviews"), reviews_calls);
    }

    #[ntex::test]
    async fn nested_entities_are_cached_per_entity() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let router = router(&subgraphs, &config("", "")).build().start().await;
        let query = r#"{ topProducts { upc reviews { id body author { id username } } } }"#;

        let first = router
            .send_graphql_request(query, None, None)
            .await
            .json_body_string_pretty_stable()
            .await;
        let calls: Vec<usize> = ["products", "reviews", "accounts"]
            .iter()
            .map(|name| requests(&subgraphs, name))
            .collect();
        settle(&router).await;
        let second = router
            .send_graphql_request(query, None, None)
            .await
            .json_body_string_pretty_stable()
            .await;
        assert_eq!(first, second);
        assert!(!first.contains("errors"), "{first}");
        for (name, before) in ["products", "reviews", "accounts"].iter().zip(calls) {
            assert_eq!(
                requests(&subgraphs, name),
                before,
                "{name} was called again"
            );
        }
    }

    #[ntex::test]
    async fn responses_without_cache_control_are_not_cached() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(&subgraphs, &config("", "")).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        router.send_graphql_request(query, None, None).await;
        settle(&router).await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);

        // without `allow_explain`, asking for an explanation gets none
        let res = router
            .send_graphql_request(
                query,
                None,
                some_header_map! {
                    http::header::HeaderName::from_static("hive-explain-response-cache") => "true",
                },
            )
            .await;
        assert!(json(res).await.get("extensions").is_none());
    }

    #[ntex::test]
    async fn client_no_cache_skips_reads_and_no_store_skips_writes() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let router = router(&subgraphs, &config("", "")).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        let directive =
            |value: &'static str| some_header_map! { http::header::CACHE_CONTROL => value };

        // no-store: not written
        router
            .send_graphql_request(query, None, directive("no-store"))
            .await;
        settle(&router).await;
        router
            .send_graphql_request(query, None, directive("no-store"))
            .await;
        assert_eq!(requests(&subgraphs, "products"), 2);

        // written now, then no-cache skips the read
        router.send_graphql_request(query, None, None).await;
        settle(&router).await;
        router
            .send_graphql_request(query, None, directive("no-cache"))
            .await;
        assert_eq!(requests(&subgraphs, "products"), 4);
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 4);
    }

    #[ntex::test]
    async fn only_if_cached_answers_from_the_cache_or_504() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let router = router(&subgraphs, &config("", "")).build().start().await;
        let only = || some_header_map! { http::header::CACHE_CONTROL => "only-if-cached" };

        // nothing cached: no subgraph is called
        let res = router
            .send_graphql_request(r#"{ topProducts(first: 2) { upc inStock } }"#, None, only())
            .await;
        assert_eq!(res.status(), 504);
        let body = res.json_body().await;
        assert_eq!(
            body["errors"][0]["extensions"]["code"],
            "NOT_IN_RESPONSE_CACHE"
        );
        assert_eq!(requests(&subgraphs, "products"), 0);

        router
            .send_graphql_request(r#"{ topProducts(first: 2) { upc inStock } }"#, None, None)
            .await;
        assert_eq!(requests(&subgraphs, "inventory"), 1);
        settle(&router).await;

        // all cached
        let res = router
            .send_graphql_request(r#"{ topProducts(first: 2) { upc inStock } }"#, None, only())
            .await;
        assert_eq!(res.status(), 200);
        assert!(sonic_rs::JsonValueTrait::is_null(
            &res.json_body().await["errors"]
        ));

        // two entities missing: the cached ones come back, the subgraph isn't called
        let res = router
            .send_graphql_request(r#"{ topProducts(first: 4) { upc inStock } }"#, None, only())
            .await;
        assert_eq!(res.status(), 504);
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert_eq!(requests(&subgraphs, "inventory"), 1);
    }

    #[ntex::test]
    async fn disabled_subgraph_isnt_cached_and_adds_only_its_subgraph_tag() {
        let subgraphs = subgraphs_with("public, max-age=60, s-maxage=600").await;
        let config = config(
            "  cdn:\n    cache_tags:\n      enabled: true\n  subgraphs:\n    products:\n      enabled: false",
            "",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc inStock } }"#;
        let res = router.send_graphql_request(query, None, None).await;
        // products' own Cache-Control decides, a purge by `subgraph-products` reaches it
        assert_eq!(
            res.header("cache-control").unwrap().to_str().unwrap(),
            "public, max-age=60, s-maxage=600"
        );
        assert_eq!(
            res.header("cache-tag").unwrap().to_str().unwrap(),
            "subgraph-inventory,subgraph-products,type-inventory-Product"
        );
        settle(&router).await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
        assert_eq!(requests(&subgraphs, "inventory"), 1);
    }

    #[ntex::test]
    async fn unreachable_redis_counts_as_misses_and_hides_invalidation_errors() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let port = crate::testkit::get_available_port();
        let key = "a-shared-key-that-is-long-enough-1234";
        let config = config(
            &format!(
                "  storage:\n    type: redis\n    redis:\n      urls: [\"redis://127.0.0.1:1\"]\n      fetch_timeout: 50ms\n      insert_timeout: 50ms\n      invalidate_timeout: 50ms\n  invalidation:\n    enabled: true\n    listen: 127.0.0.1:{port}\n    shared_key: \"{key}\""
            ),
            "",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc inStock } }"#;
        for _ in 0..2 {
            let res = router.send_graphql_request(query, None, None).await;
            assert_eq!(res.status(), 200);
            let body = res.json_body_string_pretty_stable().await;
            assert!(!body.contains("errors"), "{body}");
        }
        assert_eq!(requests(&subgraphs, "products"), 2);

        // a failed invalidation doesn't say why
        let res = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/invalidation"))
            .header("authorization", key)
            .body(r#"[{ "kind": "subgraph", "subgraph": "products" }]"#)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 500);
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(body, serde_json::json!({ "error": "invalidation failed" }));
    }

    /// Needs a Redis 7: `REDIS_URL=redis://localhost:6379 cargo test_e2e --run-ignored only response_cache`
    #[ntex::test]
    #[ignore = "needs a Redis at REDIS_URL"]
    async fn redis_stores_root_and_entity_entries() {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
        let subgraphs = subgraphs_with("public, max-age=60").await;
        // a fresh prefix, so earlier runs don't answer
        let prefix = format!("hive_rc_test_{}:", rand_suffix());
        let port = crate::testkit::get_available_port();
        let key = "a-shared-key-that-is-long-enough-1234";
        let config = config(
            &format!(
                "  storage:\n    type: redis\n    redis:\n      urls: [\"{url}\"]\n      key_prefix: \"{prefix}\"\n      required_to_start: true\n  invalidation:\n    enabled: true\n    listen: 127.0.0.1:{port}\n    shared_key: \"{key}\""
            ),
            "",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc inStock } }"#;
        let first = router
            .send_graphql_request(query, None, None)
            .await
            .json_body_string_pretty_stable()
            .await;
        settle(&router).await;
        let second = router
            .send_graphql_request(query, None, None)
            .await
            .json_body_string_pretty_stable()
            .await;
        assert_eq!(first, second);
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert_eq!(requests(&subgraphs, "inventory"), 1);

        // tagged entries went through the pending/confirm path, so invalidation finds them
        let res = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/invalidation"))
            .header("authorization", key)
            .body(r#"[{ "kind": "entity", "type": "Product", "key": { "upc": "1" } }]"#)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 202);
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(body["count"], 2);
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
        assert_eq!(last_representations(&subgraphs, "inventory"), 1);

        // that refetch started within a second of the invalidation, so its write was dropped
        // rather than confirmed: the next request misses again
        settle(&router).await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 3);
    }

    /// Forwards to Redis until paused, then holds every byte: the connection stays open and
    /// nothing answers, like a hanging Redis. Resuming sends what it held, in order.
    struct PausableProxy {
        port: u16,
        paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl PausableProxy {
        async fn start(target: String) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let paused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = paused.clone();
            tokio::spawn(async move {
                while let Ok((client, _)) = listener.accept().await {
                    let Ok(server) = tokio::net::TcpStream::connect(&target).await else {
                        continue;
                    };
                    let (client_read, client_write) = client.into_split();
                    let (server_read, server_write) = server.into_split();
                    tokio::spawn(Self::pump(client_read, server_write, flag.clone()));
                    tokio::spawn(Self::pump(server_read, client_write, flag.clone()));
                }
            });
            Self { port, paused }
        }

        async fn pump(
            mut from: tokio::net::tcp::OwnedReadHalf,
            mut to: tokio::net::tcp::OwnedWriteHalf,
            paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = vec![0; 16 * 1024];
            while let Ok(n @ 1..) = from.read(&mut buf).await {
                while paused.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if to.write_all(&buf[..n]).await.is_err() {
                    return;
                }
            }
        }

        fn set_paused(&self, paused: bool) {
            self.paused
                .store(paused, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Needs a Redis 7: `REDIS_URL=redis://localhost:6379 cargo test_e2e --run-ignored only response_cache`
    #[ntex::test]
    #[ignore = "needs a Redis at REDIS_URL"]
    async fn hanging_redis_stops_slowing_requests_down() {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
        let target = url.trim_start_matches("redis://").to_string();
        let proxy = PausableProxy::start(target).await;
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let prefix = format!("hive_rc_test_{}:", rand_suffix());
        let config = config(
            &format!(
                "  storage:\n    type: redis\n    redis:\n      urls: [\"redis://127.0.0.1:{}\"]\n      key_prefix: \"{prefix}\"\n      required_to_start: true\n      fetch_timeout: 500ms\n      insert_timeout: 500ms",
                proxy.port
            ),
            "",
        ) + "telemetry:\n  metrics:\n    exporters:\n      - kind: prometheus\n";
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        // the `hive.router.response_cache.paused` gauge
        let paused_gauge = || async {
            let body = router
                .serv()
                .get("/metrics")
                .send()
                .await
                .expect("failed to scrape /metrics")
                .string_body()
                .await;
            body.lines()
                .find(|line| line.starts_with("hive_router_response_cache_paused"))
                .and_then(|line| line.rsplit(' ').next())
                .map(str::to_string)
                .unwrap_or_else(|| panic!("no paused gauge in:\n{body}"))
        };
        assert_eq!(paused_gauge().await, "0");
        let send = || async {
            let started = std::time::Instant::now();
            let res = router.send_graphql_request(query, None, None).await;
            assert_eq!(res.status(), 200);
            let body = res.json_body_string_pretty_stable().await;
            assert!(!body.contains("errors"), "{body}");
            started.elapsed()
        };

        send().await;
        settle(&router).await;
        send().await;
        assert_eq!(requests(&subgraphs, "products"), 1, "a hit before the hang");

        proxy.set_paused(true);
        // requests wait out fetch_timeout until 3 reads or writes in a row fail. The writes
        // of those misses count too, so it can take fewer than 3 slow requests.
        let mut slow = 0;
        while send().await >= Duration::from_millis(400) {
            slow += 1;
            assert!(slow <= 3, "the cache never paused");
        }
        assert!(
            slow >= 1,
            "the first request after the hang waits for Redis"
        );
        for _ in 0..3 {
            let paused = send().await;
            assert!(
                paused < Duration::from_millis(250),
                "a paused cache shouldn't wait for Redis, took {paused:?}"
            );
        }
        let misses = requests(&subgraphs, "products");
        assert_eq!(misses, 1 + slow + 4, "every request misses while paused");
        assert_eq!(paused_gauge().await, "1");

        // the probe pings every second, and the first answer resumes the cache
        proxy.set_paused(false);
        ntex::time::sleep(Duration::from_millis(2500)).await;
        send().await;
        assert_eq!(
            requests(&subgraphs, "products"),
            misses,
            "a hit again once Redis answers"
        );
        assert_eq!(paused_gauge().await, "0");
    }

    fn rand_suffix() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    }

    #[ntex::test]
    async fn invalidation_endpoint_removes_entries() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let port = crate::testkit::get_available_port();
        let key = "a-shared-key-that-is-long-enough-1234";
        let config = config(
            &format!(
                "  invalidation:\n    enabled: true\n    listen: 127.0.0.1:{port}\n    shared_key: \"{key}\""
            ),
            "",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc inStock } }"#;
        let url = format!("http://127.0.0.1:{port}/invalidation");
        let client = reqwest::Client::new();
        let invalidate = |body: &'static str, key: Option<&'static str>| {
            let mut request = client.post(&url).body(body);
            if let Some(key) = key {
                request = request.header("authorization", key);
            }
            request.send()
        };

        router.send_graphql_request(query, None, None).await;
        settle(&router).await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert_eq!(requests(&subgraphs, "inventory"), 1);

        // one product: its inventory entry, and the root entry that holds it
        let res = invalidate(
            r#"[{ "kind": "entity", "type": "Product", "key": { "upc": "1" } }]"#,
            Some(key),
        )
        .await
        .unwrap();
        assert_eq!(res.status(), 202);
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(body["count"], 2);
        // writes whose lookup starts within a second of an invalidation are dropped, to allow
        // for clock differences
        ntex::time::sleep(Duration::from_millis(1100)).await;

        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
        assert_eq!(requests(&subgraphs, "inventory"), 2);
        assert_eq!(last_representations(&subgraphs, "inventory"), 1);
        settle(&router).await;

        // a whole subgraph
        let res = invalidate(
            r#"[{ "kind": "subgraph", "subgraph": "inventory" }]"#,
            Some(key),
        )
        .await
        .unwrap();
        assert_eq!(res.status(), 202);
        ntex::time::sleep(Duration::from_millis(1100)).await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
        assert_eq!(last_representations(&subgraphs, "inventory"), 2);
        settle(&router).await;

        // the root type: the root entry goes, the entities stay
        let res = invalidate(
            r#"[{ "kind": "type", "subgraph": "products", "type": "Query" }]"#,
            Some(key),
        )
        .await
        .unwrap();
        assert_eq!(res.status(), 202);
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(body["count"], 1);
        ntex::time::sleep(Duration::from_millis(1100)).await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 3);
        assert_eq!(requests(&subgraphs, "inventory"), 3);
        settle(&router).await;

        // the errors
        let unauthorized = invalidate("[]", None).await.unwrap();
        assert_eq!(unauthorized.status(), 401);
        let wrong_key = invalidate("[]", Some("a-wrong-key-that-is-long-enough-12345"))
            .await
            .unwrap();
        assert_eq!(wrong_key.status(), 401);
        let get = client
            .get(&url)
            .header("authorization", key)
            .send()
            .await
            .unwrap();
        assert_eq!(get.status(), 405);
        // what's invalid is in `invalidation.rs`'s tests, this is only the status
        let empty = invalidate("[]", Some(key)).await.unwrap();
        assert_eq!(empty.status(), 400);
    }

    #[ntex::test]
    async fn invalidation_by_scope_drops_one_users_entries() {
        let subgraphs = subgraphs_with("private, max-age=60").await;
        let port = crate::testkit::get_available_port();
        let key = "a-shared-key-that-is-long-enough-1234";
        let config = config(
            &format!(
                "  invalidation:\n    enabled: true\n    listen: 127.0.0.1:{port}\n    shared_key: \"{key}\"\n  subgraphs:\n    all:\n      scope:\n        expression: '.request.headers.\"x-user\"'"
            ),
            "",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        let user =
            |id: &'static str| some_header_map! { ::http::HeaderName::from_static("x-user") => id };

        router.send_graphql_request(query, None, user("a")).await;
        router.send_graphql_request(query, None, user("b")).await;
        settle(&router).await;
        assert_eq!(requests(&subgraphs, "products"), 2);

        let res = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/invalidation"))
            .header("authorization", key)
            .body(r#"[{ "kind": "scope", "scope": "a" }]"#)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 202);
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(body["count"], 1);
        ntex::time::sleep(Duration::from_millis(1100)).await;

        // a's entry is gone, b's is still there
        router.send_graphql_request(query, None, user("a")).await;
        assert_eq!(requests(&subgraphs, "products"), 3);
        router.send_graphql_request(query, None, user("b")).await;
        assert_eq!(requests(&subgraphs, "products"), 3);
    }

    #[ntex::test]
    async fn fallback_ttl_reaches_the_client_on_the_miss() {
        let subgraphs = subgraphs_with("public").await;
        let config = config("  subgraphs:\n    all:\n      fallback_ttl: 60s", "");
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc } }"#;
        let header = |res: &ntex::client::ClientResponse, name: &str| {
            res.header(name).map(|v| v.to_str().unwrap().to_string())
        };
        let miss = router.send_graphql_request(query, None, None).await;
        assert_eq!(
            header(&miss, "cache-control").as_deref(),
            Some("public, max-age=60")
        );
        settle(&router).await;
        let hit = router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert!(header(&hit, "cache-control")
            .unwrap()
            .starts_with("public, max-age="));
    }

    /// Cache tags reach the CDN even when the client sent `no-store`, but a tag that can't be
    /// built keeps the response from the CDN and from the router.
    #[ntex::test]
    async fn cache_tags_reach_the_cdn_unless_one_cant_be_built() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = config("  cdn:\n    cache_tags:\n      enabled: true", "").replace(
            "path: supergraph.graphql",
            "path: supergraph-cache-tag.graphql",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc } }"#;
        let tags = |res: &ntex::client::ClientResponse| {
            res.header("cache-tag")
                .map(|v| v.to_str().unwrap().to_string())
        };
        let expected = Some("subgraph-products,type-products-Query,top-products-2".to_string());

        // not stored by the router, but a CDN can still store it
        let no_store = router
            .send_graphql_request(
                query,
                None,
                some_header_map! { http::header::CACHE_CONTROL => "no-store" },
            )
            .await;
        assert_eq!(tags(&no_store), expected);
        let miss = router.send_graphql_request(query, None, None).await;
        assert_eq!(tags(&miss), expected);
        settle(&router).await;
        let hit = router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
        assert_eq!(tags(&hit), expected);

        // `first` is null, so `top-products-{$args.first}` can't be built
        let query = r#"query ($first: Int) { topProducts(first: $first) { upc } }"#;
        let variables = || Some(sonic_rs::json!({ "first": null }));
        let res = router.send_graphql_request(query, variables(), None).await;
        assert_eq!(requests(&subgraphs, "products"), 3);
        // a purge by the missing tag couldn't reach a CDN copy, so there's none
        assert!(tags(&res).is_none());
        assert_eq!(
            res.header("cache-control").unwrap().to_str().unwrap(),
            "private, max-age=60"
        );
        // and the router doesn't store it either
        settle(&router).await;
        router.send_graphql_request(query, variables(), None).await;
        assert_eq!(requests(&subgraphs, "products"), 4);
    }

    #[ntex::test]
    async fn cdn_headers_are_the_same_on_hits_and_misses() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = config(
            "  cdn:\n    vary: [Accept-Language]\n    cache_tags:\n      enabled: true\n      provider: cloudflare",
            "",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc inStock } }"#;
        let header = |res: &ntex::client::ClientResponse, name: &str| {
            res.header(name).map(|v| v.to_str().unwrap().to_string())
        };
        let expected =
            "subgraph-inventory,subgraph-products,type-inventory-Product,type-products-Query";

        let miss = router.send_graphql_request(query, None, None).await;
        assert_eq!(header(&miss, "cache-tag").as_deref(), Some(expected));
        // compression adds accept-encoding on its own
        assert!(header(&miss, "vary")
            .unwrap()
            .starts_with("accept-language"));
        settle(&router).await;
        let hit = router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert_eq!(header(&hit, "cache-tag").as_deref(), Some(expected));
        assert!(header(&hit, "vary").unwrap().starts_with("accept-language"));
    }

    /// Every subgraph answers with `public, max-age=60` and this `Vary`.
    async fn subgraphs_varying_on(vary: &'static str) -> TestSubgraphs<crate::testkit::Started> {
        TestSubgraphs::builder()
            .with_on_request(move |_| {
                Some(ResponseLike::new(
                    StatusCode::OK,
                    None,
                    some_header_map! {
                        http::header::CACHE_CONTROL => "public, max-age=60",
                        http::header::VARY => vary,
                    },
                ))
            })
            .build()
            .start()
            .await
    }

    /// Propagates `x-tenant` to every subgraph.
    const PROPAGATE_TENANT: &str = "    request:\n      - propagate:\n          named: x-tenant";

    fn tenant(id: &'static str) -> Option<::http::HeaderMap> {
        some_header_map! { ::http::HeaderName::from_static("x-tenant") => id }
    }

    fn header(res: &ntex::client::ClientResponse, name: &str) -> Option<String> {
        res.header(name).map(|v| v.to_str().unwrap().to_string())
    }

    /// A response that varies on a header outside `key_headers` is stored once per value of
    /// it, and isn't left to shared caches, which would answer every value with it.
    #[ntex::test]
    async fn vary_outside_key_headers_is_stored_per_value() {
        let subgraphs = subgraphs_varying_on("X-Tenant, Accept-Encoding").await;
        let config = config("  cache_status_header: true", PROPAGATE_TENANT);
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        let send = async |id| router.send_graphql_request(query, None, tenant(id)).await;

        let res = send("a").await;
        assert_eq!(cache_status(&res).as_deref(), Some(MISS));
        assert_eq!(
            header(&res, "cache-control").as_deref(),
            Some("private, max-age=60")
        );
        settle(&router).await;
        let res = send("a").await;
        assert_eq!(cache_status(&res).as_deref(), Some(HIT));
        assert!(header(&res, "cache-control")
            .unwrap()
            .starts_with("private, max-age="));
        assert_eq!(requests(&subgraphs, "products"), 1);

        // another tenant gets its own entry, the first keeps its own
        let res = send("b").await;
        assert_eq!(cache_status(&res).as_deref(), Some(MISS));
        assert_eq!(requests(&subgraphs, "products"), 2);
        settle(&router).await;
        for id in ["a", "b"] {
            let res = send(id).await;
            assert_eq!(cache_status(&res).as_deref(), Some(HIT), "{id}");
        }
        // no tenant is a value of its own
        assert_eq!(
            cache_status(&router.send_graphql_request(query, None, None).await).as_deref(),
            Some(MISS)
        );
        assert_eq!(requests(&subgraphs, "products"), 3);
    }

    /// `Vary` on a header the key already covers is stored as without it.
    #[ntex::test]
    async fn vary_on_a_key_header_is_stored_under_the_key() {
        let subgraphs = subgraphs_varying_on("accept-language").await;
        let config = config(
            "  cache_status_header: true",
            "    request:\n      - propagate:\n          named: accept-language",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        let language = |value: &'static str| {
            some_header_map! { http::header::ACCEPT_LANGUAGE => value }
        };

        router
            .send_graphql_request(query, None, language("pl"))
            .await;
        settle(&router).await;
        let res = router
            .send_graphql_request(query, None, language("pl"))
            .await;
        assert_eq!(cache_status(&res).as_deref(), Some(HIT));
        let res = router
            .send_graphql_request(query, None, language("en"))
            .await;
        assert_eq!(cache_status(&res).as_deref(), Some(MISS));
        assert_eq!(requests(&subgraphs, "products"), 2);
        // `cdn.vary` doesn't list it
        assert_eq!(
            header(&res, "cache-control").as_deref(),
            Some("private, max-age=60")
        );
    }

    #[ntex::test]
    async fn vary_star_isnt_stored() {
        let subgraphs = subgraphs_varying_on("*").await;
        let router = router(&subgraphs, &config("", PROPAGATE_TENANT))
            .build()
            .start()
            .await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        for _ in 0..2 {
            let res = router.send_graphql_request(query, None, tenant("a")).await;
            assert_eq!(
                header(&res, "cache-control").as_deref(),
                Some("private, max-age=60")
            );
            settle(&router).await;
        }
        assert_eq!(requests(&subgraphs, "products"), 2);
    }

    /// Listing the header in `cdn.vary` keeps the response public, with its cache tags, on
    /// misses and hits alike. Another header in `cdn.vary` doesn't.
    #[ntex::test]
    async fn cdn_vary_listing_the_header_keeps_it_public() {
        let subgraphs = subgraphs_varying_on("x-tenant").await;
        let cdn = |vary: &str| {
            config(
                &format!("  cdn:\n    vary: [{vary}]\n    cache_tags:\n      enabled: true"),
                PROPAGATE_TENANT,
            )
        };
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        let expected = "subgraph-products,type-products-Query";

        let listed = router(&subgraphs, &cdn("X-Tenant")).build().start().await;
        let miss = listed.send_graphql_request(query, None, tenant("a")).await;
        settle(&listed).await;
        let hit = listed.send_graphql_request(query, None, tenant("a")).await;
        assert_eq!(requests(&subgraphs, "products"), 1);
        for res in [&miss, &hit] {
            assert!(header(res, "cache-control")
                .unwrap()
                .starts_with("public, max-age="));
            assert_eq!(header(res, "cache-tag").as_deref(), Some(expected));
            assert!(header(res, "vary").unwrap().starts_with("x-tenant"));
        }

        let unlisted = router(&subgraphs, &cdn("accept-language"))
            .build()
            .start()
            .await;
        for id in ["a", "b"] {
            let res = unlisted.send_graphql_request(query, None, tenant(id)).await;
            assert!(header(&res, "cache-control")
                .unwrap()
                .starts_with("private, max-age="));
            assert!(header(&res, "cache-tag").is_none());
        }
    }

    /// Entities are stored per entity and per value, so another value's entities are
    /// fetched, and a partial hit sends only the misses.
    #[ntex::test]
    async fn entities_that_vary_hit_per_entity() {
        let subgraphs = subgraphs_varying_on("x-tenant").await;
        let config = config("  cache_status_header: true", PROPAGATE_TENANT);
        let router = router(&subgraphs, &config).build().start().await;
        let query = |first: u32| format!("{{ topProducts(first: {first}) {{ upc inStock }} }}");

        router
            .send_graphql_request(&query(2), None, tenant("a"))
            .await;
        assert_eq!(last_representations(&subgraphs, "inventory"), 2);
        settle(&router).await;
        let res = router
            .send_graphql_request(&query(2), None, tenant("a"))
            .await;
        assert_eq!(cache_status(&res).as_deref(), Some(HIT));
        assert_eq!(requests(&subgraphs, "inventory"), 1);

        // another tenant misses every entity
        router
            .send_graphql_request(&query(2), None, tenant("b"))
            .await;
        assert_eq!(requests(&subgraphs, "inventory"), 2);
        assert_eq!(last_representations(&subgraphs, "inventory"), 2);
        settle(&router).await;

        // the first tenant hits its two and sends the two new ones
        let res = router
            .send_graphql_request(&query(4), None, tenant("a"))
            .await;
        assert_eq!(cache_status(&res).as_deref(), Some(PARTIAL_HIT));
        assert_eq!(requests(&subgraphs, "inventory"), 3);
        assert_eq!(last_representations(&subgraphs, "inventory"), 2);
    }

    /// The explanation names the headers an entry varied on, and why the response is private.
    #[ntex::test]
    async fn explains_vary() {
        let subgraphs = subgraphs_varying_on("x-tenant").await;
        let config = config("  allow_explain: true", PROPAGATE_TENANT);
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        let explain = async || {
            let mut headers = tenant("a").unwrap();
            headers.insert(
                ::http::HeaderName::from_static("hive-explain-response-cache"),
                ::http::HeaderValue::from_static("true"),
            );
            let res = router
                .send_graphql_request(query, None, Some(headers))
                .await;
            let body = json(res).await;
            settle(&router).await;
            body["extensions"]["responseCache"].clone()
        };
        let reason = "it varies on `x-tenant`, which `cdn.vary` doesn't list, so a shared cache would answer every value with this response";
        for read in ["miss", "hit"] {
            let report = explain().await;
            assert_eq!(report["private"], reason, "{read}");
            assert_eq!(report["fetches"][0]["cacheRead"], read);
            assert_eq!(
                report["fetches"][0]["vary"],
                serde_json::json!(["x-tenant"]),
                "{read}"
            );
        }
    }

    /// A `@fromContext` subgraph that answers every `_entities` field it gets. A
    /// transaction's `amount` is its number times 10 plus the currency, so each entity and
    /// context value has its own answer. Records the representations of each request.
    struct ContextSubgraph {
        server: mockito::ServerGuard,
        sent: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    }

    impl ContextSubgraph {
        /// `roots` are the root responses, in call order, the last one repeats. With
        /// `fail`, the first `_entities` request returns an error for entity 0 of that alias.
        async fn start(roots: Vec<serde_json::Value>, fail: Option<&'static str>) -> Self {
            use std::sync::{
                atomic::{AtomicUsize, Ordering},
                Arc, Mutex,
            };
            fn body(request: &mockito::Request) -> serde_json::Value {
                serde_json::from_slice(request.body().unwrap()).unwrap()
            }
            let mut server = mockito::Server::new_async().await;
            let root_calls = AtomicUsize::new(0);
            server
                .mock("POST", "/a")
                .match_request(|r| !body(r)["query"].as_str().unwrap().contains("_entities"))
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_header("cache-control", "public, max-age=60")
                .with_body_from_request(move |_| {
                    let call = root_calls.fetch_add(1, Ordering::SeqCst);
                    let root = &roots[call.min(roots.len() - 1)];
                    serde_json::to_vec(&serde_json::json!({ "data": root })).unwrap()
                })
                .create_async()
                .await;
            let sent = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&sent);
            let entity_calls = AtomicUsize::new(0);
            server
                .mock("POST", "/a")
                .match_request(|r| body(r)["query"].as_str().unwrap().contains("_entities"))
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_header("cache-control", "public, max-age=60")
                .with_body_from_request(move |request| {
                    let first = entity_calls.fetch_add(1, Ordering::SeqCst) == 0;
                    let body = body(request);
                    log.lock().unwrap().push(body["variables"].clone());
                    let query: String = body["query"]
                        .as_str()
                        .unwrap()
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect();
                    let name_end = |text: &str| {
                        text.find(|c: char| !c.is_alphanumeric() && c != '_')
                            .unwrap_or(text.len())
                    };
                    let marker = ":_entities(representations:$";
                    let mut data = serde_json::Map::new();
                    let mut errors = Vec::new();
                    let mut at = 0;
                    while let Some(found) = query[at..].find(marker) {
                        let start = at + found;
                        let alias_start = query[..start]
                            .rfind(|c: char| !c.is_alphanumeric() && c != '_')
                            .map_or(0, |i| i + 1);
                        let alias = &query[alias_start..start];
                        let rest = &query[start + marker.len()..];
                        let reps = &rest[..name_end(rest)];
                        let code_at = rest.find("code:$").unwrap() + "code:$".len();
                        let code = &rest[code_at..code_at + name_end(&rest[code_at..])];
                        let currency: i64 =
                            body["variables"][code].as_str().unwrap().parse().unwrap();
                        let entities: Vec<_> = body["variables"][reps]
                            .as_array()
                            .unwrap()
                            .iter()
                            .enumerate()
                            .map(|(index, rep)| {
                                if first && fail == Some(alias) && index == 0 {
                                    errors.push(serde_json::json!({
                                        "message": "amount failed",
                                        "path": [alias, 0, "amount"],
                                    }));
                                    return serde_json::json!({ "amount": null });
                                }
                                let id: i64 = rep["id"].as_str().unwrap()[1..].parse().unwrap();
                                serde_json::json!({ "amount": id * 10 + currency })
                            })
                            .collect();
                        data.insert(alias.to_string(), entities.into());
                        at = start + marker.len();
                    }
                    let mut response = serde_json::json!({ "data": data });
                    if !errors.is_empty() {
                        response["errors"] = errors.into();
                    }
                    serde_json::to_vec(&response).unwrap()
                })
                .create_async()
                .await;
            Self { server, sent }
        }

        fn router(&self) -> TestRouterBuilder {
            let host = self.server.host_with_port();
            TestRouter::builder().inline_config(format!(
                r#"
supergraph:
  source: file
  path: ../bin/router/fixture/tests/context-basic.supergraph.graphql
override_subgraph_urls:
  subgraphs:
    a:
      url: "http://{host}/a"
    b:
      url: "http://{host}/b"
response_cache:
  enabled: true
  cache_status_header: true
"#
            ))
        }

        /// Representations in the last `_entities` request, over every list variable.
        fn last_representations(&self) -> Vec<serde_json::Value> {
            let sent = self.sent.lock().unwrap();
            let variables = sent.last().expect("no _entities request");
            variables
                .as_object()
                .unwrap()
                .values()
                .filter_map(|value| value.as_array())
                .flatten()
                .cloned()
                .collect()
        }

        fn entity_requests(&self) -> usize {
            self.sent.lock().unwrap().len()
        }
    }

    fn user(currency: &str, tx: &str) -> serde_json::Value {
        serde_json::json!({
            "__typename": "User",
            "id": format!("u{currency}{tx}"),
            "currency": currency,
            "txs": [{ "__typename": "Transaction", "id": tx }],
        })
    }

    /// `amount` of each user's single transaction, as the client gets it.
    fn amounts(users: &[(&str, &str)]) -> serde_json::Value {
        users
            .iter()
            .map(|(currency, tx)| {
                let amount =
                    tx[1..].parse::<i64>().unwrap() * 10 + currency.parse::<i64>().unwrap();
                serde_json::json!({ "txs": [{ "amount": amount }] })
            })
            .collect()
    }

    async fn json(response: ntex::client::ClientResponse) -> serde_json::Value {
        serde_json::from_str(&response.json_body_string_pretty().await).unwrap()
    }

    #[ntex::test]
    async fn batch_fetch_with_context_waves_sends_only_the_misses() {
        let users = [("1", "t1"), ("2", "t2")];
        let second = [("1", "t1"), ("3", "t3")];
        let more_second = [("1", "t1"), ("3", "t3"), ("4", "t4")];
        let to_users = |list: &[(&str, &str)]| -> Vec<serde_json::Value> {
            list.iter().map(|(c, t)| user(c, t)).collect()
        };
        let subgraph = ContextSubgraph::start(
            vec![
                serde_json::json!({ "users": to_users(&users), "secondUsers": to_users(&second) }),
                serde_json::json!({ "users": to_users(&users), "secondUsers": to_users(&more_second) }),
            ],
            None,
        )
        .await;
        let router = subgraph.router().build().start().await;
        // one BatchFetch with an alias per list, each alias a context group per currency
        let query = "{ users { txs { amount } } secondUsers { txs { amount } } }";

        let res = router.send_graphql_request(query, None, None).await;
        assert_eq!(cache_status(&res).as_deref(), Some(MISS));
        assert_eq!(
            json(res).await,
            serde_json::json!({ "data": { "users": amounts(&users), "secondUsers": amounts(&second) } })
        );
        assert_eq!(subgraph.entity_requests(), 1);
        assert_eq!(subgraph.last_representations().len(), 4);
        settle(&router).await;

        let res = router.send_graphql_request(query, None, None).await;
        assert_eq!(cache_status(&res).as_deref(), Some(HIT));
        assert_eq!(subgraph.entity_requests(), 1);
        settle(&router).await;

        // another root fetch brings a user with a new currency: only its entity goes out
        let query = "{ users { txs { amount } } secondUsers { id txs { amount } } }";
        let res = router.send_graphql_request(query, None, None).await;
        assert_eq!(cache_status(&res).as_deref(), Some(PARTIAL_HIT));
        let mut expected_second = amounts(&more_second);
        for (entry, (currency, tx)) in expected_second
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(more_second)
        {
            entry["id"] = format!("u{currency}{tx}").into();
        }
        assert_eq!(
            json(res).await,
            serde_json::json!({ "data": { "users": amounts(&users), "secondUsers": expected_second } })
        );
        assert_eq!(subgraph.entity_requests(), 2);
        assert_eq!(
            subgraph.last_representations(),
            vec![serde_json::json!({ "__typename": "Transaction", "id": "t4" })]
        );
    }

    #[ntex::test]
    async fn batch_fetch_error_in_one_alias_keeps_the_others_cached() {
        let users = [("1", "t1"), ("1", "t2")];
        let second = [("1", "t1")];
        let to_users = |list: &[(&str, &str)]| -> Vec<serde_json::Value> {
            list.iter().map(|(c, t)| user(c, t)).collect()
        };
        // `_e1` is `users`: its first entity fails once
        let subgraph = ContextSubgraph::start(
            vec![
                serde_json::json!({ "users": to_users(&users), "secondUsers": to_users(&second) }),
            ],
            Some("_e1"),
        )
        .await;
        let router = subgraph.router().build().start().await;
        let query = "{ users { txs { amount } } secondUsers { txs { amount } } }";

        let res = router.send_graphql_request(query, None, None).await;
        let first = json(res).await;
        assert_eq!(
            first["data"]["users"][0]["txs"][0]["amount"],
            serde_json::Value::Null
        );
        assert_eq!(first["errors"].as_array().map(Vec::len), Some(1));
        settle(&router).await;

        // only the failed entity goes out again
        let res = router.send_graphql_request(query, None, None).await;
        assert_eq!(cache_status(&res).as_deref(), Some(PARTIAL_HIT));
        assert_eq!(
            json(res).await,
            serde_json::json!({ "data": { "users": amounts(&users), "secondUsers": amounts(&second) } })
        );
        assert_eq!(subgraph.entity_requests(), 2);
        assert_eq!(
            subgraph.last_representations(),
            vec![serde_json::json!({ "__typename": "Transaction", "id": "t1" })]
        );
    }

    /// `max-age` in a response's `Cache-Control`.
    fn max_age(response: &ntex::client::ClientResponse) -> u32 {
        let header = response
            .header("cache-control")
            .map(|value| value.to_str().unwrap().to_string())
            .expect("no cache-control");
        header
            .split(',')
            .find_map(|part| part.trim().strip_prefix("max-age="))
            .unwrap_or_else(|| panic!("no max-age in {header}"))
            .parse()
            .unwrap()
    }

    #[ntex::test]
    async fn cache_control_spec_gives_each_entity_its_own_lifetime() {
        use std::sync::{Arc, Mutex};
        fn body(request: &mockito::Request) -> serde_json::Value {
            serde_json::from_slice(request.body().unwrap()).unwrap()
        }
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("cache-control", "public, max-age=600")
            .with_body_from_request(|request| {
                // the root field's alias, if any, keeps the response key
                let query = body(request)["query"].as_str().unwrap().to_string();
                let key = if query.contains("again:") {
                    "again"
                } else {
                    "media"
                };
                let data = serde_json::json!({ key: [
                    { "__typename": "Book", "id": "1" },
                    { "__typename": "Movie", "id": "2" },
                ] });
                serde_json::to_vec(&serde_json::json!({ "data": data })).unwrap()
            })
            .create_async()
            .await;
        let sent: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let log = Arc::clone(&sent);
        server
            .mock("POST", "/b")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("cache-control", "public, max-age=600")
            .with_body_from_request(move |request| {
                let representations = body(request)["variables"]["representations"].clone();
                let representations = representations.as_array().unwrap();
                log.lock().unwrap().push(
                    representations
                        .iter()
                        .map(|rep| rep["__typename"].as_str().unwrap().to_string())
                        .collect(),
                );
                let entities: Vec<_> = representations
                    .iter()
                    .map(|rep| {
                        serde_json::json!({
                            "__typename": rep["__typename"],
                            "title": format!("title {}", rep["id"].as_str().unwrap()),
                        })
                    })
                    .collect();
                serde_json::to_vec(&serde_json::json!({ "data": { "_entities": entities } }))
                    .unwrap()
            })
            .create_async()
            .await;
        let host = server.host_with_port();
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
supergraph:
  source: file
  path: ../bin/router/fixture/tests/cache-control-spec.supergraph.graphql
override_subgraph_urls:
  subgraphs:
    a:
      url: "http://{host}/a"
    b:
      url: "http://{host}/b"
headers:
  all:
    response:
      - propagate:
          named: cache-control
          algorithm: append
response_cache:
  enabled: true
  cache_status_header: true
"#
            ))
            .build()
            .start()
            .await;
        let selection = "{ ... on Book { title } ... on Movie { title } }";

        // Book (300s) and Movie (1s) come back in one `_entities` batch, the header says 600s.
        // `a` doesn't use the spec, so its root fetch goes by its header alone.
        let res = router
            .send_graphql_request(&format!("{{ media {selection} }}"), None, None)
            .await;
        assert_eq!(res.status(), 200);
        // the client gets the lowest
        assert_eq!(max_age(&res), 1);
        assert_eq!(sent.lock().unwrap().len(), 1);

        // the Movie entry is gone, the Book entry from the same batch is still there
        ntex::time::sleep(Duration::from_millis(1500)).await;
        let res = router
            .send_graphql_request(&format!("{{ again: media {selection} }}"), None, None)
            .await;
        assert_eq!(cache_status(&res).as_deref(), Some(PARTIAL_HIT));
        assert_eq!(
            sent.lock().unwrap().last().unwrap(),
            &vec!["Movie".to_string()]
        );
    }

    /// A router over `cache-control-private.supergraph.graphql`. Subgraph `a` answers with the
    /// `Authorization` it got, and `cache_control` if any. `b` greets by the token `a` gave.
    /// `c`, whose products `b` answers for, writes who's asking into every field.
    /// The number of requests to `a` is counted.
    async fn hinted_router(
        cache_control: Option<&'static str>,
        missing_scope: &str,
    ) -> (
        mockito::ServerGuard,
        TestRouter<crate::testkit::Started>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = requests.clone();
        let mut server = mockito::Server::new_async().await;
        let mut a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json");
        if let Some(value) = cache_control {
            a = a.with_header("cache-control", value);
        }
        a.with_body_from_request(move |request| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let who = request
                .header("authorization")
                .first()
                .map(|value| value.to_str().unwrap().to_string());
            let body: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let query = body["query"].as_str().unwrap();
            let data = if query.contains("product") {
                let product = serde_json::json!({ "__typename": "Product", "id": "1" });
                ["product", "priced"]
                    .into_iter()
                    .filter(|key| query.contains(key))
                    .map(|key| (key.to_string(), product.clone()))
                    .collect::<serde_json::Map<_, _>>()
                    .into()
            } else if query.contains("user") {
                serde_json::json!({ "user": {
                    "__typename": "User", "id": "1", "internal": { "token": who }
                } })
            } else if query.contains("unscoped") {
                serde_json::json!({ "unscoped": { "name": who } })
            } else {
                serde_json::json!({ "shared": { "name": who } })
            };
            serde_json::to_vec(&serde_json::json!({ "data": data })).unwrap()
        })
        .create_async()
        .await;
        server
            .mock("POST", "/b")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("cache-control", "public, max-age=600")
            .with_body_from_request(|request| {
                let body: serde_json::Value =
                    serde_json::from_slice(request.body().unwrap()).unwrap();
                let query = body["query"].as_str().unwrap();
                if query.contains("Product") {
                    let who = request
                        .header("authorization")
                        .first()
                        .map(|value| value.to_str().unwrap().to_string());
                    let product = |selection: &str| {
                        let mut product = serde_json::json!({ "__typename": "Product" });
                        for field in ["title", "price"] {
                            if selection.contains(field) {
                                product[field] = who.clone().into();
                            }
                        }
                        serde_json::json!([product])
                    };
                    // `_entities(..){..}`, or a batch's `_e0: _entities(..){..} _e1: ..`
                    let parts: Vec<&str> = query.split("_entities").collect();
                    let data: serde_json::Map<_, _> = parts
                        .windows(2)
                        .map(|pair| {
                            let alias = pair[0].trim_end().strip_suffix(':').map(|before| {
                                &before[before.rfind("_e").expect("a batch alias")..]
                            });
                            (alias.unwrap_or("_entities").to_string(), product(pair[1]))
                        })
                        .collect();
                    return serde_json::to_vec(&serde_json::json!({ "data": data })).unwrap();
                }
                let token = &body["variables"]["representations"][0]["internal"]["token"];
                serde_json::to_vec(&serde_json::json!({ "data": { "_entities": [
                    { "__typename": "User", "greeting": token }
                ] } }))
                .unwrap()
            })
            .create_async()
            .await;
        let host = server.host_with_port();
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
supergraph:
  source: file
  path: ../bin/router/fixture/tests/cache-control-private.supergraph.graphql
override_subgraph_urls:
  subgraphs:
    a:
      url: "http://{host}/a"
    b:
      url: "http://{host}/b"
    c:
      url: "http://{host}/b"
headers:
  all:
    request:
      - propagate:
          named: authorization
    response:
      - propagate:
          named: cache-control
          algorithm: append
response_cache:
  enabled: true
  cache_status_header: true
  allow_explain: true
  subgraphs:
    all:
      cache_control:
        missing_scope: {missing_scope}
"#
            ))
            .build()
            .start()
            .await;
        (server, router, requests)
    }

    #[ntex::test]
    async fn a_private_type_behind_inaccessible_is_never_shared() {
        // `greeting` requires `internal { token }`: clients don't see either in the schema, so
        // the hint on Secret is only in the supergraph. The header says `public`.
        let (_server, router, requests) =
            hinted_router(Some("public, max-age=600"), "public").await;
        for (sent, user) in ["alice", "bob"].into_iter().enumerate() {
            let res = router
                .send_graphql_request(
                    "{ user { greeting } }",
                    None,
                    some_header_map! { http::header::AUTHORIZATION => user },
                )
                .await;
            let header = res.header("cache-control").unwrap().to_str().unwrap();
            assert!(header.contains("private"), "{header}");
            assert_eq!(
                json(res).await,
                serde_json::json!({ "data": { "user": { "greeting": user } } })
            );
            settle(&router).await;
            assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), sent + 1);
        }
    }

    #[ntex::test]
    async fn missing_scope_public_shares_hints_without_a_scope() {
        let (_server, router, requests) = hinted_router(None, "public").await;
        for user in ["alice", "bob"] {
            let res = router
                .send_graphql_request(
                    "{ unscoped { name } }",
                    None,
                    some_header_map! { http::header::AUTHORIZATION => user },
                )
                .await;
            assert_eq!(
                json(res).await,
                serde_json::json!({ "data": { "unscoped": { "name": "alice" } } })
            );
            settle(&router).await;
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// `extensions.responseCache` for `query`, sent by `user`.
    async fn explain(
        router: &TestRouter<crate::testkit::Started>,
        query: &str,
        user: &'static str,
    ) -> serde_json::Value {
        let res = router
            .send_graphql_request(
                query,
                None,
                some_header_map! {
                    http::header::AUTHORIZATION => user,
                    http::header::HeaderName::from_static("hive-explain-response-cache") => "true",
                },
            )
            .await;
        // nobody else can get this response
        let header = res.header("cache-control").unwrap().to_str().unwrap();
        assert!(header.contains("no-store"), "{header}");
        let body = json(res).await;
        settle(router).await;
        body["extensions"]["responseCache"].clone()
    }

    #[ntex::test]
    async fn explains_each_fetch() {
        let (_server, router, requests) = hinted_router(None, "private").await;
        assert_eq!(
            explain(&router, "{ unscoped { name } }", "alice").await,
            serde_json::json!({
                "cacheControl": "private, max-age=300",
                "fetches": [{
                    "subgraph": "a", "kind": "root", "type": "Query", "fields": ["unscoped"],
                    "cacheRead": "miss", "cacheWrite": "private_without_scope", "private": true,
                    "key": { "variables": [], "headers": ["accept-language"] },
                    "reasons": {
                        "cacheWrite": "it's private, and the request has no `scope` id to keep it under",
                        "private": "the request has credentials, and the hint on `Query.unscoped` has no `scope` (`missing_scope: private`), so it can't be shared",
                    },
                }],
            })
        );

        let stored = serde_json::json!({
            "cacheControl": "max-age=300",
            "fetches": [{
                "subgraph": "a", "kind": "root", "type": "Query", "fields": ["shared"],
                "cacheRead": "miss", "cacheWrite": "stored", "ttl": 300, "private": false,
                "key": { "variables": [], "headers": ["accept-language"] },
                "reasons": { "ttl": "`maxAge: 300` on `Query.shared`" },
            }],
        });
        assert_eq!(
            explain(&router, "{ shared { name } }", "alice").await,
            stored
        );
        // a hit says what decided when it was stored
        let mut hit = explain(&router, "{ shared { name } }", "bob").await["fetches"][0].clone();
        assert!(hit["ttl"].as_u64().unwrap() <= 300, "{hit}");
        hit["ttl"] = 300.into();
        let mut expected = stored["fetches"][0].clone();
        expected["cacheRead"] = "hit".into();
        expected.as_object_mut().unwrap().remove("cacheWrite");
        assert_eq!(hit, expected);
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);

        // a hint clients can't see decides, and `b`, without hints, goes by its header
        let fetches = explain(&router, "{ user { greeting } }", "alice").await["fetches"].clone();
        assert_eq!(
            fetches[0]["reasons"]["private"],
            "`scope: PRIVATE` on `Secret`"
        );
        assert_eq!(
            fetches[1],
            serde_json::json!({
                "subgraph": "b", "kind": "entity", "type": "User", "fields": ["greeting"],
                "entities": 1, "cacheRead": "miss", "cacheWrite": "stored", "ttl": 600,
                "private": false,
                "key": { "variables": [], "headers": ["accept-language"] },
                "reasons": { "ttl": "the lifetime in the subgraph's `Cache-Control`" },
            })
        );

        // only for requests that ask. Without headers only the public hint shares, and it
        // did: bob gets the name stored for alice
        let res = router
            .send_graphql_request(
                "{ shared { name } }",
                None,
                some_header_map! { http::header::AUTHORIZATION => "bob" },
            )
            .await;
        let body = json(res).await;
        assert!(body.get("extensions").is_none(), "{body}");
        assert_eq!(body["data"]["shared"]["name"], "alice");
    }

    #[ntex::test]
    async fn explains_each_alias_of_a_batch() {
        let (_server, router, _) = hinted_router(None, "private").await;
        let query = "{ product { title } priced: product { price } }";
        let of = |report: &serde_json::Value, field: &str| {
            report["fetches"]
                .as_array()
                .unwrap()
                .iter()
                .find(|fetch| fetch["fields"] == serde_json::json!([field]))
                .unwrap_or_else(|| panic!("no {field} in {report}"))
                .clone()
        };
        let report = explain(&router, query, "alice").await;
        let title = of(&report, "title");
        assert_eq!(title["cacheWrite"], "stored", "{report}");
        assert_eq!(title["private"], false);
        let price = of(&report, "price");
        assert_eq!(price["cacheWrite"], "private_without_scope");
        assert_eq!(
            price["reasons"]["private"],
            "`scope: PRIVATE` on `Product.price`"
        );

        // only the private alias goes out again
        let report = explain(&router, query, "bob").await;
        assert_eq!(of(&report, "price")["cacheRead"], "miss", "{report}");
        let title = of(&report, "title");
        assert_eq!(title["cacheRead"], "hit");
        assert_eq!(title["reasons"]["ttl"], "`maxAge: 300` on `Product`");

        let data = async |query: &str, user: &'static str| {
            let res = router
                .send_graphql_request(
                    query,
                    None,
                    some_header_map! { http::header::AUTHORIZATION => user },
                )
                .await;
            let body = json(res).await;
            settle(&router).await;
            body["data"].clone()
        };
        assert_eq!(
            data(query, "alice").await,
            serde_json::json!({ "product": { "title": "alice" }, "priced": { "price": "alice" } })
        );
        // `title` is PUBLIC, `price` next to it didn't change that: bob gets alice's title
        // and his own price
        assert_eq!(
            data("{ product { title } }", "bob").await,
            serde_json::json!({ "product": { "title": "alice" } })
        );
        assert_eq!(
            data("{ priced: product { price } }", "bob").await,
            serde_json::json!({ "priced": { "price": "bob" } })
        );
    }

    #[ntex::test]
    async fn explains_the_first_part_of_a_deferred_response() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = format!(
            "{}  allow_explain: true\ndefer:\n  enabled: true\n",
            config("", "")
        );
        let router = router(&subgraphs, &config).build().start().await;
        let res = router
            .send_graphql_request(
                r#"{ topProducts(first: 2) { upc ... @defer { inStock } } }"#,
                None,
                some_header_map! {
                    http::header::ACCEPT => "multipart/mixed",
                    http::header::HeaderName::from_static("hive-explain-response-cache") => "true",
                },
            )
            .await;
        let body = res.string_body().await;
        assert_eq!(body.matches("responseCache").count(), 1, "{body}");
        assert!(body.contains(r#""fields":["topProducts"]"#), "{body}");
        assert!(!body.contains(r#""fields":["inStock"]"#), "{body}");
    }

    #[ntex::test]
    async fn explains_fetches_that_fail_or_arent_cached() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = format!(
            "{}  allow_explain: true\noverride_subgraph_urls:\n  subgraphs:\n    inventory:\n      url: http://127.0.0.1:1/\n",
            config("  subgraphs:\n    products:\n      enabled: false", "")
        );
        let router = router(&subgraphs, &config).build().start().await;
        let report = explain(&router, "{ topProducts(first: 2) { inStock } }", "alice").await;
        assert_eq!(
            report["fetches"][0],
            serde_json::json!({
                "subgraph": "products", "kind": "root", "fields": ["topProducts"],
                "cacheRead": "skipped", "cacheWrite": "disabled",
                "reasons": { "cacheWrite": "the cache is off for this subgraph" },
            })
        );
        let failed = &report["fetches"][1];
        assert_eq!(failed["subgraph"], "inventory", "{report}");
        assert_eq!(failed["entities"], 2);
        assert_eq!(failed["cacheRead"], "miss");
        assert_eq!(failed["cacheWrite"], "no_response", "{report}");
    }

    // no user ever gets another user's data. The subgraphs below write whoever they think
    // is asking into every field, so a response with another name in it is a leak.

    /// Who the subgraph thinks is asking, from the headers the router forwarded.
    fn caller(headers: &::http::HeaderMap) -> String {
        ["x-user", "authorization", "cookie"]
            .iter()
            .find_map(|name| headers.get(*name))
            .map(|value| value.to_str().unwrap().to_string())
            .unwrap_or_else(|| "anonymous".to_string())
    }

    /// `topProducts` returns as many products as `first` asks for (2 or 3), named after
    /// `who`. `_entities` gives each product one review whose body is `who`.
    fn echo_body(body: &[u8], who: &str) -> String {
        let request: serde_json::Value = serde_json::from_slice(body).unwrap();
        if let Some(representations) = request["variables"]["representations"].as_array() {
            let entities: Vec<_> = representations
                .iter()
                .map(|_| serde_json::json!({ "__typename": "Product", "reviews": [{ "body": who }] }))
                .collect();
            return serde_json::json!({ "data": { "_entities": entities } }).to_string();
        }
        let query = request["query"]
            .as_str()
            .unwrap_or_default()
            .replace(' ', "");
        let three = request["variables"]["first"] == 3 || query.contains("first:3");
        let products: Vec<_> = (1..=if three { 3 } else { 2 })
            .map(|upc| serde_json::json!({ "__typename": "Product", "upc": upc.to_string(), "name": who }))
            .collect();
        serde_json::json!({ "data": { "topProducts": products } }).to_string()
    }

    /// Every subgraph answers with `cache_control` and the caller's name in every field.
    async fn echo_subgraphs(cache_control: &'static str) -> TestSubgraphs<crate::testkit::Started> {
        TestSubgraphs::builder()
            .with_on_request(move |request| {
                let who = caller(&request.headers);
                Some(ResponseLike::new(
                    StatusCode::OK,
                    Some(echo_body(request.body.as_deref().unwrap_or(b"{}"), &who)),
                    some_header_map! {
                        http::header::CACHE_CONTROL => cache_control,
                        http::header::CONTENT_TYPE => "application/json",
                    },
                ))
            })
            .build()
            .start()
            .await
    }

    /// Every `name` and `body` in the response.
    fn names(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    match value {
                        serde_json::Value::String(text) if key == "name" || key == "body" => {
                            out.push(text.clone())
                        }
                        _ => names(value, out),
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|item| names(item, out)),
            _ => {}
        }
    }

    const LEAK_QUERIES: [&str; 3] = [
        "{ topProducts(first: 2) { upc name } }",
        "{ topProducts(first: 2) { upc name reviews { body } } }",
        // the first two products are entity hits by now, the third a miss
        "{ topProducts(first: 3) { upc name reviews { body } } }",
    ];

    /// Sends every query as each user, interleaved so later users run into what earlier ones
    /// cached, and checks each response only has the sender's own name in it.
    async fn assert_no_leaks(
        router: &TestRouter<crate::testkit::Started>,
        users: &[(::http::HeaderName, &str)],
        case: &str,
    ) {
        for query in LEAK_QUERIES {
            for (header, value) in users.iter().chain(users.iter().rev()) {
                let res = router
                    .send_graphql_request(
                        query,
                        None,
                        some_header_map! { header.clone() => *value },
                    )
                    .await;
                assert_eq!(res.status(), 200, "{case}");
                let body = json(res).await;
                let mut seen = Vec::new();
                names(&body["data"], &mut seen);
                assert!(!seen.is_empty(), "{case}: no data in {body}");
                for name in seen {
                    assert_eq!(
                        name, *value,
                        "{case}: {value} got {name}'s data from `{query}`"
                    );
                }
                settle(router).await;
            }
        }
    }

    #[ntex::test]
    async fn no_user_gets_another_users_data() {
        let header = |name: &'static str| ::http::HeaderName::from_static(name);
        let propagate =
            |name: &str| format!("    request:\n      - propagate:\n          named: {name}");
        let scope = |expression: &str| {
            format!("  subgraphs:\n    all:\n      scope:\n        expression: '{expression}'")
        };
        // (case, subgraph Cache-Control, response_cache config, request header rules, header)
        let cases: Vec<(&str, &'static str, String, String, &'static str)> = vec![
            (
                "authorization, no scope",
                "max-age=60",
                String::new(),
                propagate("authorization"),
                "authorization",
            ),
            (
                "authorization, scoped by it",
                "max-age=60",
                scope(".request.headers.authorization"),
                propagate("authorization"),
                "authorization",
            ),
            (
                "cookie, no scope",
                "max-age=60",
                String::new(),
                propagate("cookie"),
                "cookie",
            ),
            (
                "private, scoped",
                "private, max-age=60",
                scope(".request.headers.\"x-user\""),
                propagate("x-user"),
                "x-user",
            ),
            (
                "private, no scope",
                "private, max-age=60",
                String::new(),
                propagate("x-user"),
                "x-user",
            ),
            (
                "private with a fallback ttl, scoped",
                "private",
                format!(
                    "{}\n      fallback_ttl: 60s",
                    scope(".request.headers.\"x-user\"")
                ),
                propagate("x-user"),
                "x-user",
            ),
            (
                "public, header in key_headers",
                "public, max-age=60",
                "  subgraphs:\n    all:\n      key_headers: [x-user]".to_string(),
                propagate("x-user"),
                "x-user",
            ),
        ];
        for (case, cache_control, response_cache, request_headers, name) in cases {
            let subgraphs = echo_subgraphs(cache_control).await;
            let router = router(&subgraphs, &config(&response_cache, &request_headers))
                .build()
                .start()
                .await;
            let users: Vec<_> = ["alice", "bob", "carol"]
                .into_iter()
                .map(|user| (header(name), user))
                .collect();
            assert_no_leaks(&router, &users, case).await;
        }
    }

    #[ntex::test]
    async fn responses_that_set_a_cookie_are_never_shared() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sessions = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = sessions.clone();
        // a new session per request, in the cookie and in the body, on a response that
        // says it's public
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |request| {
                let session = format!("session-{}", counter.fetch_add(1, Ordering::SeqCst));
                Some(ResponseLike::new(
                    StatusCode::OK,
                    Some(echo_body(
                        request.body.as_deref().unwrap_or(b"{}"),
                        &session,
                    )),
                    some_header_map! {
                        http::header::CACHE_CONTROL => "public, max-age=60",
                        http::header::CONTENT_TYPE => "application/json",
                        http::header::SET_COOKIE => format!("sid={session}"),
                    },
                ))
            })
            .build()
            .start()
            .await;
        let router = router(&subgraphs, &config("", "")).build().start().await;
        let query = LEAK_QUERIES[0];

        let first = json(router.send_graphql_request(query, None, None).await).await;
        settle(&router).await;
        let second = json(router.send_graphql_request(query, None, None).await).await;
        assert_ne!(first, second, "a session reached another client");
        assert_eq!(requests(&subgraphs, "products"), 2);
    }

    #[ntex::test]
    async fn backends_behind_one_subgraph_never_share_entries() {
        // the URL picks a tenant's backend, everything else about the request is the same
        let tenant = |name: &'static str| {
            TestSubgraphs::builder()
                .with_on_request(move |request| {
                    Some(ResponseLike::new(
                        StatusCode::OK,
                        Some(echo_body(request.body.as_deref().unwrap_or(b"{}"), name)),
                        some_header_map! {
                            http::header::CACHE_CONTROL => "public, max-age=60",
                            http::header::CONTENT_TYPE => "application/json",
                        },
                    ))
                })
                .build()
                .start()
        };
        let acme = tenant("acme").await;
        let globex = tenant("globex").await;
        let config = format!(
            "{}override_subgraph_urls:\n  all:\n    url:\n      expression: |\n        if .request.headers.\"x-tenant\" == \"globex\" {{ \"{}/\" + string!(.subgraph.name) }} else {{ .default }}\n",
            config("", ""),
            globex.url()
        );
        let router = router(&acme, &config).build().start().await;
        let tenant_header = ::http::HeaderName::from_static("x-tenant");
        assert_no_leaks(
            &router,
            &[(tenant_header.clone(), "acme"), (tenant_header, "globex")],
            "per-tenant url",
        )
        .await;
        assert!(requests(&globex, "products") > 0);
    }
}
