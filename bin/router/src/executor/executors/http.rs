use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::traffic_shaping::{
    AcceptEncodingConfig, ClientTLSConfig, CompressionAlgorithm, HttpClientMode,
    SupergraphTrafficShapingConfig, TrafficShapingSubgraphRequestCompressionConfig,
};
use crate::executor::executors::dedupe::unique_leader_fingerprint;
use crate::executor::executors::inflight::{InFlightClaim, InFlightRole};
use crate::executor::executors::map::InflightRequestsMap;
use crate::executor::executors::multipart_subscribe;
use crate::executor::executors::sse;
use crate::executor::executors::subscription_buffer;
use crate::executor::hooks::on_subgraph_http_request::{
    OnSubgraphHttpRequestHookPayload, OnSubgraphHttpResponseHookPayload,
};
use crate::executor::json_writer::{named_operation_parts, write_named_operation};
use crate::executor::plugin_context::PluginRequestState;
use crate::executor::plugin_trait::{EndControlFlow, StartControlFlow};
use crate::executor::plugins::hooks;
use crate::executor::response::subgraph_response::SubgraphResponse;
use crate::http_utils::compression;
use crate::query_planner::planner::plan_nodes::CustomScalarPaths;
use crate::telemetry::external_wait;
use crate::telemetry::logging::targets;
use crate::telemetry::metrics::catalog::values::GraphQLResponseStatus;
use crate::telemetry::metrics::connection_limit_metrics::SlotWaitMetrics;
use crate::telemetry::metrics::http_client_metrics::HttpClientRequestStateCapture;
use crate::telemetry::metrics::subscription_metrics::SubscriptionTransport;
use crate::telemetry::TelemetryContext;
use futures::stream::BoxStream;

use async_trait::async_trait;

use bytes::{BufMut, Bytes, BytesMut};
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::body::Body as _;
use hyper::Version;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use smallvec::SmallVec;

use crate::executor::executors::connection_age::{self, AgedConnector};
use crate::executor::executors::tls::build_https_connector;
use thread_local::ThreadLocal;
use tokio::sync::{Semaphore, SemaphorePermit};
use tracing::{debug, trace, warn};

use crate::executor::executors::common::{
    body_query, sha256_hex, SubgraphExecutionRequest, SubgraphRequestExtensions,
};
use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::utils::consts::CLOSE_BRACE;
use crate::executor::utils::consts::COLON;
use crate::executor::utils::consts::COMMA;
use crate::executor::utils::consts::QUOTE;
use crate::executor::{executors::common::SubgraphExecutor, json_writer::write_and_escape_string};
use crate::telemetry::traces::spans::http_request::HttpClientRequestSpan;
use crate::telemetry::traces::spans::http_request::HttpInflightRequestSpan;
use tracing::Instrument;

pub struct HTTPSubgraphExecutor {
    pub subgraph_name: String,
    pub endpoint: http::Uri,
    pub http_client: Arc<HttpClientProvider>,
    pub header_map: HeaderMap,
    /// Slots under `max_connections_per_host`, shared by the subgraphs on the same origin.
    /// `None` when the limit is off.
    pub semaphore: Option<Arc<Semaphore>>,
    pub dedupe_enabled: bool,
    pub in_flight_requests: InflightRequestsMap,
    pub telemetry_context: Arc<TelemetryContext>,
    pub subgraph_buffer_capacity: usize,
    pub compression: TrafficShapingSubgraphRequestCompressionConfig,
    apq: SubgraphApq,
    /// Waits for a slot under `max_connections_per_host`.
    slot_wait_metrics: SlotWaitMetrics,
}

/// How long APQ stays off after a subgraph says it doesn't support it.
const APQ_COOLDOWN: Duration = Duration::from_secs(5 * 60);

struct SubgraphApq {
    configured: bool,
    /// Until when APQ is off, in ms since `since`. 0 when it's on.
    off_until: AtomicU64,
    since: Instant,
}

impl SubgraphApq {
    fn new(configured: bool) -> Self {
        Self {
            configured,
            off_until: AtomicU64::new(0),
            since: Instant::now(),
        }
    }

    fn should_send_hash(&self) -> bool {
        if !self.configured {
            return false;
        }
        let off_until = self.off_until.load(Ordering::Relaxed);
        off_until == 0 || self.cooldown_over(off_until, self.now_ms())
    }

    /// Returns whether this started a new cooldown, so a burst of rejections logs once.
    fn record_not_supported(&self) -> bool {
        self.record_not_supported_at(self.now_ms())
    }

    fn cooldown_over(&self, off_until: u64, now_ms: u64) -> bool {
        if now_ms < off_until {
            return false;
        }
        // `Err(0)`: someone else cleared it. Any other `Err`: someone renewed it.
        matches!(
            self.off_until
                .compare_exchange(off_until, 0, Ordering::Relaxed, Ordering::Relaxed),
            Ok(_) | Err(0)
        )
    }

    fn record_not_supported_at(&self, now_ms: u64) -> bool {
        let previous = self
            .off_until
            .fetch_max(now_ms + APQ_COOLDOWN.as_millis() as u64, Ordering::Relaxed);
        previous <= now_ms
    }

    fn now_ms(&self) -> u64 {
        self.since.elapsed().as_millis() as u64
    }
}

const QUERY_STR: &[u8] = b"\"query\":";
const VARIABLES_STR: &[u8] = b"\"variables\":{";
const OPERATION_NAME_STR: &[u8] = b"\"operationName\":";
const EXTENSIONS_STR: &[u8] = b"\"extensions\":{";
const PERSISTED_QUERY_STR: &[u8] = b"\"persistedQuery\":{\"version\":1,\"sha256Hash\":\"";

#[derive(Clone, Copy)]
pub enum Apq<'h> {
    Off,
    HashOnly(&'h str),
    QueryAndHash(&'h str),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ApqError {
    NotFound,
    NotSupported,
    /// Failed without an APQ error. Retried with the plain query, APQ stays on.
    Failed,
}

enum HashOnlyResult<'a> {
    Done(SubgraphResponse<'static>),
    Rejected(Box<SubgraphExecutionRequest<'a>>, ApqError),
}

/// SHA-256 of the query as sent, operation name included.
fn query_hash<'a>(execution_request: &SubgraphExecutionRequest<'a>) -> Cow<'a, str> {
    match (
        &execution_request.operation_name,
        execution_request.query_hash,
    ) {
        // a plugin may have swapped the query, so the cache only counts for the plan's own one
        (None, Some((plan_query, cached))) if std::ptr::eq(plan_query, execution_request.query) => {
            Cow::Borrowed(cached.get(plan_query))
        }
        (None, _) => Cow::Owned(sha256_hex([execution_request.query])),
        (Some(name), _) => Cow::Owned(sha256_hex(named_operation_parts(
            name,
            execution_request.document_name_write_pos,
            execution_request.query,
        ))),
    }
}

/// An APQ error, but only if nothing ran (no data, no error path).
fn apq_rejection(response: &SubgraphResponse<'_>) -> Option<ApqError> {
    if !response.data.is_null()
        || response
            .errors
            .iter()
            .flatten()
            .any(|error| error.path.is_some())
    {
        return None;
    }
    let errors = response.errors.as_deref().unwrap_or_default();
    let apq_error = errors.iter().find_map(|error| {
        match (error.extensions.code.as_deref(), error.message.as_str()) {
            (Some("PERSISTED_QUERY_NOT_FOUND"), _) | (_, "PersistedQueryNotFound") => {
                Some(ApqError::NotFound)
            }
            (Some("PERSISTED_QUERY_NOT_SUPPORTED"), _) | (_, "PersistedQueryNotSupported") => {
                Some(ApqError::NotSupported)
            }
            _ => None,
        }
    });
    apq_error.or((!errors.is_empty()).then_some(ApqError::Failed))
}

/// A plugin response is final. Retrying a mutation requires an explicit APQ
/// rejection, because a generic failure may follow a successful write.
fn apq_retry(
    error: Option<ApqError>,
    is_query: bool,
    answered_by_plugin: bool,
) -> Option<ApqError> {
    error.filter(|err| !answered_by_plugin && (is_query || *err != ApqError::Failed))
}

/// `persistedQuery` added to the body's `extensions`, first, or as a new `extensions`. One a
/// plugin put there goes: the router's hash is the one the subgraph checks.
fn add_persisted_query(body: &mut Vec<u8>, hash: &str) {
    let member = [PERSISTED_QUERY_STR, hash.as_bytes(), &b"\"}"[..]];
    super::common::insert_extensions(body, ["persistedQuery"], &member);
}

/// `apq_rejection` for a body handed back unread, read only when it has errors
fn body_apq_rejection(response: &SubgraphResponse<'_>) -> Option<ApqError> {
    let bytes = response.bytes.as_ref()?;
    if !bytes.windows(8).any(|w| w == b"\"errors\"") {
        return None;
    }
    let parsed = SubgraphResponse::deserialize_from_bytes(bytes.clone(), None).ok()?;
    apq_rejection(&parsed)
}

#[inline]
fn put_field(body: &mut Vec<u8>, needs_comma: &mut bool, field: &[u8]) {
    if *needs_comma {
        body.put(COMMA);
    }
    body.put(field);
    *needs_comma = true;
}

pub type HttpClient = Client<HttpsConnector<AgedConnector>, Full<Bytes>>;

pub struct HttpClientProvider {
    clients: HttpClients,
    /// On when `max_connection_age` is set. Only then do requests pay for the age check.
    retire_old_connections: bool,
    /// Plain HTTP only speaks HTTP/2 when this forces it.
    http2_only: bool,
}

#[allow(clippy::large_enum_variant)]
enum HttpClients {
    /// One client for all workers.
    Shared(HttpClient),
    /// One client per worker thread.
    PerWorker(WorkerLocalClients),
}

