// Needed because of ntex's way of defining middlewares
#![recursion_limit = "256"]

#[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))]
compile_error!(
    "hive-router needs a crypto backend: enable its `aws-lc-rs` feature (on by default) or its `ring` feature"
);

mod allocator;
pub mod anonymize;
pub mod background_tasks;
mod cache_state;
pub mod config;
mod consts;
pub mod embedded;
pub mod error;
pub mod executor;
mod http_utils;
mod jwt;
pub mod pipeline;
pub mod plugins;
pub mod query_planner;
mod response_cache;
mod router_runtime;
mod schema_state;
mod shared_state;
mod storage;
mod supergraph;
pub mod telemetry;
mod utils;

use http::{
    header::{ACCEPT, CONTENT_TYPE, USER_AGENT},
    HeaderName,
};
use ntex_http::body::{Body, BodySize, MessageBody, ResponseBody};
use std::ops::ControlFlow;
use std::sync::Arc;
use tracing::{debug, error};

use crate::{
    consts::ROUTER_VERSION,
    error::RouterInitError,
    http_utils::{
        body::read_request_body_size,
        landing_page::landing_page_handler,
        probes::{health_check_handler, readiness_check_handler},
    },
    jwt::JwtAuthRuntime,
    pipeline::{
        active_subscriptions::ActiveSubscriptions,
        error::handle_pipeline_error,
        graphql_request_handler,
        header::ResponseMode,
        http_callback::handler,
        long_lived_client_limit::LongLivedClientLimitService,
        persisted_documents::PersistedDocumentsBackgroundTasks,
        request_extensions::{
            read_deferred_response_error_count, read_graphql_operation_metric_identity,
            read_graphql_response_metric_status, write_graphql_operation_metric_identity,
            write_graphql_response_metric_status,
        },
        request_identifiers::RequestIdentifiersService,
        request_summary::RequestSummaryService,
        response_compression::ResponseCompressionService,
        timeout::handle_timeout,
        usage_reporting::HiveUsageReportingBackgroundTasks,
        validation::{
            defer_in_subscription_rule::DeferInSubscriptionRule, max_aliases_rule::MaxAliasesRule,
            max_defers_rule::MaxDefersRule, max_depth_rule::MaxDepthRule,
            max_directives_rule::MaxDirectivesRule,
        },
        websocket_server::ws_index,
    },
    plugins::plugins_service::PluginService,
    storage::StorageManager,
    telemetry::{HeaderExtractor, PrometheusAttached},
};

use crate::background_tasks::{BackgroundTask, CancellationToken};
use crate::cache_state::register_cache_size_observers;
pub use crate::config::humantime_serde;
use crate::config::{
    http_server::HttpWorkersConfig, load_config, subscriptions::CallbackConfig, HiveRouterConfig,
};
pub use crate::embedded::{
    ExecuteError, ExecutionRequest, ExecutionResponse, Router, RouterBuildError, RouterBuilder,
};
pub use crate::executor::execution::plan::PlanExecutionOutput;
pub use crate::response_cache::{ResponseCache, ResponseCacheError};

/// What this crate's response cache benchmarks and memory test reach into. Not a public API:
/// anything here can change in any release.
#[doc(hidden)]
pub mod __response_cache {
    pub use crate::response_cache::{
        entity_hits_response, key, root_hit_response, store, tags, HitCdnTags,
    };
}
pub use crate::executor::executors::http::SubgraphHttpResponse;
use crate::executor::headers::response::ResponseHeaderSink;
pub use crate::executor::response::graphql_error::GraphQLError;
pub use crate::pipeline::authorization::user_auth_context::{
    AuthorizationMetadataError, UserAuthContext,
};
pub use crate::plugins::registry::PluginRegistry;
use crate::router_runtime::RouterRuntime;
use crate::telemetry::external_wait::{ExternalWaitTracker, WithExternalWaitTracker};
use crate::telemetry::logging::request_id::{self, REQUEST_IDENTIFIERS};
use crate::telemetry::metrics::catalog::values::GraphQLResponseStatus;
use crate::telemetry::metrics::http_server_metrics::ResponseFacts;
use crate::telemetry::{
    logging::{summary, targets},
    traces::spans::http_request::HttpServerRequestSpan,
    utils::RequestRoutePattern,
    TelemetryContext,
};
pub use crate::utils::BoxError;
pub use crate::{schema_state::SchemaState, shared_state::RouterSharedState};
pub use allocator::RouterGlobalAllocator;
pub use arc_swap::ArcSwap;
pub use async_trait::async_trait;
pub use dashmap::DashMap;
pub use graphql_tools;
use graphql_tools::validation::rules::{
    default_rules_validation_plan_with_options, DeferDirectiveLabel, DeferDirectiveOnRootField,
    ValidationOptions,
};
pub use http;
pub use ntex;
pub use ntex::main;
use ntex::{
    http::{HttpServiceConfig, KeepAlive},
    time::Seconds,
    web::{self, HttpRequest},
    SharedCfg,
};
pub use opentelemetry;
pub use sonic_rs;
pub use tokio;
pub use tracing;
use tracing::{info, warn, Instrument};
use tracing_opentelemetry::OpenTelemetrySpanExt;
pub mod tls;
mod vrl;

#[cfg(not(feature = "graphiql"))]
static LABORATORY_HTML: &str = include_str!(concat!(env!("OUT_DIR"), "/laboratory.html"));
#[cfg(feature = "graphiql")]
static LABORATORY_HTML: &str = include_str!("../static/graphiql.html");

struct CallbackServer(std::sync::Mutex<Option<ntex::server::Server>>);

