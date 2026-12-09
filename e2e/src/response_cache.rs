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

    /// Writes run on a spawned task, give them a moment.
    async fn settle() {
        ntex::time::sleep(Duration::from_millis(50)).await;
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
        settle().await;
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
        settle().await;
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
        settle().await;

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

        settle().await;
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

    fn debug_header(response: &ntex::client::ClientResponse) -> Option<String> {
        response
            .header("cache-status")
            .map(|value| value.to_str().unwrap().to_string())
    }

    #[ntex::test]
    async fn batch_fetch_is_cached_per_alias_and_entity() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = config("  debug_header: true", "");
        let cached = router(&subgraphs, &config).build().start().await;
        // the planner merges both `reviews` fetches into one BatchFetch with two aliases
        let query = |first: u32| {
            format!("{{ users {{ reviews {{ body }} }} topProducts(first: {first}) {{ reviews {{ body }} }} }}")
        };

        let res = cached.send_graphql_request(&query(2), None, None).await;
        assert_eq!(res.status(), 200);
        assert_eq!(debug_header(&res).as_deref(), Some(MISS));
        assert_eq!(requests(&subgraphs, "reviews"), 1);
        let sent = last_batch_representations(&subgraphs, "reviews");
        settle().await;

        // two more products: only they go out, the users alias sends none
        let res = cached.send_graphql_request(&query(4), None, None).await;
        assert_eq!(res.status(), 200);
        assert_eq!(debug_header(&res).as_deref(), Some(PARTIAL_HIT));
        let with_cache = res.json_body_string_pretty_stable().await;
        assert_eq!(requests(&subgraphs, "reviews"), 2);
        assert_eq!(last_batch_representations(&subgraphs, "reviews"), 2);
        assert!(sent > 2, "the first batch sent users and products: {sent}");

        let uncached = router(
            &subgraphs,
            &config.replace("enabled: true", "enabled: false"),
        )
        .build()
        .start()
        .await;
        let without_cache = uncached
            .send_graphql_request(&query(4), None, None)
            .await
            .json_body_string_pretty_stable()
            .await;
        assert_eq!(with_cache, without_cache);

        settle().await;
        // everything cached, reviews isn't called
        let res = cached.send_graphql_request(&query(4), None, None).await;
        assert_eq!(debug_header(&res).as_deref(), Some(HIT));
        assert_eq!(res.json_body_string_pretty_stable().await, without_cache);
        assert_eq!(requests(&subgraphs, "reviews"), 3);
    }

    #[ntex::test]
    async fn batch_and_flatten_share_entries() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = config("  debug_header: true", "");
        let cached = router(&subgraphs, &config).build().start().await;

        // a Flatten to reviews stores the products' reviews
        cached
            .send_graphql_request(r#"{ topProducts { reviews { body } } }"#, None, None)
            .await;
        assert_eq!(requests(&subgraphs, "reviews"), 1);
        let products = last_representations(&subgraphs, "reviews");
        settle().await;

        // the same selection as one alias of a batch hits them, only the users go out
        let query = r#"{ users { reviews { body } } topProducts { reviews { body } } }"#;
        let res = cached.send_graphql_request(query, None, None).await;
        assert_eq!(debug_header(&res).as_deref(), Some(PARTIAL_HIT));
        let with_cache = res.json_body_string_pretty_stable().await;
        assert_eq!(requests(&subgraphs, "reviews"), 2);
        let sent = last_batch_representations(&subgraphs, "reviews");
        assert!(sent > 0, "the users went out");
        settle().await;

        let uncached = router(
            &subgraphs,
            &config.replace("enabled: true", "enabled: false"),
        )
        .build()
        .start()
        .await;
        let without_cache = uncached
            .send_graphql_request(query, None, None)
            .await
            .json_body_string_pretty_stable()
            .await;
        assert_eq!(with_cache, without_cache);
        // the uncached batch sent users and products, the cached one only the users
        let all = last_batch_representations(&subgraphs, "reviews");
        assert_eq!(sent + products, all);
        let reviews_calls = requests(&subgraphs, "reviews");

        // and a Flatten hits what the batch stored
        let res = cached
            .send_graphql_request(r#"{ users { reviews { body } } }"#, None, None)
            .await;
        assert_eq!(debug_header(&res).as_deref(), Some(HIT));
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
        settle().await;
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
        settle().await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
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
        settle().await;
        router
            .send_graphql_request(query, None, directive("no-store"))
            .await;
        assert_eq!(requests(&subgraphs, "products"), 2);

        // written now, then no-cache skips the read
        router.send_graphql_request(query, None, None).await;
        settle().await;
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
        settle().await;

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
    async fn authorization_without_a_scope_isnt_cached() {
        let subgraphs = subgraphs_with("max-age=60").await;
        let config = config(
            "",
            "    request:\n      - propagate:\n          named: authorization",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        let auth = || some_header_map! { http::header::AUTHORIZATION => "Bearer a" };

        let res = router.send_graphql_request(query, None, auth()).await;
        let cache_control = res
            .header("cache-control")
            .map(|v| v.to_str().unwrap().to_string());
        assert_eq!(cache_control.as_deref(), Some("private, max-age=60"));
        settle().await;
        router.send_graphql_request(query, None, auth()).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
    }

    #[ntex::test]
    async fn private_responses_are_cached_per_scope() {
        let subgraphs = subgraphs_with("private, max-age=60").await;
        let config = config(
            "  subgraphs:\n    all:\n      scope:\n        expression: '.request.headers.\"x-user\"'",
            "",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc name } }"#;
        let user =
            |id: &'static str| some_header_map! { ::http::HeaderName::from_static("x-user") => id };

        router.send_graphql_request(query, None, user("a")).await;
        settle().await;
        router.send_graphql_request(query, None, user("a")).await;
        assert_eq!(requests(&subgraphs, "products"), 1);
        // another user doesn't see it
        router.send_graphql_request(query, None, user("b")).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
        // no id: private responses aren't cached
        router.send_graphql_request(query, None, None).await;
        settle().await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 4);
    }

    #[ntex::test]
    async fn disabled_subgraph_isnt_cached() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = config("  subgraphs:\n    products:\n      enabled: false", "");
        let router = router(&subgraphs, &config).build().start().await;
        let query = r#"{ topProducts(first: 2) { upc inStock } }"#;
        router.send_graphql_request(query, None, None).await;
        settle().await;
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
        assert_eq!(requests(&subgraphs, "inventory"), 1);
    }

    #[ntex::test]
    async fn uncached_subgraph_adds_only_its_subgraph_label() {
        let subgraphs = subgraphs_with("public, max-age=60, s-maxage=600").await;
        let config = config(
            "  cdn:\n    cache_tags:\n      enabled: true\n  subgraphs:\n    products:\n      enabled: false",
            "",
        );
        let router = router(&subgraphs, &config).build().start().await;
        let res = router
            .send_graphql_request(r#"{ topProducts(first: 2) { upc inStock } }"#, None, None)
            .await;
        // products' own Cache-Control decides, a purge by `subgraph-products` reaches it
        assert_eq!(
            res.header("cache-control").unwrap().to_str().unwrap(),
            "public, max-age=60, s-maxage=600"
        );
        assert_eq!(
            res.header("cache-tag").unwrap().to_str().unwrap(),
            "subgraph-inventory,subgraph-products,type-inventory-Product"
        );
    }

    #[ntex::test]
    async fn unreachable_redis_counts_as_misses() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = config(
            "  storage:\n    type: redis\n    redis:\n      urls: [\"redis://127.0.0.1:1\"]\n      fetch_timeout: 50ms\n      insert_timeout: 50ms",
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
    }

    /// Needs a Redis 7: `REDIS_URL=redis://localhost:6379 cargo test_e2e response_cache -- --ignored`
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
        settle().await;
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
        settle().await;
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

    /// Needs a Redis 7: `REDIS_URL=redis://localhost:6379 cargo test_e2e response_cache -- --ignored`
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
        settle().await;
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
        settle().await;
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
        settle().await;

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
        settle().await;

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
        settle().await;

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
        let bad = invalidate(
            r#"[{ "kind": "subgraph", "subgraph": "products" }, { "kind": "subgraph", "subgraph": "nope" }]"#,
            Some(key),
        )
        .await
        .unwrap();
        assert_eq!(bad.status(), 400);
        let body: serde_json::Value = bad.json().await.unwrap();
        assert_eq!(body["errors"][0]["index"], 1);
        // nothing was removed by the bad request
        router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 3);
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
        settle().await;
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
    async fn failed_invalidation_hides_the_store_error() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let port = crate::testkit::get_available_port();
        let key = "a-shared-key-that-is-long-enough-1234";
        let config = config(
            &format!(
                "  storage:\n    type: redis\n    redis:\n      urls: [\"redis://127.0.0.1:1\"]\n      invalidate_timeout: 50ms\n  invalidation:\n    enabled: true\n    listen: 127.0.0.1:{port}\n    shared_key: \"{key}\""
            ),
            "",
        );
        let _router = router(&subgraphs, &config).build().start().await;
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

    #[ntex::test]
    async fn fallback_ttl_reaches_the_client_on_the_miss() {
        let subgraphs = subgraphs_with("public").await;
        let config = config(
            "  subgraphs:\n    all:\n      fallback_ttl: 60s\n  cdn:\n    cache_tags:\n      enabled: true",
            "",
        );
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
        settle().await;
        let hit = router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert!(header(&hit, "cache-control")
            .unwrap()
            .starts_with("public, max-age="));
        assert!(header(&miss, "cache-tag").is_some());
        assert_eq!(header(&miss, "cache-tag"), header(&hit, "cache-tag"));
    }

    #[ntex::test]
    async fn cache_tags_reach_the_cdn_when_the_client_sent_no_store() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|_| {
                Some(ResponseLike::new(
                    StatusCode::OK,
                    Some(r#"{"data":{"topProducts":[{"upc":"1"},{"upc":"2"}]}}"#.to_string()),
                    some_header_map! {
                        http::header::CACHE_CONTROL => "public, max-age=60",
                        http::header::CONTENT_TYPE => "application/json"
                    },
                ))
            })
            .build()
            .start()
            .await;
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
        settle().await;
        let hit = router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
        assert_eq!(tags(&hit), expected);
    }

    #[ntex::test]
    async fn unbuilt_cache_tags_keep_the_response_from_the_cdn() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|_| {
                Some(ResponseLike::new(
                    StatusCode::OK,
                    Some(r#"{"data":{"topProducts":[{"upc":"1"}]}}"#.to_string()),
                    some_header_map! {
                        http::header::CACHE_CONTROL => "public, max-age=60",
                        http::header::CONTENT_TYPE => "application/json"
                    },
                ))
            })
            .build()
            .start()
            .await;
        let config = config("  cdn:\n    cache_tags:\n      enabled: true", "").replace(
            "path: supergraph.graphql",
            "path: supergraph-cache-tag.graphql",
        );
        let router = router(&subgraphs, &config).build().start().await;
        // `first` is null, so `top-products-{$args.first}` can't be built
        let query = r#"query ($first: Int) { topProducts(first: $first) { upc } }"#;
        let variables = || Some(sonic_rs::json!({ "first": null }));
        let res = router.send_graphql_request(query, variables(), None).await;
        // a purge by the missing tag couldn't reach a CDN copy, so there's none
        assert!(res.header("cache-tag").is_none());
        assert_eq!(
            res.header("cache-control").unwrap().to_str().unwrap(),
            "private, max-age=60"
        );
        // and the router doesn't store it either
        settle().await;
        router.send_graphql_request(query, variables(), None).await;
        assert_eq!(requests(&subgraphs, "products"), 2);
    }

    #[ntex::test]
    async fn cdn_headers_are_the_same_on_hits_and_misses() {
        let subgraphs = subgraphs_with("public, max-age=60").await;
        let config = config(
            "  cdn:\n    vary: [Accept-Language]\n    cache_tags:\n      enabled: true\n      cdn: cloudflare",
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
        settle().await;
        let hit = router.send_graphql_request(query, None, None).await;
        assert_eq!(requests(&subgraphs, "products"), 1);
        assert_eq!(header(&hit, "cache-tag").as_deref(), Some(expected));
        assert!(header(&hit, "vary").unwrap().starts_with("accept-language"));
    }

    #[ntex::test]
    async fn no_cache_tag_header_on_private_responses() {
        let subgraphs = subgraphs_with("private, max-age=60").await;
        let config = config("  cdn:\n    cache_tags:\n      enabled: true", "");
        let router = router(&subgraphs, &config).build().start().await;
        let res = router
            .send_graphql_request(r#"{ topProducts(first: 2) { upc } }"#, None, None)
            .await;
        assert!(res.header("cache-tag").is_none());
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
  debug_header: true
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
        assert_eq!(debug_header(&res).as_deref(), Some(MISS));
        assert_eq!(
            json(res).await,
            serde_json::json!({ "data": { "users": amounts(&users), "secondUsers": amounts(&second) } })
        );
        assert_eq!(subgraph.entity_requests(), 1);
        assert_eq!(subgraph.last_representations().len(), 4);
        settle().await;

        let res = router.send_graphql_request(query, None, None).await;
        assert_eq!(debug_header(&res).as_deref(), Some(HIT));
        assert_eq!(subgraph.entity_requests(), 1);
        settle().await;

        // another root fetch brings a user with a new currency: only its entity goes out
        let query = "{ users { txs { amount } } secondUsers { id txs { amount } } }";
        let res = router.send_graphql_request(query, None, None).await;
        assert_eq!(debug_header(&res).as_deref(), Some(PARTIAL_HIT));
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
        settle().await;

        // only the failed entity goes out again
        let res = router.send_graphql_request(query, None, None).await;
        assert_eq!(debug_header(&res).as_deref(), Some(PARTIAL_HIT));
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
  debug_header: true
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
        assert_eq!(debug_header(&res).as_deref(), Some(PARTIAL_HIT));
        assert_eq!(
            sent.lock().unwrap().last().unwrap(),
            &vec!["Movie".to_string()]
        );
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
        for round in 0..2 {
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
                            "{case}, round {round}: {value} got {name}'s data from `{query}`"
                        );
                    }
                    settle().await;
                }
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
                "cookie, scoped by it",
                "max-age=60",
                scope(".request.headers.cookie"),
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
        settle().await;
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