struct WorkerLocalClients {
    builder: hyper_util::client::legacy::Builder,
    connector: HttpsConnector<AgedConnector>,
    clients: ThreadLocal<HttpClient>,
}

impl HttpClientProvider {
    /// Builds the client for subgraph requests. The arguments are the settings a subgraph can
    /// override; everything else comes from `traffic_shaping.all`.
    pub fn new(
        traffic_shaping: &SupergraphTrafficShapingConfig,
        tls_config: Option<&ClientTLSConfig>,
        pool_idle_timeout: Duration,
        http2_only: bool,
    ) -> Result<Self, SubgraphExecutorError> {
        let all = &traffic_shaping.all;
        let mut builder = Client::builder(TokioExecutor::new());
        builder
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(pool_idle_timeout)
            .pool_max_idle_per_host(max_idle_per_host(traffic_shaping.max_connections_per_host))
            .http2_only(http2_only);
        if let Some(interval) = all.http2_keep_alive_interval {
            // HTTP/2 pings need their own timer
            builder
                .timer(TokioTimer::new())
                .http2_keep_alive_interval(interval)
                .http2_keep_alive_while_idle(true);
        }
        let connector =
            build_https_connector(tls_config, all.max_connection_age, all.tcp_keepalive)?;
        let clients = match traffic_shaping.http_client_mode {
            HttpClientMode::Shared => HttpClients::Shared(builder.build(connector)),
            HttpClientMode::PerWorker => HttpClients::PerWorker(WorkerLocalClients {
                builder,
                connector,
                clients: ThreadLocal::new(),
            }),
        };
        Ok(Self {
            clients,
            retire_old_connections: all.max_connection_age.is_some(),
            http2_only,
        })
    }

    /// The client for the current thread.
    fn client(&self) -> &HttpClient {
        match &self.clients {
            HttpClients::Shared(client) => client,
            HttpClients::PerWorker(local) => local
                .clients
                .get_or(|| local.builder.build(local.connector.clone())),
        }
    }

    /// Sends `req`, failing with the outer `Err` if `timeout` runs out first, like
    /// `tokio::time::timeout`.
    pub async fn request(
        &self,
        req: hyper::Request<Full<Bytes>>,
        timeout: Option<Duration>,
    ) -> Result<
        Result<hyper::Response<hyper::body::Incoming>, hyper_util::client::legacy::Error>,
        tokio::time::error::Elapsed,
    > {
        let client = self.client();
        // HTTP/1 closes a timed-out connection itself, HTTP/2 doesn't. Retiring it needs a
        // handle that costs an allocation, so only take one when HTTP/2 is possible.
        let retire_on_timeout = timeout.is_some()
            && (self.http2_only || req.uri().scheme() == Some(&http::uri::Scheme::HTTPS));
        if self.retire_old_connections || retire_on_timeout {
            return connection_age::request_and_retire(
                client,
                req,
                timeout,
                self.retire_old_connections,
            )
            .await;
        }
        match timeout {
            Some(timeout) => tokio::time::timeout(timeout, client.request(req)).await,
            None => Ok(client.request(req).await),
        }
    }
}

struct FetchedSubgraphResponse<'a> {
    response: SubgraphHttpResponse,
    http_request_capture: HttpClientRequestStateCapture<'a>,
    transport_duration: Duration,
}

struct HttpRequestTelemetryCapture<'a> {
    capture: HttpClientRequestStateCapture<'a>,
    response_body_size: u64,
    transport_duration: Duration,
}

pub fn build_request_body(
    execution_request: &SubgraphExecutionRequest<'_>,
) -> Result<Vec<u8>, SubgraphExecutorError> {
    build_request_body_with_apq(execution_request, Apq::Off)
}

/// A body the caller built, with `extensions` an executor adds (a subscription's callback)
/// merged into its own
fn prebuilt_body(
    body: &[u8],
    extensions: Option<&SubgraphRequestExtensions>,
) -> Result<Vec<u8>, SubgraphExecutorError> {
    let mut body = body.to_vec();
    if let Some(extensions) = extensions.filter(|e| !e.is_empty()) {
        super::common::add_extensions(&mut body, extensions);
    }
    Ok(body)
}

pub fn build_request_body_with_apq(
    execution_request: &SubgraphExecutionRequest<'_>,
    apq: Apq<'_>,
) -> Result<Vec<u8>, SubgraphExecutorError> {
    if let Some(body) = &execution_request.body {
        return prebuilt_body(body, execution_request.extensions.as_ref());
    }
    let capacity = match apq {
        // no query, so mostly the raw variables
        Apq::HashOnly(_) => {
            256 + execution_request
                .raw_variable_values
                .iter()
                .flatten()
                .map(|(name, value)| name.len() + value.len() + 4)
                .sum::<usize>()
        }
        _ => 4096,
    };
    let mut body = Vec::with_capacity(capacity);
    body.put_u8(b'{');
    let mut needs_comma = false;

    let apq_hash = match apq {
        Apq::Off => None,
        Apq::HashOnly(hash) | Apq::QueryAndHash(hash) => Some(hash),
    };

    if !matches!(apq, Apq::HashOnly(_)) {
        put_field(&mut body, &mut needs_comma, QUERY_STR);
        if let Some(operation_name) = &execution_request.operation_name {
            write_named_operation(
                &mut body,
                operation_name.as_bytes(),
                execution_request.document_name_write_pos,
                execution_request.query,
            );
        } else {
            write_and_escape_string(&mut body, execution_request.query);
        }
    }

    let mut first_variable = true;
    if let Some(variables) = &execution_request.variables {
        // in name order when deduped: the map's order changes from one request to the next,
        // and dedupe hashes these bytes, so two equal requests would rarely look the same
        let mut variables: SmallVec<[_; 8]> = variables.iter().collect();
        if execution_request.dedupe {
            variables.sort_unstable_by_key(|(name, _)| **name);
        }
        for (variable_name, variable_value) in variables {
            if first_variable {
                put_field(&mut body, &mut needs_comma, VARIABLES_STR);
                first_variable = false;
            } else {
                body.put(COMMA);
            }
            body.put(QUOTE);
            body.put(variable_name.as_bytes());
            body.put(QUOTE);
            body.put(COLON);
            sonic_rs::to_writer(&mut body, variable_value).map_err(|err| {
                SubgraphExecutorError::VariablesSerializationFailure(variable_name.to_string(), err)
            })?;
        }
    }
    if let Some(raw_variable_values) = &execution_request.raw_variable_values {
        for (variable_name, variable_value) in raw_variable_values {
            if first_variable {
                put_field(&mut body, &mut needs_comma, VARIABLES_STR);
                first_variable = false;
            } else {
                body.put(COMMA);
            }
            body.put(QUOTE);
            body.put(variable_name.as_bytes());
            body.put(QUOTE);
            body.put(COLON);
            body.extend_from_slice(variable_value);
        }
    }
    // "first_variable" should be still true if there are no variables
    if !first_variable {
        body.put(CLOSE_BRACE);
    }

    if let Some(operation_name) = &execution_request.operation_name {
        put_field(&mut body, &mut needs_comma, OPERATION_NAME_STR);
        body.put(QUOTE);
        body.put(operation_name.as_bytes());
        body.put(QUOTE);
    }

    let mut first_extension = true;
    if let Some(hash) = apq_hash {
        put_field(&mut body, &mut needs_comma, EXTENSIONS_STR);
        first_extension = false;
        body.put(PERSISTED_QUERY_STR);
        body.put(hash.as_bytes());
        body.put(&b"\"}"[..]);
    }
    if let Some(extensions) = &execution_request.extensions {
        for (name, value) in extensions {
            if apq_hash.is_some() && name == "persistedQuery" {
                continue;
            }
            if first_extension {
                put_field(&mut body, &mut needs_comma, EXTENSIONS_STR);
                first_extension = false;
            } else {
                body.put(COMMA);
            }
            write_and_escape_string(&mut body, name);
            body.put(COLON);
            sonic_rs::to_writer(&mut body, value).expect("extension values are JSON values");
        }
    }
    if !first_extension {
        body.put(CLOSE_BRACE);
    }

    body.put(CLOSE_BRACE);

    Ok(body)
}

impl HTTPSubgraphExecutor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        subgraph_name: String,
        endpoint: http::Uri,
        http_client: Arc<HttpClientProvider>,
        semaphore: Option<Arc<Semaphore>>,
        dedupe_enabled: bool,
        in_flight_requests: InflightRequestsMap,
        telemetry_context: Arc<TelemetryContext>,
        subgraph_buffer_capacity: usize,
        compression: TrafficShapingSubgraphRequestCompressionConfig,
        accept_encoding: AcceptEncodingConfig,
        apq_enabled: bool,
    ) -> Self {
        let mut header_map = HeaderMap::new();
        header_map.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        header_map.insert(
            http::header::CONNECTION,
            HeaderValue::from_static("keep-alive"),
        );
        // Ask for the media types we can parse (see `VALID_GRAPHQL_CONTENT_TYPES`).
        // `header_map` is applied after header propagation, so a client's `Accept`
        // (e.g. `text/event-stream`) can't make the subgraph respond in a format we reject.
        header_map.insert(
            http::header::ACCEPT,
            HeaderValue::from_static(SUBGRAPH_ACCEPT_HEADER_VALUE),
        );

        // Advertise the algorithms we can decompress, regardless of whether outbound request
        // compression is enabled - unless the user disabled or emptied out the list.
        if let Some(value) = accept_encoding.header_value() {
            if let Ok(value) = HeaderValue::from_str(&value) {
                header_map.insert(http::header::ACCEPT_ENCODING, value);
            }
        }

        let (host, port) = endpoint_host_port(&endpoint);
        let slot_wait_metrics =
            telemetry_context
                .metrics
                .connection_limit
                .slot_wait(&subgraph_name, host, port);

        Self {
            subgraph_name,
            endpoint,
            http_client,
            header_map,
            semaphore,
            dedupe_enabled,
            in_flight_requests,
            telemetry_context,
            subgraph_buffer_capacity,
            compression,
            apq: SubgraphApq::new(apq_enabled),
            slot_wait_metrics,
        }
    }
}