impl From<ntex::server::Server> for CallbackServer {
    fn from(server: ntex::server::Server) -> Self {
        Self(std::sync::Mutex::new(Some(server)))
    }
}

#[async_trait]
impl BackgroundTask for CallbackServer {
    fn id(&self) -> &str {
        "callback_server"
    }

    async fn run(&self, token: CancellationToken) {
        token.cancelled().await;
        // only poisoned if a thread panicked while holding the lock; since the only
        // operation inside is .take(), that can't happen
        let server = self.0.lock().unwrap().take();
        if let Some(server) = server {
            server.stop(true).await;
        }
    }
}

/// Cancels `token` when `server` starts stopping or has already stopped. This signals open
/// WebSocket connections to send `1001` (going away).
pub async fn cancel_on_server_stop(server: ntex::server::Server, token: CancellationToken) {
    use ntex::server::ServerStatus;
    loop {
        // capture the change before checking so we can't miss a concurrent stop
        let changed = server.status_changed();
        if matches!(
            server.status(),
            ServerStatus::Stopping | ServerStatus::Stopped
        ) {
            break;
        }
        changed.await;
    }
    token.cancel();
}

/// Lets plugins enrich the current request's summary log line with a custom attribute.
/// Setting the same key again overwrites the previous value.
///
/// A no-op outside a request (e.g. during `on_plugin_init`) or when the summary log target is filtered off.
pub fn set_summary_attribute(key: impl Into<String>, value: impl Into<sonic_rs::Value>) {
    summary::record(|s| s.set_custom(key, value));
}

/// Returns the current request log summary for the current request, if one exists.
pub fn get_current_summary() -> Option<Arc<summary::RequestSummary>> {
    summary::current_summary()
}

/// Lets plugins attach a custom correlation to every log line of the current request (not
/// just the summary), e.g. a tenant or project id extracted from the URL.
/// Setting the same key again overwrites the previous value. A no-op outside a request.
pub fn set_log_correlation(key: impl Into<String>, value: impl std::fmt::Display) {
    request_id::set_correlation(key, value);
}

/// Lets plugins override the request summary log line's message.
/// This can be called only once per request, and only during the request's lifetime.
/// Calling it more than once, for the same request is a no-op.
/// Calling it outside of a request is a no-op.
pub fn set_summary_message(message: impl Into<std::borrow::Cow<'static, str>>) {
    summary::record(|s| s.set_message(message));
}

#[inline]
fn obtain_header_value<'a>(
    header_map: &'a ntex::http::HeaderMap,
    header_name: &HeaderName,
) -> &'a str {
    header_map
        .get(header_name)
        .map(|h| h.to_str().unwrap_or(""))
        .unwrap_or("")
}

async fn graphql_endpoint_handler(
    state: &RouterAppState,
    _: (),
    mut request: HttpRequest,
    body_stream: web::types::Payload,
) -> web::HttpResponse {
    let app_state = &state.shared;
    request
        .extensions_mut()
        .insert(RequestRoutePattern(app_state.router_config.graphql_path()));
    let parent_ctx = app_state
        .telemetry_context
        .extract_context(&HeaderExtractor(request.headers()));

    let http_request_capture = app_state
        .telemetry_context
        .metrics
        .http_server
        .capture_request(&request);

    // logged here rather than in `RequestSummaryMiddleware` because we want custom coorelations to be included as well
    debug!(
        target: targets::HTTP_SERVER,
        method = request.method().as_str(),
        path = request.path(),
        query_string = request.query_string(),
        content_type = obtain_header_value(request.headers(), &CONTENT_TYPE),
        accept = obtain_header_value(request.headers(), &ACCEPT),
        user_agent = obtain_header_value(request.headers(), &USER_AGENT),
        "http request started",
    );

    let overhead_tracker = http_request_capture
        .needs_external_wait()
        .then(ExternalWaitTracker::new);
    let dispatch = graphql_endpoint_dispatch(
        &mut request,
        body_stream,
        &state.schema,
        app_state,
        parent_ctx,
    );
    let (response, http_server_span) = match &overhead_tracker {
        Some(tracker) => dispatch.with_external_wait_tracker(tracker.clone()).await,
        None => dispatch.await,
    };
    let external_wait = overhead_tracker
        .map(|tracker| tracker.total())
        .unwrap_or_default();

    let status_code = response.status().as_u16();
    let payload_bytes = match response.body().size() {
        BodySize::Empty | BodySize::None => 0,
        BodySize::Sized(size) => i64::try_from(size).unwrap_or(i64::MAX),
        BodySize::Stream => -1,
    };

    debug!(
        target: targets::HTTP_SERVER,
        status_code,
        payload_bytes,
        "http request completed",
    );

    summary::record(|s| {
        s.status_code
            .store(status_code, std::sync::atomic::Ordering::Relaxed);
        s.payload_bytes
            .store(payload_bytes, std::sync::atomic::Ordering::Relaxed);
    });

    let graphql_operation = read_graphql_operation_metric_identity(&request).unwrap_or_default();
    let graphql_response_status =
        read_graphql_response_metric_status(&request).unwrap_or(GraphQLResponseStatus::Ok);
    let supergraph_name = request
        .extensions()
        .get::<crate::schema_state::SelectedSupergraph>()
        .map(|selected| selected.snapshot.name.clone());
    let response_facts = ResponseFacts::of(&response);
    let request_body_size = read_request_body_size(&request);
    // a streamed body's size is only known once it's all out, `response_body_size` has it then
    let finish = move |graphql_response_status, response_body_size: Option<u64>| {
        http_request_capture.finish(
            ResponseFacts {
                body_size: response_body_size.or(response_facts.body_size),
                ..response_facts
            },
            request_body_size,
            graphql_operation.operation_name.as_deref(),
            graphql_operation.operation_type,
            graphql_response_status,
            supergraph_name.as_deref(),
            external_wait,
        );
    };

    // an incremental (`@defer`) response is done once its last part is out, or the client left.
    // Its duration and status go in then, with every part's errors
    let deferred = read_deferred_response_error_count(&request)
        .filter(|_| matches!(response_facts.body, BodySize::Stream));
    let Some(error_count) = deferred else {
        finish(graphql_response_status, None);
        return response;
    };
    response.map_body(move |_, body| {
        ResponseBody::Body(Body::from_message(OnBodyEnd {
            body,
            bytes: 0,
            span: http_server_span.span.clone(),
            on_end: Some(Box::new(move |bytes, completed| {
                let errors = error_count.load(std::sync::atomic::Ordering::Relaxed);
                http_server_span.record_deferred_end(bytes, completed, errors > 0);
                let status = if errors > 0 {
                    GraphQLResponseStatus::Error
                } else {
                    graphql_response_status
                };
                finish(status, Some(bytes));
            })),
        }))
    })
}

