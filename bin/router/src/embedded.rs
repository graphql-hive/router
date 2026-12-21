//! Runs the router inside another application, without its HTTP server.

use std::{
    collections::HashMap,
    convert::Infallible,
    ops::ControlFlow,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant},
};

use http::{header::RETRY_AFTER, HeaderValue, Method, StatusCode};
use ntex::{
    http::{
        body::{Body, ResponseBody},
        HeaderMap,
    },
    router::Path,
    url::Url,
    util::Bytes,
    web,
};
use serde::de::DeserializeOwned;
use sonic_rs::Value;
use tokio::sync::{oneshot, RwLock};
use tracing::{error, info, warn, Instrument};

use crate::{
    config::{supergraph::SupergraphSource, HiveRouterConfig},
    error::RouterInitError,
    executor::{
        coprocessor::stages::graphql::GraphqlResponseParts,
        headers::response::ResponseHeaderSink,
        hooks::{on_graphql_params::GraphQLParams, on_supergraph_load::SupergraphSnapshot},
        plugin_context::{PluginContext, PluginRequestState, RouterHttpRequest},
        request_context::SharedRequestContext,
    },
    pipeline::{
        client_identification::identify_client,
        error::{pipeline_error_response, InternalPipelineError, PipelineError},
        execution_request::{OperationPreparation, OperationPreparationResult},
        header::{ResponseMode, SingleContentType},
        operation::{execute_operation, OperationOutcome, OperationRequest, Transport},
        persisted_documents::types::PersistedDocumentId,
        request_view::RequestView,
        timeout::handle_timeout_on_tokio,
        usage_reporting,
    },
    router_runtime::RouterRuntime,
    schema_state::SelectedSupergraph,
    telemetry::{
        logging::{
            request_id::WithRequestIdentifiers, summary, summary::WithRequestSummary, targets,
        },
        traces::{spans::graphql::GraphQLOperationSpan, InProcessTracing, WithInProcessTracing},
        HeaderExtractor, Telemetry,
    },
    PluginRegistry, RouterSharedState, SchemaState,
};

/// A router running inside another application, without its own HTTP server.
///
/// [`Router::builder`] starts the router on the caller's Tokio runtime. The router's startup
/// and its background work (supergraph polling, JWKS refresh, usage reporting, the tasks
/// plugins register) run on one thread the router owns, `hive-router`. That thread runs an
/// ntex runtime on top of the caller's Tokio runtime, so plugins that spawn on ntex keep
/// working. No second Tokio runtime is created.
///
/// `Router` is cheap to clone. Call [`Router::shutdown`] to stop it gracefully. Dropping the
/// last clone stops it too, without waiting.
///
/// The router also stops when that Tokio runtime does, as when `main` returns, and then
/// without the graceful part: its telemetry isn't flushed and the plugins' `on_shutdown`
/// doesn't run. The runtime's shutdown waits for the router's thread to stop, for
/// `http.shutdown_timeout` at most, and that's for each router on the runtime. So call
/// [`Router::shutdown`] before the runtime stops. A `Router` that outlives its runtime is shut
/// down: it isn't ready, and [`Router::execute`] fails with [`ExecuteError::ShutDown`], from
/// other runtimes too.
///
/// A router thread that's busy for longer than `http.shutdown_timeout` (blocked in a plugin,
/// say) is left behind: the runtime stops without it. When the thread gets back to its work,
/// what it polls next that uses a timer panics with `A Tokio 1.x context was found, but it is
/// being shutdown`. The thread ends either way, but the panic is printed, and it aborts an
/// application built with `panic = "abort"`.
#[derive(Clone)]
pub struct Router {
    inner: Arc<RouterInner>,
}

struct RouterInner {
    shared_state: Arc<RouterSharedState>,
    schema_state: Arc<SchemaState>,
    /// The configured GraphQL endpoint. Operations executed in-process appear to plugins and
    /// coprocessors as a `POST` to it.
    graphql_uri: Url,
    graphql_path: Path<Url>,
    /// [`RouterBuilder::spans`]
    spans: bool,
    lifecycle: Arc<Lifecycle>,
    /// Asks the router thread to shut down, with a sender for its acknowledgement. Dropped
    /// with the last `Router`, which also tells the thread to shut down.
    shutdown: Mutex<Option<oneshot::Sender<oneshot::Sender<()>>>>,
}