pub struct SendRequestOpts<'a> {
    pub http_client: &'a HttpClientProvider,
    pub endpoint: &'a http::Uri,
    pub subgraph_name: &'a str,
    pub method: http::Method,
    pub body: Vec<u8>,
    pub headers: HeaderMap,
    pub timeout: Option<Duration>,
    pub telemetry_context: &'a Arc<TelemetryContext>,
    pub compression: TrafficShapingSubgraphRequestCompressionConfig,
}

/// The most we reserve up front from `content-length`. Past that the buffer grows as data
/// arrives, so a bogus header can't make us allocate a lot before reading anything.
const MAX_BODY_PREALLOCATION: usize = 16 * 1024 * 1024;

/// From this size a one-chunk body is kept as hyper read it instead of copied: the copy costs
/// more, and the body is a large enough share of the read buffer it holds on to.
const MIN_UNCOPIED_BODY: usize = 32 * 1024;

/// Reads the whole response body into one buffer. A small body that arrives in one chunk is
/// copied out of hyper's read buffer, a large one (`MIN_UNCOPIED_BODY`) is kept as it came.
/// Otherwise every chunk is copied in and dropped right away, so hyper can reuse its read
/// buffer, instead of keeping all the chunks alive until the end and copying them then.
async fn read_body(mut body: hyper::body::Incoming) -> Result<Bytes, hyper::Error> {
    let Some(first) = next_chunk(&mut body).await? else {
        return Ok(Bytes::new());
    };
    let Some(second) = next_chunk(&mut body).await? else {
        if first.len() >= MIN_UNCOPIED_BODY {
            return Ok(first);
        }
        // copied out: the chunk shares the connection's whole read buffer (8 KB, up to ~400 KB
        // once big responses grew it), and holding it for the rest of the request makes hyper
        // allocate a fresh one for the next response on that connection
        return Ok(Bytes::copy_from_slice(&first));
    };

    let remaining = body.size_hint().lower() as usize;
    let mut buf = BytesMut::with_capacity(
        (first.len() + second.len()).saturating_add(remaining.min(MAX_BODY_PREALLOCATION)),
    );
    buf.extend_from_slice(&first);
    buf.extend_from_slice(&second);
    drop((first, second));
    while let Some(chunk) = next_chunk(&mut body).await? {
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

async fn next_chunk(body: &mut hyper::body::Incoming) -> Result<Option<Bytes>, hyper::Error> {
    while let Some(frame) = body.frame().await {
        // trailers aren't part of the body
        if let Ok(data) = frame?.into_data() {
            if !data.is_empty() {
                return Ok(Some(data));
            }
        }
    }
    Ok(None)
}

/// Awaits `fut`, giving up at `deadline` if there is one.
async fn until<F: std::future::Future>(
    deadline: Option<tokio::time::Instant>,
    fut: F,
) -> Result<F::Output, tokio::time::error::Elapsed> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, fut).await,
        None => Ok(fut.await),
    }
}

pub(crate) fn endpoint_host_port(endpoint: &http::Uri) -> (&str, u16) {
    let port = endpoint
        .port_u16()
        .unwrap_or_else(|| match endpoint.scheme_str() {
            Some("https") | Some("wss") => 443,
            _ => 80,
        });
    (endpoint.host().unwrap_or(""), port)
}

/// How many idle connections the pool keeps per host. It follows `max_connections_per_host`,
/// so the pool can keep a connection for every request in flight. `0` turns that limit off,
/// and must not turn connection reuse off with it.
fn max_idle_per_host(max_connections_per_host: usize) -> usize {
    match max_connections_per_host {
        0 => usize::MAX,
        max => max,
    }
}

/// Takes a slot under `max_connections_per_host`, counting the wait toward the timeout: all
/// pods behind the URL share the slots, so a hung pod mustn't make requests queue forever.
/// Returns the permit (`None` without a limit) and the time left for the request.
async fn acquire_slot<'a>(
    semaphore: Option<&'a Semaphore>,
    timeout: Option<Duration>,
    slot_wait_metrics: &SlotWaitMetrics,
) -> Result<(Option<SemaphorePermit<'a>>, Option<Duration>), SubgraphExecutorError> {
    let Some(semaphore) = semaphore else {
        return Ok((None, timeout));
    };
    // a free slot is the common case, so skip the clock, the timer and the metric for it
    if let Ok(permit) = semaphore.try_acquire() {
        return Ok((Some(permit), timeout));
    }
    // counted as pending until it gets a slot, times out or is dropped (cancelled)
    let mut wait = slot_wait_metrics.start();
    // the semaphore is never closed, so acquire() can't fail
    let Some(timeout) = timeout else {
        let permit = semaphore.acquire().await.unwrap();
        wait.acquired();
        return Ok((Some(permit), None));
    };
    let started = Instant::now();
    let Ok(permit) = tokio::time::timeout(timeout, semaphore.acquire()).await else {
        wait.timed_out();
        // not RequestTimeout: the subgraph never saw it, so the circuit breaker mustn't count it
        return Err(SubgraphExecutorError::RequestSlotTimeout);
    };
    let permit = permit.unwrap();
    wait.acquired();
    Ok((
        Some(permit),
        Some(timeout.saturating_sub(started.elapsed())),
    ))
}

/// Deduplicates under one per-request deadline. A joiner gives up at its own deadline, and if the
/// leader fails, the joiner that takes over gets only its remaining time (passed to `init`),
/// not a fresh timeout.
async fn get_or_init_by<V, F, Fut>(
    claim: InFlightClaim<u128, V>,
    timeout: Option<Duration>,
    init: F,
) -> Result<(Arc<V>, InFlightRole), SubgraphExecutorError>
where
    F: FnOnce(Option<Duration>) -> Fut,
    Fut: std::future::Future<Output = Result<V, SubgraphExecutorError>>,
{
    let Some(timeout) = timeout else {
        return claim.get_or_try_init(|| init(None)).await;
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let initializing = std::sync::atomic::AtomicBool::new(false);
    let mut joined = std::pin::pin!(claim.get_or_try_init(|| {
        initializing.store(true, Ordering::Relaxed);
        init(Some(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
        ))
    }));
    match tokio::time::timeout_at(deadline, &mut joined).await {
        Ok(result) => result,
        // sending it ourselves: its own timeouts end it, and they poison a stuck connection
        Err(_) if initializing.load(Ordering::Relaxed) => joined.await,
        // still waiting on someone else's request
        Err(elapsed) => Err(elapsed.into()),
    }
}

async fn send_request<'a>(
    opts: SendRequestOpts<'a>,
) -> Result<FetchedSubgraphResponse<'a>, SubgraphExecutorError> {
    let SendRequestOpts {
        http_client,
        endpoint,
        subgraph_name,
        method,
        body,
        mut headers,
        timeout,
        telemetry_context,
        compression,
    } = opts;

    let body = if compression.enabled {
        match compression::compress(&body, compression.algorithm) {
            Some(compressed) => {
                headers.insert(
                    http::header::CONTENT_ENCODING,
                    HeaderValue::from_static(compression.algorithm.token()),
                );
                compressed
            }
            // compression is best-effort: if it fails, send the original body uncompressed
            // rather than failing the whole subgraph request over it.
            None => body,
        }
    } else {
        body
    };

    let request_body_size = body.len() as u64;

    let mut req = hyper::Request::builder()
        .method(method)
        .uri(endpoint)
        .version(Version::HTTP_11)
        .body(Full::new(Bytes::from(body)))?;

    *req.headers_mut() = headers;

    debug!(target: targets::HTTP_CLIENT, endpoint = ?endpoint, subgraph = subgraph_name, "making http request");

    let http_request_span = HttpClientRequestSpan::from_request(&req);
    let mut http_request_capture = telemetry_context.metrics.http_client.capture_request(
        &req,
        request_body_size,
        Some(subgraph_name),
    );
    let transport_started_at = Instant::now();

    let response: Result<SubgraphHttpResponse, SubgraphExecutorError> = async {
        // TODO: let's decide at some point if the tracing headers
        //       should be part of the fingerprint or not.
        telemetry_context.inject_context_into_http_headers(req.headers_mut());

        // one deadline for the headers and the body, so a subgraph can't stall mid-body forever
        let deadline = timeout.map(|timeout| tokio::time::Instant::now() + timeout);
        let res = http_client.request(req, timeout).await??;

        http_request_span.record_response(&res);
        http_request_capture.set_status_code(res.status().as_u16());

        debug!(
            target: targets::HTTP_CLIENT,
            endpoint = ?endpoint,
            subgraph = subgraph_name,
            status = res.status().as_u16(),
            "subgraph http request completed",
        );

        let (parts, body) = res.into_parts();

        let body = match until(deadline, read_body(body)).await? {
            Ok(body) => body,
            Err(err) => {
                return Err(SubgraphExecutorError::ResponseBodyReadFailure(
                    endpoint.to_string(),
                    err.to_string(),
                    parts.headers.into(),
                ));
            }
        };

        let body = match parts.headers.get(http::header::CONTENT_ENCODING) {
            // `identity` (RFC 9110 §8.4.1) and an empty token both mean "no encoding".
            // An empty body has nothing to decode, it goes to the hooks as is
            Some(content_encoding)
                if !body.is_empty() && !is_identity_or_empty_encoding(content_encoding) =>
            {
                let algorithm = content_encoding
                    .to_str()
                    .ok()
                    .and_then(CompressionAlgorithm::from_token);
                let decompressed =
                    algorithm.and_then(|algorithm| compression::decompress(&body, algorithm));
                match decompressed {
                    Some(decompressed) => Bytes::from(decompressed),
                    None => {
                        return Err(SubgraphExecutorError::ResponseDecompressionFailure(
                            subgraph_name.to_string(),
                            content_encoding.to_str().unwrap_or("<invalid>").to_string(),
                            parts.headers.into(),
                        ));
                    }
                }
            }
            _ => body,
        };

        // the empty body fails later, after the hooks, but the span ends here
        if body.is_empty() {
            http_request_span.record_error("SUBGRAPH_RESPONSE_BODY_EMPTY");
        }

        Ok(SubgraphHttpResponse {
            status: parts.status,
            body,
            headers: parts.headers.into(),
        })
    }
    .instrument(http_request_span.clone())
    .await;

    let transport_duration = transport_started_at.elapsed();

    match response {
        Ok(response) => Ok(FetchedSubgraphResponse {
            response,
            http_request_capture,
            transport_duration,
        }),
        Err(err) => {
            http_request_span.record_error(err.error_code());
            http_request_capture.finish_error(err.error_code(), transport_duration);
            Err(err)
        }
    }
}