/// A response body that runs `on_end` once it's all out, or when it's dropped before that (the
/// client left). `on_end` gets the bytes that went out and whether the body ran to its end.
/// `span` is entered for every poll, it's the `http.server` span: a span ends at its last exit,
/// so it ends with the last part, not with the response head.
struct OnBodyEnd {
    body: ResponseBody<Body>,
    bytes: u64,
    span: tracing::Span,
    on_end: Option<Box<dyn FnOnce(u64, bool)>>,
}

impl MessageBody for OnBodyEnd {
    fn size(&self) -> BodySize {
        self.body.size()
    }

    fn poll_next_chunk(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<ntex::util::Bytes, std::rc::Rc<dyn std::error::Error>>>>
    {
        let _entered = self.span.enter();
        let poll = self.body.poll_next_chunk(cx);
        match &poll {
            std::task::Poll::Ready(Some(Ok(chunk))) => self.bytes += chunk.len() as u64,
            std::task::Poll::Ready(None) => {
                if let Some(on_end) = self.on_end.take() {
                    on_end(self.bytes, true);
                }
            }
            _ => {}
        }
        poll
    }
}

impl Drop for OnBodyEnd {
    fn drop(&mut self) {
        if let Some(on_end) = self.on_end.take() {
            let _entered = self.span.enter();
            on_end(self.bytes, false);
        }
    }
}

async fn graphql_endpoint_dispatch(
    request: &mut HttpRequest,
    body_stream: web::types::Payload,
    schema_state: &Arc<SchemaState>,
    app_state: &Arc<RouterSharedState>,
    parent_ctx: opentelemetry::Context,
) -> (web::HttpResponse, HttpServerRequestSpan) {
    let root_http_request_span = HttpServerRequestSpan::from_request(
        request,
        &app_state
            .router_config
            .telemetry
            .client_identification
            .ip_header,
    );
    let _ = root_http_request_span.set_parent(parent_ctx);

    #[allow(unused_must_use)]
    REQUEST_IDENTIFIERS.try_with(|request_identifiers| {
        root_http_request_span.record_request_id(request_identifiers.req_id());
    });

    let response_header_sink = ResponseHeaderSink::default();

    let response = async {
        // Set it to the default value in case of the negotiation failing,
        // so that we can still generate an error response in the correct format.
        // It will be updated to the negotiated value if the negotiation succeeds,
        // inside the graphql_request_handler function.
        let mut response_mode = ResponseMode::default();
        // filled in by the pipeline as it learns the operation's identity. It lives out here,
        // so the request's metrics still name the operation when the request times out
        let mut metric_identity = None;

        // boxed: the handler's future is ~24 KB, and held inline here (and again inside
        // `handle_timeout`) it made this future ~98 KB, copied every time ntex moved it
        let req_handler_fut = Box::pin(graphql_request_handler(
            request,
            body_stream,
            app_state,
            schema_state,
            &root_http_request_span,
            &mut response_mode,
            response_header_sink.clone(),
            &mut metric_identity,
        ));

        // Handle the request with a timeout. If the timeout is reached, a timeout error response will be generated.
        let result = handle_timeout(req_handler_fut, app_state).await;
        if let Some(identity) = metric_identity {
            write_graphql_operation_metric_identity(request, identity);
        }
        let mut response = match result {
            Ok(response) => response,
            // If the request handler returns an error, convert it to an HTTP response.
            Err(err) => {
                write_graphql_response_metric_status(request, GraphQLResponseStatus::Error);
                handle_pipeline_error(err, request, app_state, &response_mode)
            }
        };

        if let Err(err) = response_header_sink
            .take()
            .modify_client_response_headers(response.headers_mut())
        {
            error!(target: targets::HEADER_MANIPULATION, error = %err, "failed to apply response header rules to the outgoing client response");
        }

        // Apply CORS headers to the final response if CORS is configured.
        if let Some(cors) = app_state.cors_runtime.as_ref() {
            cors.set_headers(request, response.headers_mut());
        }

        if let Some(coprocessor_runtime) = app_state.coprocessor.as_ref() {
            response = match coprocessor_runtime
                .on_graphql_response(response, request, || {
                    // reuse the exact snapshot execution already resolved and stored on the
                    // request - never re-resolve here, which could observe a different
                    // generation than the one that actually executed the operation
                    request
                        .extensions()
                        .get::<crate::schema_state::SelectedSupergraph>()
                        .map(|selected| selected.snapshot.public_schema.sdl.clone())
                })
                .await
            {
                Ok(
                    ControlFlow::Break(updated_response) | ControlFlow::Continue(updated_response),
                ) => updated_response,
                Err(error) => {
                    warn!(target: targets::COPROCESSOR, error = ?error, "coprocessor graphql.response stage failed");
                    write_graphql_response_metric_status(request, GraphQLResponseStatus::Error);
                    handle_pipeline_error(error.into(), request, app_state, &response_mode)
                }
            };
        }

        root_http_request_span.record_response(&response);

        // application/json encodes graphql errors in a 200 response, so http
        // status alone is insufficient to figure out if the http request is error
        if matches!(
            read_graphql_response_metric_status(request),
            Some(GraphQLResponseStatus::Error)
        ) {
            root_http_request_span.record_error();
        }

        response
    }
    .instrument(root_http_request_span.clone())
    .await;
    (response, root_http_request_span)
}

/// ntex expresses HTTP/1 timeouts in whole seconds. Sub-second values round
/// up so a configured timeout cannot collapse to "close immediately", and
/// oversized values clamp instead of wrapping.
fn to_ntex_seconds(duration: std::time::Duration) -> Seconds {
    let secs = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);

