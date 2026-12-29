#[cfg(test)]
mod embedded_router_e2e_tests {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use hive_router::{
        async_trait,
        background_tasks::{BackgroundTask, CancellationToken},
        config::parse_yaml_config,
        error::RouterInitError,
        http::StatusCode,
        ntex::http::{
            header::{HeaderName, HeaderValue},
            HeaderMap,
        },
        plugins::{
            hooks::{
                on_execute::{OnExecuteStartHookPayload, OnExecuteStartHookResult},
                on_graphql_params::{
                    OnGraphQLParamsStartHookPayload, OnGraphQLParamsStartHookResult,
                },
                on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
                on_subgraph_execute::{
                    OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
                },
                on_supergraph_load::{Supergraph, SupergraphOptions},
            },
            plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload},
            registry::PluginRegistryError,
        },
        telemetry::traces::is_level_enabled,
        tracing::{self, instrument::WithSubscriber, Instrument, Level},
        ExecuteError, ExecutionRequest, GraphQLError, PluginRegistry, Router, RouterBuildError,
    };
    use tracing_subscriber::layer::SubscriberExt;

    use crate::testkit::{
        supergraph_temp_file_with_subgraphs, TestSubgraphs, DEFAULT_SUBGRAPH_ORIGIN,
    };
    use serde::Deserialize;
    use sonic_rs::JsonValueTrait;

    /// A builder for a router in a process that has a crypto provider, as an application
    /// installs one before it builds the router.
    fn router_builder(config: hive_router::config::HiveRouterConfig) -> hive_router::RouterBuilder {
        static CRYPTO_PROVIDER: std::sync::Once = std::sync::Once::new();
        CRYPTO_PROVIDER.call_once(hive_router::init_rustls_crypto_provider);
        Router::builder(config)
    }

    /// What the probe plugins did, as `"{name}:{event}"`. Each test uses its own name.
    static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record(name: &str, event: &str) {
        EVENTS.lock().unwrap().push(format!("{name}:{event}"));
    }

    fn happened(name: &str, event: &str) -> bool {
        let expected = format!("{name}:{event}");
        EVENTS.lock().unwrap().contains(&expected)
    }

    async fn wait_for(name: &str, event: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !happened(name, event) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {name}:{event}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[derive(Deserialize)]
    struct ProbeConfig {
        name: String,
        /// See [`NtexSpawningTask::run`]. In milliseconds.
        #[serde(default)]
        holds_the_thread_ms: u64,
        /// The same, while the router starts: in the plugin's init.
        #[serde(default)]
        holds_the_start_ms: u64,
    }

    /// A timer of the application's runtime for the router thread to poll, later in the turn
    /// it's in. It panics when that runtime's timers are gone by then.
    fn poll_a_timer_later_in_this_turn() {
        let never = Duration::from_secs(3600);
        drop(ntex::rt::spawn(tokio::time::sleep(never)));
    }

    /// Registers a background task that spawns on ntex, and records its shutdown. For each
    /// operation, records whether its `on_execute` end hook ran before or after that shutdown.
    struct ProbePlugin {
        name: String,
    }

    struct NtexSpawningTask {
        name: String,
        holds_the_thread: Duration,
    }

    #[async_trait]
    impl BackgroundTask for NtexSpawningTask {
        fn id(&self) -> &str {
            "embedded_probe"
        }

        async fn run(&self, token: CancellationToken) {
            // needs the ntex runtime the router thread provides, and panics without it
            let name = self.name.clone();
            drop(ntex::rt::spawn(async move { record(&name, "ntex_spawn") }));
            if !self.holds_the_thread.is_zero() {
                // A turn of the router thread that's still running when the test stops the
                // runtime, with a timer of that runtime left to poll in it.
                poll_a_timer_later_in_this_turn();
                record(&self.name, "holds_the_thread");
                std::thread::sleep(self.holds_the_thread);
                record(&self.name, "held_the_thread");
            }
            token.cancelled().await;
        }
    }

    impl Drop for ProbePlugin {
        fn drop(&mut self) {
            record(&self.name, "dropped");
        }
    }

    #[async_trait]
    impl RouterPlugin for ProbePlugin {
        type Config = ProbeConfig;

        fn plugin_name() -> &'static str {
            "embedded_probe"
        }

        fn on_plugin_init(mut payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            let config = payload.config()?;
            if config.holds_the_start_ms > 0 {
                poll_a_timer_later_in_this_turn();
                record(&config.name, "holds_the_start");
                std::thread::sleep(Duration::from_millis(config.holds_the_start_ms));
            }
            payload.register_background_task(NtexSpawningTask {
                name: config.name.clone(),
                holds_the_thread: Duration::from_millis(config.holds_the_thread_ms),
            });
            payload.initialize_plugin(Self { name: config.name })
        }

        async fn on_execute<'exec>(
            &'exec self,
            payload: OnExecuteStartHookPayload<'exec>,
        ) -> OnExecuteStartHookResult<'exec> {
            let name = self.name.clone();
            // runs once the subgraphs have answered
            payload.on_end(move |payload| {
                let event = if happened(&name, "shutdown") {
                    "hook_after_shutdown"
                } else {
                    "hook_before_shutdown"
                };
                record(&name, event);
                payload.proceed()
            })
        }

        async fn on_shutdown<'exec>(&'exec self) {
            record(&self.name, "shutdown");
        }
    }

    fn config_with_probe(name: &str) -> hive_router::config::HiveRouterConfig {
        config_with_probe_options(name, "")
    }

    /// `options`: more of the probe plugin's config, as YAML keys.
    fn config_with_probe_options(
        name: &str,
        options: &str,
    ) -> hive_router::config::HiveRouterConfig {
        let supergraph =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
        parse_yaml_config(format!(
            r#"
            supergraph:
              source: file
              path: {}
            plugins:
              embedded_probe:
                enabled: true
                config:
                  name: {name}
                  {options}
            "#,
            supergraph.display()
        ))
        .expect("valid config")
    }

    fn probe_plugins() -> PluginRegistry {
        PluginRegistry::new().register::<ProbePlugin>()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn starts_and_shuts_down_on_a_multi_thread_runtime() {
        let name = "starts_and_shuts_down";
        let router = router_builder(config_with_probe(name))
            .plugins(probe_plugins())
            .build()
            .await
            .expect("router starts");

        // a plugin's background task can spawn on ntex
        wait_for(name, "ntex_spawn").await;
        assert!(!happened(name, "shutdown"));

        router.shutdown().await;
        // `shutdown` returns after the plugins' `on_shutdown`
        assert!(happened(name, "shutdown"));

        // shutting down again, from any clone, returns right away
        router.clone().shutdown().await;
    }

    #[tokio::test]
    async fn starts_and_shuts_down_on_a_current_thread_runtime() {
        let name = "current_thread";
        let router = router_builder(config_with_probe(name))
            .plugins(probe_plugins())
            .build()
            .await
            .expect("router starts");

        wait_for(name, "ntex_spawn").await;
        router.shutdown().await;
        assert!(happened(name, "shutdown"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stops_when_the_last_clone_is_dropped() {
        let name = "stops_when_dropped";
        let router = router_builder(config_with_probe(name))
            .plugins(probe_plugins())
            .build()
            .await
            .expect("router starts");
        wait_for(name, "ntex_spawn").await;

        let clone = router.clone();
        drop(router);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!happened(name, "shutdown"), "a clone is still alive");

        drop(clone);
        wait_for(name, "shutdown").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requires_a_crypto_provider() {
        // each test runs in a process of its own, so nothing installed one here. That doesn't
        // hold when the tests share a process, and one of the others got to it first
        if rustls::crypto::CryptoProvider::get_default().is_some() {
            return;
        }

        let result = Router::builder(config_with_probe("requires_a_crypto_provider"))
            .build()
            .await;
        assert!(
            matches!(result, Err(RouterBuildError::NoCryptoProvider)),
            "unexpected result: {:?}",
            result.err()
        );
        // the application's to pick, so the router didn't
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_with_the_crypto_provider_the_application_installed() {
        // `ring`, in place of the AWS-LC that `init_rustls_crypto_provider` installs. As in
        // `requires_a_crypto_provider`, this needs a process of its own
        if rustls::crypto::CryptoProvider::get_default().is_some() {
            return;
        }
        rustls::crypto::ring::default_provider()
            .install_default()
            .expect("no provider is installed yet");

        let (subgraphs, key_pair) = crate::testkit::generate_tls_subgraph().await;
        let (config, _supergraph) = config_with_subgraphs(
            &subgraphs,
            &format!(
                "traffic_shaping:\n  subgraphs:\n    accounts:\n      tls:\n        cert_file: \"{}\"\n",
                key_pair.cert_file_path
            ),
        );
        let router = Router::builder(config)
            .build()
            .await
            .expect("router starts");
        wait_until_ready(&router).await;

        // over TLS, to the subgraph
        let response = router
            .execute(
                ExecutionRequest::new("query User($id: ID!) { user(id: $id) { name } }")
                    .variable("id", "1"),
            )
            .await
            .expect("executes");

        insta::assert_snapshot!(format!("{} {}", response.status, body(&response)), @r#"200 OK {"data":{"user":{"name":"Uri Goldshtein"}}}"#);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn frees_what_it_holds_when_it_is_gone() {
        let name = "frees_what_it_holds";
        let otlp_collector = crate::testkit::otel::OtlpCollector::start()
            .await
            .expect("Failed to start OTLP collector");
        let subgraphs = TestSubgraphs::builder().build().start().await;
        // with metrics on, the router's gauges read its caches for as long as the meter lives
        let (router, _supergraph) = router_with_probe(
            name,
            &subgraphs,
            &format!(
                "telemetry:\n  metrics:\n    exporters:\n      - kind: otlp\n        endpoint: {}\n        protocol: http\n        interval: 30ms\n        max_export_timeout: 2s\n",
                otlp_collector.http_metrics_endpoint()
            ),
        )
        .await;
        let response = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK);

        router.shutdown().await;
        drop(router);

        // the plugins go with the router's state
        wait_for(name, "dropped").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn returns_startup_errors() {
        // the config enables a plugin the registry doesn't have
        let result = router_builder(config_with_probe("returns_startup_errors"))
            .build()
            .await;

        assert!(
            matches!(
                result,
                Err(RouterBuildError::Init(RouterInitError::PluginRegistryError(
                    PluginRegistryError::MissingInRegistry(ref plugin)
                ))) if plugin == "embedded_probe"
            ),
            "unexpected result: {:?}",
            result.err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exports_metrics_without_global_providers() {
        let otlp_collector = crate::testkit::otel::OtlpCollector::start()
            .await
            .expect("Failed to start OTLP collector");
        let supergraph =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
        let config = parse_yaml_config(format!(
            r#"
            supergraph:
              source: file
              path: {}
            telemetry:
              metrics:
                exporters:
                  - kind: otlp
                    endpoint: {}
                    protocol: http
                    interval: 30ms
                    max_export_timeout: 2s
            "#,
            supergraph.display(),
            otlp_collector.http_metrics_endpoint()
        ))
        .expect("valid config");

        let router = router_builder(config).build().await.expect("router starts");
        tokio::time::sleep(Duration::from_millis(500)).await;

        let metrics = otlp_collector.metrics_view().await;
        let no_attrs: [(&str, &str); 0] = [];
        assert!(
            metrics.has_gauge(
                hive_router::telemetry::metrics::catalog::names::PARSE_CACHE_SIZE,
                &no_attrs
            ),
            "expected the router's cache size gauges to be exported"
        );

        router.shutdown().await;
    }

    #[test]
    fn requires_a_tokio_runtime() {
        let result = futures::executor::block_on(
            router_builder(config_with_probe("requires_a_tokio_runtime"))
                .plugins(probe_plugins())
                .build(),
        );

        assert!(matches!(result, Err(RouterBuildError::NoTokioRuntime)));
    }

    /// The panics of router threads. One fails no test by itself: it stays on its thread.
    static ROUTER_THREAD_PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record_router_thread_panics() {
        static HOOK: std::sync::Once = std::sync::Once::new();
        HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if std::thread::current().name() == Some("hive-router") {
                    ROUTER_THREAD_PANICS.lock().unwrap().push(info.to_string());
                }
                previous(info);
            }));
        });
    }

    fn assert_no_router_thread_panicked() {
        let panics = ROUTER_THREAD_PANICS.lock().unwrap().join("\n");
        assert_eq!(panics, "", "the router thread panicked");
    }

    fn wait_for_blocking(name: &str, event: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !happened(name, event) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {name}:{event}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn multi_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    }

    fn current_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// The router isn't ready and runs nothing anymore, also from a runtime that's alive.
    fn assert_shut_down(router: &Router) {
        assert!(!router.is_ready());
        let result = current_thread_runtime()
            .block_on(router.execute(ExecutionRequest::new("{ __typename }")));
        assert!(
            matches!(result, Err(ExecuteError::ShutDown)),
            "the operation ran: {:?}",
            result.map(|response| response.status)
        );
    }

    /// Stops an application's runtime with a router in it, as when `main` returns without a
    /// call to `Router::shutdown`, once the probe plugin has recorded `started`.
    ///
    /// `keep_the_router`: the `Router` outlives the runtime. Otherwise it's dropped right
    /// before, so the runtime stops while the router thread shuts the router down.
    fn stops_quietly_with_its_runtime(
        runtime: tokio::runtime::Runtime,
        config: hive_router::config::HiveRouterConfig,
        name: &str,
        started: &str,
        keep_the_router: bool,
    ) {
        record_router_thread_panics();
        let router = runtime.block_on(async {
            let router = router_builder(config)
                .plugins(probe_plugins())
                .build()
                .await
                .expect("router starts");
            wait_for(name, started).await;
            router
        });

        let router = keep_the_router.then_some(router);
        drop(runtime);

        if let Some(router) = router {
            // the router thread went with the runtime, without the graceful shutdown
            assert!(!happened(name, "shutdown"));
            // and the router went with its thread
            assert_shut_down(&router);
            drop(router);
        }
        // nothing holds the router's state anymore: its thread is gone
        wait_for_blocking(name, "dropped");
        assert_no_router_thread_panicked();
    }

    #[test]
    fn stops_quietly_when_a_multi_thread_runtime_stops_under_it() {
        let name = "runtime_stops_multi_thread";
        stops_quietly_with_its_runtime(
            multi_thread_runtime(),
            config_with_probe(name),
            name,
            "ntex_spawn",
            true,
        );
    }

    #[test]
    fn stops_quietly_when_a_current_thread_runtime_stops_under_it() {
        let name = "runtime_stops_current_thread";
        stops_quietly_with_its_runtime(
            current_thread_runtime(),
            config_with_probe(name),
            name,
            "ntex_spawn",
            true,
        );
    }

    #[test]
    fn stops_quietly_when_the_runtime_stops_right_after_the_router_is_dropped() {
        let name = "runtime_stops_after_drop";
        stops_quietly_with_its_runtime(
            multi_thread_runtime(),
            config_with_probe(name),
            name,
            "ntex_spawn",
            false,
        );
    }

    // The router thread is in the middle of a turn when the runtime stops, and polls a timer
    // of that runtime later in the same turn: the runtime's shutdown has to wait for it.
    #[test]
    fn stops_quietly_when_the_runtime_stops_while_the_router_thread_is_busy() {
        let name = "runtime_stops_busy_thread";
        stops_quietly_with_its_runtime(
            multi_thread_runtime(),
            config_with_probe_options(name, "holds_the_thread_ms: 500"),
            name,
            "holds_the_thread",
            true,
        );
    }

    // The runtime's shutdown waits for a busy router thread for `http.shutdown_timeout`, and
    // this one is busy for longer.
    #[test]
    fn its_runtime_stops_without_a_router_thread_that_stays_busy() {
        let name = "runtime_stops_past_the_timeout";
        record_router_thread_panics();
        let mut config = config_with_probe_options(name, "holds_the_thread_ms: 3000");
        config.http.shutdown_timeout = Duration::from_millis(500);
        // ready from the start, so only the runtime's stop makes it not ready
        config.supergraph = hive_router::config::supergraph::SupergraphSource::Plugin;
        let runtime = multi_thread_runtime();
        let router = runtime.block_on(async {
            let router = router_builder(config)
                .plugins(probe_plugins())
                .build()
                .await
                .expect("router starts");
            wait_for(name, "holds_the_thread").await;
            router
        });
        assert!(router.is_ready());

        let stopping = Instant::now();
        drop(runtime);
        let waited = stopping.elapsed();

        // the runtime is gone, and the router thread is still at it
        assert!(
            !happened(name, "held_the_thread"),
            "the runtime waited for the router thread, for {waited:?}"
        );
        // the router is shut down all the same, ahead of its thread
        assert_shut_down(&router);
        drop(router);

        // The thread ends when it's done. It gets back to its tasks after the runtime's timers
        // are gone, so it may end with the panic the wait is there to prevent, and no other.
        // The panics are recorded per process: each test runs in a process of its own, or
        // these would fail the tests that expect none.
        wait_for_blocking(name, "dropped");
        for panic in ROUTER_THREAD_PANICS.lock().unwrap().iter() {
            assert!(
                panic.contains("it is being shutdown"),
                "the router thread panicked: {panic}"
            );
        }
    }

    /// Two routers on one runtime, each in the middle of a turn when the runtime stops. They've
    /// no supergraph to load, so the turn is as long as the probe holds it.
    fn two_routers_stop_quietly_with_their_runtime(runtime: tokio::runtime::Runtime, name: &str) {
        record_router_thread_panics();
        let names = [format!("{name}_a"), format!("{name}_b")];
        let routers = runtime.block_on(async {
            let mut routers = Vec::new();
            for name in &names {
                let mut config = config_with_probe_options(name, "holds_the_thread_ms: 500");
                config.supergraph = hive_router::config::supergraph::SupergraphSource::Plugin;
                let router = router_builder(config)
                    .plugins(probe_plugins())
                    .build()
                    .await
                    .expect("router starts");
                wait_for(name, "holds_the_thread").await;
                routers.push(router);
            }
            routers
        });

        drop(runtime);

        for router in &routers {
            assert_shut_down(router);
        }
        drop(routers);
        for name in &names {
            wait_for_blocking(name, "dropped");
        }
        assert_no_router_thread_panicked();
    }

    #[test]
    fn two_routers_stop_quietly_when_their_multi_thread_runtime_stops() {
        two_routers_stop_quietly_with_their_runtime(multi_thread_runtime(), "two_routers_mt");
    }

    #[test]
    fn two_routers_stop_quietly_when_their_current_thread_runtime_stops() {
        two_routers_stop_quietly_with_their_runtime(current_thread_runtime(), "two_routers_ct");
    }

    // `build` is still waiting for the router to start, and the router thread is in the middle
    // of starting it.
    #[test]
    fn stops_quietly_when_the_runtime_stops_while_the_router_starts() {
        let name = "runtime_stops_during_build";
        record_router_thread_panics();
        let runtime = multi_thread_runtime();
        let building = runtime.spawn(
            router_builder(config_with_probe_options(name, "holds_the_start_ms: 500"))
                .plugins(probe_plugins())
                .build(),
        );
        wait_for_blocking(name, "holds_the_start");
        assert!(!building.is_finished());

        drop(runtime);

        // `build` went with the runtime, and returned no router
        let built = current_thread_runtime().block_on(building);
        assert!(built.is_err_and(|err| err.is_cancelled()));
        // the router thread stopped starting the router, and let go of what it had so far
        wait_for_blocking(name, "dropped");
        assert_no_router_thread_panicked();
    }

    // The other tests stop the runtime while the supergraph loads. Here the router is ready and
    // serving, and a clone of it outlives the runtime.
    #[test]
    fn is_shut_down_once_its_runtime_stopped() {
        let name = "shut_down_with_its_runtime";
        let runtime = multi_thread_runtime();
        let router = runtime.block_on(async {
            let router = router_builder(config_with_probe(name))
                .plugins(probe_plugins())
                .build()
                .await
                .expect("router starts");
            wait_until_ready(&router).await;
            let response = router
                .execute(ExecutionRequest::new("{ __typename }"))
                .await
                .expect("executes");
            assert_eq!(response.status, StatusCode::OK);
            router
        });
        let clone = router.clone();
        assert!(clone.is_ready());

        drop(runtime);

        assert_shut_down(&router);
        assert_shut_down(&clone);
        // nothing is left to stop
        current_thread_runtime().block_on(router.shutdown());
        assert!(!happened(name, "shutdown"));
    }

    /// Ends an operation from `on_graphql_params` when the request has an `x-block` header.
    struct BlockPlugin;

    #[async_trait]
    impl RouterPlugin for BlockPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "embedded_block"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin(Self)
        }

        async fn on_graphql_params<'exec>(
            &'exec self,
            payload: OnGraphQLParamsStartHookPayload<'exec>,
        ) -> OnGraphQLParamsStartHookResult<'exec> {
            if payload.router_http_request.headers.contains_key("x-block") {
                return payload.end_with_graphql_error(
                    GraphQLError::from_message_and_code("blocked by a plugin", "BLOCKED"),
                    StatusCode::FORBIDDEN,
                );
            }
            payload.proceed()
        }
    }

    /// Tells each subgraph which tenant an operation is for. `on_subgraph_execute` reads the
    /// `x-tenant` header passed with the operation, and sends `x-tenant-subgraph`.
    struct TenantPlugin;

    #[async_trait]
    impl RouterPlugin for TenantPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "embedded_tenant"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin(Self)
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            let tenant = payload
                .router_http_request
                .headers
                .get("x-tenant")
                .and_then(|value| value.to_str().ok());
            if let Some(tenant) = tenant {
                let value = format!("{tenant}/{}", payload.subgraph_name);
                payload.execution_request.headers.insert(
                    "x-tenant-subgraph",
                    hive_router::http::HeaderValue::from_str(&value).expect("valid header value"),
                );
            }
            payload.proceed()
        }
    }

    /// A router config whose supergraph points at `subgraphs`. The returned path must outlive
    /// the router.
    fn config_with_subgraphs(
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        extra: &str,
    ) -> (hive_router::config::HiveRouterConfig, tempfile::TempPath) {
        config_with_supergraph("supergraph.graphql", subgraphs, extra)
    }

    /// As [`config_with_subgraphs`], for another of this crate's supergraphs.
    fn config_with_supergraph(
        supergraph_file: &str,
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        extra: &str,
    ) -> (hive_router::config::HiveRouterConfig, tempfile::TempPath) {
        let supergraph = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(supergraph_file);
        let supergraph = supergraph_temp_file_with_subgraphs(
            supergraph.to_str().unwrap(),
            &subgraphs.url(),
            &[DEFAULT_SUBGRAPH_ORIGIN],
        );
        let config = parse_yaml_config(format!(
            "supergraph:\n  source: file\n  path: {}\n{extra}",
            supergraph.display()
        ))
        .expect("valid config");
        (config, supergraph)
    }

    async fn router_with_subgraphs(
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        extra: &str,
    ) -> (Router, tempfile::TempPath) {
        let (config, supergraph) = config_with_subgraphs(subgraphs, extra);
        // each one runs only where the config turns it on
        let router = router_builder(config)
            .plugins(
                PluginRegistry::new()
                    .register::<BlockPlugin>()
                    .register::<TenantPlugin>(),
            )
            .build()
            .await
            .expect("router starts");
        wait_until_ready(&router).await;
        (router, supergraph)
    }

    /// The supergraph loads in the background, after `build` returns. Building it takes a few
    /// seconds in a debug build, and longer on a busy machine.
    async fn wait_until_ready(router: &Router) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !router.is_ready() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the supergraph"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A router with the probe plugin, whose supergraph points at `subgraphs`.
    async fn router_with_probe(
        name: &str,
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        extra: &str,
    ) -> (Router, tempfile::TempPath) {
        let (config, supergraph) = config_with_subgraphs(
            subgraphs,
            &format!(
                "plugins:\n  embedded_probe:\n    enabled: true\n    config:\n      name: {name}\n{extra}"
            ),
        );
        let router = router_builder(config)
            .plugins(probe_plugins())
            .build()
            .await
            .expect("router starts");
        wait_until_ready(&router).await;
        (router, supergraph)
    }

    fn body(response: &hive_router::ExecutionResponse) -> &str {
        std::str::from_utf8(&response.body).expect("utf-8 body")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn executes_an_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        let response = router
            .execute(
                ExecutionRequest::new("query User($id: ID!) { user(id: $id) { id name } }")
                    .operation_name("User")
                    .variable("id", "1"),
            )
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(
            response
                .headers
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("application/graphql-response+json")
        );
        insta::assert_snapshot!(body(&response), @r#"{"data":{"user":{"id":"1","name":"Uri Goldshtein"}}}"#);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn executes_connectors_with_request_context() {
        let mut upstream = mockito::Server::new_async().await;
        let plain = upstream
            .mock("GET", "/plain/42")
            .with_body(r#""rest""#)
            .create_async()
            .await;
        let mut coprocessor = crate::testkit::coprocessor::TestCoprocessor::new().await;
        let stage = coprocessor
            .mock_stage("graphql.request")
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"version":1,"control":"continue","context":{"tenant.info":{"id":"eu"}}}"#,
            )
            .create_async()
            .await;
        let supergraph = supergraph_temp_file_with_subgraphs(
            "../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql",
            &upstream.url(),
            &[DEFAULT_SUBGRAPH_ORIGIN],
        );
        let config = parse_yaml_config(format!(
            r#"supergraph:
  source: file
  path: {}
coprocessor:
  url: http://{}/coprocessor
  protocol: http1
  stages:
    graphql:
      request:
        include: {{ headers: true }}
{}"#,
            supergraph.display(),
            coprocessor.host_with_port(),
            websocket_execution(&[]),
        ))
        .expect("valid config");
        let router = router_builder(config).build().await.expect("router starts");
        wait_until_ready(&router).await;

        let response = router
            .execute(ExecutionRequest::new(r#"{ plain(id: "42") contextInput }"#))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::OK);
        insta::assert_snapshot!(body(&response), @r#"{"data":{"plain":"rest","contextInput":"{\"tenant\":{\"id\":\"eu\"}}"}}"#);
        plain.assert_async().await;
        stage.assert_async().await;
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_concurrently_on_tokio_tasks() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        // `execute` is `Send`, so it can run on any worker thread
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let router = router.clone();
                tokio::spawn(async move {
                    router
                        .execute(ExecutionRequest::new("{ users { id } }"))
                        .await
                        .expect("executes")
                        .status
                })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap(), StatusCode::OK);
        }
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn returns_validation_errors_as_a_response() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        let response = router
            .execute(ExecutionRequest::new("{ nope }"))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        insta::assert_snapshot!(body(&response), @r#"{"errors":[{"message":"Cannot query field \"nope\" on type \"Query\".","locations":[{"line":1,"column":3}],"extensions":{"code":"FieldsOnCorrectType"}}]}"#);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn propagates_the_passed_headers() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(
            &subgraphs,
            "headers:\n  all:\n    request:\n      - propagate:\n          named: x-context\n",
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-context"),
            HeaderValue::from_static("my-context-value"),
        );
        let response = router
            .execute(ExecutionRequest::new("{ users { id } }").headers(headers))
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK);

        let requests = subgraphs
            .get_requests_log("accounts")
            .expect("accounts was called");
        assert_eq!(
            requests[0]
                .headers
                .get("x-context")
                .and_then(|value| value.to_str().ok()),
            Some("my-context-value")
        );
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugins_read_the_passed_headers_in_on_subgraph_execute() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(
            &subgraphs,
            "plugins:\n  embedded_tenant:\n    enabled: true\n",
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-tenant"),
            HeaderValue::from_static("acme"),
        );
        let response = router
            .execute(
                ExecutionRequest::new(
                    "{ topProducts(first: 1) { name reviews { author { name } } } }",
                )
                .headers(headers),
            )
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK);

        for subgraph in ["products", "reviews", "accounts"] {
            let requests = subgraphs
                .get_requests_log(subgraph)
                .unwrap_or_else(|| panic!("{subgraph} was called"));
            let sent = |name: &str| {
                requests[0]
                    .headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
            };
            assert_eq!(
                sent("x-tenant-subgraph"),
                Some(format!("acme/{subgraph}").as_str())
            );
            // no header rule passes it on, so only the plugin read it
            assert_eq!(sent("x-tenant"), None);
        }
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn evaluates_override_labels_against_the_passed_headers() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        // in this supergraph `User.username` moves from accounts to reviews while the label
        // is on, and the two subgraphs answer differently
        let (config, _supergraph) = config_with_supergraph(
            "supergraph-override.graphql",
            &subgraphs,
            "override_labels:\n  username_in_reviews:\n    expression: '.request.headers.\"x-username-in-reviews\" == \"true\"'\n",
        );
        let router = router_builder(config).build().await.expect("router starts");
        wait_until_ready(&router).await;
        let username = || {
            ExecutionRequest::new("query User($id: ID!) { user(id: $id) { username } }")
                .variable("id", "1")
        };

        let label_off = router.execute(username()).await.expect("executes");
        insta::assert_snapshot!(body(&label_off), @r#"{"data":{"user":{"username":"urigo"}}}"#);
        assert!(subgraphs.get_requests_log("reviews").is_none());

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-username-in-reviews"),
            HeaderValue::from_static("true"),
        );
        let label_on = router
            .execute(username().headers(headers))
            .await
            .expect("executes");
        insta::assert_snapshot!(body(&label_on), @r#"{"data":{"user":{"username":"user"}}}"#);
        assert!(subgraphs.get_requests_log("reviews").is_some());

        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reports_usage_with_the_client_of_the_passed_headers() {
        let usage = crate::telemetry::usage_reporting::MockUsageEndpoint::start();
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(
            &subgraphs,
            &format!(
                "telemetry:\n  hive:\n    token: test-token\n    usage_reporting:\n      enabled: true\n      endpoint: {}\n      buffer_size: 1\n      flush_interval: 100ms\n",
                usage.address
            ),
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("graphql-client-name"),
            HeaderValue::from_static("mobile-app"),
        );
        headers.insert(
            HeaderName::from_static("graphql-client-version"),
            HeaderValue::from_static("1.4.0"),
        );
        let named = router
            .execute(ExecutionRequest::new("{ users { id } }").headers(headers))
            .await
            .expect("executes");
        assert_eq!(named.status, StatusCode::OK);
        // one operation fills the buffer, so each gets a report of its own
        usage.wait_for_reports(1).await;

        let unnamed = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");
        assert_eq!(unnamed.status, StatusCode::OK);
        usage.wait_for_reports(2).await;

        let reports = usage.reports().await;
        for report in &reports[..2] {
            let operations = report["operations"].as_array().expect("operations");
            assert_eq!(operations.len(), 1, "unexpected report: {report}");
        }
        assert_eq!(
            reports[0]["operations"][0]["metadata"]["client"],
            serde_json::json!({ "name": "mobile-app", "version": "1.4.0" }),
            "unexpected report: {}",
            reports[0]
        );
        assert!(
            reports[1]["operations"][0]["metadata"].is_null(),
            "unexpected report: {}",
            reports[1]
        );
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn returns_a_plugin_early_response() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(
            &subgraphs,
            "plugins:\n  embedded_block:\n    enabled: true\n",
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-block"),
            HeaderValue::from_static("1"),
        );
        let response = router
            .execute(ExecutionRequest::new("{ users { id } }").headers(headers))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::FORBIDDEN);
        // the plugin's error serializes its keys in no fixed order
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response.body).unwrap(),
            serde_json::json!({
                "errors": [{ "message": "blocked by a plugin", "extensions": { "code": "BLOCKED" } }]
            })
        );
        assert!(
            subgraphs.get_requests_log("accounts").is_none(),
            "the plugin ended the operation before execution"
        );
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn times_out_with_the_router_request_timeout() {
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_secs(5))
            .build()
            .start()
            .await;
        let (router, _supergraph) = router_with_subgraphs(
            &subgraphs,
            "traffic_shaping:\n  router:\n    request_timeout: 500ms\n",
        )
        .await;

        let response = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::GATEWAY_TIMEOUT);
        insta::assert_snapshot!(body(&response), @r#"{"errors":[{"message":"Request timed out","extensions":{"code":"GATEWAY_TIMEOUT"}}]}"#);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_subscriptions() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        let response = router
            .execute(ExecutionRequest::new("subscription { reviewAdded { id } }"))
            .await
            .expect("executes");

        insta::assert_snapshot!(format!("{} {}", response.status, body(&response)), @r#"415 Unsupported Media Type {"errors":[{"message":"Subscriptions are not supported","extensions":{"code":"SUBSCRIPTIONS_NOT_SUPPORTED"}}]}"#);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_deferred_operations() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) =
            router_with_subgraphs(&subgraphs, "defer:\n  enabled: true\n").await;

        // an in-process response is a single one, so there's nowhere for the parts to go
        let response = router
            .execute(ExecutionRequest::new("{ me { id ... @defer { name } } }"))
            .await
            .expect("executes");

        insta::assert_snapshot!(format!("{} {}", response.status, body(&response)), @r#"406 Not Acceptable {"errors":[{"message":"The operation uses @defer, but the client doesn't accept an incremental response. Accept multipart/mixed or text/event-stream.","extensions":{"code":"DEFER_TRANSPORT_NOT_SUPPORTED"}}]}"#);
        assert!(
            subgraphs.get_requests_log("accounts").is_none(),
            "refused before any subgraph call"
        );

        // with `if: false` nothing is deferred, and it runs as a plain query
        let response = router
            .execute(ExecutionRequest::new(
                "{ me { id ... @defer(if: false) { name } } }",
            ))
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK);

        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fails_after_shutdown() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        router.shutdown().await;
        let result = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await;

        assert!(matches!(result, Err(ExecuteError::ShutDown)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_waits_for_running_operations() {
        let name = "shutdown_waits";
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_secs(1))
            .build()
            .start()
            .await;
        let (router, _supergraph) = router_with_probe(name, &subgraphs, "").await;

        let operation = tokio::spawn({
            let router = router.clone();
            async move {
                router
                    .execute(ExecutionRequest::new("{ users { id } }"))
                    .await
            }
        });
        // the operation is now waiting for the subgraph
        tokio::time::sleep(Duration::from_millis(200)).await;

        let shutdown = tokio::spawn({
            let router = router.clone();
            async move { router.shutdown().await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        // while the operation runs, new ones are refused and the plugins aren't shut down
        let refused = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await;
        assert!(matches!(refused, Err(ExecuteError::ShutDown)));
        assert!(!operation.is_finished());
        assert!(!happened(name, "shutdown"));

        shutdown.await.unwrap();

        // `shutdown` returned after the operation: its hooks ran before `on_shutdown`
        let response = operation.await.unwrap().expect("executes");
        assert_eq!(response.status, StatusCode::OK);
        assert!(happened(name, "hook_before_shutdown"));
        assert!(!happened(name, "hook_after_shutdown"));
        assert!(happened(name, "shutdown"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_goes_on_when_the_caller_stops_waiting_for_it() {
        let name = "shutdown_cancelled";
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_secs(1))
            .build()
            .start()
            .await;
        let (router, _supergraph) = router_with_probe(name, &subgraphs, "").await;

        let operation = tokio::spawn({
            let router = router.clone();
            async move {
                router
                    .execute(ExecutionRequest::new("{ users { id } }"))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        // the caller gives up on `shutdown` while the operation is still running
        let gave_up = tokio::time::timeout(Duration::from_millis(100), router.shutdown()).await;
        assert!(gave_up.is_err());
        assert!(!happened(name, "shutdown"));

        // the router still waits for the operation, and then stops
        let response = operation.await.unwrap().expect("executes");
        assert_eq!(response.status, StatusCode::OK);
        wait_for(name, "shutdown").await;
        assert!(happened(name, "hook_before_shutdown"));
        assert!(!happened(name, "hook_after_shutdown"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_stops_waiting_after_the_shutdown_timeout() {
        let name = "shutdown_timeout";
        let subgraphs = TestSubgraphs::builder()
            .with_delay(Duration::from_secs(5))
            .build()
            .start()
            .await;
        let (router, _supergraph) =
            router_with_probe(name, &subgraphs, "http:\n  shutdown_timeout: 500ms\n").await;

        let operation = tokio::spawn({
            let router = router.clone();
            async move {
                router
                    .execute(ExecutionRequest::new("{ users { id } }"))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        let started = Instant::now();
        router.shutdown().await;
        let waited = started.elapsed();

        // it waited for the operation, but no longer than `http.shutdown_timeout`
        assert!(waited >= Duration::from_millis(500), "waited {waited:?}");
        assert!(waited < Duration::from_secs(4), "waited {waited:?}");
        assert!(!operation.is_finished());
        assert!(happened(name, "shutdown"));
        operation.abort();
    }

    /// Every subgraph takes subscriptions over WebSocket, and queries and mutations go the
    /// same way, except to the subgraphs in `over_http`.
    fn websocket_execution(over_http: &[&str]) -> String {
        let mut config = String::from(
            "subscriptions:\n  enabled: true\n  websocket:\n    all:\n      path: /ws\ntraffic_shaping:\n  all:\n    websocket:\n      execute_mode: websocket\n",
        );
        if !over_http.is_empty() {
            config.push_str("  subgraphs:\n");
        }
        for subgraph in over_http {
            config.push_str(&format!(
                "    {subgraph}:\n      websocket:\n        execute_mode: http\n"
            ));
        }
        config
    }

    /// A supergraph for [`ExecutionRequest::supergraph`], with the options the config in
    /// `extra` gives it.
    fn supergraph_with_options(
        name: &str,
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        extra: &str,
    ) -> Supergraph {
        let (config, _supergraph) = config_with_subgraphs(subgraphs, extra);
        let sdl = std::fs::read_to_string(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql"),
        )
        .expect("supergraph file");
        Supergraph::from_sdl(
            name,
            &crate::testkit::supergraph_with_subgraphs(&sdl, &subgraphs.url()),
            SupergraphOptions::try_from(&config).expect("valid options"),
        )
        .expect("valid supergraph")
    }

    /// The error logs of an operation, as an application's subscriber sees them.
    #[derive(Clone, Default)]
    struct ErrorLogs(Arc<Mutex<Vec<String>>>);

    #[derive(Default)]
    struct FieldsAsText(String);

    impl tracing::field::Visit for FieldsAsText {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!("{}={value:?} ", field.name()));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ErrorLogs {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() != Level::ERROR {
                return;
            }
            let mut fields = FieldsAsText::default();
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_over_http_when_no_subgraph_takes_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        // the execute mode only applies to subgraphs `subscriptions.websocket` names, and
        // there are none
        let (router, _supergraph) = router_with_subgraphs(
            &subgraphs,
            "traffic_shaping:\n  all:\n    websocket:\n      execute_mode: websocket\n",
        )
        .await;

        let response = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::OK);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_over_http_when_every_subgraph_overrides_websocket_execution() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let over_http = websocket_execution(&["accounts", "inventory", "products", "reviews"]);
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, &over_http).await;
        let passed = supergraph_with_options("over_http", &subgraphs, &over_http);

        let configured = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");
        let from_the_caller = router
            .execute(ExecutionRequest::new("{ users { id } }").supergraph(&passed))
            .await
            .expect("executes");

        assert_eq!(configured.status, StatusCode::OK);
        assert_eq!(from_the_caller.status, StatusCode::OK);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stays_unready_when_a_subgraph_executes_over_websocket() {
        use hive_router::telemetry::metrics::catalog::{labels, names};

        let otlp_collector = crate::testkit::otel::OtlpCollector::start()
            .await
            .expect("Failed to start OTLP collector");
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (config, _supergraph) = config_with_subgraphs(
            &subgraphs,
            &format!(
                "{}telemetry:\n  metrics:\n    exporters:\n      - kind: otlp\n        endpoint: {}\n        protocol: http\n        interval: 30ms\n        max_export_timeout: 2s\n",
                websocket_execution(&["accounts", "inventory", "products"]),
                otlp_collector.http_metrics_endpoint()
            ),
        );

        // a supergraph is checked when it loads, which is after the router has started
        let router = router_builder(config).build().await.expect("router starts");

        let refused = [(labels::STATUS, "error")];
        let deadline = Instant::now() + Duration::from_secs(30);
        while !otlp_collector
            .metrics_view()
            .await
            .has_histogram(names::SUPERGRAPH_PROCESS_DURATION, &refused)
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the supergraph to be refused"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(!router.is_ready());
        let response = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refuses_a_passed_supergraph_that_executes_over_websocket() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;
        let over_websocket = supergraph_with_options(
            "over_websocket",
            &subgraphs,
            &websocket_execution(&["inventory", "products"]),
        );
        let logs = ErrorLogs::default();

        let refused = router
            .execute(ExecutionRequest::new("{ users { id } }").supergraph(&over_websocket))
            .with_subscriber(tracing_subscriber::registry().with(logs.clone()))
            .await
            .expect("executes");
        let configured = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");

        insta::assert_snapshot!(format!("{} {}", refused.status, body(&refused)), @r#"500 Internal Server Error {"errors":[{"message":"Internal server error","extensions":{"code":"SUPERGRAPH_RUNTIME_ERROR"}}]}"#);
        // the response doesn't say why, the logs do
        let logs = logs.0.lock().unwrap().join("\n");
        assert!(
            logs.contains("accounts, reviews") && logs.contains("execute_mode"),
            "unexpected logs: {logs}"
        );
        assert_eq!(configured.status, StatusCode::OK);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_the_graphql_response_coprocessor_stage() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let mut coprocessor = crate::testkit::coprocessor::TestCoprocessor::new().await;
        let host = coprocessor.host_with_port();
        // the stage gets the executed response's body, and replaces it
        let stage = coprocessor
            .mock_stage_with_matcher("graphql.response", |payload| {
                payload.to_string().contains("Uri Goldshtein")
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                sonic_rs::json!({
                    "version": 1,
                    "control": "continue",
                    "body": { "data": { "me": { "name": "from coprocessor" } } }
                })
                .to_string(),
            )
            .expect(1)
            .create();

        let (router, _supergraph) = router_with_subgraphs(
            &subgraphs,
            &format!(
                "coprocessor:\n  url: http://{host}/coprocessor\n  protocol: http1\n  stages:\n    graphql:\n      response:\n        include:\n          body: true\n"
            ),
        )
        .await;

        let response = router
            .execute(ExecutionRequest::new("{ me { name } }"))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::OK);
        insta::assert_snapshot!(body(&response), @r#"{"data":{"me":{"name":"from coprocessor"}}}"#);
        stage.assert_async().await;
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_against_a_supergraph_the_caller_provides() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let config =
            parse_yaml_config("supergraph:\n  source: plugin\n".to_string()).expect("valid config");
        let router = router_builder(config).build().await.expect("router starts");

        // nothing to load with `source: plugin`, the operations bring their supergraph
        assert!(router.is_ready());

        let without_supergraph = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");
        assert_eq!(without_supergraph.status, StatusCode::SERVICE_UNAVAILABLE);
        insta::assert_snapshot!(body(&without_supergraph), @r#"{"errors":[{"message":"Internal server error","extensions":{"code":"NO_SUPERGRAPH_AVAILABLE"}}]}"#);

        let sdl = std::fs::read_to_string(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql"),
        )
        .expect("supergraph file");
        let supergraph = Supergraph::from_sdl(
            "from_the_caller",
            &crate::testkit::supergraph_with_subgraphs(&sdl, &subgraphs.url()),
            SupergraphOptions::default(),
        )
        .expect("valid supergraph");

        let response = router
            .execute(
                ExecutionRequest::new("query User($id: ID!) { user(id: $id) { name } }")
                    .variable("id", "1")
                    .supergraph(&supergraph),
            )
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK);
        insta::assert_snapshot!(body(&response), @r#"{"data":{"user":{"name":"Uri Goldshtein"}}}"#);

        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plans_across_subgraphs() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        let response = router
            .execute(ExecutionRequest::new(
                "{ topProducts(first: 1) { name reviews { author { name } } } }",
            ))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::OK);
        for subgraph in ["products", "reviews", "accounts"] {
            assert!(
                subgraphs.get_requests_log(subgraph).is_some(),
                "expected a request to {subgraph}"
            );
        }
        insta::assert_snapshot!(body(&response), @r#"{"data":{"topProducts":[{"name":"Table","reviews":[{"author":{"name":"Uri Goldshtein"}},{"author":{"name":"Uri Goldshtein"}},{"author":{"name":"Uri Goldshtein"}},{"author":{"name":"Uri Goldshtein"}}]}]}}"#);
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authenticates_with_the_passed_headers() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let jwks = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("jwks.rsa512.json");
        let (router, _supergraph) = router_with_subgraphs(
            &subgraphs,
            &format!(
                "jwt:\n  enabled: true\n  require_authentication: true\n  jwks_providers:\n    - source: file\n      path: {}\n",
                jwks.display()
            ),
        )
        .await;

        let unauthenticated = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");
        assert_eq!(unauthenticated.status, StatusCode::UNAUTHORIZED);

        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header {
                alg: jsonwebtoken::Algorithm::RS512,
                kid: Some("test_id".to_string()),
                ..Default::default()
            },
            &sonic_rs::json!({ "sub": "user1", "iat": 1516239022, "exp": exp }),
            &jsonwebtoken::EncodingKey::from_rsa_pem(include_str!("../jwks.rsa512.pem").as_bytes())
                .expect("valid pem"),
        )
        .expect("token");
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::try_from(format!("Bearer {token}")).unwrap(),
        );
        let authenticated = router
            .execute(ExecutionRequest::new("{ users { id } }").headers(headers))
            .await
            .expect("executes");
        assert_eq!(authenticated.status, StatusCode::OK);

        router.shutdown().await;
    }

    struct RecordedSpan {
        name: &'static str,
        parent: Option<&'static str>,
        /// its `otel.kind` field, which an OpenTelemetry layer turns into the span's kind
        kind: Option<String>,
    }

    #[derive(Default)]
    struct OtelKind(Option<String>);

    impl tracing::field::Visit for OtelKind {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "otel.kind" {
                self.0 = Some(value.to_string());
            }
        }

        fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn std::fmt::Debug) {}
    }

    /// Records the spans the router creates, as an application's subscriber sees them.
    #[derive(Clone, Default)]
    struct RouterSpans(Arc<Mutex<Vec<RecordedSpan>>>);

    impl RouterSpans {
        fn names(&self) -> Vec<&'static str> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|span| span.name)
                .collect()
        }

        fn parent_of(&self, name: &str) -> Option<&'static str> {
            let spans = self.0.lock().unwrap();
            spans.iter().find(|span| span.name == name)?.parent
        }

        fn kind_of(&self, name: &str) -> Option<String> {
            let spans = self.0.lock().unwrap();
            spans.iter().find(|span| span.name == name)?.kind.clone()
        }
    }

    impl<S> tracing_subscriber::Layer<S> for RouterSpans
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if attrs.metadata().target() != "hive-router" {
                return;
            }
            let parent = if attrs.is_contextual() {
                ctx.lookup_current()
            } else {
                attrs.parent().and_then(|id| ctx.span(id))
            };
            let mut kind = OtelKind::default();
            attrs.record(&mut kind);
            self.0.lock().unwrap().push(RecordedSpan {
                name: attrs.metadata().name(),
                parent: parent.map(|parent| parent.name()),
                kind: kind.0,
            });
        }
    }

    const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

    fn request_with_traceparent() -> ExecutionRequest {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("traceparent"),
            HeaderValue::from_static(TRACEPARENT),
        );
        ExecutionRequest::new("{ users { id } }").headers(headers)
    }

    fn traceparent_sent_to(
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        subgraph: &str,
    ) -> Option<String> {
        let requests = subgraphs.get_requests_log(subgraph).expect("was called");
        requests[0]
            .headers
            .get("traceparent")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leaves_the_tracing_of_other_routers_alone() {
        // what a router with an HTTP server and a trace exporter sets for the process
        assert!(is_level_enabled(Level::INFO));

        let failed = router_builder(config_with_probe("leaves_tracing_alone"))
            .build()
            .await;
        assert!(failed.is_err());
        assert!(is_level_enabled(Level::INFO));

        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;
        let response = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK);
        assert!(is_level_enabled(Level::INFO));

        router.shutdown().await;
        assert!(is_level_enabled(Level::INFO));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn creates_no_spans_by_default() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        let spans = RouterSpans::default();
        let response = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .with_subscriber(tracing_subscriber::registry().with(spans.clone()))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(spans.names(), Vec::<&str>::new());
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn creates_spans_in_the_application_subscriber_when_enabled() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (config, _supergraph) = config_with_subgraphs(&subgraphs, "");
        let router = router_builder(config)
            .spans(true)
            .build()
            .await
            .expect("router starts");
        wait_until_ready(&router).await;

        let spans = RouterSpans::default();
        let response = async {
            router
                .execute(request_with_traceparent())
                .instrument(tracing::info_span!("application request"))
                .await
        }
        .with_subscriber(tracing_subscriber::registry().with(spans.clone()))
        .await
        .expect("executes");
        assert_eq!(response.status, StatusCode::OK);

        let names = spans.names();
        assert_eq!(names.first(), Some(&"graphql.operation"), "{names:?}");
        assert_eq!(
            spans.parent_of("graphql.operation"),
            Some("application request")
        );
        assert_eq!(spans.parent_of("graphql.plan"), Some("graphql.operation"));
        // the application owns the server span of the request, when there is one: the
        // operation runs inside it, and the subgraph request is still an outgoing call
        assert_eq!(
            spans.kind_of("graphql.operation").as_deref(),
            Some("Internal")
        );
        assert_eq!(
            spans.kind_of("graphql.subgraph.operation").as_deref(),
            Some("Client")
        );
        for expected in [
            "graphql.parse",
            "graphql.validate",
            "graphql.plan",
            "graphql.execute",
            "graphql.subgraph.operation",
            "http.client",
        ] {
            assert!(names.contains(&expected), "no {expected} span in {names:?}");
        }

        // this subscriber has no OpenTelemetry layer, so the router's spans carry no trace,
        // and the subgraph request continues the one the headers name
        assert_eq!(
            traceparent_sent_to(&subgraphs, "accounts").as_deref(),
            Some(TRACEPARENT)
        );
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continues_the_trace_of_the_passed_headers() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        // no span is current here, as when the application records its spans with an
        // OpenTelemetry version the router can't read
        let response = router
            .execute(request_with_traceparent())
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(
            traceparent_sent_to(&subgraphs, "accounts").as_deref(),
            Some(TRACEPARENT)
        );

        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sends_no_trace_when_none_is_passed() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;

        let response = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(traceparent_sent_to(&subgraphs, "accounts"), None);

        router.shutdown().await;
    }

    const PERSISTED_DOCUMENT_ID: &str = "sha256:abc123";

    /// A manifest with one persisted document, and the config that requires an id from it.
    /// `selectors` says where an HTTP request carries the id.
    fn require_a_persisted_document(selectors: &str) -> (tempfile::NamedTempFile, String) {
        let manifest = tempfile::NamedTempFile::new().expect("manifest file");
        std::fs::write(
            manifest.path(),
            format!(r#"{{"{PERSISTED_DOCUMENT_ID}": "{{ users {{ id }} }}"}}"#),
        )
        .expect("manifest written");
        let config = format!(
            "persisted_documents:\n  enabled: true\n  require_id: true\n  storage:\n    type: file\n    path: \"{}\"\n{selectors}",
            manifest.path().display()
        );
        (manifest, config)
    }

    fn error_code(response: &hive_router::ExecutionResponse) -> String {
        let body: sonic_rs::Value = response.json().expect("json body");
        body["errors"][0]["extensions"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("no error code in {body}"))
            .to_string()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refuses_operation_text_when_a_document_id_is_required() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (_manifest, config) = require_a_persisted_document("");
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, &config).await;

        let response = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .await
            .expect("executes");

        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&response), "PERSISTED_DOCUMENT_ID_REQUIRED");
        assert!(
            subgraphs.get_requests_log("accounts").is_none(),
            "a subgraph was called"
        );
        router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_a_persisted_document_by_its_id() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        // an HTTP request would carry the id in its URL. The caller names it here, so where
        // a request carries it doesn't matter
        let (_manifest, config) = require_a_persisted_document(
            "  selectors:\n    - type: url_query_param\n      name: id\n",
        );
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, &config).await;

        let response = router
            .execute(ExecutionRequest::document_id(PERSISTED_DOCUMENT_ID))
            .await
            .expect("executes");
        assert_eq!(response.status, StatusCode::OK, "{}", body(&response));
        let data: sonic_rs::Value = response.json().expect("json body");
        assert!(data["data"]["users"].is_array(), "{data}");

        // the safelist still decides what runs
        let unknown = router
            .execute(ExecutionRequest::document_id("sha256:unknown"))
            .await
            .expect("executes");
        assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&unknown), "PERSISTED_DOCUMENT_NOT_FOUND");

        router.shutdown().await;
    }

    /// The status and size each request summary logged, as an application's subscriber
    /// sees them.
    #[derive(Clone, Default)]
    struct RequestSummaries(Arc<Mutex<Vec<(u64, i64)>>>);

    #[derive(Default)]
    struct StatusAndSize {
        status_code: u64,
        payload_bytes: i64,
    }

    impl tracing::field::Visit for StatusAndSize {
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            match field.name() {
                "status_code" => self.status_code = value,
                "payload_bytes" => self.payload_bytes = value as i64,
                _ => {}
            }
        }

        fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
            if field.name() == "payload_bytes" {
                self.payload_bytes = value;
            }
        }

        fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RequestSummaries {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() != hive_router::telemetry::logging::targets::SUMMARY {
                return;
            }
            let mut summary = StatusAndSize::default();
            event.record(&mut summary);
            self.0
                .lock()
                .unwrap()
                .push((summary.status_code, summary.payload_bytes));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn logs_the_status_and_size_of_the_response() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (router, _supergraph) = router_with_subgraphs(&subgraphs, "").await;
        let summaries = RequestSummaries::default();

        let executed = router
            .execute(ExecutionRequest::new("{ users { id } }"))
            .with_subscriber(tracing_subscriber::registry().with(summaries.clone()))
            .await
            .expect("executes");
        let refused = router
            .execute(ExecutionRequest::new("{ nope }"))
            .with_subscriber(tracing_subscriber::registry().with(summaries.clone()))
            .await
            .expect("executes");
        assert_eq!(executed.status, StatusCode::OK);
        assert_eq!(refused.status, StatusCode::BAD_REQUEST);

        assert_eq!(
            *summaries.0.lock().unwrap(),
            vec![
                (200, executed.body.len() as i64),
                (400, refused.body.len() as i64)
            ]
        );
        router.shutdown().await;
    }
}