pub enum DeduplicationHint {
    Deduped {
        fingerprint: u128,
        leader_id: u64,
        is_leader: bool,
    },
    NotDeduped,
}

impl HTTPSubgraphExecutor {
    /// One HTTP request. Gives the request back, without its headers, and whether a plugin
    /// answered instead of the subgraph or replaced its answer.
    async fn attempt<'s, 'a: 's, 'p: 's>(
        &'s self,
        execution_request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
        plugin_req_state: Option<&'p PluginRequestState<'p>>,
        apq: Apq<'_>,
    ) -> Result<
        (
            SubgraphResponse<'static>,
            SubgraphExecutionRequest<'s>,
            bool,
        ),
        SubgraphExecutorError,
    > {
        let mut execution_request: SubgraphExecutionRequest<'s> = execution_request;
        let mut body = match execution_request.body.take() {
            Some(body) => body,
            None => build_request_body_with_apq(&execution_request, apq)?,
        };

        self.header_map.iter().for_each(|(key, value)| {
            execution_request.headers.insert(key, value.clone());
        });

        let mut method = http::Method::POST;
        let mut bypass_deduplication = !self.dedupe_enabled || !execution_request.dedupe;

        let mut on_end_callbacks = vec![];
        let mut response = None;

        if let Some(plugin_req_state) = plugin_req_state.as_ref() {
            // the request's `query()`, `variables()` and the rest read the body: a copy stays
            // in it while the hooks run
            if !plugin_req_state.plugins.is_empty() {
                execution_request.body = Some(body.clone());
            }
            let mut start_payload = OnSubgraphHttpRequestHookPayload {
                subgraph_name: &self.subgraph_name,
                endpoint: &self.endpoint,
                method,
                body,
                execution_request,
                deduplicate_request: bypass_deduplication,
                context: &plugin_req_state.context,
                request_context: plugin_req_state
                    .request_context
                    .for_plugin::<hooks::OnSubgraphHttp>(),
            };
            for plugin in plugin_req_state.plugins.as_ref() {
                let result = plugin.on_subgraph_http_request(start_payload).await;
                start_payload = result.payload;
                match result.control_flow {
                    StartControlFlow::Proceed => { /* continue to next plugin */ }
                    StartControlFlow::EndWithResponse(early_response) => {
                        response = Some(early_response);
                        // Break so other plugins are not called
                        break;
                    }
                    StartControlFlow::OnEnd(callback) => {
                        on_end_callbacks.push(callback);
                    }
                }
            }
            // Give the ownership back to variables
            method = start_payload.method;
            execution_request = start_payload.execution_request;
            execution_request.body = None;
            body = start_payload.body;
            bypass_deduplication = start_payload.deduplicate_request;
        }

        let mut deduplication_hint = DeduplicationHint::NotDeduped;
        let mut http_request_capture = None;
        let mut answered_by_plugin = response.is_some();

        let mut response = match response {
            Some(resp) => resp,
            None => {
                let send_request_opts = SendRequestOpts {
                    http_client: &self.http_client,
                    endpoint: &self.endpoint,
                    subgraph_name: &self.subgraph_name,
                    method,
                    body,
                    headers: std::mem::take(&mut execution_request.headers),
                    timeout,
                    telemetry_context: &self.telemetry_context,
                    compression: self.compression,
                };

                if bypass_deduplication {
                    let (_permit, timeout) = acquire_slot(
                        self.semaphore.as_deref(),
                        send_request_opts.timeout,
                        &self.slot_wait_metrics,
                    )
                    .await?;
                    let external_wait_guard = external_wait::enter();
                    let fetched_response = send_request(SendRequestOpts {
                        timeout,
                        ..send_request_opts
                    })
                    .await;
                    drop(external_wait_guard);
                    let fetched_response = fetched_response?;
                    http_request_capture = Some(HttpRequestTelemetryCapture {
                        capture: fetched_response.http_request_capture,
                        response_body_size: fetched_response.response.body.len() as u64,
                        transport_duration: fetched_response.transport_duration,
                    });
                    fetched_response.response
                } else {
                    let fingerprint = send_request_opts.fingerprint();

                    let inflight_span = HttpInflightRequestSpan::new(
                        &send_request_opts.method,
                        send_request_opts.endpoint,
                        &send_request_opts.headers,
                        &send_request_opts.body,
                    );

                    let result: Result<_, SubgraphExecutorError> = async {
                        let claim = self.in_flight_requests.claim(fingerprint);
                        let mut leader_http_request_capture = None;
                        let external_wait_guard = external_wait::enter();
                        let leader_capture = &mut leader_http_request_capture;
                        let init_result = get_or_init_by(
                            claim,
                            send_request_opts.timeout,
                            |timeout| async move {
                                let (_permit, timeout) = acquire_slot(
                                    self.semaphore.as_deref(),
                                    timeout,
                                    &self.slot_wait_metrics,
                                )
                                .await?;
                                send_request(SendRequestOpts {
                                    timeout,
                                    ..send_request_opts
                                })
                                .await
                                .map(|fetched_response| {
                                    *leader_capture = Some(HttpRequestTelemetryCapture {
                                        capture: fetched_response.http_request_capture,
                                        response_body_size: fetched_response.response.body.len()
                                            as u64,
                                        transport_duration: fetched_response.transport_duration,
                                    });
                                    (fetched_response.response, unique_leader_fingerprint())
                                })
                            },
                        )
                        .await;
                        drop(external_wait_guard);
                        let (shared_response, role) = init_result?;

                        // A request without joiners owns the response outright.
                        let (shared_response, leader_id) = Arc::unwrap_or_clone(shared_response);

                        if role == InFlightRole::Leader {
                            inflight_span.record_as_leader(&leader_id);
                        } else {
                            inflight_span.record_as_joiner(&leader_id);
                        }

                        inflight_span
                            .record_response(&shared_response.body, &shared_response.status);

                        deduplication_hint = DeduplicationHint::Deduped {
                            fingerprint,
                            leader_id,
                            is_leader: role == InFlightRole::Leader,
                        };

                        Ok((shared_response, leader_http_request_capture))
                    }
                    .instrument(inflight_span.clone())
                    .await;

                    let (shared_response, leader_http_request_capture) = result?;
                    // only the request that went out has transport telemetry to finish
                    http_request_capture = leader_http_request_capture;
                    shared_response
                }
            }
        };

        if !on_end_callbacks.is_empty() {
            let plugin_state_ref = plugin_req_state
                .as_ref()
                .expect("plugin state not available, but on_end_callbacks are present");
            let mut end_payload = OnSubgraphHttpResponseHookPayload {
                context: &plugin_state_ref.context,
                request_context: plugin_state_ref
                    .request_context
                    .for_plugin::<hooks::OnSubgraphHttp>(),
                response,
                deduplication_hint,
            };
            for callback in on_end_callbacks {
                let result = callback(end_payload);
                end_payload = result.payload;
                match result.control_flow {
                    EndControlFlow::Proceed => { /* continue to next plugin */ }
                    EndControlFlow::EndWithResponse(early_response) => {
                        end_payload.response = early_response;
                        answered_by_plugin = true;
                        // Break so other plugins are not called
                        break;
                    }
                }
            }
            // Give the ownership back to variables
            response = end_payload.response;
        }

        // body checks run after the hooks, so a plugin sees every response the subgraph sent,
        // empty or not, and can replace it
        let response_result = response.deserialize_http_response(
            &self.subgraph_name,
            execution_request.custom_scalar_paths,
            execution_request.unparsed_body,
        );

        if let Some(mut http_request_capture) = http_request_capture {
            finish_capture_from_subgraph_result(
                &mut http_request_capture.capture,
                http_request_capture.response_body_size,
                http_request_capture.transport_duration,
                &response_result,
            );
        }

        response_result.map(|response| (response, execution_request, answered_by_plugin))
    }

    async fn send_hash_only<'s, 'a: 's, 'p: 's>(
        &'s self,
        mut execution_request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
        plugin_req_state: Option<&'p PluginRequestState<'p>>,
        hash: &str,
    ) -> Result<HashOnlyResult<'s>, SubgraphExecutorError> {
        // a retry starts from the request as it came in, hooks can change all of it.
        // The representations can be big, so the retry takes them from the first attempt
        let has_hooks = plugin_req_state.is_some_and(|state| !state.plugins.is_empty());
        let original = has_hooks.then(|| {
            let raw_variable_values = execution_request.raw_variable_values.take();
            let original = execution_request.clone();
            execution_request.raw_variable_values = raw_variable_values;
            original
        });
        let headers = if has_hooks {
            HeaderMap::new()
        } else {
            execution_request.headers.clone()
        };

        let is_query = execution_request.is_query;
        let (response, execution_request, answered_by_plugin) = self
            .attempt(
                execution_request,
                timeout,
                plugin_req_state,
                Apq::HashOnly(hash),
            )
            .await?;
        let Some(apq_error) = apq_retry(apq_rejection(&response), is_query, answered_by_plugin)
        else {
            return Ok(HashOnlyResult::Done(response));
        };
        let retry = match original {
            Some(original) => SubgraphExecutionRequest {
                raw_variable_values: execution_request.raw_variable_values,
                ..original
            },
            None => SubgraphExecutionRequest {
                headers,
                ..execution_request
            },
        };
        Ok(HashOnlyResult::Rejected(Box::new(retry), apq_error))
    }

    /// APQ for a body the caller built: the body without its query first, then, when the
    /// subgraph doesn't know the hash, with it
    async fn execute_body_with_apq<'a>(
        &self,
        mut execution_request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
        plugin_req_state: Option<&'a PluginRequestState<'a>>,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        let body = execution_request.body.take().unwrap_or_default();
        let Some((query_end, query)) = body_query(&body) else {
            execution_request.body = Some(body);
            return self
                .attempt(execution_request, timeout, plugin_req_state, Apq::Off)
                .await
                .map(|(response, ..)| response);
        };
        let hash = sha256_hex([query.as_str()]);
        // `{"query":"…",` dropped: what's after the query's comma, or `{}` with nothing else
        let mut hash_only = Vec::with_capacity(body.len() + 100);
        hash_only.push(b'{');
        match body.get(query_end) {
            Some(b',') => hash_only.extend_from_slice(&body[query_end + 1..]),
            _ => hash_only.push(b'}'),
        }
        add_persisted_query(&mut hash_only, &hash);

        let started = Instant::now();
        let is_query = execution_request.is_query;
        let mut retry = execution_request.clone();
        execution_request.body = Some(hash_only);
        let (response, _, answered_by_plugin) = self
            .attempt(execution_request, timeout, plugin_req_state, Apq::Off)
            .await?;
        let Some(apq_error) =
            apq_retry(body_apq_rejection(&response), is_query, answered_by_plugin)
        else {
            return Ok(response);
        };
        if apq_error == ApqError::NotSupported {
            self.turn_apq_off();
        }
        let mut body = body;
        if apq_error == ApqError::NotFound {
            add_persisted_query(&mut body, &hash);
        }
        retry.body = Some(body);
        // both attempts share one timeout
        let timeout = timeout.map(|timeout| timeout.saturating_sub(started.elapsed()));
        self.attempt(retry, timeout, plugin_req_state, Apq::Off)
            .await
            .map(|(response, ..)| response)
    }

    fn turn_apq_off(&self) {
        if self.apq.record_not_supported() {
            warn!(
                target: targets::HTTP_CLIENT,
                subgraph = self.subgraph_name,
                "subgraph doesn't support automatic persisted queries, turning them off for {}s",
                APQ_COOLDOWN.as_secs(),
            );
        }
    }
}