    Seconds(u16::try_from(secs).unwrap_or(u16::MAX))
}

/// Zero disables keep-alive.
fn to_ntex_keep_alive(duration: std::time::Duration) -> KeepAlive {
    match to_ntex_seconds(duration) {
        Seconds(0) => KeepAlive::Disabled,
        secs => KeepAlive::Timeout(secs),
    }
}

/// Resolves `http.workers` into an explicit worker count. `None` leaves the count to ntex,
/// which uses `std::thread::available_parallelism()`.
fn resolve_http_workers(workers: HttpWorkersConfig) -> Option<std::num::NonZeroUsize> {
    match workers {
        // ntex's own count is capped by the cgroup cpu quota on linux, so the affinity mask
        // is counted here to keep `cpuset` independent of cpu limits
        HttpWorkersConfig::Cpuset => cpuset_cpu_count(),
        // on Linux, the smaller of the affinity mask size and the cgroup CPU quota
        HttpWorkersConfig::Container => match std::thread::available_parallelism() {
            Ok(count) => {
                info!(target: targets::CORE, workers_count = count, "detected HTTP server worker(s) from the CPU affinity mask and CPU limit");
                Some(count)
            }
            Err(err) => {
                warn!(target: targets::CORE, error = %err, "failed to detect the container's CPU limit, falling back to one HTTP server worker per CPU in the cpuset");
                None
            }
        },
        HttpWorkersConfig::Count(count) => Some(count),
    }
}

/// Counts the CPUs in the process' affinity mask, the cgroup cpuset on Linux.
#[cfg(target_os = "linux")]
fn cpuset_cpu_count() -> Option<std::num::NonZeroUsize> {
    // shortcut: `cpu_set_t` holds 1024 CPUs, larger masks fail and fall back to ntex's count
    // SAFETY: `set` is a zeroed `cpu_set_t` and the kernel writes at most its size into it
    let count = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return None;
        }
        libc::CPU_COUNT(&set)
    };
    std::num::NonZeroUsize::new(usize::try_from(count).ok()?)
}

/// Other platforms have no cgroup quota, so ntex's count already is the cpuset size.
#[cfg(not(target_os = "linux"))]
fn cpuset_cpu_count() -> Option<std::num::NonZeroUsize> {
    None
}

/// Raises the soft open files limit up to the hard one on start
#[cfg(unix)]
fn raise_open_files_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes into `limit`
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let previous = limit.rlim_cur;
    // capped at 1<<20 like Node, Bun and Deno: an unlimited hard limit can't be the soft one, and
    // a huge soft limit breaks programs that read it into an int
    #[allow(unused_mut)]
    let mut target = limit.rlim_max.min(1 << 20);

    // macOS refuses anything above kern.maxfilesperproc, even when the hard limit is unlimited
    #[cfg(target_os = "macos")]
    {
        let mut max: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: the name is nul-terminated and `max` and `len` describe a c_int buffer
        let ok = unsafe {
            libc::sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&mut max as *mut libc::c_int).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        if ok && max > 0 {
            target = target.min(max as libc::rlim_t);
        }
    }

    if target <= previous {
        return;
    }
    limit.rlim_cur = target;
    // SAFETY: setrlimit only reads `limit`
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        warn!(target: targets::CORE, limit = previous, error = %std::io::Error::last_os_error(), "failed to raise the open files limit");
    }
}

#[cfg(not(unix))]
fn raise_open_files_limit() {}

pub fn build_http_service_config(router_config: &HiveRouterConfig) -> HttpServiceConfig {
    let keep_alive = to_ntex_keep_alive(router_config.keep_alive());
    let header_read_timeout =
        to_ntex_seconds(router_config.traffic_shaping.router.header_read_timeout);

    let max_request_header_size = router_config.limits.max_request_header_size.to_bytes() as usize;
    // ntex's parse buffer must fit the whole request head, otherwise limits
    // above its 64KiB default would be unreachable; the exact per-request
    // limit is enforced in the pipeline (`graphql_request_handler`)
    let max_head_size = max_request_header_size.max(64 * 1024);

    let config = HttpServiceConfig::new()
        .set_keepalive(keep_alive)
        // time allowed to receive the complete request head, zero disables it. the interval and
        // the cumulative limit are both the timeout, so slow clients get no extension past it and
        // values above ntex's default 16s limit aren't capped. the body has its own deadline,
        // see `read_body_stream`
        .set_headers_read_rate(header_read_timeout, header_read_timeout, 256)
        .set_max_buf_size(max_head_size)
        // ntex limits the request line to 16KiB by default, which rejects large graphql GET
        // queries with 414, so the line is bounded by the head limit alone
        .set_max_start_line_size(max_head_size);

    if router_config.websocket.enabled && router_config.websocket.permessage_deflate {
        config.set_ws_deflate(ntex::ws::DeflateConfig::new())
    } else {
        config
    }
}