/// What the `Router`s share with the router thread, and with the [`RuntimeWatch`].
struct Lifecycle {
    /// The router runs no more operations. Set by [`Router::shutdown`], and without it when
    /// the router's Tokio runtime stops ([`RuntimeWatch`]) or its thread ends
    /// ([`ShutDownWithTheThread`]): what the router relies on is gone then.
    shut_down: AtomicBool,
    /// Tracks the operations that are running, so shutdown can wait for them. Each one holds
    /// a read lock for as long as it runs. The router thread takes the write lock before it
    /// stops the router, and nothing else does.
    in_flight: RwLock<()>,
}

/// Held by the router thread, so the router is shut down when the thread ends, however it
/// does: the runtime stopped under it, or it unwinds.
struct ShutDownWithTheThread(Arc<Lifecycle>);

impl Drop for ShutDownWithTheThread {
    fn drop(&mut self) {
        self.0.shut_down.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RouterBuildError {
    #[error(transparent)]
    Init(#[from] RouterInitError),
    #[error("Router::builder(..).build() must be called from within a Tokio runtime")]
    NoTokioRuntime,
    #[error("failed to start the router thread: {0}")]
    ThreadSpawn(std::io::Error),
    #[error("the router thread stopped before the router started")]
    ThreadStopped,
    #[error("no rustls crypto provider is installed for the process: call `hive_router::init_rustls_crypto_provider()`, or install another one, before building the router")]
    NoCryptoProvider,
}

impl Router {
    /// Configures a router. The config is kept for the life of the process.
    pub fn builder(config: HiveRouterConfig) -> RouterBuilder {
        RouterBuilder {
            config,
            plugins: PluginRegistry::new(),
            spans: false,
        }
    }

    /// Whether the router can run operations. Use this for the application's readiness probe.
    ///
    /// The configured supergraph loads in the background after [`RouterBuilder::build`]
    /// returns. Until then, [`Router::execute`] responds with `503 Service Unavailable` and a
    /// `Retry-After` header, as the HTTP server does, unless the operation brings its own
    /// supergraph with [`ExecutionRequest::supergraph`]. With `supergraph.source: plugin`
    /// there's nothing to load, and the router is ready once it's started.
    ///
    /// A supergraph the router can't use is logged as an error and not loaded: the one
    /// before it keeps serving, and when there's none, the router stays not ready. That
    /// covers a supergraph that sends queries and mutations to a subgraph over WebSocket
    /// (see [`RouterBuilder::build`]).
    ///
    /// A router that's shut down isn't ready, whether [`Router::shutdown`] was called or its
    /// Tokio runtime stopped.
    pub fn is_ready(&self) -> bool {
        let inner = &*self.inner;
        // there's no configured supergraph to wait for when each operation brings its own
        let supergraph_per_operation = matches!(
            inner.shared_state.router_config.supergraph,
            SupergraphSource::Plugin
        );

        !inner.lifecycle.shut_down.load(Ordering::Relaxed)
            && (supergraph_per_operation || inner.schema_state.has_configured_supergraph())
    }

    /// Waits for the operations that are running, then stops the background tasks, flushes
    /// telemetry and runs the plugins' `on_shutdown`, and returns. Calling it again, or from
    /// another clone, returns right away.
    ///
    /// [`Router::execute`] fails with [`ExecuteError::ShutDown`] from the moment this is
    /// called. Running operations get `http.shutdown_timeout` to finish, as requests to the
    /// HTTP server do. The router stops when that passes, even if some are still running.
    ///
    /// The router thread does the waiting and the stopping. Dropping this future doesn't
    /// interrupt them.
    pub async fn shutdown(&self) {
        self.inner
            .lifecycle
            .shut_down
            .store(true, Ordering::Relaxed);
        let shutdown = self
            .inner
            .shutdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(shutdown) = shutdown else {
            return;
        };

        let (done_tx, done_rx) = oneshot::channel();
        if shutdown.send(done_tx).is_ok() {
            // `Err` means the router thread is gone already
            let _ = done_rx.await;
        }
    }
}

pub struct RouterBuilder {
    config: HiveRouterConfig,
    plugins: PluginRegistry,
    spans: bool,
}

impl RouterBuilder {
    /// The plugins the config can enable.
    pub fn plugins(mut self, plugins: PluginRegistry) -> Self {
        self.plugins = plugins;
        self
    }

    /// Whether the router creates its own spans for the operations it runs: the operation,
    /// its parsing, validation, planning and execution, and each subgraph request. Off by
    /// default.
    ///
    /// The spans go to the application's `tracing` subscriber, with the target `hive-router`,
    /// under the span that's current when [`Router::execute`] is called. This setting is this
    /// router's alone: it doesn't change what other routers in the process do.
    ///
    /// The `graphql.operation` span is an `internal` one (its `otel.kind`), not the `server`
    /// span it is in the router's HTTP server: the application owns the span of the request
    /// it serves.
    pub fn spans(mut self, enabled: bool) -> Self {
        self.spans = enabled;
        self
    }

    /// Starts the router and returns once it's ready: plugins are initialized and background
    /// tasks are running.
    ///
    /// Doesn't install a tracing subscriber or global OpenTelemetry providers. The router's
    /// logs go to the subscriber the application installed, and so do its spans, when
    /// [`RouterBuilder::spans`] turns them on.
    ///
    /// Doesn't install a rustls crypto provider either. There's one per process, so the
    /// application picks it, before calling this:
    /// [`init_rustls_crypto_provider`](crate::init_rustls_crypto_provider) installs the one
    /// this crate is built with, which is AWS-LC unless the `ring` feature replaces the default
    /// ones. Fails with [`RouterBuildError::NoCryptoProvider`] when there's none.
    ///
    /// The supergraph isn't loaded yet when this returns, so what's wrong with it isn't
    /// reported here: see [`Router::is_ready`]. One case is specific to a router that runs
    /// in-process. Queries and mutations can't go to a subgraph over WebSocket yet, so a
    /// supergraph is refused when one of its subgraphs takes subscriptions over WebSocket
    /// (`subscriptions.websocket`) and resolves to `traffic_shaping`
    /// `websocket.execute_mode: websocket`. The setting alone is fine when no subgraph ends
    /// up with it, or when a subgraph overrides it with `http`.
    pub async fn build(self) -> Result<Router, RouterBuildError> {
        let tokio_handle =
            tokio::runtime::Handle::try_current().map_err(|_| RouterBuildError::NoTokioRuntime)?;
        if !crate::has_rustls_crypto_provider() {
            return Err(RouterBuildError::NoCryptoProvider);
        }
        let router_config = self.config.into_static();
        let plugins = self.plugins;
        let spans = self.spans;

        let (started_tx, started_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<oneshot::Sender<()>>();
        let (runtime_alive_tx, runtime_stopping_rx) = oneshot::channel::<Infallible>();
        let (router_thread_alive_tx, router_thread_alive_rx) =
            std::sync::mpsc::channel::<Infallible>();
        let lifecycle = Arc::new(Lifecycle {
            shut_down: AtomicBool::new(false),
            in_flight: RwLock::new(()),
        });
        let router_lifecycle = lifecycle.clone();
        let thread_lifecycle = ShutDownWithTheThread(lifecycle.clone());

        std::thread::Builder::new()
            .name("hive-router".into())
            .spawn(move || {
                // Declared first, so it's dropped last: by then this thread polls nothing
                // anymore, also when it unwinds. `RuntimeWatch` waits for that.
                let _polling = router_thread_alive_tx;
                // Dropped before `_polling`: the router is shut down by the time the runtime's
                // shutdown stops waiting for this thread.
                let _shut_down = thread_lifecycle;
                // ntex runs on the Tokio runtime it finds entered on its thread
                let _tokio = tokio_handle.enter();
                ntex::rt::System::build()
                    .name("hive-router")
                    .build(ntex::rt::DefaultRuntime)
                    .block_on(async move {
                        tokio::select! {
                            // the runtime is checked first, each time this thread wakes
                            biased;
                            // `Err`, as nothing is ever sent: `RuntimeWatch` dropped the sender
                            _ = runtime_stopping_rx => warn!(
                                target: targets::CORE,
                                "the Tokio runtime of the embedded router stopped before the router did: its telemetry isn't flushed and the plugins' `on_shutdown` doesn't run. Call `Router::shutdown` before the runtime stops"
                            ),
                            () = run_router(
                                router_config,
                                plugins,
                                started_tx,
                                shutdown_rx,
                                router_lifecycle,
                            ) => {}
                        }
                    });
            })
            .map_err(RouterBuildError::ThreadSpawn)?;

        tokio::spawn(
            RuntimeWatch {
                runtime_alive: Some(runtime_alive_tx),
                router_thread_alive: router_thread_alive_rx,
                wait: router_config.http.shutdown_timeout,
                lifecycle: lifecycle.clone(),
            }
            .until_the_router_thread_ends(),
        );

        let (shared_state, schema_state) = started_rx
            .await
            .map_err(|_| RouterBuildError::ThreadStopped)??;

        let graphql_uri: Url = router_config
            .graphql_path()
            .parse()
            .unwrap_or_else(|_| Url::from_static("/graphql"));

        Ok(Router {
            inner: Arc::new(RouterInner {
                shared_state,
                schema_state,
                graphql_path: Path::new(graphql_uri.clone()),
                graphql_uri,
                spans,
                lifecycle,
                shutdown: Mutex::new(Some(shutdown_tx)),
            }),
        })
    }
}

/// Stops the router thread when the application's Tokio runtime stops under it, as when `main`
/// returns without a call to [`Router::shutdown`].
///
/// The router thread polls its tasks on that runtime, and a timer panics when it's polled
/// after its runtime's timers are gone. A runtime drops its tasks before it stops its timers,
/// so a task holds this, and its drop holds the runtime there until the router thread polls
/// nothing anymore. A check on the router thread alone can't do that: the thread may be in
/// the middle of a turn, with timers still to poll in it.
///
/// The runtime isn't held forever for a thread that's stuck: after `wait` it stops, and what
/// that thread polls next that uses a timer panics. The thread ends either way: Tokio catches
/// the panic of a task, and one in the router's own start or stop unwinds the thread.
struct RuntimeWatch {
    /// Dropped to tell the router thread that the runtime is stopping. `None` once the router
    /// thread has ended by itself.
    runtime_alive: Option<oneshot::Sender<Infallible>>,
    /// Disconnects when the router thread polls nothing anymore.
    router_thread_alive: std::sync::mpsc::Receiver<Infallible>,
    /// How long the runtime is held for a router thread that's busy: `http.shutdown_timeout`.
    wait: Duration,
    lifecycle: Arc<Lifecycle>,
}

impl RuntimeWatch {
    async fn until_the_router_thread_ends(mut self) {
        if let Some(runtime_alive) = &mut self.runtime_alive {
            runtime_alive.closed().await;
        }
        self.runtime_alive = None;
    }
}

impl Drop for RuntimeWatch {
    fn drop(&mut self) {
        // `None`: the router thread ended first, there's nothing to hold the runtime for.
        // Otherwise the runtime is stopping, and the sender dropped here tells the router thread.
        if self.runtime_alive.take().is_none() {
            return;
        }
        // No operation starts from here on. The router thread does the same when it ends, but
        // it may be busy for longer than this waits.
        self.lifecycle.shut_down.store(true, Ordering::Relaxed);
        // Holds the runtime until the router thread is done. `Disconnected` is the answer: the
        // router thread never sends.
        if self.router_thread_alive.recv_timeout(self.wait)
            == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            warn!(
                target: targets::CORE,
                timeout = ?self.wait,
                "the embedded router's thread is still busy after `http.shutdown_timeout`, its Tokio runtime stops without waiting for it: that thread may panic with `A Tokio 1.x context was found, but it is being shutdown`"
            );
        }
    }
}

/// Refuses config an embedded router can't run yet, rather than failing on the first operation.
type Started = Result<(Arc<RouterSharedState>, Arc<SchemaState>), RouterInitError>;

/// Runs on the router thread: starts the router, then keeps its ntex runtime (and with it the
/// background tasks) running until the router is shut down or dropped.
async fn run_router(
    router_config: &'static HiveRouterConfig,
    plugins: PluginRegistry,
    started_tx: oneshot::Sender<Started>,
    shutdown_rx: oneshot::Receiver<oneshot::Sender<()>>,
    lifecycle: Arc<Lifecycle>,
) {
    let started = match Telemetry::init_embedded(router_config) {
        Ok(telemetry) => RouterRuntime::start(router_config, telemetry, plugins, true).await,
        Err(err) => Err(err.into()),
    };
    let runtime = match started {
        Ok(runtime) => runtime,
        Err(err) => {
            error!(target: targets::CORE, error = %err, "failed to start the embedded router");
            let _ = started_tx.send(Err(err));
            return;
        }
    };

    info!(target: targets::CORE, "embedded router started");
    if started_tx
        .send(Ok((
            runtime.shared_state.clone(),
            runtime.schema_state.clone(),
        )))
        .is_err()
    {
        // the caller stopped waiting for `build`
        runtime.shutdown().await;
        return;
    }

    // `Err` when the last `Router` was dropped without `shutdown`
    let done = shutdown_rx.await.ok();

    // Running operations finish first, so none of them calls a plugin hook or reports usage
    // after the router has stopped. The write lock is granted once they're all done, and
    // holding it keeps new ones out. This happens here and not in `Router::shutdown`, so a
    // caller that stops waiting for `shutdown` can't leave the router half stopped.
    info!(target: targets::CORE, "embedded router stopping, waiting for running operations");
    let drain_timeout = router_config.http.shutdown_timeout;
    let _no_operations = match tokio::time::timeout(drain_timeout, lifecycle.in_flight.write())
        .await
    {
        Ok(guard) => Some(guard),
        Err(_) => {
            warn!(
                target: targets::CORE,
                timeout = ?drain_timeout,
                "operations are still running after `http.shutdown_timeout`, stopping the embedded router anyway"
            );
            None
        }
    };

    info!(target: targets::CORE, "embedded router stopping, clearing background tasks");
    runtime.shutdown().await;
    if let Some(done) = done {
        let _ = done.send(());
    }
}

/// A GraphQL operation for [`Router::execute`].
#[derive(Default)]
pub struct ExecutionRequest {
    params: GraphQLParams,
    document_id: Option<String>,
    headers: HeaderMap,
    supergraph: Option<SupergraphSnapshot>,
}

impl ExecutionRequest {
    /// A request for an operation, by its text.
    ///
    /// With `persisted_documents.require_id`, the router refuses it, as it does over HTTP: see
    /// [`ExecutionRequest::document_id`].
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            params: GraphQLParams {
                query: Some(query.into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A request for a persisted document, by its id, in place of an operation's text.
    ///
    /// The router looks the id up in the storage `persisted_documents` configures. The
    /// `selectors` configured there don't apply: they say where an HTTP request carries the
    /// id, and here the caller names it.
    pub fn document_id(document_id: impl Into<String>) -> Self {
        Self {
            document_id: Some(document_id.into()),
            ..Default::default()
        }
    }

    pub fn operation_name(mut self, operation_name: impl Into<String>) -> Self {
        self.params.operation_name = Some(operation_name.into());
        self
    }

    pub fn variable(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.params.variables.insert(name.into(), value.into());
        self
    }

    pub fn variables(mut self, variables: HashMap<String, Value>) -> Self {
        self.params.variables = variables;
        self
    }

    pub fn extensions(mut self, extensions: HashMap<String, Value>) -> Self {
        self.params.extensions = Some(extensions);
        self
    }

    /// The request headers the operation runs with: JWT authentication, header propagation,
    /// client identification, trace propagation and plugins read them as they would an HTTP
    /// request's.
    ///
    /// Takes ntex's `HeaderMap`. An `http::HeaderMap` converts into it, copying each value.
    pub fn headers(mut self, headers: impl Into<HeaderMap>) -> Self {
        self.headers = headers.into();
        self
    }

    /// The supergraph to run the operation against, instead of the router's configured one.
    ///
    /// This is how an in-process operation selects a supergraph: plugins select one with
    /// `set_supergraph` in `on_http_request`, which doesn't run in-process. Required with
    /// `supergraph.source: plugin`, where the router has no supergraph of its own.
    ///
    /// Takes a snapshot of a [`Supergraph`](crate::plugins::hooks::on_supergraph_load::Supergraph)
    /// (or the supergraph itself, by reference). Keep the `Supergraph` alive for as long as
    /// operations should use it, as a plugin does: the router caches what it builds for it
    /// until it's dropped.
    ///
    /// A supergraph the router can't use gets a `500` response with the code
    /// `SUPERGRAPH_RUNTIME_ERROR`, and the reason is logged as an error. That covers one
    /// whose options send queries and mutations to a subgraph over WebSocket (see
    /// [`RouterBuilder::build`]). The router checks it on every operation that passes it.
    pub fn supergraph(mut self, supergraph: impl Into<SupergraphSnapshot>) -> Self {
        self.supergraph = Some(supergraph.into());
        self
    }
}

/// The response to an operation run with [`Router::execute`]: what an HTTP client would get,
/// in the GraphQL over HTTP format (`application/graphql-response+json`).
///
/// Pipeline errors, like validation errors, failed authorization or a timeout, are part of
/// it, with the status the HTTP server would use.
pub struct ExecutionResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl ExecutionResponse {
    /// Deserializes the body.
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, sonic_rs::Error> {
        sonic_rs::from_slice(&self.body)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExecuteError {
    /// [`Router::shutdown`] was called, and the router is waiting for running operations to
    /// finish or has stopped. Or the router's Tokio runtime stopped, and the router with it.
    #[error("the router is shut down")]
    ShutDown,
    /// A plugin or coprocessor ended the operation with a streamed body, which an in-process
    /// response can't carry.
    #[error("the operation ended with a streamed response body, which isn't supported in-process")]
    StreamedBody,
}

impl Router {
    /// Runs a GraphQL operation through the router's pipeline, on the caller's runtime.
    ///
    /// What runs: client identification, JWT authentication from the passed headers, plugin
    /// hooks from `on_graphql_params` on, the coprocessor `graphql.*` stages, authorization,
    /// header propagation, progressive override, planning, execution, the request timeout,
    /// deduplication and usage reporting. What doesn't: the HTTP server's own work (CORS, CSRF
    /// prevention, content negotiation, body limits), `on_http_request`, and the coprocessor
    /// `router.*` stages.
    ///
    /// Persisted documents apply as they do over HTTP, `require_id` included: an operation
    /// sent as text is refused then, and [`ExecutionRequest::document_id`] runs a persisted
    /// one.
    ///
    /// Plugins and coprocessors see the operation as a `POST` to the configured GraphQL
    /// endpoint. It runs against the router's configured supergraph, or the one passed with
    /// [`ExecutionRequest::supergraph`]. Subscriptions aren't supported yet and get an error
    /// response.
    ///
    /// Requests to subgraphs and coprocessors continue the trace of the span that's current
    /// when this is called, the router's own when [`RouterBuilder::spans`] is on. When that
    /// span carries no trace the router can read, they continue the one the passed headers
    /// name (`traceparent`, or whichever format `telemetry.tracing.propagation` enables).
    ///
    /// Plugin hooks run on the caller's runtime here, not on ntex's, so a hook that calls
    /// `ntex::rt::spawn` panics. Background tasks plugins register aren't affected: they run
    /// on the router's thread.
    pub async fn execute(
        &self,
        request: ExecutionRequest,
    ) -> Result<ExecutionResponse, ExecuteError> {
        let inner = &*self.inner;
        // Held until the operation is done, response and summary included, so shutdown waits
        // for it. Only shutdown takes the write lock, so when the read lock isn't free the
        // router is waiting for running operations, or stopping.
        let Ok(_in_flight) = inner.lifecycle.in_flight.try_read() else {
            return Err(ExecuteError::ShutDown);
        };
        // Checked under the lock: `shutdown` was called, and the router thread hasn't asked
        // for the write lock yet, or gave up waiting for it. Or the router's runtime stopped,
        // and nothing takes the write lock then.
        if inner.lifecycle.shut_down.load(Ordering::Relaxed) {
            return Err(ExecuteError::ShutDown);
        }

        let ExecutionRequest {
            params,
            document_id,
            headers,
            supergraph,
        } = request;
        let started_at = Instant::now();
        let telemetry_context = &inner.shared_state.telemetry_context;
        let parent_ctx = telemetry_context.extract_context(&HeaderExtractor(&headers));
        let request_identifiers = Arc::new(
            telemetry_context
                .logging_correlation_extractor
                .extract(&headers, &parent_ctx),
        );

        async {
            let _summary = summary::SummaryOnDrop::new(started_at);
            let result =
                run_in_process(inner, params, document_id, &headers, supergraph, started_at).await;
            // what the caller gets, after the response header rules and the coprocessor
            if let Ok(response) = &result {
                summary::record(|s| {
                    s.status_code
                        .store(response.status.as_u16(), Ordering::Relaxed);
                    s.payload_bytes.store(
                        i64::try_from(response.body.len()).unwrap_or(i64::MAX),
                        Ordering::Relaxed,
                    );
                });
            }
            result
        }
        .with_request_id(request_identifiers)
        .with_request_summary()
        .with_in_process_tracing(InProcessTracing {
            spans: inner.spans,
            parent: parent_ctx,
        })
        .await
    }
}

async fn run_in_process(
    inner: &RouterInner,
    params: GraphQLParams,
    document_id: Option<String>,
    headers: &HeaderMap,
    supergraph: Option<SupergraphSnapshot>,
    started_at: Instant,
) -> Result<ExecutionResponse, ExecuteError> {
    let shared_state = &inner.shared_state;
    let request = RequestView {
        method: &Method::POST,
        uri: &inner.graphql_uri,
        headers,
    };
    // as in the GraphQL over HTTP format, a request that fails before execution gets a 4xx
    let response_mode = ResponseMode::SingleOnly(SingleContentType::GraphQLResponseJSON);
    let request_context = SharedRequestContext::default();
    let response_header_sink = ResponseHeaderSink::default();
    let plugin_context = shared_state
        .plugins
        .is_some()
        .then(|| Arc::new(PluginContext::default()));
    // filled in once the supergraph is selected, and kept when the operation times out
    let mut selected = None;

    // the ntex response isn't `Send`, so it's taken apart before the coprocessor call. It's
    // passed straight on, never bound, so it isn't held across that await
    let parts = finish_response(
        handle_timeout_on_tokio(
            // boxed, as the HTTP handler's is: held inline it makes this future about 22 KB,
            // copied every time the caller moves it
            Box::pin(prepare_and_execute(
                inner,
                request,
                &request_context,
                params,
                document_id,
                supergraph,
                plugin_context.as_ref(),
                &response_mode,
                response_header_sink.clone(),
                started_at,
                &mut selected,
            )),
            shared_state,
        )
        .await,
        shared_state,
        plugin_context.as_deref(),
        &request_context,
        selected.as_ref(),
        &response_mode,
        &response_header_sink,
    )?;
    let Some(coprocessor) = shared_state.coprocessor.as_ref() else {
        return Ok(parts.into());
    };

    let flow = coprocessor
        .on_graphql_response_parts(parts, request, &request_context, || {
            selected
                .as_ref()
                .map(|selected| selected.snapshot.public_schema.sdl.clone())
        })
        .await;

    match flow {
        Ok(ControlFlow::Continue(parts)) => Ok(parts.into()),
        Ok(ControlFlow::Break(response)) => Ok(response_parts(response)?.into()),
        Err(err) => {
            tracing::warn!(target: targets::COPROCESSOR, error = ?err, "coprocessor graphql.response stage failed");
            let response = pipeline_error_response(
                err.into(),
                plugin_context.as_deref(),
                Some(&request_context),
                selected.map(|selected| selected.snapshot.name.clone()),
                shared_state,
                &response_mode,
            );
            Ok(response_parts(response)?.into())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_and_execute<'a>(
    inner: &'a RouterInner,
    request: RequestView<'a>,
    request_context: &'a SharedRequestContext,
    params: GraphQLParams,
    document_id: Option<String>,
    supergraph: Option<SupergraphSnapshot>,
    plugin_context: Option<&Arc<PluginContext>>,
    response_mode: &'a ResponseMode,
    response_header_sink: ResponseHeaderSink,
    started_at: Instant,
    selected: &mut Option<SelectedSupergraph>,
) -> Result<web::HttpResponse, PipelineError> {
    let shared_state = &inner.shared_state;

    let client = identify_client(
        request.headers,
        request_context,
        &shared_state.router_config.telemetry.client_identification,
    )?;
    let client_name = client.name.as_deref();
    let client_version = client.version.as_deref();
    summary::record(|s| {
        s.set_client_info(client_name, client_version);
        s.set_response_mode(response_mode.as_str());
    });

    let plugin_req_state = match (shared_state.plugins.as_ref(), plugin_context) {
        (Some(plugins), Some(plugin_context)) => Some(PluginRequestState {
            plugins: plugins.clone(),
            router_http_request: RouterHttpRequest {
                uri: request.uri,
                method: request.method,
                version: http::Version::HTTP_11,
                headers: request.headers,
                path: request.uri.path().as_str(),
                query_string: "",
                match_info: &inner.graphql_path,
            },
            context: plugin_context.clone(),
            request_context: request_context.clone(),
        }),
        _ => None,
    };

    let supergraph = match inner.schema_state.select_supergraph_for(supergraph).await {
        Ok(Some(supergraph)) => supergraph,
        Ok(None) => {
            return Err(InternalPipelineError::NoSupergraphAvailable {
                response_headers: vec![(RETRY_AFTER, HeaderValue::from_static("10"))],
            }
            .into())
        }
        Err(err) => {
            // the response only says "Internal server error", so the reason goes here
            error!(
                target: targets::SUPERGRAPH,
                error = %err,
                "the supergraph passed with the operation can't be used"
            );
            return Err(err.into());
        }
    };
    let supergraph = selected.insert(supergraph);

    let operation_span = GraphQLOperationSpan::in_process();
    operation_span.record_supergraph_name(&supergraph.snapshot.name);
    operation_span.record_hive_target(supergraph.snapshot.options.hive_target.as_deref());

    let span = operation_span.clone();
    async move {
        let prepared = match OperationPreparation::prepare_with_params(
            request,
            request_context,
            shared_state,
            supergraph,
            &plugin_req_state,
            params,
            // an empty id names nothing, as in an HTTP request
            document_id
                .filter(|id| !id.is_empty())
                .map(PersistedDocumentId::new),
            client_name,
            client_version,
        )
        .await?
        {
            OperationPreparationResult::Operation(prepared) => prepared,
            OperationPreparationResult::EarlyResponse(response) => return Ok(response),
        };
        summary::record(|s| s.set_persisted_document_id(prepared.resolved_document_id.as_deref()));

        let usage_request_details = supergraph
            .runtime
            .hive_usage_agent
            .is_some()
            .then(|| usage_reporting::request_details_from_view(request));

        let outcome = execute_operation(
            OperationRequest {
                method: request.method,
                uri: request.uri,
                path_params: Default::default(),
                headers: request.headers.clone(),
                graphql_params: prepared.graphql_params,
                resolved_document_id: prepared.resolved_document_id.as_deref(),
                client_name,
                client_version,
                supergraph,
                plugin_req_state,
                request_context,
                response_mode,
                response_header_sink,
                operation_span,
                started_at,
                usage_request_details,
                transport: Transport::InProcess,
            },
            shared_state,
            &inner.schema_state,
        )
        .await?;

        match outcome {
            OperationOutcome::EarlyResponse(response) => Ok(response),
            OperationOutcome::Executed {
                response,
                long_lived_client_guard,
            } => response.into_response(
                response_mode,
                &shared_state.telemetry_context.metrics,
                long_lived_client_guard,
            ),
        }
    }
    .instrument(span)
    .await
}

/// Renders a pipeline error as a response, applies the response header rules, and takes the
/// response apart.
fn finish_response(
    result: Result<web::HttpResponse, PipelineError>,
    shared_state: &RouterSharedState,
    plugin_context: Option<&PluginContext>,
    request_context: &SharedRequestContext,
    selected: Option<&SelectedSupergraph>,
    response_mode: &ResponseMode,
    response_header_sink: &ResponseHeaderSink,
) -> Result<GraphqlResponseParts, ExecuteError> {
    let mut response = match result {
        Ok(response) => response,
        Err(err) => pipeline_error_response(
            err,
            plugin_context,
            Some(request_context),
            selected.map(|selected| selected.snapshot.name.clone()),
            shared_state,
            response_mode,
        ),
    };

    if let Err(err) = response_header_sink
        .take()
        .modify_client_response_headers(response.headers_mut())
    {
        error!(target: targets::HEADER_MANIPULATION, error = %err, "failed to apply response header rules to the in-process response");
    }

    response_parts(response)
}

/// Takes an ntex response apart into its status, headers and body, without copying.
fn response_parts(mut response: web::HttpResponse) -> Result<GraphqlResponseParts, ExecuteError> {
    let headers = std::mem::take(response.headers_mut());
    let body = match response.take_body() {
        ResponseBody::Body(Body::Bytes(bytes)) | ResponseBody::Other(Body::Bytes(bytes)) => bytes,
        ResponseBody::Body(Body::None | Body::Empty)
        | ResponseBody::Other(Body::None | Body::Empty) => Bytes::new(),
        _ => return Err(ExecuteError::StreamedBody),
    };

    Ok(GraphqlResponseParts {
        status: response.status(),
        headers,
        body: Some(body),
    })
}

impl From<GraphqlResponseParts> for ExecutionResponse {
    fn from(parts: GraphqlResponseParts) -> Self {
        Self {
            status: parts.status,
            headers: parts.headers,
            body: parts.body.unwrap_or_default(),
        }
    }
}

/// Fails to compile when `Router::execute` stops being `Send`, which an application's
/// multi-threaded runtime (an Axum handler, `tokio::spawn`) requires.
const _: () = {
    fn assert_send<T: Send>(_: T) {}

    #[allow(dead_code)]
    fn execute_is_send(router: &Router, request: ExecutionRequest) {
        assert_send(router.execute(request));
    }
};