#[async_trait]
impl SubgraphExecutor for HTTPSubgraphExecutor {
    fn executor_name(&self) -> &str {
        "http"
    }

    fn endpoint(&self) -> &http::Uri {
        &self.endpoint
    }

    async fn execute<'a>(
        &self,
        execution_request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
        plugin_req_state: Option<&'a PluginRequestState<'a>>,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        if !self.apq.should_send_hash() {
            return self
                .attempt(execution_request, timeout, plugin_req_state, Apq::Off)
                .await
                .map(|(response, ..)| response);
        }
        if execution_request.body.is_some() {
            return self
                .execute_body_with_apq(execution_request, timeout, plugin_req_state)
                .await;
        }

        let started = Instant::now();
        let hash = query_hash(&execution_request);
        let (execution_request, apq_error) = match self
            .send_hash_only(execution_request, timeout, plugin_req_state, &hash)
            .await?
        {
            HashOnlyResult::Done(response) => return Ok(response),
            HashOnlyResult::Rejected(execution_request, apq_error) => {
                (*execution_request, apq_error)
            }
        };

        if apq_error == ApqError::NotSupported {
            self.turn_apq_off();
        }
        let apq = match apq_error {
            ApqError::NotFound => Apq::QueryAndHash(&hash),
            ApqError::NotSupported | ApqError::Failed => Apq::Off,
        };

        // both attempts share one timeout
        let timeout = timeout.map(|timeout| timeout.saturating_sub(started.elapsed()));
        // a generic error (a timeout, say) doesn't turn APQ off, only PERSISTED_QUERY_NOT_SUPPORTED does
        self.attempt(execution_request, timeout, plugin_req_state, apq)
            .await
            .map(|(response, ..)| response)
    }

    async fn subscribe<'a>(
        &self,
        execution_request: SubgraphExecutionRequest<'a>,
        connection_timeout: Option<Duration>,
    ) -> Result<
        BoxStream<'static, Result<SubgraphResponse<'static>, SubgraphExecutorError>>,
        SubgraphExecutorError,
    > {
        let custom_scalar_paths = execution_request.custom_scalar_paths.cloned();
        let buffer_capacity = self.subgraph_buffer_capacity;
        let body = build_request_body(&execution_request)?;

        let mut req = hyper::Request::builder()
            .method(http::Method::POST)
            .uri(&self.endpoint)
            .version(Version::HTTP_11)
            .body(Full::new(Bytes::from(body)))?;

        let mut headers = execution_request.headers;
        self.header_map.iter().for_each(|(key, value)| {
            headers.insert(key, value.clone());
        });

        // Prefer multipart over SSE for subscriptions
        // https://www.apollographql.com/docs/graphos/routing/operations/subscriptions/multipart-protocol
        headers.insert(
            http::header::ACCEPT,
            HeaderValue::from_static(
                r#"multipart/mixed;subscriptionSpec="1.0", text/event-stream"#,
            ),
        );
        *req.headers_mut() = headers;

        debug!(
            target: targets::HTTP_CLIENT,
            subgraph = self.subgraph_name,
            endpoint = ?self.endpoint,
            "establishing subscription connection"
        );

        let res = self.http_client.request(req, connection_timeout).await??;

        debug!(
            target: targets::HTTP_CLIENT,
            subgraph = self.subgraph_name,
            endpoint = ?self.endpoint,
            status = res.status().as_u16(),
            "subscription connection established"
        );

        if !res.status().is_success() {
            return Err(SubgraphExecutorError::StreamStatusCodeNotOk(res.status()));
        }

        let (parts, body_stream) = res.into_parts();

        let content_type = parts
            .headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        let is_multipart = content_type.starts_with("multipart/mixed");
        let is_sse = content_type.starts_with("text/event-stream");

        if !is_multipart && !is_sse {
            return Err(SubgraphExecutorError::UnsupportedContentTypeError(
                content_type.to_string(),
            ));
        }

        if is_multipart {
            debug!(
                target: targets::HTTP_CLIENT,
                subgraph = self.subgraph_name,
                "using multipart HTTP for subscription",
            );

            let boundary = multipart_subscribe::parse_boundary_from_header(content_type)
                .map_err(|e| SubgraphExecutorError::MultipartBoundaryParseFailure(e.to_string()))?;
            let stream = multipart_subscribe::parse_to_stream(
                boundary,
                body_stream,
                custom_scalar_paths.clone(),
            );

            let op_guard = self
                .telemetry_context
                .metrics
                .subscriptions
                .active_subgraph_operation(&self.subgraph_name);
            let conn_guard = self
                .telemetry_context
                .metrics
                .subscriptions
                .active_subgraph_connection(
                    &self.subgraph_name,
                    SubscriptionTransport::HttpMultipart,
                );

            let mapped = Box::pin(async_stream::stream! {
                let _op_guard = op_guard;
                let _conn_guard = conn_guard;

                trace!(target: targets::HTTP_CLIENT, "multipart subscription stream started");

                for await result in stream {
                    match result {
                        Ok(response) => {
                            trace!(target: targets::HTTP_CLIENT, response = ?response, "multipart subscription event received");

                            yield Ok(response);
                        }
                        Err(e) => {
                            yield Err(SubgraphExecutorError::MultipartStreamError(e.to_string()));
                            return;
                        }
                    }
                }
            });

            // buffer decouples the emitting subgraph from slow downstream consumers, dropping
            // messages under backpressure instead of throttling the subgraph
            Ok(subscription_buffer::buffered(
                mapped,
                buffer_capacity,
                self.telemetry_context.clone(),
                SubscriptionTransport::HttpMultipart,
                self.subgraph_name.clone(),
                self.endpoint.to_string(),
            ))
        } else {
            debug!(
                target: targets::HTTP_CLIENT,
                subgraph = self.subgraph_name,
                endpoint = ?self.endpoint,
                "using SSE for subscription connection to subgraph",
            );

            let stream = sse::parse_to_stream(body_stream, custom_scalar_paths.clone());

            let op_guard = self
                .telemetry_context
                .metrics
                .subscriptions
                .active_subgraph_operation(&self.subgraph_name);
            let conn_guard = self
                .telemetry_context
                .metrics
                .subscriptions
                .active_subgraph_connection(&self.subgraph_name, SubscriptionTransport::HttpSse);

            let mapped = Box::pin(async_stream::stream! {
                let _op_guard = op_guard;
                let _conn_guard = conn_guard;

                trace!(target: targets::HTTP_CLIENT, "SSE subscription stream started");
                for await result in stream {
                    match result {
                        Ok(response) => {
                            trace!(target: targets::HTTP_CLIENT, response = ?response, "SSE subscription event received");
                            yield Ok(response);
                        }
                        Err(e) => {
                            yield Err(SubgraphExecutorError::SseStreamError(e.to_string()));
                            return;
                        }
                    }
                }
            });

            // buffer decouples the emitting subgraph from slow downstream consumers, dropping
            // messages under backpressure instead of throttling the subgraph
            Ok(subscription_buffer::buffered(
                mapped,
                buffer_capacity,
                self.telemetry_context.clone(),
                SubscriptionTransport::HttpSse,
                self.subgraph_name.clone(),
                self.endpoint.to_string(),
            ))
        }
    }
}