/// Runs the router with its HTTP server, until it's stopped.
///
/// The process needs a rustls crypto provider first: [`init_rustls_crypto_provider`] installs
/// the one this crate is built with, and an application can install another. Fails with
/// [`RouterInitError::NoCryptoProvider`] when there's none.
pub async fn router_entrypoint(plugin_registry: PluginRegistry) -> Result<(), RouterInitError> {
    // first, as it's about the binary and not its config
    if !has_rustls_crypto_provider() {
        return Err(RouterInitError::NoCryptoProvider);
    }

    if cfg!(debug_assertions) && std::env::var("CARGO").is_err() {
        eprintln!("WARNING: You are running Hive Router using a debug binary, which is not recommended for production use.");
        eprintln!("  Please consider to use the official binary / Docker image instead:");
        eprintln!("    https://the-guild.dev/graphql/hive/docs/router/getting-started");
        eprintln!("  Or, if you are building with custom plugins, refer to the documentation for building from source:");
        eprintln!("    https://the-guild.dev/graphql/hive/docs/router/customizations/plugin-system/usage#build-your-router");
    }

    let config_path = std::env::var("ROUTER_CONFIG_FILE_PATH").ok();
    let router_config = load_config(config_path)?.into_static();
    let telemetry = telemetry::Telemetry::init_global(router_config)?;
    for warning in router_config.from_env_warnings() {
        info!(target: targets::CONFIG, "{warning}");
    }
    let prometheus = telemetry
        .prometheus
        .as_ref()
        .and_then(|prom| prom.to_attached());
    info!(target: targets::CORE, version = ROUTER_VERSION, "hive-router starting...");
    raise_open_files_limit();
    let addr = router_config.address();
    let graphql_path = router_config.graphql_path().to_string();
    let websocket_path = router_config.websocket_path().map(|p| p.to_string());
    let callback_conf = router_config.callback_conf().cloned();
    let workers = resolve_http_workers(router_config.workers());
    let mut runtime =
        RouterRuntime::start(router_config, telemetry, plugin_registry, false).await?;
    let shared_state = runtime.shared_state.clone();

    let shared_state_clone = shared_state.clone();
    let app_state = RouterAppState {
        shared: shared_state.clone(),
        schema: runtime.schema_state.clone(),
    };

    // when `listen` is set, the callback route lives on a dedicated server bound to that address
    // otherwise, the callback route is mounted on the main server on the `callback_path`
    let callback_path = match callback_conf {
        Some(CallbackConfig {
            listen: Some(listen),
            ref path,
            ..
        }) => {
            let cb_path = path.to_string();
            let cb_addr = listen.to_string();
            let cb_state = app_state.clone();
            // the callback handler reads the subscriptions map and telemetry from the same
            // typed state as the main server, every worker gets a cheap arc clone of it
            let mut cb_server_builder = web::HttpServer::with_config(
                async move || Ok::<_, std::io::Error>(cb_state.clone()),
                async move |_| {
                    let cb_path = cb_path.clone();
                    web::App::<RouterAppState>::new()
                        .configure(move |m| add_callback_handler(m, &cb_path))
                },
            );
            if let Some(workers) = workers {
                info!(
                    target: targets::CORE,
                    workers_count = workers,
                    "configuring HTTP callback server worker(s)",
                );
                cb_server_builder = cb_server_builder.workers(workers.get());
            }
            let cb_cfg = SharedCfg::new("HIVE_ROUTER_CALLBACK")
                .add(build_http_service_config(router_config));
            let cb_server = cb_server_builder
                // see `affinity` on the main server below
                .affinity(ntex::server::Affinity::Disabled)
                .graceful_shutdown_timeout(router_config.shutdown_timeout())
                .bind(&cb_addr, cb_cfg)
                .map_err(|err| RouterInitError::HttpCallbackServerBindError(cb_addr, err))?
                .run();

            runtime
                .bg_tasks_manager
                .register_task(CallbackServer::from(cb_server));

            None
        }
        Some(ref cb) => Some(cb.path.to_string()),
        None => None,
    };

    // after callback config check because there we decide if callback_path should be set
    let paths = RouterPaths::new(graphql_path.clone(), websocket_path, callback_path);
    paths.detect_conflicts(&prometheus)?;

    let graphql_path = graphql_path.to_string();
    let long_lived_client_limit_service =
        LongLivedClientLimitService::new(shared_state.router_config);
    let response_compression_service = ResponseCompressionService::new(shared_state.router_config);

    // every worker gets a cheap arc clone of the typed state, handlers get it by reference
    let mut server = web::HttpServer::with_config(
        async move || Ok::<_, std::io::Error>(app_state.clone()),
        async move |_| {
            let landing_page_path = graphql_path.clone();
            let prometheus = prometheus.clone();
            let long_lived_client_limit_service = long_lived_client_limit_service.clone();
            let response_compression_service = response_compression_service.clone();
            let paths_for_plugin = paths.clone();
            // the first registered middleware is the outermost layer
            web::App::<RouterAppState>::new()
                // first: the outermost layer, so it's the final thing touching the response body
                // before it reaches the socket - everything below still sees the real,
                // uncompressed size/content (RequestSummaryService's logged size included).
                .middleware(response_compression_service)
                .middleware(RequestIdentifiersService)
                .middleware(RequestSummaryService::new(&graphql_path))
                .middleware(PluginService::new(
                    paths_for_plugin,
                    prometheus.as_ref().map(|p| p.endpoint.clone()),
                ))
                .middleware(long_lived_client_limit_service)
                // `App::configure` can only be called once, so both registrations share it
                .configure(|m| {
                    configure_ntex_app(m, &paths, prometheus);
                    if let Some(ref callback) = paths.callback {
                        // callback path will be some only if callback is enabled and if
                        // its listen is not configured to be on another server
                        add_callback_handler(m, callback);
                    }
                })
                .default_service(web::to(move || {
                    landing_page_handler(landing_page_path.clone())
                }))
        },
    );

    if let Some(workers) = workers {
        info!(target: targets::CORE, workers_count = workers, "configuring HTTP server worker(s)");
        server = server.workers(workers.get());
    }

    let cfg = SharedCfg::new("HIVE_ROUTER").add(build_http_service_config(router_config));

    // ntex pins workers to cores by default, but the plan ignores cgroup cpu quotas and
    // starts at the same core for every server (main, callback, metrics) and every pod on
    // the node. blocking pool threads inherit the pin too, so let the os scheduler place them
    //
    // with no pinning, ntex's default balancing picks the less busy of two random workers.
    // when many connections open at once, the worker that was just busy looks busy for all
    // of them and can end up with none, sitting idle while the others queue. hand them out
    // in turn instead.
    server = server
        .affinity(ntex::server::Affinity::Disabled)
        .load_balancing(ntex::server::LoadBalancing::RoundRobin)
        .graceful_shutdown_timeout(router_config.shutdown_timeout());

    let tls_config = shared_state_clone
        .router_config
        .traffic_shaping
        .router
        .tls
        .as_ref();

    let server = if let Some(tls_config) = tls_config {
        let rustls_config = tls::build_rustls_config(tls_config)?;
        server.bind_rustls(&addr, &rustls_config, cfg)
    } else {
        server.bind(&addr, cfg)
    }
    .map_err(|err| RouterInitError::HttpServerBindError(addr.to_string(), err))?
    .run();
    ntex::rt::spawn(cancel_on_server_stop(
        server.clone(),
        shared_state_clone.server_shutdown.clone(),
    ));
    let maybe_error = server.await.map_err(RouterInitError::HttpServerStartError);

    info!(target: targets::CORE, "router stopped, clearing background tasks");
    runtime.shutdown().await;

    maybe_error
}