fn finish_capture_from_subgraph_result(
    capture: &mut HttpClientRequestStateCapture<'_>,
    response_body_size: u64,
    transport_duration: Duration,
    response_result: &Result<SubgraphResponse<'_>, SubgraphExecutorError>,
) {
    if capture.get().is_none() {
        return;
    }
    use crate::executor::response::subgraph_response::body_has_errors;
    let (ok, error_code) = match response_result {
        Err(err) => (false, Some(err.error_code())),
        Ok(response) => match (&response.errors, &response.bytes) {
            (Some(errors), _) => (errors.is_empty(), None),
            // a body read later (`unparsed_body`) is looked into here; one that isn't a
            // GraphQL response is read in full for the error the usual read gives
            (None, Some(body)) => match body_has_errors(body) {
                Some(errors) => (!errors, None),
                None => match SubgraphResponse::deserialize_from_bytes(body.clone(), None) {
                    Ok(read) => (read.errors.as_ref().is_none_or(Vec::is_empty), None),
                    Err(err) => (false, Some(err.error_code())),
                },
            },
            (None, None) => (true, None),
        },
    };
    let graphql_response_status = if ok {
        GraphQLResponseStatus::Ok
    } else {
        GraphQLResponseStatus::Error
    };

    capture.finish(
        response_body_size,
        transport_duration,
        graphql_response_status,
        error_code,
    );
}

#[derive(Default, Clone)]
pub struct SubgraphHttpResponse {
    pub status: StatusCode,
    pub headers: Arc<HeaderMap>,
    pub body: Bytes,
}

const VALID_GRAPHQL_CONTENT_TYPES: [&str; 2] =
    ["application/json", "application/graphql-response+json"];

/// `Accept` sent on regular subgraph fetches, preferring `application/graphql-response+json`
/// as recommended by the GraphQL over HTTP spec.
const SUBGRAPH_ACCEPT_HEADER_VALUE: &str =
    "application/graphql-response+json, application/json;q=0.9";

/// Whether a `Content-Encoding` value means "no encoding" - either the explicit `identity`
/// token (RFC 9110 §8.4.1) or an empty value - so the body can be used as-is without
/// decompression
#[inline]
fn is_identity_or_empty_encoding(value: &HeaderValue) -> bool {
    match value.to_str() {
        Ok(token) => {
            let token = token.trim();
            token.is_empty() || token.eq_ignore_ascii_case("identity")
        }
        Err(_) => false,
    }
}

#[inline]
fn is_valid_graphql_content_type(header_value: &str) -> bool {
    // Split by `;` to remove any charset or boundary parameters
    // and then take the first one.
    // We can't rely on simple string comparison because of additianal attributes (like charset),
    // and we can't rely on starts_with because there are valid values that start with `application/json` and can confuse our check.
    let essence = header_value.split(';').next().unwrap_or("").trim();

    VALID_GRAPHQL_CONTENT_TYPES
        .iter()
        .any(|valid| valid.eq_ignore_ascii_case(essence))
}

#[inline]
fn validate_response_content_type(headers: &HeaderMap) -> (bool, Option<&str>) {
    let content_type = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());

    let Some(content_type) = content_type else {
        return (false, None);
    };

    if !is_valid_graphql_content_type(content_type) {
        return (false, Some(content_type));
    }

    (true, Some(content_type))
}

impl SubgraphHttpResponse {
    fn deserialize_http_response(
        self,
        subgraph_name: &str,
        custom_scalar_paths: Option<&CustomScalarPaths>,
        unparsed_body: bool,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        // empty first: an empty error response often has no content-type either
        if self.body.is_empty() {
            return Err(SubgraphExecutorError::EmptyResponseBody(
                subgraph_name.to_string(),
                self.headers,
            ));
        }

        let (is_content_type_valid, content_type) = validate_response_content_type(&self.headers);
        if !is_content_type_valid {
            return Err(SubgraphExecutorError::InvalidContentType(
                subgraph_name.to_string(),
                content_type.unwrap_or("").to_string(),
                self.headers,
            ));
        }

        if unparsed_body {
            return Ok(SubgraphResponse {
                data: Default::default(),
                errors: None,
                extensions: None,
                headers: Some(self.headers),
                bytes: Some(self.body),
                status: Some(self.status),
            });
        }

        SubgraphResponse::deserialize_from_bytes(self.body, custom_scalar_paths)
            .map(|mut resp: SubgraphResponse| {
                resp.headers = Some(self.headers.clone());
                resp.status = Some(self.status);
                resp
            })
            .map_err(|e| match e {
                SubgraphExecutorError::ResponseDeserializationFailure(err, _) => {
                    SubgraphExecutorError::ResponseDeserializationFailure(err, Some(self.headers))
                }
                other => other,
            })
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderMap;
    use serde_json::json;

    use std::time::Duration;

    use tokio::sync::Semaphore;

    use super::{acquire_slot, build_request_body, get_or_init_by, max_idle_per_host};
    use crate::executor::executors::common::SubgraphExecutionRequest;
    use crate::executor::executors::error::SubgraphExecutorError;
    use crate::executor::executors::inflight::{InFlightMap, InFlightRole};
    use crate::telemetry::metrics::catalog::names;
    use crate::telemetry::metrics::catalog::{labels, values::SlotWaitResult};
    use crate::telemetry::metrics::connection_limit_metrics::{
        ConnectionLimitMetrics, SlotWaitMetrics,
    };
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::{
        data::{AggregatedMetrics, Metric, MetricData},
        InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
    };

    const MS: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn joiner_that_takes_over_gets_only_the_time_left() {
        let map = InFlightMap::<u128, Option<Duration>>::default();
        let leader = get_or_init_by(map.claim(1), Some(200 * MS), |_| async {
            tokio::time::sleep(100 * MS).await;
            Err(SubgraphExecutorError::RequestSlotTimeout)
        });
        let joiner = async {
            tokio::time::sleep(10 * MS).await;
            get_or_init_by(map.claim(1), Some(200 * MS), |left| async move { Ok(left) }).await
        };
        let (leader, joiner) = tokio::join!(leader, joiner);
        assert!(leader.is_err());
        let (left, role) = joiner.unwrap();
        assert_eq!(role, InFlightRole::Leader);
        // joined at ~10ms, took over at ~100ms: ~110ms of its 200ms left
        let left = left.unwrap();
        assert!(left > 50 * MS && left < 150 * MS, "{left:?}");
    }

    #[tokio::test]
    async fn joiner_gives_up_at_its_own_deadline() {
        let map = InFlightMap::<u128, ()>::default();
        let leader = get_or_init_by(map.claim(1), None, |_| async {
            tokio::time::sleep(500 * MS).await;
            Ok(())
        });
        let joiner = async {
            tokio::time::sleep(10 * MS).await;
            let started = std::time::Instant::now();
            let res = get_or_init_by(map.claim(1), Some(100 * MS), |_| async { Ok(()) }).await;
            (res, started.elapsed())
        };
        let (_, (res, waited)) = tokio::join!(leader, joiner);
        assert!(matches!(res, Err(SubgraphExecutorError::RequestTimeout(_))));
        assert!(waited < 300 * MS, "{waited:?}");
    }

    #[tokio::test]
    async fn deadline_does_not_cut_off_our_own_request() {
        // the request's own timeouts end it, so the outer deadline must not drop it early
        let map = InFlightMap::<u128, ()>::default();
        let res = get_or_init_by(map.claim(1), Some(20 * MS), |_| async {
            tokio::time::sleep(60 * MS).await;
            Ok(())
        })
        .await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn acquire_slot_keeps_the_whole_timeout_when_a_slot_is_free() {
        let no_metrics = SlotWaitMetrics::disabled();
        let semaphore = Semaphore::new(1);
        let (_permit, left) =
            acquire_slot(Some(&semaphore), Some(Duration::from_secs(5)), &no_metrics)
                .await
                .unwrap();
        assert_eq!(left, Some(Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn acquire_slot_times_out_when_every_slot_stays_taken() {
        let no_metrics = SlotWaitMetrics::disabled();
        let semaphore = Semaphore::new(1);
        let _held = semaphore.acquire().await.unwrap();
        let result = acquire_slot(
            Some(&semaphore),
            Some(Duration::from_millis(50)),
            &no_metrics,
        )
        .await;
        assert!(matches!(
            result,
            Err(SubgraphExecutorError::RequestSlotTimeout)
        ));
    }

    #[tokio::test]
    async fn acquire_slot_takes_the_wait_out_of_the_timeout() {
        let no_metrics = SlotWaitMetrics::disabled();
        let semaphore = std::sync::Arc::new(Semaphore::new(1));
        let held = semaphore.clone().acquire_owned().await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(held);
        });
        let (_permit, left) =
            acquire_slot(Some(&*semaphore), Some(Duration::from_secs(5)), &no_metrics)
                .await
                .unwrap();
        let left = left.unwrap();
        // waited ~100ms for the slot, so less than the full 5s is left for the request
        assert!(left <= Duration::from_millis(4900), "{left:?}");
        assert!(left > Duration::from_secs(4), "{left:?}");
    }

    /// Reads the slot-wait metrics back through an in-memory exporter.
    struct SlotWaitProbe {
        provider: SdkMeterProvider,
        exporter: InMemoryMetricExporter,
        metrics: SlotWaitMetrics,
    }

    impl SlotWaitProbe {
        fn new() -> Self {
            let exporter = InMemoryMetricExporter::default();
            let provider = SdkMeterProvider::builder()
                .with_reader(PeriodicReader::builder(exporter.clone()).build())
                .build();
            let metrics = ConnectionLimitMetrics::new(Some(&provider.meter("test")));
            let metrics = metrics.slot_wait("accounts", "localhost", 4200);
            Self {
                provider,
                exporter,
                metrics,
            }
        }

        /// Exports now and reads the metric called `name`, if it was recorded.
        fn read<T>(&self, name: &str, read: impl FnOnce(&Metric) -> T) -> Option<T> {
            self.exporter.reset();
            self.provider.force_flush().unwrap();
            let exported = self.exporter.get_finished_metrics().unwrap();
            let value = exported
                .last()?
                .scope_metrics()
                .flat_map(|scope| scope.metrics())
                .find(|metric| metric.name() == name)
                .map(read);
            value
        }

        /// The current pending count, or `None` if nothing was ever recorded.
        fn pending(&self) -> Option<i64> {
            self.read(names::SUBGRAPH_REQUESTS_PENDING, |metric| {
                match metric.data() {
                    AggregatedMetrics::I64(MetricData::Sum(sum)) => {
                        sum.data_points().map(|point| point.value()).sum()
                    }
                    _ => panic!("pending requests must be an i64 sum"),
                }
            })
        }

        /// How many waits ended with `result`, and their total duration in seconds.
        fn waits(&self, result: SlotWaitResult) -> (u64, f64) {
            self.read(names::SUBGRAPH_REQUEST_SLOT_WAIT_DURATION, |metric| {
                let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
                    panic!("slot wait duration must be an f64 histogram");
                };
                histogram
                    .data_points()
                    .filter(|point| {
                        point.attributes().any(|attribute| {
                            attribute.key.as_str() == labels::RESULT
                                && attribute.value.as_str() == result.as_str()
                        })
                    })
                    .fold((0, 0.0), |(count, sum), point| {
                        (count + point.count(), sum + point.sum())
                    })
            })
            .unwrap_or((0, 0.0))
        }

        /// Every recorded wait, whatever its result.
        fn all_waits(&self) -> u64 {
            SlotWaitResult::ALL
                .iter()
                .map(|result| self.waits(*result).0)
                .sum()
        }
    }

    #[tokio::test]
    async fn acquire_slot_without_a_limit_keeps_the_whole_timeout() {
        let probe = SlotWaitProbe::new();
        let (permit, left) = acquire_slot(None, Some(Duration::from_secs(5)), &probe.metrics)
            .await
            .unwrap();
        assert!(permit.is_none());
        assert_eq!(left, Some(Duration::from_secs(5)));
        // nothing waits without a limit, so nothing is recorded
        assert_eq!(probe.pending(), None);
        assert_eq!(probe.all_waits(), 0);
    }

    #[test]
    fn max_idle_per_host_follows_max_connections_per_host() {
        assert_eq!(max_idle_per_host(100), 100);
        assert_eq!(max_idle_per_host(1), 1);
    }

    #[test]
    fn max_idle_per_host_is_unlimited_without_a_connection_limit() {
        // 0 turns the limit off, it must not stop the pool from keeping idle connections
        assert_eq!(max_idle_per_host(0), usize::MAX);
    }

    #[tokio::test]
    async fn acquire_slot_does_not_count_a_request_that_gets_a_free_slot() {
        let probe = SlotWaitProbe::new();
        let semaphore = Semaphore::new(1);
        let _permit = acquire_slot(
            Some(&semaphore),
            Some(Duration::from_secs(5)),
            &probe.metrics,
        )
        .await
        .unwrap();
        assert_eq!(probe.pending(), None);
        assert_eq!(probe.all_waits(), 0);
    }

    #[tokio::test]
    async fn acquire_slot_counts_a_request_while_it_waits_for_a_slot() {
        let probe = SlotWaitProbe::new();
        let semaphore = Semaphore::new(1);
        let held = semaphore.acquire().await.unwrap();

        let mut waiting = std::pin::pin!(acquire_slot(
            Some(&semaphore),
            Some(Duration::from_secs(5)),
            &probe.metrics
        ));
        assert!(futures::poll!(&mut waiting).is_pending());
        assert_eq!(probe.pending(), Some(1));
        // the duration is recorded once the wait ends
        assert_eq!(probe.all_waits(), 0);

        drop(held);
        let (_permit, _) = waiting.await.unwrap();
        // it holds the slot now, so it's no longer pending
        assert_eq!(probe.pending(), Some(0));
        assert_eq!(probe.waits(SlotWaitResult::Acquired).0, 1);
        assert_eq!(probe.all_waits(), 1);
    }

    #[tokio::test]
    async fn acquire_slot_counts_a_request_waiting_without_a_timeout() {
        let probe = SlotWaitProbe::new();
        let semaphore = Semaphore::new(1);
        let held = semaphore.acquire().await.unwrap();

        let mut waiting = std::pin::pin!(acquire_slot(Some(&semaphore), None, &probe.metrics));
        assert!(futures::poll!(&mut waiting).is_pending());
        assert_eq!(probe.pending(), Some(1));

        drop(held);
        let (_permit, _) = waiting.await.unwrap();
        assert_eq!(probe.pending(), Some(0));
        assert_eq!(probe.waits(SlotWaitResult::Acquired).0, 1);
        assert_eq!(probe.all_waits(), 1);
    }

    #[tokio::test]
    async fn acquire_slot_records_how_long_a_request_waited_for_a_slot() {
        let probe = SlotWaitProbe::new();
        let semaphore = std::sync::Arc::new(Semaphore::new(1));
        let held = semaphore.clone().acquire_owned().await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(100 * MS).await;
            drop(held);
        });

        let (_permit, _) = acquire_slot(
            Some(&*semaphore),
            Some(Duration::from_secs(5)),
            &probe.metrics,
        )
        .await
        .unwrap();
        let (count, seconds) = probe.waits(SlotWaitResult::Acquired);
        assert_eq!(count, 1);
        assert!((0.09..1.0).contains(&seconds), "{seconds}");
    }