pub async fn invoke_shutdown_hooks(shared_state: &RouterSharedState) {
    if let Some(plugins) = &shared_state.plugins {
        debug!(target: targets::CORE, "invoking plugin shutdown hooks");

        for plugin in plugins.as_ref() {
            plugin.on_shutdown().await;
        }
    }
}

pub async fn configure_app_from_config(
    router_config: &'static HiveRouterConfig,
    telemetry_context: TelemetryContext,
    bg_tasks_manager: &mut background_tasks::BackgroundTasksManager,
    plugin_registry: PluginRegistry,
) -> Result<(Arc<RouterSharedState>, Arc<SchemaState>), RouterInitError> {
    configure_app(
        router_config,
        telemetry_context,
        bg_tasks_manager,
        plugin_registry,
        false,
    )
    .await
}

/// `in_process`: the router is embedded in an application and runs operations on the
/// application's runtime, not behind the HTTP server.
pub(crate) async fn configure_app(
    router_config: &'static HiveRouterConfig,
    telemetry_context: TelemetryContext,
    bg_tasks_manager: &mut background_tasks::BackgroundTasksManager,
    plugin_registry: PluginRegistry,
    in_process: bool,
) -> Result<(Arc<RouterSharedState>, Arc<SchemaState>), RouterInitError> {
    let jwt_runtime = match router_config.jwt.is_jwt_auth_enabled() {
        true => Some(JwtAuthRuntime::init(bg_tasks_manager, &router_config.jwt).await?),
        false => None,
    };

    let plugins_arc = plugin_registry.initialize_plugins(router_config, bg_tasks_manager)?;

    let active_subscriptions =
        ActiveSubscriptions::new(router_config.subscriptions.broadcast_capacity);
    let storage_manager = Arc::new(StorageManager::new(&router_config.storages)?);
    let telemetry_context_arc = Arc::new(telemetry_context);

    let (persisted_documents_background_tasks, persisted_documents_background_task) =
        PersistedDocumentsBackgroundTasks::new();
    bg_tasks_manager.register_graceful_task(persisted_documents_background_task);
    let (hive_usage_reporting_background_tasks, hive_usage_reporting_background_task) =
        HiveUsageReportingBackgroundTasks::new();
    bg_tasks_manager.register_graceful_task(hive_usage_reporting_background_task);

    let schema_state = SchemaState::new_from_config(
        bg_tasks_manager,
        telemetry_context_arc.clone(),
        router_config,
        plugins_arc.clone(),
        active_subscriptions.clone(),
        storage_manager.clone(),
        persisted_documents_background_tasks,
        hive_usage_reporting_background_tasks,
        in_process,
    )
    .await?;
    let schema_state_arc = Arc::new(schema_state);

    let validation_options = ValidationOptions {
        disable_int_value_range_validation: router_config
            .validation
            .disable_int_value_range_validation,
        disable_unknown_input_fields_validation: router_config
            .validation
            .disable_unknown_input_fields_validation,
    };
    let mut validation_plan = default_rules_validation_plan_with_options(validation_options);
    if let Some(max_depth_config) = &router_config.limits.max_depth {
        validation_plan.add_rule(Box::new(MaxDepthRule {
            config: max_depth_config.clone(),
        }));
    }
    if let Some(max_directives_config) = &router_config.limits.max_directives {
        validation_plan.add_rule(Box::new(MaxDirectivesRule {
            config: max_directives_config.clone(),
        }));
    }
    // with `@defer` off it isn't in the schema, and `KnownDirectives` rejects it
    if router_config.defer.enabled {
        validation_plan.add_rule(Box::new(DeferDirectiveOnRootField::new()));
        validation_plan.add_rule(Box::new(DeferInSubscriptionRule));
        validation_plan.add_rule(Box::new(DeferDirectiveLabel::new()));
        if let Some(config) = &router_config.limits.max_defers {
            validation_plan.add_rule(Box::new(MaxDefersRule {
                config: config.clone(),
            }));
        }
    }
    if let Some(max_aliases_config) = &router_config.limits.max_aliases {
        validation_plan.add_rule(Box::new(MaxAliasesRule {
            config: max_aliases_config.clone(),
        }));
    }
    let response_cache = crate::response_cache::ResponseCache::from_config(
        &router_config.response_cache,
        telemetry_context_arc.metrics.response_cache.clone(),
    )
    .await?;
    if let Some(response_cache) = &response_cache {
        start_invalidation_endpoint(
            router_config,
            response_cache,
            &schema_state_arc,
            bg_tasks_manager,
        )
        .await?;
    }
    let metrics_enabled = router_config.telemetry.metrics.is_enabled();
    let shared_state = Arc::new(RouterSharedState::new(
        router_config,
        jwt_runtime,
        validation_plan,
        validation_options,
        telemetry_context_arc.clone(),
        plugins_arc,
        active_subscriptions.clone(),
        storage_manager,
        response_cache,
    )?);

    if metrics_enabled {
        register_cache_size_observers(
            telemetry_context_arc,
            shared_state.clone(),
            schema_state_arc.clone(),
        );
    }

    Ok((shared_state, schema_state_arc))
}