    #[tokio::test]
    async fn acquire_slot_stops_counting_a_request_that_times_out_waiting() {
        let probe = SlotWaitProbe::new();
        let semaphore = Semaphore::new(1);
        let _held = semaphore.acquire().await.unwrap();

        let mut waiting = std::pin::pin!(acquire_slot(
            Some(&semaphore),
            Some(50 * MS),
            &probe.metrics
        ));
        assert!(futures::poll!(&mut waiting).is_pending());
        assert_eq!(probe.pending(), Some(1));

        assert!(matches!(
            waiting.await,
            Err(SubgraphExecutorError::RequestSlotTimeout)
        ));
        assert_eq!(probe.pending(), Some(0));
        let (count, seconds) = probe.waits(SlotWaitResult::Timeout);
        assert_eq!(count, 1);
        assert!(seconds >= 0.045, "{seconds}");
        assert_eq!(probe.all_waits(), 1);
    }

    #[tokio::test]
    async fn acquire_slot_stops_counting_a_request_that_is_cancelled_while_waiting() {
        let probe = SlotWaitProbe::new();
        let semaphore = Semaphore::new(1);
        let _held = semaphore.acquire().await.unwrap();

        {
            let mut waiting = std::pin::pin!(acquire_slot(
                Some(&semaphore),
                Some(Duration::from_secs(5)),
                &probe.metrics
            ));
            assert!(futures::poll!(&mut waiting).is_pending());
            assert_eq!(probe.pending(), Some(1));
            // dropped here, as when the router's `request_timeout` drops the request
        }

        assert_eq!(probe.pending(), Some(0));
        assert_eq!(probe.waits(SlotWaitResult::Cancelled).0, 1);
        assert_eq!(probe.all_waits(), 1);
    }

    #[tokio::test]
    async fn acquire_slot_counts_every_request_waiting_for_the_same_slot() {
        let probe = SlotWaitProbe::new();
        let semaphore = Semaphore::new(1);
        let held = semaphore.acquire().await.unwrap();

        let mut first = std::pin::pin!(acquire_slot(Some(&semaphore), None, &probe.metrics));
        let mut second = std::pin::pin!(acquire_slot(Some(&semaphore), None, &probe.metrics));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(probe.pending(), Some(2));

        drop(held);
        let (permit, _) = first.await.unwrap();
        assert_eq!(probe.pending(), Some(1));
        drop(permit);
        let (_permit, _) = second.await.unwrap();
        assert_eq!(probe.pending(), Some(0));
        assert_eq!(probe.waits(SlotWaitResult::Acquired).0, 2);
    }

    #[test]
    fn build_request_body_with_forwarded_operation_name_and_no_variables_is_valid_json() {
        let execution_request = SubgraphExecutionRequest {
            query: "query { me { id } }",
            document_name_write_pos: 5,
            dedupe: false,
            operation_name: Some("GetMe_accounts_0".to_string()),
            variables: None,
            headers: HeaderMap::new(),
            raw_variable_values: None,
            extensions: None,
            custom_scalar_paths: None,
            connection_fingerprint: None,
            query_hash: None,
            is_query: false,
            body: None,
            unparsed_body: false,
        };

        let body = build_request_body(&execution_request).expect("request body should serialize");
        let json_body: serde_json::Value =
            serde_json::from_slice(&body).expect("request body should be valid JSON");

        assert_eq!(
            json_body,
            json!({
                "query": "query GetMe_accounts_0 { me { id } }",
                "operationName": "GetMe_accounts_0",
            })
        );
    }