/// Binds the response cache invalidation endpoint, when it's on, and runs it in the
/// background.
async fn start_invalidation_endpoint(
    router_config: &'static HiveRouterConfig,
    response_cache: &Arc<crate::response_cache::ResponseCache>,
    schema_state: &Arc<SchemaState>,
    bg_tasks_manager: &mut background_tasks::BackgroundTasksManager,
) -> Result<(), RouterInitError> {
    use crate::response_cache::{invalidation::InvalidationServer, ResponseCacheError};

    let config = &router_config.response_cache.invalidation;
    if !config.enabled {
        return Ok(());
    }
    let shared_key = config
        .checked_shared_key()
        .map_err(ResponseCacheError::Invalidation)?;
    let schema_state = Arc::clone(schema_state);
    let server = InvalidationServer::bind(
        config.listen,
        config.path.clone(),
        shared_key,
        Arc::clone(response_cache),
        Arc::new(move || schema_state.loaded_metadata()),
    )
    .await
    .map_err(|e| {
        ResponseCacheError::Invalidation(format!("failed to bind {}: {e}", config.listen))
    })?;
    info!(target: targets::CORE, address = %config.listen, path = config.path, "response cache invalidation endpoint listening");
    bg_tasks_manager.register_task(server);
    Ok(())
}

/// The application state of the router's web servers.
///
/// Every worker holds a clone of it, and state-aware handlers receive it by reference,
/// so cloning only bumps the reference counts of the shared values.
#[derive(Clone)]
pub struct RouterAppState {
    pub shared: Arc<RouterSharedState>,
    pub schema: Arc<SchemaState>,
}

impl web::State for RouterAppState {
    type Error = web::DefaultError;
}

#[derive(Clone)]
pub struct RouterPaths {
    pub graphql: String,
    websocket: Option<String>,
    callback: Option<String>,
    pub health: String,
    pub readiness: String,
}

impl RouterPaths {
    pub fn new(graphql: String, websocket: Option<String>, callback: Option<String>) -> Self {
        RouterPaths {
            graphql,
            websocket,
            callback,
            health: "/health".to_string(),
            readiness: "/readiness".to_string(),
        }
    }

    pub fn detect_conflicts(
        &self,
        prometheus: &Option<PrometheusAttached>,
    ) -> Result<(), RouterInitError> {
        // A pair of context and actual path (only include optional paths when present)
        let mut paths = vec![
            ("graphql", self.graphql.as_str()),
            ("health", self.health.as_str()),
            ("readiness", self.readiness.as_str()),
        ];

        if let Some(ws) = self.websocket.as_deref() {
            // its safe to have graphql and websocket on same path
            if ws != self.graphql.as_str() {
                paths.push(("websocket", ws));
            }
        }

        if let Some(cb) = self.callback.as_deref() {
            paths.push(("callback", cb));
        }

        if let Some(prom) = prometheus {
            paths.push(("prometheus", prom.endpoint.as_str()));
        }

        for (name_a, path_a) in &paths {
            let conflict = paths
                .iter()
                .find(|(name_b, path_b)| name_a != name_b && path_a == path_b);

            if let Some((name_b, _)) = conflict {
                return Err(RouterInitError::EndpointConflict {
                    endpoint_name_one: (*name_a).to_string(),
                    endpoint_name_two: (*name_b).to_string(),
                    endpoint: (*path_a).to_string(),
                });
            }
        }

        Ok(())
    }
}

pub fn add_callback_handler(cfg: &mut web::ServiceConfig<RouterAppState>, callback_path: &str) {
    let callback_route = format!(
        "{}/{{subscription_id}}",
        callback_path.trim_end_matches('/'),
    );
    cfg.route(&callback_route, web::post().to_with_state(handler));
}