    #[test]
    fn apq_hash_covers_forwarded_operation_name() {
        use super::{build_request_body_with_apq, query_hash, Apq};

        let id = sonic_rs::json!("1");
        let execution_request = SubgraphExecutionRequest {
            query: "query($id:ID!){user(id:$id){id}}",
            document_name_write_pos: 5,
            dedupe: false,
            operation_name: Some("GetUser_accounts_0".to_string()),
            variables: Some([("id", &id)].into_iter().collect()),
            headers: HeaderMap::new(),
            raw_variable_values: None,
            extensions: None,
            custom_scalar_paths: None,
            connection_fingerprint: None,
            query_hash: None,
            is_query: false,
            body: None,
            unparsed_body: false,
        };
        let hash = query_hash(&execution_request);

        let body = build_request_body_with_apq(&execution_request, Apq::QueryAndHash(&hash))
            .expect("request body should serialize");
        let with_query: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let query = with_query["query"].as_str().unwrap();
        assert_eq!(query, "query GetUser_accounts_0($id:ID!){user(id:$id){id}}");
        assert_eq!(
            hash,
            "dc1e705408c9a80c7499e0a849917146cb42cb2eee65281ad68ea203b4cac8c1"
        );

        let body = build_request_body_with_apq(&execution_request, Apq::HashOnly(&hash))
            .expect("request body should serialize");
        let hash_only: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            hash_only,
            json!({
                "variables": { "id": "1" },
                "operationName": "GetUser_accounts_0",
                "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
            })
        );
    }

    #[test]
    fn persisted_query_goes_into_a_built_body() {
        use super::add_persisted_query;
        use crate::executor::executors::common::body_query;
        let body = br#"{"query":"{a(s:\"x\")}","variables":{"v":1}}"#.to_vec();
        let (end, text) = body_query(&body).unwrap();
        assert_eq!(text, r#"{a(s:"x")}"#);
        assert_eq!(&body[end..], br#","variables":{"v":1}}"#);

        let mut with_hash = body.clone();
        add_persisted_query(&mut with_hash, "h");
        let json: serde_json::Value = serde_json::from_slice(&with_hash).unwrap();
        assert_eq!(json["extensions"]["persistedQuery"]["sha256Hash"], "h");

        // a body that's only the query
        let mut bare = b"{}".to_vec();
        add_persisted_query(&mut bare, "h");
        let json: serde_json::Value = serde_json::from_slice(&bare).unwrap();
        assert_eq!(json["extensions"]["persistedQuery"]["sha256Hash"], "h");

        // claims already there stay
        let mut jwt =
            br#"{"query":"{a}","variables":{},"extensions":{"jwt":{"sub":"1"}}}"#.to_vec();
        add_persisted_query(&mut jwt, "h");
        let json: serde_json::Value = serde_json::from_slice(&jwt).unwrap();
        assert_eq!(json["extensions"]["persistedQuery"]["sha256Hash"], "h");
        assert_eq!(json["extensions"]["jwt"]["sub"], "1");

        // one a plugin put there is replaced, not doubled
        let mut plugin = br#"{"query":"{a}","extensions":{"persistedQuery":{"version":1,"sha256Hash":"old"},"t":1}}"#.to_vec();
        add_persisted_query(&mut plugin, "h");
        let text = std::str::from_utf8(&plugin).unwrap();
        assert_eq!(text.matches("persistedQuery").count(), 1, "{text}");
        let json: serde_json::Value = serde_json::from_slice(&plugin).unwrap();
        assert_eq!(json["extensions"]["persistedQuery"]["sha256Hash"], "h");
        assert_eq!(json["extensions"]["t"], 1);
    }

    #[test]
    fn persisted_query_goes_into_bodies_with_whitespace() {
        use super::add_persisted_query;
        let pq = r#""persistedQuery":{"version":1,"sha256Hash":"h"}"#;
        for (body, expected) in [
            ("{ }".to_string(), format!(r#"{{ "extensions":{{{pq}}}}}"#)),
            (
                "{\"query\":\"{a}\"}\n".to_string(),
                format!("{{\"query\":\"{{a}}\",\"extensions\":{{{pq}}}}}\n"),
            ),
            (
                r#"{"query":"{a}","extensions":{ }}"#.to_string(),
                format!(r#"{{"query":"{{a}}","extensions":{{{pq} }}}}"#),
            ),
            (
                r#"{"query":"{a}","extensions": { "t" : 1 } }"#.to_string(),
                format!(r#"{{"query":"{{a}}","extensions": {{{pq}, "t" : 1 }} }}"#),
            ),
        ] {
            let mut bytes = body.clone().into_bytes();
            add_persisted_query(&mut bytes, "h");
            let text = String::from_utf8(bytes).unwrap();
            assert_eq!(text, expected, "{body}");
            serde_json::from_str::<serde_json::Value>(&text).unwrap();
        }

        // the only member there, replaced: the object written again is empty
        let mut only =
            br#"{"query":"{a}","extensions":{ "persistedQuery" : {"sha256Hash":"old"} }}"#.to_vec();
        add_persisted_query(&mut only, "h");
        assert_eq!(
            std::str::from_utf8(&only).unwrap(),
            format!(r#"{{"query":"{{a}}","extensions":{{{pq}}}}}"#)
        );
    }

    #[test]
    fn apq_cooldown() {
        use super::{SubgraphApq, APQ_COOLDOWN};
        let off_until = 2_000 + APQ_COOLDOWN.as_millis() as u64;

        assert!(!SubgraphApq::new(false).should_send_hash());
        let apq = SubgraphApq::new(true);
        assert!(apq.should_send_hash());

        assert!(apq.record_not_supported_at(1_000));
        assert!(!apq.record_not_supported_at(2_000));
        assert!(!apq.record_not_supported_at(1_500));
        assert!(!apq.cooldown_over(off_until, off_until - 1));
        // renewed in the meantime
        assert!(!apq.cooldown_over(off_until - 1_000, off_until));
        assert!(apq.cooldown_over(off_until, off_until));
        assert!(apq.should_send_hash());
    }

    #[test]
    fn apq_rejection_only_when_nothing_ran() {
        use super::{apq_rejection, ApqError};
        use crate::executor::response::subgraph_response::SubgraphResponse;

        let rejection = |body: &'static str| {
            apq_rejection(&SubgraphResponse::deserialize_from_bytes(body.into(), None).unwrap())
        };

        assert_eq!(
            rejection(
                r#"{"errors":[{"message":"x","extensions":{"code":"PERSISTED_QUERY_NOT_FOUND"}}]}"#
            ),
            Some(ApqError::NotFound)
        );
        assert_eq!(
            rejection(r#"{"data":null,"errors":[{"message":"PersistedQueryNotSupported"}]}"#),
            Some(ApqError::NotSupported)
        );
        assert_eq!(
            rejection(r#"{"errors":[{"message":"Must provide query string."}]}"#),
            Some(ApqError::Failed)
        );
        assert_eq!(
            rejection(r#"{"data":{"a":1},"errors":[{"message":"PersistedQueryNotFound"}]}"#),
            None
        );
        assert_eq!(
            rejection(
                r#"{"data":null,"errors":[{"message":"PersistedQueryNotFound","path":["a"]}]}"#
            ),
            None
        );
    }

    /// Dedupe hashes the body, so the same variables have to give the same bytes. Every
    /// `HashMap` has its own order, these are a few of them.
    #[test]
    fn build_request_body_writes_variables_in_the_same_order() {
        let values: Vec<(String, sonic_rs::Value)> = (0..8)
            .map(|i| (format!("v{i}"), sonic_rs::json!(i)))
            .collect();
        let bodies: std::collections::HashSet<Vec<u8>> = (0..20)
            .map(|_| {
                let variables: std::collections::HashMap<&str, &sonic_rs::Value> = values
                    .iter()
                    .map(|(name, value)| (name.as_str(), value))
                    .collect();
                let execution_request = SubgraphExecutionRequest {
                    query: "query { a }",
                    document_name_write_pos: 5,
                    dedupe: true,
                    operation_name: None,
                    variables: Some(variables),
                    headers: HeaderMap::new(),
                    raw_variable_values: None,
                    extensions: None,
                    custom_scalar_paths: None,
                    connection_fingerprint: None,
                    query_hash: None,
                    is_query: false,
                    body: None,
                    unparsed_body: false,
                };
                build_request_body(&execution_request).expect("request body should serialize")
            })
            .collect();
        assert_eq!(bodies.len(), 1);
        let body = String::from_utf8(bodies.into_iter().next().unwrap()).unwrap();
        assert!(
            body.contains(
                r#""variables":{"v0":0,"v1":1,"v2":2,"v3":3,"v4":4,"v5":5,"v6":6,"v7":7}"#
            ),
            "{body}"
        );
    }

    /// A one-chunk body from hyper is a slice of the connection's read buffer, so holding it
    /// holds the whole buffer. For a small body, `read_body` hands back a copy that owns just
    /// the body.
    #[tokio::test]
    async fn a_one_chunk_body_owns_only_its_bytes() {
        use bytes::Bytes;
        use http_body_util::{Empty, Full};
        use hyper_util::rt::TokioIo;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = hyper::service::service_fn(|req: http::Request<_>| async move {
                // a big response first grows the read buffer, like a real subgraph would
                let len = if req.uri().path() == "/big" {
                    300_000
                } else {
                    100
                };
                Ok::<_, std::convert::Infallible>(http::Response::new(Full::new(Bytes::from(
                    vec![b'x'; len],
                ))))
            });
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
                .unwrap();
        });
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        let conn = tokio::spawn(conn);
        let mut get = async |path: &str| {
            let req = http::Request::get(path)
                .body(Empty::<Bytes>::new())
                .unwrap();
            sender.send_request(req).await.unwrap().into_body()
        };

        super::read_body(get("/big").await).await.unwrap();
        let mut raw = get("/small").await;
        let raw = super::next_chunk(&mut raw).await.unwrap().unwrap();
        let copied = super::read_body(get("/small").await).await.unwrap();

        conn.abort();
        let _ = conn.await;
        // with the connection gone, each is the only owner of its allocation, and its capacity
        // says how big that allocation is
        let raw_pins = raw.try_into_mut().unwrap().capacity();
        let copied_pins = copied.try_into_mut().unwrap().capacity();
        println!("100 B body pins: raw chunk {raw_pins} B, read_body {copied_pins} B");
        assert!(raw_pins > 100);
        assert_eq!(copied_pins, 100);
    }
}