pub fn configure_ntex_app(
    cfg: &mut web::ServiceConfig<RouterAppState>,
    paths: &RouterPaths,
    prometheus: Option<PrometheusAttached>,
) {
    if let Some(websocket) = &paths.websocket {
        cfg.service(
            web::resource(websocket.as_str())
                // guard ensures this resource is only matched for actual ws upgrade requests,
                // so a plain GET to the same path (e.g. graphql GET request) falls through
                // to the next registered resource instead of hitting the ws handshake
                .guard(web::guard::fn_guard(|head| {
                    head.headers()
                        .get(ntex::http::header::UPGRADE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
                }))
                .route(web::get().to_with_state(ws_index)),
        );
    }

    cfg.route(
        paths.graphql.as_str(),
        web::to_with_state(graphql_endpoint_handler),
    )
    .route(paths.health.as_str(), web::to(health_check_handler))
    .route(
        paths.readiness.as_str(),
        web::to_with_state(readiness_check_handler),
    );

    if let Some(prom) = prometheus {
        let registry = prom.registry;
        cfg.route(
            prom.endpoint.as_str(),
            web::get().to(move || {
                let registry = registry.clone();
                async move { telemetry::build_metrics_response(&registry) }
            }),
        );
    }

    // Enables /graphql/sha256:12345 cases for persisted documents
    if paths.graphql != "/" {
        cfg.service(
            web::scope(paths.graphql.as_str())
                .default_service(web::to_with_state(graphql_endpoint_handler)),
        );
    }
}

/// Initializes the rustls cryptographic provider for the entire process.
///
/// Rustls requires a cryptographic provider to be set as the default before any TLS operations occur.
/// Installs the one the crate is built with: AWS-LC, with the `aws-lc-rs` feature, which is on by
/// default, and `ring` with the `ring` feature alone.
///
/// This function should be called early in the application startup, before any rustls-based TLS
/// connections are established.
/// In the hive-router binary and docker image, it's called automatically during router initialization.
/// This ensures that all TLS operations throughout the application can use the configured provider.
///
/// This function can only be called successfully once per process.
/// Subsequent calls will log a warning, but will not fail.
///
///
/// This allows consumers of the `hive-router` crate to use their own cryptographic provider if needed,
/// by calling this function or setting their own provider before initializing the router.
///
/// This function does not return an error. If the provider is already installed, it logs a warning.
pub fn init_rustls_crypto_provider() {
    #[cfg(feature = "aws-lc-rs")]
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    #[cfg(not(feature = "aws-lc-rs"))]
    let provider = rustls::crypto::ring::default_provider();

    if provider.install_default().is_err() {
        error!(target: targets::TLS, "rustls crypto provider already installed, ignoring");
    }
}

/// Whether the process has a rustls crypto provider. Both ways to start the router check it
/// before they set up anything, as the router panics later without one, and where depends on
/// the build and the config. reqwest panics when it creates a client (the Hive CDN's, say): the
/// router compiles it without a crypto backend of its own. rustls picks its backend by itself
/// when the build has one, and panics on its first TLS config when the build has both.
pub(crate) fn has_rustls_crypto_provider() -> bool {
    rustls::crypto::CryptoProvider::get_default().is_some()
}

#[macro_export]
macro_rules! configure_global_allocator {
    () => {
        #[global_allocator]
        static GLOBAL: RouterGlobalAllocator = RouterGlobalAllocator;
    };
}

#[cfg(test)]
mod crypto_provider_tests {
    use super::{error::RouterInitError, router_entrypoint, PluginRegistry};

    #[ntex::test]
    async fn router_entrypoint_fails_without_a_crypto_provider() {
        // each test runs in a process of its own, so nothing installed one here. That doesn't
        // hold when the tests share a process, and one of the others got to it first
        if rustls::crypto::CryptoProvider::get_default().is_some() {
            return;
        }

        let result = router_entrypoint(PluginRegistry::new()).await;

        assert!(
            matches!(result, Err(RouterInitError::NoCryptoProvider)),
            "unexpected result: {result:?}"
        );
    }
}

#[cfg(test)]
mod to_ntex_keep_alive_tests {
    use super::to_ntex_keep_alive;
    use ntex::{http::KeepAlive, time::Seconds};
    use std::time::Duration;

    #[test]
    fn keeps_whole_seconds() {
        assert_eq!(
            to_ntex_keep_alive(Duration::from_secs(80)),
            KeepAlive::Timeout(Seconds(80))
        );
    }

    #[test]
    fn rounds_partial_seconds_up() {
        assert_eq!(
            to_ntex_keep_alive(Duration::from_millis(1)),
            KeepAlive::Timeout(Seconds(1))
        );
        assert_eq!(
            to_ntex_keep_alive(Duration::from_millis(1500)),
            KeepAlive::Timeout(Seconds(2))
        );
    }

    #[test]
    fn disables_keep_alive_for_zero() {
        assert_eq!(
            to_ntex_keep_alive(Duration::from_secs(0)),
            KeepAlive::Disabled
        );
    }

    #[test]
    fn clamps_oversized_durations() {
        assert_eq!(
            to_ntex_keep_alive(Duration::from_secs(u64::from(u16::MAX) + 1)),
            KeepAlive::Timeout(Seconds(u16::MAX))
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod resolve_http_workers_tests {
    use super::*;

    // `available_parallelism` is the affinity mask capped by the cgroup quota, so the plain
    // mask count `cpuset` uses can never be smaller
    #[test]
    fn cpuset_counts_the_affinity_mask_ignoring_the_cpu_quota() {
        let cpuset = resolve_http_workers(HttpWorkersConfig::Cpuset)
            .expect("the affinity mask should be readable");
        let container = std::thread::available_parallelism().unwrap();
        assert!(
            cpuset >= container,
            "cpuset {cpuset} < container {container}"
        );
    }
}
