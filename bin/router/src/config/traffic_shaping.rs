use std::{borrow::Cow, collections::HashMap, fmt, time::Duration};

use http::StatusCode;
use human_size::Size;
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{de, Deserialize, Serialize};

use crate::config::primitives::{
    file_path::FilePath, http_header::HttpHeaderName, percentage::Percentage,
    single_or_multiple::SingleOrMultiple, toggle::ToggleWith,
};

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TrafficShapingConfig {
    /// The default configuration that will be applied to all subgraphs, unless overridden by a specific subgraph configuration.
    #[serde(default)]
    pub all: TrafficShapingExecutorGlobalConfig,
    /// Optional per-subgraph configurations that will override the default configuration for specific subgraphs.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub subgraphs: HashMap<String, TrafficShapingExecutorSubgraphConfig>,
    /// Limits the concurrent amount of requests/connections per host/subgraph.
    /// Set to `0` to remove the limit.
    #[serde(default = "default_max_connections_per_host")]
    pub max_connections_per_host: usize,
    /// How the router keeps its HTTP clients (and connection pools) to subgraphs.
    #[serde(default)]
    pub http_client_mode: HttpClientMode,
    /// Copy entities that are already in the response instead of asking a subgraph for them
    /// again. Off by default.
    ///
    /// Can also be set via the `ROUTER_TRAFFIC_SHAPING_ENTITY_REUSE` environment variable.
    #[serde(default)]
    pub entity_reuse: bool,

    #[serde(default)]
    /// Configuration for the router itself, e.g., for handling incoming requests, or other router-level traffic shaping configurations.
    pub router: TrafficShapingRouterConfig,
}

impl Default for TrafficShapingConfig {
    fn default() -> Self {
        Self {
            all: TrafficShapingExecutorGlobalConfig::default(),
            subgraphs: HashMap::new(),
            max_connections_per_host: default_max_connections_per_host(),
            http_client_mode: HttpClientMode::default(),
            entity_reuse: false,
            router: TrafficShapingRouterConfig::default(),
        }
    }
}

/// Traffic shaping that belongs to one supergraph's subgraph executors.
#[derive(Clone)]
#[non_exhaustive]
pub struct SupergraphTrafficShapingConfig {
    pub all: TrafficShapingExecutorGlobalConfig,
    pub subgraphs: HashMap<String, TrafficShapingExecutorSubgraphConfig>,
    pub max_connections_per_host: usize,
    pub http_client_mode: HttpClientMode,
    pub entity_reuse: bool,
}

impl SupergraphTrafficShapingConfig {
    /// Returns whether WebSocket connections should be reused for a subgraph.
    ///
    /// A per-subgraph value takes precedence over the value configured in `all`.
    pub fn websocket_reuse_connections(&self, subgraph_name: &str) -> bool {
        self.subgraphs
            .get(subgraph_name)
            .and_then(|config| config.websocket.as_ref())
            .and_then(|config| config.reuse_connections)
            .or(self.all.websocket.reuse_connections)
            .unwrap_or(true)
    }

    /// Returns how queries and mutations should be transported to a WebSocket-enabled subgraph.
    ///
    /// A per-subgraph value takes precedence over the value configured in `all`.
    pub fn websocket_execute_mode(&self, subgraph_name: &str) -> WebSocketExecuteMode {
        self.subgraphs
            .get(subgraph_name)
            .and_then(|config| config.websocket.as_ref())
            .and_then(|config| config.execute_mode)
            .or(self.all.websocket.execute_mode)
            .unwrap_or_default()
    }

    /// Returns whether the `permessage-deflate` extension should be offered to a subgraph.
    ///
    /// A per-subgraph value takes precedence over the value configured in `all`.
    pub fn websocket_permessage_deflate(&self, subgraph_name: &str) -> bool {
        self.subgraphs
            .get(subgraph_name)
            .and_then(|config| config.websocket.as_ref())
            .and_then(|config| config.permessage_deflate)
            .or(self.all.websocket.permessage_deflate)
            .unwrap_or(false)
    }

    /// Returns how long to wait for a subgraph's `connection_ack`.
    ///
    /// A per-subgraph value takes precedence over the value configured in `all`.
    pub fn websocket_connection_ack_timeout(&self, subgraph_name: &str) -> Duration {
        self.subgraphs
            .get(subgraph_name)
            .and_then(|config| config.websocket.as_ref())
            .and_then(|config| config.connection_ack_timeout)
            .or(self.all.websocket.connection_ack_timeout)
            .unwrap_or(DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
    }

    /// Returns the idle timeout used by HTTP and pooled WebSocket connections for a subgraph.
    ///
    /// A per-subgraph value takes precedence over `traffic_shaping.all.pool_idle_timeout`.
    pub fn pool_idle_timeout(&self, subgraph_name: &str) -> Duration {
        self.subgraphs
            .get(subgraph_name)
            .and_then(|config| config.pool_idle_timeout)
            .unwrap_or(self.all.pool_idle_timeout)
    }

    /// Returns the resolved compression config for a subgraph.
    ///
    /// A per-subgraph `compression` block fully replaces `traffic_shaping.all.compression`
    /// (unlike `websocket`, fields aren't merged - `request.enabled` and `request.algorithm`
    /// always come from the same level).
    pub fn subgraph_compression(
        &self,
        subgraph_name: &str,
    ) -> TrafficShapingSubgraphCompressionConfig {
        self.subgraphs
            .get(subgraph_name)
            .and_then(|config| config.compression.clone())
            .unwrap_or_else(|| self.all.compression.clone())
    }

    /// Returns the AWS SigV4 config of a subgraph, `None` when its requests aren't signed.
    ///
    /// A per-subgraph block replaces the one in `all` as a whole.
    pub fn subgraph_aws_sigv4(&self, subgraph_name: &str) -> Option<&AwsSigV4Config> {
        self.subgraphs
            .get(subgraph_name)
            .and_then(|config| config.aws_sigv4.as_ref())
            .or(self.all.aws_sigv4.as_ref())
            .filter(|config| config.enabled)
    }

    /// Returns whether any configured traffic-shaping rule can reuse WebSocket connections.
    ///
    /// This is used to avoid connection fingerprinting when pooling is disabled globally and for
    /// every explicit subgraph override.
    pub fn any_websocket_connection_reuse_enabled(&self) -> bool {
        self.all.websocket.reuse_connections.unwrap_or(true)
            || self.subgraphs.values().any(|config| {
                config
                    .websocket
                    .as_ref()
                    .and_then(|websocket| websocket.reuse_connections)
                    .unwrap_or(false)
            })
    }
}

impl Default for SupergraphTrafficShapingConfig {
    fn default() -> Self {
        Self {
            all: TrafficShapingExecutorGlobalConfig::default(),
            subgraphs: HashMap::new(),
            max_connections_per_host: default_max_connections_per_host(),
            http_client_mode: HttpClientMode::default(),
            entity_reuse: false,
        }
    }
}

impl From<&TrafficShapingConfig> for SupergraphTrafficShapingConfig {
    fn from(config: &TrafficShapingConfig) -> Self {
        Self {
            all: config.all.clone(),
            subgraphs: config.subgraphs.clone(),
            max_connections_per_host: config.max_connections_per_host,
            http_client_mode: config.http_client_mode,
            entity_reuse: config.entity_reuse,
        }
    }
}

fn default_max_connections_per_host() -> usize {
    100
}

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HttpClientMode {
    /// One client for all workers. A connection opened by one worker can serve requests from
    /// any other, so fewer connections stay open, but a response often has to wake up another
    /// thread.
    #[default]
    Shared,
    /// One client per worker, so a subgraph request stays on the worker that handles the
    /// incoming request. It uses less CPU per request, but each worker keeps its own idle
    /// connections, so more connections can stay open. `max_connections_per_host` still caps
    /// the requests in flight.
    PerWorker,
}

fn default_pool_idle_timeout() -> Duration {
    Duration::from_secs(50)
}

/// How long the router waits for a subgraph's `connection_ack`, unless
/// `traffic_shaping.*.websocket.connection_ack_timeout` sets another.
pub const DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// `humantime_serde` that refuses `0s`, which would stop connection reuse or ping nonstop.
pub(super) fn deserialize_nonzero_duration<'de, D>(
    deserializer: D,
) -> Result<Option<Duration>, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value: Option<Duration> = humantime_serde::deserialize(deserializer)?;
    if value == Some(Duration::ZERO) {
        return Err(de::Error::custom("must be more than 0s"));
    }
    Ok(value)
}

/// `humantime_serde` that refuses anything under 1s. The OS takes whole seconds, and Linux
/// rejects 0, quietly leaving the OS defaults in place.
fn deserialize_tcp_keepalive<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
where
    D: de::Deserializer<'de>,
{
    let value: Option<Duration> = humantime_serde::deserialize(deserializer)?;
    if value.is_some_and(|value| value < Duration::from_secs(1)) {
        return Err(de::Error::custom("must be at least 1s"));
    }
    Ok(value)
}

fn default_tcp_keepalive() -> Option<Duration> {
    Some(Duration::from_secs(30))
}

fn default_subgraph_pool_idle_timeout() -> Option<Duration> {
    None
}

fn default_dedupe_enabled() -> bool {
    true
}

fn default_router_dedupe_enabled() -> bool {
    false
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TrafficShapingExecutorSubgraphConfig {
    /// Overrides how long idle pooled connections for this subgraph remain available for reuse.
    ///
    /// This timeout applies to both the HTTP connection pool and pooled WebSocket connections for
    /// this subgraph. Active WebSocket operations are never expired by this setting. Their idle
    /// timer starts only after the last operation on the pooled connection finishes.
    ///
    /// When omitted, `traffic_shaping.all.pool_idle_timeout` is used.
    #[serde(
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize",
        skip_serializing_if = "Option::is_none",
        default = "default_subgraph_pool_idle_timeout"
    )]
    #[schemars(with = "Option<String>")]
    pub pool_idle_timeout: Option<Duration>,

    /// Enables/disables request deduplication to subgraphs.
    ///
    /// When requests exactly matches the hashing mechanism (e.g., subgraph name, URL, headers, query, variables), and are executed at the same time, they will
    /// be deduplicated by sharing the response of other in-flight requests.
    pub dedupe_enabled: Option<bool>,

    /// Optional timeout configuration for requests to subgraphs.
    ///
    /// Example with a fixed duration:
    /// ```yaml
    ///   timeout:
    ///     duration: 5s
    /// ```
    ///
    /// Or with a VRL expression that can return a duration based on the operation kind:
    /// ```yaml
    ///   timeout:
    ///     expression: |
    ///      if (.request.operation.type == "mutation") {
    ///        "10s"
    ///      } else {
    ///        "15s"
    ///      }
    /// ```
    pub request_timeout: Option<DurationOrExpression>,

    /// Circuit Breaker configuration for the subgraph.
    /// When the circuit breaker is open, requests to the subgraph will be short-circuited and an error will be returned to the client.
    /// The circuit breaker will be triggered based on the error rate of requests to the subgraph, and will attempt to reset after a certain timeout.
    pub circuit_breaker: Option<TrafficShapingSubgraphCircuitBreakerConfig>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<ClientTLSConfig>,

    /// Forces HTTP/2 for requests to subgraphs.
    ///
    /// For plain HTTP, it will use HTTP/2 cleartext (h2c).
    /// For HTTPS, it also requires HTTP/2.
    /// This will make the subgraph requests never fall back to HTTP/1.1,
    /// and will fail if the subgraph doesn't support HTTP/2.
    pub allow_only_http2: Option<bool>,

    /// When enabled, forwards client operation name to the selected subgraph.
    /// The operation name will include fetch node id and operation name from the client request.
    /// Format: <Client Operation Name>__<Fetch Node ID>
    ///
    /// This setting takes precedence over the value set in `all` section.
    #[serde(default)]
    pub forward_operation_name: Option<bool>,

    /// Overrides WebSocket connection reuse and execution behavior for this subgraph.
    ///
    /// Omitted fields inherit their values from `traffic_shaping.all.websocket`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket: Option<TrafficShapingWebSocketConfig>,

    /// Overrides compression of request bodies sent to this subgraph.
    ///
    /// When omitted, `traffic_shaping.all.compression` is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<TrafficShapingSubgraphCompressionConfig>,

    /// Overrides how many aliased `_entities` fields one entity request to this subgraph may carry.
    ///
    /// When omitted, `traffic_shaping.all.max_aliases_per_request` is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_aliases_per_request: Option<usize>,

    /// Overrides `traffic_shaping.all.automatic_persisted_queries` for this subgraph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_persisted_queries: Option<bool>,

    /// Overrides `traffic_shaping.all.aws_sigv4` for this subgraph. The block replaces the one in
    /// `all` as a whole: set `enabled: false` to send unsigned requests to this subgraph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws_sigv4: Option<AwsSigV4Config>,
}

/// Controls which transport queries and mutations use for WebSocket-enabled subgraphs.
///
/// This setting does not select the subscription protocol. WebSocket support and endpoint paths
/// are declared under `subscriptions.websocket`. It only controls whether ordinary query and
/// mutation fetches may use those declared WebSocket endpoints.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WebSocketExecuteMode {
    /// Always executes queries and mutations over HTTP.
    ///
    /// WebSocket subscriptions are unaffected and may still reuse connections when
    /// `reuse_connections` is enabled.
    #[default]
    Http,
    /// Uses an already initialized matching WebSocket connection when one exists.
    ///
    /// A missing or still-connecting pool entry immediately falls back to HTTP. Queries and
    /// mutations never create or wait for a WebSocket in this mode.
    ReuseExisting,
    /// Executes queries and mutations over WebSocket.
    ///
    /// With `reuse_connections` enabled, a missing connection is initialized lazily and
    /// concurrent operations wait for the same initialization. With reuse disabled, every
    /// operation creates its own WebSocket connection.
    Websocket,
}

/// WebSocket traffic-shaping behavior used by both `all` and per-subgraph configuration.
///
/// Fields are optional so a subgraph can override one behavior while inheriting the other from
/// `traffic_shaping.all.websocket`. Fields omitted from `all` use their documented defaults.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TrafficShapingWebSocketConfig {
    /// Enables multiplexing operations over matching initialized WebSocket connections.
    ///
    /// When enabled, subscriptions retain initialized connections in a pool and can share one
    /// physical connection. Queries and mutations use that pool according to `execute_mode`.
    /// When disabled, each WebSocket operation owns a dedicated connection.
    ///
    /// A pooled connection is discovered using two values:
    ///
    /// 1. The resolved WebSocket endpoint. Endpoint overrides and expressions are evaluated first,
    ///    then the configured WebSocket path is applied. Connections to different resolved
    ///    endpoints are never considered a match.
    /// 2. The inbound connection fingerprint. This fingerprint contains the inbound HTTP method,
    ///    request path, selected inbound headers, and schema checksum. It deliberately excludes the
    ///    GraphQL operation, variables, and extensions, allowing different operations from the
    ///    same connection identity to share one physical WebSocket.
    ///
    /// Header selection uses `traffic_shaping.router.dedupe.headers`, even when router request
    /// deduplication itself is disabled. The default is `all`. If a custom header selection is
    /// configured, it must include every inbound header that can change the authentication,
    /// authorization, cookie, or tenant identity sent in `connection_init`. Excluding such a
    /// header can make requests with different identities appear to match and reuse the same
    /// authenticated connection.
    ///
    /// A subscription can create the matching pool entry. With `execute_mode: reuse_existing`, a
    /// query or mutation uses the connection only after it is fully initialized. A missing entry
    /// or one still waiting for `connection_ack` falls back to HTTP. With
    /// `execute_mode: websocket`, queries and mutations may create a missing entry or join an
    /// initialization already in progress.
    ///
    /// For example, the following configuration lets subscriptions create shared connections and
    /// lets queries and mutations reuse them when available:
    ///
    /// ```yaml
    /// traffic_shaping:
    ///   all:
    ///     websocket:
    ///       reuse_connections: true
    ///       execute_mode: reuse_existing
    ///   router:
    ///     dedupe:
    ///       headers:
    ///         include: [authorization, cookie, x-tenant]
    /// ```
    ///
    /// The following keeps reuse enabled globally but gives one subgraph a dedicated connection
    /// for every WebSocket operation:
    ///
    /// ```yaml
    /// traffic_shaping:
    ///   all:
    ///     websocket:
    ///       reuse_connections: true
    ///   subgraphs:
    ///     payments:
    ///       websocket:
    ///         reuse_connections: false
    /// ```
    ///
    /// Idle pooled connections use the effective `pool_idle_timeout` from traffic shaping. At the
    /// `all` level `reuse_connections` defaults to `true`. At the per-subgraph level omission
    /// inherits the `all` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_connections: Option<bool>,

    /// Controls whether queries and mutations use WebSocket-enabled subgraphs.
    ///
    /// The default is `http`, preserving HTTP execution unless WebSocket execution is explicitly
    /// enabled. Subscriptions continue to use the protocol selected under `subscriptions`.
    /// At the per-subgraph level omission inherits the `all` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execute_mode: Option<WebSocketExecuteMode>,

    /// Offers the `permessage-deflate` extension (RFC 7692) when connecting to WebSocket-enabled
    /// subgraphs.
    ///
    /// When the subgraph accepts the offer, text and binary messages are compressed in both
    /// directions. A subgraph that does not support the extension declines the offer and the
    /// connection continues uncompressed.
    ///
    /// Compression trades CPU and memory for bandwidth. Each compressed connection allocates its
    /// own compressor and decompressor, which use about 420KiB together.
    ///
    /// ```yaml
    /// traffic_shaping:
    ///   all:
    ///     websocket:
    ///       permessage_deflate: true
    /// ```
    ///
    /// At the `all` level `permessage_deflate` defaults to `false`. At the per-subgraph level
    /// omission inherits the `all` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permessage_deflate: Option<bool>,

    /// How long the router waits for a WebSocket-enabled subgraph to answer its
    /// `connection_init` with `connection_ack`.
    ///
    /// A subgraph that doesn't answer in time is disconnected with the `4504` close code, and the
    /// operations waiting for the connection fail.
    ///
    /// This is separate from `websocket.connection_init_timeout`, which limits how long clients
    /// of the router have to send their own `connection_init`.
    ///
    /// ```yaml
    /// traffic_shaping:
    ///   all:
    ///     websocket:
    ///       connection_ack_timeout: 30s
    /// ```
    ///
    /// At the `all` level `connection_ack_timeout` defaults to 10 seconds. At the per-subgraph
    /// level omission inherits the `all` value.
    #[serde(
        default,
        deserialize_with = "deserialize_nonzero_duration",
        serialize_with = "humantime_serde::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub connection_ack_timeout: Option<Duration>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TrafficShapingExecutorGlobalConfig {
    /// Controls how long idle pooled connections remain available for reuse by default.
    ///
    /// This timeout applies to both HTTP connection pools and pooled WebSocket connections for
    /// every subgraph that does not provide an override. Active WebSocket operations are never
    /// expired by this setting. Their idle timer starts only after the last operation on the
    /// pooled connection finishes.
    ///
    /// Defaults to 50 seconds.
    #[serde(
        default = "default_pool_idle_timeout",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub pool_idle_timeout: Duration,

    /// How long a subgraph HTTP connection is reused before it's replaced.
    ///
    /// Busy connections never go idle, so `pool_idle_timeout` never closes them and they stay
    /// on the same pod. With this set, a connection is retired at roughly this age (up to 10%
    /// earlier, so they don't all reconnect at once). Requests already on it finish normally.
    ///
    /// The age is checked when a request on the connection gets its response (or is cancelled).
    /// From then on the connection takes no new requests, and the next one opens a new
    /// connection. HTTP only, not WebSockets. Disabled by default.
    #[serde(
        default,
        deserialize_with = "deserialize_nonzero_duration",
        serialize_with = "humantime_serde::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub max_connection_age: Option<Duration>,

    /// How long a subgraph connection can sit idle before the OS sends TCP keepalive probes.
    /// They repeat at the same interval, and 3 unanswered ones close the connection, so a
    /// vanished host is noticed in about 2 minutes. The OS answers them, so they don't catch a
    /// hung process; use `http2_keep_alive_interval` for that.
    ///
    /// At least 1s, in whole seconds (`1500ms` acts as `1s`). Defaults to 30s, `null` turns it off.
    #[serde(
        default = "default_tcp_keepalive",
        deserialize_with = "deserialize_tcp_keepalive",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "Option<String>")]
    pub tcp_keepalive: Option<Duration>,

    /// How often to send HTTP/2 pings on subgraph connections, idle ones included. A ping not
    /// answered within 20s closes the connection and fails its requests. The subgraph process
    /// itself has to answer, so this also catches a hung one. HTTP/2 only. Disabled by default.
    #[serde(
        default,
        deserialize_with = "deserialize_nonzero_duration",
        serialize_with = "humantime_serde::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub http2_keep_alive_interval: Option<Duration>,

    /// Enables/disables request deduplication to subgraphs.
    ///
    /// When requests exactly matches the hashing mechanism (e.g., subgraph name, URL, headers, query, variables), and are executed at the same time, they will
    /// be deduplicated by sharing the response of other in-flight requests.
    #[serde(default = "default_dedupe_enabled")]
    pub dedupe_enabled: bool,

    /// Optional timeout configuration for requests to subgraphs.
    ///
    /// Example with a fixed duration:
    /// ```yaml
    ///   timeout:
    ///     duration: 5s
    /// ```
    ///
    /// Or with a VRL expression that can return a duration based on the operation kind:
    /// ```yaml
    ///   timeout:
    ///     expression: |
    ///      if (.request.operation.type == "mutation") {
    ///        "10s"
    ///      } else {
    ///        "15s"
    ///      }
    /// ```
    #[serde(default = "default_request_timeout")]
    pub request_timeout: DurationOrExpression,

    /// Circuit Breaker configuration for all subgraphs.
    /// When the circuit breaker is open, requests to the subgraph will be
    /// short-circuited and an error will be returned to the client.
    /// The circuit breaker will be triggered based on the error rate of requests to the subgraph, and will attempt to reset after a certain timeout.
    pub circuit_breaker: Option<TrafficShapingSubgraphCircuitBreakerConfig>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<ClientTLSConfig>,

    /// Forces HTTP/2 for requests to subgraphs.
    ///
    /// For plain HTTP, it will use HTTP/2 cleartext (h2c).
    /// For HTTPS, it also requires HTTP/2.
    /// This will make the subgraph requests never fall back to HTTP/1.1,
    /// and will fail if the subgraph doesn't support HTTP/2.
    #[serde(default)]
    pub allow_only_http2: bool,

    /// When enabled, forwards client operation name to subgraphs.
    /// The operation name will fetch node id and operation name from the client request.
    /// Format: <Client Operation Name>__<Fetch Node ID>
    #[serde(default)]
    pub forward_operation_name: bool,

    /// Default WebSocket connection reuse and execution behavior for subgraphs.
    ///
    /// Per-subgraph values under `traffic_shaping.subgraphs.<name>.websocket` take precedence.
    #[serde(default)]
    pub websocket: TrafficShapingWebSocketConfig,

    /// Default compression of request bodies sent to subgraphs.
    ///
    /// Per-subgraph values under `traffic_shaping.subgraphs.<name>.compression` take precedence.
    ///
    /// This only controls the router -> subgraph direction. Subgraph responses are always
    /// transparently decompressed when they carry a recognized `Content-Encoding` (`gzip`,
    /// `deflate`, `br`, `zstd`) - there's no configuration for that direction, matching Apollo
    /// Router, Cosmo, and Hive Gateway's behavior here.
    #[serde(default)]
    pub compression: TrafficShapingSubgraphCompressionConfig,

    /// The most aliased `_entities` fields one entity request to a subgraph may carry.
    ///
    /// The router aliases `_entities` fields in two cases:
    /// - When planning, entity fetches to the same subgraph that run in parallel are batched
    ///   into one request, one alias per distinct fetch shape (`_e0`, `_e1`, ...). Batches with
    ///   more aliases than this limit are split into several batches.
    /// - When executing, entities with different contextual argument values (`@fromContext`)
    ///   can not share one `_entities` field, so the field is repeated once per distinct value
    ///   (`_entities_0`, `_entities_1`, ...). When there are more distinct values than fit in
    ///   this limit, the router sends several such requests.
    ///
    /// Subgraphs often limit the number of aliases in an operation (for example, graphql-armor's
    /// max-aliases rule), so keep this at or below that limit. Set it for such subgraphs even if
    /// your operations look small: the number of contextual argument groups depends on the
    /// response data, so it can grow past the subgraph's limit at any time. Aliases written in
    /// the client's own query are not counted. A value of `1` (or `0`) allows one `_entities`
    /// field per request.
    ///
    /// Per-subgraph values under `traffic_shaping.subgraphs.<name>.max_aliases_per_request` take precedence.
    ///
    /// Not set by default, so there's no limit: batches are never split, and all contextual
    /// argument groups of a fetch go in one request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_aliases_per_request: Option<usize>,

    /// Sends Automatic Persisted Queries (APQ) to subgraphs: the query's SHA-256 hash instead of
    /// the query, and both when the subgraph doesn't know the hash yet. A subgraph that answers
    /// `PERSISTED_QUERY_NOT_SUPPORTED` gets plain queries for the next 5 minutes. When a query's
    /// hash fails with any other error, the query is sent again in full, and APQ stays on.
    ///
    /// Only turn it on for subgraphs that support APQ. A subgraph without APQ would get every
    /// query twice. Not used for subscriptions.
    ///
    /// Per-subgraph values under `traffic_shaping.subgraphs.<name>.automatic_persisted_queries` take precedence.
    /// Disabled by default.
    #[serde(default)]
    pub automatic_persisted_queries: bool,

    /// Signs the requests sent to subgraphs with AWS Signature Version 4.
    ///
    /// Per-subgraph values under `traffic_shaping.subgraphs.<name>.aws_sigv4` take precedence.
    /// Disabled by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws_sigv4: Option<AwsSigV4Config>,
}

/// Signs the HTTP requests sent to a subgraph with AWS Signature Version 4 (SigV4), for AWS
/// services that authorize callers with IAM, like Amazon VPC Lattice or Amazon API Gateway.
///
/// ```yaml
/// aws_sigv4:
///   region: eu-west-1
///   service: vpc-lattice-svcs
///   payload: unsigned
/// ```
///
/// Credentials come from the AWS default credential provider chain: environment variables,
/// shared config and credentials files, web identity token (EKS IRSA), ECS and EKS container
/// credentials, EC2 instance metadata. Profiles that use SSO or `credential_process` are not
/// supported. Providers that call AWS STS, like web identity, use the AWS SDK's default region
/// chain (`AWS_REGION`, shared config, EC2 instance metadata). The configured `region` is used
/// for signing subgraph requests. Set `AWS_EC2_METADATA_DISABLED=true` if the router doesn't
/// use EC2 instance metadata.
///
/// Credentials are loaded on the first signed request, then refreshed in the background up to 5
/// minutes before they expire. When a refresh fails, the previous ones are used until they
/// expire, and it is retried after 1 second, doubling up to 1 minute. Credentials without an
/// expiry, like environment variables or a credentials file, are loaded once: restart the router
/// to pick up new ones. A request with no valid credentials fails and is not sent.
///
/// The signature covers the request as sent, after compression and every header the router sets.
/// It replaces the `authorization` header, so a client `authorization` header doesn't reach the
/// subgraph; rename it with a header rule if the subgraph needs it. Headers are signed like the
/// AWS SDKs sign them, which leave out `user-agent`, `x-amzn-trace-id` and the connection
/// headers. `traceparent`, `tracestate` and `x-forwarded-for` are sent but not signed either,
/// since proxies can update them. A `host` header must name the host and port of the URL.
///
/// Signed requests are sent over HTTPS only, unless `allow_http` is `true`. With
/// `tls.insecure_skip_ca_verification`, the router doesn't check who it sends them to, so anyone
/// who can intercept the connection gets the signature and the session token.
/// Restrict `override_subgraph_urls` expressions to trusted destinations because the resolved
/// endpoint receives the signature and any session token.
///
/// Amazon S3 is not supported, and WebSocket requests can't be signed, so a subgraph that
/// signs can't use WebSocket subscriptions.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AwsSigV4Config {
    /// Set to `false` to send unsigned requests, for example to one subgraph while `all` signs
    /// them. Defaults to `true`.
    #[serde(default = "default_aws_sigv4_enabled")]
    pub enabled: bool,
    /// The AWS region of the service, for example `eu-west-1`. Required unless `enabled` is
    /// `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The signing name of the AWS service: `vpc-lattice-svcs` for VPC Lattice, `execute-api`
    /// for API Gateway. Required unless `enabled` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Whether the request body is part of the signature. Required unless `enabled` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<AwsSigV4PayloadSigning>,
    /// Allows signed requests to `http://` URLs, for example to a VPC Lattice HTTP listener. Over
    /// HTTP, the signature and the session token can be read on the network, and with an unsigned
    /// payload the body can be changed. Defaults to `false`.
    #[serde(default)]
    pub allow_http: bool,
}

fn default_aws_sigv4_enabled() -> bool {
    true
}

/// How the request body takes part in an AWS SigV4 signature.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AwsSigV4PayloadSigning {
    /// The SHA-256 hash of the body is part of the signature, as most AWS services expect,
    /// API Gateway included.
    Signed,
    /// The body is left out of the signature (`UNSIGNED-PAYLOAD`), as VPC Lattice requires.
    Unsigned,
}

fn default_request_timeout() -> DurationOrExpression {
    DurationOrExpression::Duration(Duration::from_secs(30))
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(untagged)]
#[non_exhaustive]
pub enum DurationOrExpression {
    /// A fixed duration, e.g., "5s" or "100ms".
    #[serde(
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    Duration(Duration),
    /// A VRL expression that evaluates to a duration. The result can be an integer (milliseconds) or a duration string (e.g. "5s").
    Expression { expression: String },
}

impl Default for TrafficShapingExecutorGlobalConfig {
    fn default() -> Self {
        Self {
            pool_idle_timeout: default_pool_idle_timeout(),
            max_connection_age: None,
            tcp_keepalive: default_tcp_keepalive(),
            http2_keep_alive_interval: None,
            dedupe_enabled: default_dedupe_enabled(),
            request_timeout: default_request_timeout(),
            circuit_breaker: default_circuit_breaker_config(),
            tls: None,
            allow_only_http2: false,
            forward_operation_name: false,
            websocket: Default::default(),
            compression: Default::default(),
            max_aliases_per_request: None,
            automatic_persisted_queries: false,
            aws_sigv4: None,
        }
    }
}

/// Compression of traffic between the router and a subgraph.
///
/// Subgraph responses are always transparently decompressed when they carry a recognized
/// `Content-Encoding` - `request` controls compressing outbound requests (opt-in, since
/// compressing unconditionally could break a subgraph that doesn't decompress) and `response`
/// controls the `Accept-Encoding` header the router advertises for that always-on response decompression.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct TrafficShapingSubgraphCompressionConfig {
    /// Compresses request bodies sent to the subgraph.
    #[serde(default)]
    pub request: TrafficShapingSubgraphRequestCompressionConfig,

    /// Compression controls for the subgraph response.
    #[serde(default)]
    pub response: TrafficShapingSubgraphResponseCompressionConfig,
}

/// Response-direction compression settings for traffic between the router and a subgraph.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct TrafficShapingSubgraphResponseCompressionConfig {
    /// Controls the `Accept-Encoding` header sent to the subgraph.
    #[serde(default)]
    pub accept_encoding: AcceptEncodingConfig,
}

/// Controls the `Accept-Encoding` header the router sends to a subgraph.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct AcceptEncodingConfig {
    /// Enables/disables sending the `Accept-Encoding` header to the subgraph.
    ///
    /// When disabled, the router sends no `Accept-Encoding` header at all, leaving it up to the
    /// subgraph whether to compress its response. This has no effect on decompression: the
    /// router still transparently decompresses any recognized `Content-Encoding` it receives.
    #[serde(default = "default_accept_encoding_publish")]
    pub publish: bool,

    /// Algorithms advertised in the `Accept-Encoding` header sent to the subgraph, in
    /// preference order.
    ///
    /// The order matters: some subgraphs pick the first algorithm from this list that they
    /// support, rather than their own preferred algorithm, so this is a preference list rather
    /// than an unordered allow-list. It only controls what the router asks for - regardless of
    /// this setting, the router always transparently decompresses any of `gzip`, `deflate`,
    /// `br`, or `zstd` it receives back.
    ///
    /// An empty list is equivalent to `publish: false`: no `Accept-Encoding` header is sent.
    #[serde(default = "default_accept_encoding_algorithms")]
    pub algorithms: Vec<CompressionAlgorithm>,
}

impl Default for AcceptEncodingConfig {
    fn default() -> Self {
        Self {
            publish: default_accept_encoding_publish(),
            algorithms: default_accept_encoding_algorithms(),
        }
    }
}

impl AcceptEncodingConfig {
    /// The `Accept-Encoding` header value to send to the subgraph, or `None` when publishing is
    /// disabled or there are no algorithms to advertise.
    pub fn header_value(&self) -> Option<String> {
        if !self.publish || self.algorithms.is_empty() {
            return None;
        }

        Some(
            self.algorithms
                .iter()
                .map(|algorithm| algorithm.token())
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

fn default_accept_encoding_publish() -> bool {
    true
}

fn default_accept_encoding_algorithms() -> Vec<CompressionAlgorithm> {
    // Matches the router's hard-coded `Accept-Encoding` value before this became configurable.
    vec![
        CompressionAlgorithm::Gzip,
        CompressionAlgorithm::Deflate,
        CompressionAlgorithm::Br,
        CompressionAlgorithm::Zstd,
    ]
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub struct TrafficShapingSubgraphRequestCompressionConfig {
    /// Enables/disables compressing request bodies sent to the subgraph.
    #[serde(default)]
    pub enabled: bool,

    /// The algorithm to compress with, and its tuning for `br`/`zstd`. Only relevant when
    /// `enabled` is `true`.
    ///
    /// Unlike the client-facing `traffic_shaping.router.compression.response.algorithms`,
    /// this is a single choice, not an allow-list: the router doesn't negotiate with the
    /// subgraph, it unilaterally picks one algorithm and sends it.
    #[serde(default = "default_subgraph_compression_algorithm")]
    pub algorithm: CompressionAlgorithmConfig,
}

impl Default for TrafficShapingSubgraphRequestCompressionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            algorithm: default_subgraph_compression_algorithm(),
        }
    }
}

fn default_subgraph_compression_algorithm() -> CompressionAlgorithmConfig {
    CompressionAlgorithmConfig::Gzip
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TrafficShapingRouterConfig {
    #[serde(default)]
    pub dedupe: TrafficShapingRouterDedupeConfig,

    /// Optional timeout configuration for incoming requests to the router.
    /// It starts once the request headers are received (`header_read_timeout` bounds the time before that),
    /// and includes the entire processing of the request (reading the body, validation, execution, etc.) until a response is sent back to the client.
    /// If a request takes longer than the specified duration, it will be aborted and a timeout error will be returned to the client.
    #[serde(
        default = "default_router_request_timeout",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub request_timeout: Duration,

    /// TLS configuration for the HTTP server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<ServerTLSConfig>,

    /// Maximum number of concurrent long-lived clients (WebSocket connections and HTTP streaming responses, e.g. subscriptions over SSE or multipart).
    /// Regular non-streaming requests are not counted toward this limit, even when their `Accept` header advertises support for streaming response formats.
    /// When the limit is reached, new WebSocket connections and HTTP subscription requests are rejected with 503.
    /// If both WebSockets and Subscriptions are disabled, this setting has no effect.
    #[serde(default = "default_max_long_lived_clients")]
    pub max_long_lived_clients: usize,

    /// How long the HTTP server waits for a follow-up request on an idle
    /// keep-alive connection before closing it.
    ///
    /// Defaults to 5 seconds, which matches ntex's own default.
    ///
    /// When the router sits behind a reverse proxy, set this above that proxy's
    /// idle timeout so the proxy closes first. Closing first from the router
    /// leaves the proxy holding a socket the server has already dropped, which
    /// then fails the next reused request.
    ///
    /// ```yaml
    /// traffic_shaping:
    ///   router:
    ///     keep_alive: 80s
    /// ```
    ///
    /// Can also be set via the `ROUTER_HTTP_KEEP_ALIVE` environment variable.
    #[serde(
        default = "http_server_keep_alive_default",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub keep_alive: Duration,

    /// How long the HTTP server waits for a client to send the complete request
    /// headers before closing the connection.
    ///
    /// Defaults to 10 seconds. Set to `0s` to disable.
    ///
    /// Bounds clients that open a connection and send the headers slowly, or not
    /// at all, so they cannot hold sockets and memory indefinitely.
    ///
    /// It runs before `request_timeout` starts, so a request can take up to
    /// `header_read_timeout` + `request_timeout` in total.
    ///
    /// ```yaml
    /// traffic_shaping:
    ///   router:
    ///     header_read_timeout: 10s
    /// ```
    #[serde(
        default = "default_router_header_read_timeout",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub header_read_timeout: Duration,

    /// How long the router waits to receive the complete request body, from the
    /// moment it starts reading it. When exceeded, the request is rejected with
    /// `408 Request Timeout` and the connection is closed.
    ///
    /// Defaults to 10 seconds. Set to `0s` to disable.
    ///
    /// Bounds clients that send the headers and then send the body slowly, or not
    /// at all, so they cannot hold sockets and memory until `request_timeout`.
    /// Raise it if clients upload large bodies over slow links.
    ///
    /// It runs within `request_timeout`, so it only takes effect when it is shorter.
    /// The exception is the coprocessor `router.request` stage with `include_body`,
    /// which reads the body before `request_timeout` starts.
    ///
    /// ```yaml
    /// traffic_shaping:
    ///   router:
    ///     body_read_timeout: 10s
    /// ```
    #[serde(
        default = "default_router_body_read_timeout",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub body_read_timeout: Duration,

    /// HTTP compression between the client and the router: compressing responses sent to the
    /// client, and decompressing requests received from the client.
    ///
    /// This is unrelated to `traffic_shaping.all`/`traffic_shaping.subgraphs`, which control
    /// compression between the router and subgraphs.
    #[serde(default)]
    pub compression: TrafficShapingRouterCompressionConfig,

    /// Caps how many operations execute at once, see [`ConcurrencyLimitConfig`].
    #[serde(default)]
    pub concurrency_limit: ConcurrencyLimitConfig,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TrafficShapingRouterDedupeConfig {
    /// Enables/disables in-flight request and active subscriptions deduplication at the router level.
    ///
    /// When enabled, the router deduplicates both queries and subscriptions using the same
    /// fingerprint key (method, path, selected headers, schema checksum, normalized operation
    /// hash, variables, and extensions). The `headers` configuration below controls which
    /// headers participate in that key for all operation types.
    ///
    /// For queries, concurrent HTTP requests that produce the same fingerprint share a single
    /// in-flight execution - only the first one runs, and the rest wait for and receive the
    /// same result.
    ///
    /// For subscriptions, the mechanism is broadcast-based rather than request-sharing. The
    /// first client with a given fingerprint becomes the leader: it runs the upstream subscription
    /// and its events are fanned out through a broadcast channel backed by an active subscriptions
    /// registry. Any subsequent client that arrives with an identical fingerprint while that subscription
    /// is still active joins as a listener on the same broadcast channel instead of starting a new upstream
    /// connection. When all listeners have dropped and the leader finishes, the entry is removed from the
    /// registry.
    ///
    /// WebSocket connections participate in the same deduplication space as HTTP. Each
    /// subscribe message is processed with a synthetic request assembled from the WebSocket
    /// path and the headers derived from the `websocket.headers` config. The fingerprint is computed
    /// from those synthetic headers using the same header policy, so a subscription started over HTTP
    /// and an identical one started over WebSocket will deduplicate against each other.
    ///
    /// The deduplication is transport agnostic. A query over WebSocket would get deduplicated with an
    /// identical query over HTTP if they arrive at the same time and have the same fingerprint.
    ///
    /// Note: `content-type` is part of the fingerprint when `headers` includes it (e.g. `all`).
    /// Since HTTP streaming clients send different `accept` headers than WebSocket clients,
    /// cross-transport deduplication for subscriptions only applies when `content-type` (and
    /// transport-specific headers) are excluded from the key. Configure `headers: none` or
    /// `headers: { include: [] }` (or exclude the relevant headers) to enable true cross-transport
    /// deduplication, where a WebSocket subscription and an SSE subscription with the same operation
    /// share a single upstream connection and the events are fanned out to both.
    #[serde(default = "default_router_dedupe_enabled")]
    pub enabled: bool,

    /// Header configuration participating in the dedupe key.
    ///
    /// Accepted forms:
    /// - `all`
    /// - `none`
    /// - `{ include: ["authorization", "cookie"] }`
    ///
    /// Header names are case-insensitive and validated as standard HTTP header names.
    #[serde(default)]
    pub headers: TrafficShapingRouterDedupeHeadersConfig,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TrafficShapingRouterDedupeHeadersKeyword {
    #[default]
    All,
    None,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(untagged)]
#[non_exhaustive]
pub enum TrafficShapingRouterDedupeHeadersConfig {
    Keyword(TrafficShapingRouterDedupeHeadersKeyword),
    Include { include: Vec<HttpHeaderName> },
}

impl Default for TrafficShapingRouterDedupeHeadersConfig {
    fn default() -> Self {
        Self::Keyword(TrafficShapingRouterDedupeHeadersKeyword::All)
    }
}

impl Default for TrafficShapingRouterDedupeConfig {
    fn default() -> Self {
        Self {
            enabled: default_router_dedupe_enabled(),
            headers: Default::default(),
        }
    }
}

fn default_router_request_timeout() -> Duration {
    Duration::from_secs(60)
}

fn default_max_long_lived_clients() -> usize {
    128
}

fn default_router_header_read_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_router_body_read_timeout() -> Duration {
    Duration::from_secs(10)
}

/// Caps how many operations execute at once. The limit starts at `min` and grows while
/// subgraph latency stays close to its usual level. When subgraphs slow down, it shrinks back
/// toward `min`, so a burst doesn't pile up thousands of half-finished operations in memory
/// when subgraphs can't keep up anyway. Operations over the limit wait in line or are
/// rejected, see `queue`.
///
/// ```yaml
/// traffic_shaping:
///   router:
///     concurrency_limit:
///       min: 64
///       max: 1024
///       queue:
///         max_wait: 5s
///         max_size: 10000
///       reject_status: 503
/// ```
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConcurrencyLimitConfig {
    /// The fewest operations that run at once; the limit never drops below this.
    /// Defaults to `0`, which turns the limit off and runs every operation as soon as it
    /// arrives. 64 is a good start.
    #[serde(default)]
    pub min: usize,
    /// The most operations that run at once; the limit never grows past this. Unset: no
    /// bound but what latency allows. Below `min`, it counts as `min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<usize>,
    /// What happens to an operation over the limit.
    /// Unset or `true` (default): it waits in line until `request_timeout`.
    /// `false`: it's rejected right away with `reject_status`.
    /// An object: it waits, but is rejected once it waited `max_wait` or the line already
    /// holds `max_size` operations.
    #[serde(default = "default_concurrency_limit_queue")]
    pub queue: ToggleWith<ConcurrencyLimitQueueBounds>,
    /// The status of a rejected operation: 503 (default) or 429.
    #[serde(default)]
    pub reject_status: RejectStatus,
}

impl Default for ConcurrencyLimitConfig {
    fn default() -> Self {
        Self {
            min: 0,
            max: None,
            queue: default_concurrency_limit_queue(),
            reject_status: Default::default(),
        }
    }
}

fn default_concurrency_limit_queue() -> ToggleWith<ConcurrencyLimitQueueBounds> {
    ToggleWith::Enabled(Default::default())
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConcurrencyLimitQueueBounds {
    /// How long an operation may wait before it's rejected. Unset: until `request_timeout`.
    #[serde(
        default,
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub max_wait: Option<Duration>,
    /// How many operations may wait; one more is rejected right away. Unset: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub enum RejectStatus {
    #[default]
    ServiceUnavailable,
    TooManyRequests,
}

impl RejectStatus {
    pub fn status_code(self) -> StatusCode {
        match self {
            Self::ServiceUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::TooManyRequests => StatusCode::TOO_MANY_REQUESTS,
        }
    }
}

impl TryFrom<u16> for RejectStatus {
    type Error = String;
    fn try_from(code: u16) -> Result<Self, String> {
        match code {
            503 => Ok(Self::ServiceUnavailable),
            429 => Ok(Self::TooManyRequests),
            _ => Err(format!("reject_status must be 503 or 429, got {code}")),
        }
    }
}

impl From<RejectStatus> for u16 {
    fn from(status: RejectStatus) -> u16 {
        status.status_code().as_u16()
    }
}

impl JsonSchema for RejectStatus {
    fn schema_name() -> Cow<'static, str> {
        "RejectStatus".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "integer", "enum": [503, 429] })
    }
}

impl Default for TrafficShapingRouterConfig {
    fn default() -> Self {
        Self {
            dedupe: Default::default(),
            request_timeout: default_router_request_timeout(),
            tls: None,
            max_long_lived_clients: default_max_long_lived_clients(),
            keep_alive: http_server_keep_alive_default(),
            header_read_timeout: default_router_header_read_timeout(),
            body_read_timeout: default_router_body_read_timeout(),
            compression: Default::default(),
            concurrency_limit: Default::default(),
        }
    }
}

/// HTTP compression settings for traffic between the client and the router.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[derive(Default)]
pub struct TrafficShapingRouterCompressionConfig {
    /// Compression of responses sent from the router to the client, negotiated via the
    /// client's `Accept-Encoding` header.
    #[serde(default)]
    pub response: TrafficShapingRouterResponseCompressionConfig,

    /// Decompression of requests sent from the client to the router, based on the
    /// client's `Content-Encoding` header.
    #[serde(default)]
    pub request: TrafficShapingRouterRequestCompressionConfig,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct TrafficShapingRouterResponseCompressionConfig {
    /// Enables/disables compressing responses sent to the client.
    #[serde(default = "default_compression_enabled")]
    pub enabled: bool,

    /// Algorithms the router is allowed to compress responses with, and their tuning.
    ///
    /// The router picks the entry from this list whose `kind` best matches the client's
    /// `Accept-Encoding` preference; a client asking for an algorithm not listed here
    /// gets an uncompressed response instead. The list's order only matters as a
    /// tie-breaker when the client's preferences don't disambiguate.
    #[serde(default = "default_response_compression_algorithms")]
    pub algorithms: Vec<CompressionAlgorithmConfig>,

    /// Responses smaller than this are sent uncompressed, since compressing small
    /// payloads costs more CPU than it saves in bytes transferred.
    #[serde(default = "default_compression_min_size")]
    #[schemars(with = "String")]
    pub min_size: Size,
}

impl Default for TrafficShapingRouterResponseCompressionConfig {
    fn default() -> Self {
        Self {
            enabled: default_compression_enabled(),
            algorithms: default_response_compression_algorithms(),
            min_size: default_compression_min_size(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct TrafficShapingRouterRequestCompressionConfig {
    /// Enables/disables decompressing requests received from the client.
    ///
    /// When disabled, a request carrying a `Content-Encoding` header is rejected with
    /// `415 Unsupported Media Type` instead of being decompressed.
    #[serde(default = "default_compression_enabled")]
    pub enabled: bool,

    /// Algorithms the router accepts in a client's `Content-Encoding` header.
    ///
    /// A request encoded with an algorithm not listed here is rejected with
    /// `415 Unsupported Media Type`.
    #[serde(default = "default_request_compression_algorithms")]
    pub algorithms: Vec<CompressionAlgorithm>,
}

impl Default for TrafficShapingRouterRequestCompressionConfig {
    fn default() -> Self {
        Self {
            enabled: default_compression_enabled(),
            algorithms: default_request_compression_algorithms(),
        }
    }
}

/// A content-coding algorithm identified by its `Accept-Encoding`/`Content-Encoding` token.
///
/// Used for `compression.request.algorithms`: decompression has no per-algorithm tuning,
/// so a plain allow-list is all that's needed there. See [`CompressionAlgorithmConfig`]
/// for the response side, where `br`/`zstd` carry inline tuning.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompressionAlgorithm {
    Gzip,
    Deflate,
    Br,
    Zstd,
}

impl CompressionAlgorithm {
    /// The `Accept-Encoding`/`Content-Encoding` token this variant matches.
    pub fn token(&self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Deflate => "deflate",
            Self::Br => "br",
            Self::Zstd => "zstd",
        }
    }

    /// Parses a single `Content-Encoding` token (case-insensitive). Returns `None` for
    /// anything that isn't one of the four known tokens - callers decide what that means
    /// (identity, unsupported, or a stacked/malformed value).
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            t if t.eq_ignore_ascii_case("gzip") => Some(Self::Gzip),
            t if t.eq_ignore_ascii_case("deflate") => Some(Self::Deflate),
            t if t.eq_ignore_ascii_case("br") => Some(Self::Br),
            t if t.eq_ignore_ascii_case("zstd") => Some(Self::Zstd),
            _ => None,
        }
    }
}

/// One entry of `compression.response.algorithms`: an allowed algorithm plus, for
/// algorithms that have one, its tuning - co-located so enabling an algorithm and
/// configuring it happen in the same place instead of a separate lookup table.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompressionAlgorithmConfig {
    Gzip,
    Deflate,
    Br(BrotliCompressionConfig),
    Zstd(ZstdCompressionConfig),
}

impl CompressionAlgorithmConfig {
    /// The `Accept-Encoding`/`Content-Encoding` token this entry matches/produces.
    pub fn token(&self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Deflate => "deflate",
            Self::Br(_) => "br",
            Self::Zstd(_) => "zstd",
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BrotliCompressionConfig {
    /// Brotli quality level, from `0` (fastest, worst ratio) to `11` (slowest, best ratio).
    ///
    /// Defaults well below the maximum: quality `11` is slow enough to become a bottleneck
    /// for dynamically generated GraphQL responses, where CPU time usually matters more
    /// than squeezing out the last few percent of size.
    #[serde(
        default = "default_brotli_quality",
        deserialize_with = "deserialize_brotli_quality"
    )]
    #[schemars(range(min = 0, max = 11))]
    pub quality: u8,
}

fn deserialize_brotli_quality<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = u8::deserialize(deserializer)?;
    if value > 11 {
        return Err(de::Error::custom(format!(
            "brotli quality must be between 0 and 11, got: {value}"
        )));
    }
    Ok(value)
}

impl Default for BrotliCompressionConfig {
    fn default() -> Self {
        Self {
            quality: default_brotli_quality(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ZstdCompressionConfig {
    /// Zstandard compression level, from `1` (fastest, worst ratio) to `22` (slowest, best ratio).
    ///
    /// Defaults to zstd's own standard default, which already gives a good balance of
    /// speed and ratio for dynamically generated GraphQL responses.
    #[serde(
        default = "default_zstd_level",
        deserialize_with = "deserialize_zstd_level"
    )]
    #[schemars(range(min = 1, max = 22))]
    pub level: i32,
}

fn deserialize_zstd_level<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i32::deserialize(deserializer)?;
    if !(1..=22).contains(&value) {
        return Err(de::Error::custom(format!(
            "zstd level must be between 1 and 22, got: {value}"
        )));
    }
    Ok(value)
}

impl Default for ZstdCompressionConfig {
    fn default() -> Self {
        Self {
            level: default_zstd_level(),
        }
    }
}

fn default_compression_enabled() -> bool {
    true
}

fn default_response_compression_algorithms() -> Vec<CompressionAlgorithmConfig> {
    vec![
        CompressionAlgorithmConfig::Gzip,
        CompressionAlgorithmConfig::Zstd(ZstdCompressionConfig::default()),
        CompressionAlgorithmConfig::Br(BrotliCompressionConfig::default()),
        CompressionAlgorithmConfig::Deflate,
    ]
}

fn default_request_compression_algorithms() -> Vec<CompressionAlgorithm> {
    vec![
        CompressionAlgorithm::Gzip,
        CompressionAlgorithm::Zstd,
        CompressionAlgorithm::Br,
        CompressionAlgorithm::Deflate,
    ]
}

fn default_compression_min_size() -> Size {
    "1KiB"
        .parse()
        .expect("Default value for 'traffic_shaping.router.compression.response.min_size' should be a valid human-readable size")
}

fn default_brotli_quality() -> u8 {
    5
}

fn default_zstd_level() -> i32 {
    // matches zstd's own `ZSTD_CLEVEL_DEFAULT`
    3
}

/// Matches ntex's own default HTTP/1 keep-alive, so configurations that omit
/// `keep_alive` keep their existing behaviour.
fn http_server_keep_alive_default() -> Duration {
    Duration::from_secs(5)
}

fn default_circuit_breaker_config() -> Option<TrafficShapingSubgraphCircuitBreakerConfig> {
    None
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ServerTLSConfig {
    pub cert_file: SingleOrMultiple<FilePath>,
    pub key_file: FilePath,
    pub client_auth: Option<ServerClientAuthConfig>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TrafficShapingSubgraphCircuitBreakerConfig {
    /// Enable or disable the circuit breaker for the subgraph.
    /// Default: false (circuit breaker is disabled)
    ///
    /// When unset on a subgraph-level configuration, the value falls back
    /// to the value defined in the global (`all`) circuit breaker
    /// configuration.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Percentage after what the circuit breaker should kick in.
    /// Default: 50%
    #[serde(default)]
    #[schemars(with = "String")]
    pub error_threshold: Option<Percentage>,
    /// Size of the rolling sample used to decide whether the breaker
    /// should open while closed. The breaker fills this sample with the
    /// outcomes of the last `volume_threshold` requests; the next request
    /// after the sample is full is the one whose result is evaluated
    /// against `error_threshold`. In practice the breaker can trip only
    /// after at least `volume_threshold + 1` requests have been observed.
    /// Default: 5
    #[serde(default)]
    pub volume_threshold: Option<usize>,
    /// The duration after which the circuit breaker will attempt to retry sending requests to the subgraph.
    /// Default: 30s
    #[serde(
        default,
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub reset_timeout: Option<Duration>,
    /// Size of the rolling sample of probe requests collected while the
    /// breaker is in the half-open state after `reset_timeout` elapses.
    /// The breaker fills this sample first; the next probe after the
    /// sample is full is the one whose result is evaluated against
    /// `error_threshold` to decide whether to transition back to `closed`
    /// (resuming normal traffic) or to `open` (waiting for another
    /// `reset_timeout` window). In practice at least
    /// `half_open_attempts + 1` probes pass through before the breaker
    /// can transition.
    ///
    /// Lower values make recovery faster but more aggressive; higher
    /// values gather more samples before re-closing the circuit.
    ///
    /// Default: 10
    #[serde(default)]
    pub half_open_attempts: Option<usize>,
    /// HTTP status codes returned by the subgraph that should be counted as
    /// failures by the circuit breaker.
    ///
    /// Each entry can be either an exact status code (integer or string,
    /// e.g. `503` or `"503"`) or a wildcard pattern in one of these forms:
    ///
    /// - `"5xx"` - matches every 500-599 status (`[1-5]xx` accepted),
    /// - `"50x"` - matches every 500-509 status (`[1-5][0-9]x` accepted).
    ///
    /// Wildcards are case-insensitive (`"5XX"` works too). Patterns can be
    /// freely mixed with exact codes in the same list, for example:
    ///
    /// ```yaml
    /// error_status_codes: [501, "5xx", "52x"]
    /// ```
    ///
    /// Only responses whose status code matches at least one entry in this
    /// list are recorded as failures by the circuit breaker. Responses with
    /// any other status code are treated as successes from the breaker's
    /// point of view.
    ///
    /// Default: `[500, 502, 503, 504]`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_status_codes: Option<Vec<StatusCodeMatcher>>,
}

/// Matches an HTTP status code either exactly or via a wildcard pattern.
///
/// See [`TrafficShapingSubgraphCircuitBreakerConfig::error_status_codes`] for
/// the accepted syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StatusCodeMatcher {
    /// A single exact HTTP status code, e.g. `503`.
    Exact(StatusCode),
    /// A `Nxx` wildcard matching every status in the `N00..=N99` range.
    /// `N` is stored as `1..=5` (e.g. `5` for `"5xx"`).
    Hundreds(u8),
    /// A `NNx` wildcard matching every status in the `NN0..=NN9` range.
    /// The prefix is stored as `10..=59` (e.g. `50` for `"50x"`).
    Tens(u16),
}

impl StatusCodeMatcher {
    /// Returns `true` if the given status code is covered by this matcher.
    pub fn matches(&self, status: StatusCode) -> bool {
        match self {
            StatusCodeMatcher::Exact(code) => *code == status,
            StatusCodeMatcher::Hundreds(n) => {
                let lower = u16::from(*n) * 100;
                let value = status.as_u16();
                value >= lower && value <= lower + 99
            }
            StatusCodeMatcher::Tens(n) => {
                let lower = *n * 10;
                let value = status.as_u16();
                value >= lower && value <= lower + 9
            }
        }
    }

    fn parse_str(input: &str) -> Result<Self, String> {
        let lower = input.to_ascii_lowercase();
        if lower.len() == 3 {
            if lower.ends_with("xx") {
                let n: u8 = lower[..1].parse().map_err(|_| {
                    format!("invalid wildcard status code pattern '{input}': expected '[1-5]xx'")
                })?;
                if !(1..=5).contains(&n) {
                    return Err(format!(
                        "invalid wildcard status code pattern '{input}': hundreds digit must be in 1-5"
                    ));
                }
                return Ok(StatusCodeMatcher::Hundreds(n));
            }
            if lower.ends_with('x') {
                let n: u16 = lower[..2].parse().map_err(|_| {
                    format!(
                        "invalid wildcard status code pattern '{input}': expected '[1-5][0-9]x'"
                    )
                })?;
                if !(10..=59).contains(&n) {
                    return Err(format!(
                        "invalid wildcard status code pattern '{input}': tens prefix must be in 10-59"
                    ));
                }
                return Ok(StatusCodeMatcher::Tens(n));
            }
        }

        let code: u16 = input
            .parse()
            .map_err(|_| format!("invalid HTTP status code or wildcard pattern '{input}'"))?;
        StatusCode::from_u16(code)
            .map(StatusCodeMatcher::Exact)
            .map_err(|_| format!("invalid HTTP status code '{input}'"))
    }
}

impl Serialize for StatusCodeMatcher {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            StatusCodeMatcher::Exact(code) => serializer.serialize_u16(code.as_u16()),
            StatusCodeMatcher::Hundreds(n) => serializer.serialize_str(&format!("{n}xx")),
            StatusCodeMatcher::Tens(n) => serializer.serialize_str(&format!("{n}x")),
        }
    }
}

impl<'de> Deserialize<'de> for StatusCodeMatcher {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = StatusCodeMatcher;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(
                    "an HTTP status code (integer 100-599) or a wildcard pattern like \"5xx\" or \"50x\"",
                )
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                let code = u16::try_from(value)
                    .map_err(|_| E::custom(format!("invalid HTTP status code: {value}")))?;
                StatusCode::from_u16(code)
                    .map(StatusCodeMatcher::Exact)
                    .map_err(|_| E::custom(format!("invalid HTTP status code: {value}")))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                let value: u64 = value
                    .try_into()
                    .map_err(|_| E::custom(format!("invalid HTTP status code: {value}")))?;
                self.visit_u64(value)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                StatusCodeMatcher::parse_str(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl JsonSchema for StatusCodeMatcher {
    fn schema_name() -> Cow<'static, str> {
        "StatusCodeMatcher".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Either an exact HTTP status code (integer 100-599 or its string form, e.g. 503) or a wildcard pattern: '[1-5]xx' (e.g. '5xx') or '[1-5][0-9]x' (e.g. '50x'). Case-insensitive.",
            "oneOf": [
                {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": 599
                },
                {
                    "type": "string",
                    "pattern": "^(?:[1-5][0-9][0-9]|[1-5][xX][xX]|[1-5][0-9][xX])$"
                }
            ]
        })
    }

    fn inline_schema() -> bool {
        true
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ServerClientAuthConfig {
    pub cert_file: SingleOrMultiple<FilePath>,
    #[serde(default)]
    pub required: Option<bool>,
}

#[derive(Default, Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ClientTLSConfig {
    pub cert_file: Option<SingleOrMultiple<FilePath>>,
    pub client_auth: Option<ClientAuthConfig>,
    #[serde(default)]
    pub insecure_skip_ca_verification: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ClientAuthConfig {
    pub cert_file: SingleOrMultiple<FilePath>,
    pub key_file: FilePath,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        SupergraphTrafficShapingConfig, TrafficShapingConfig, TrafficShapingExecutorGlobalConfig,
        TrafficShapingRouterConfig,
    };

    #[test]
    fn tcp_keepalive_is_on_by_default_and_null_turns_it_off() {
        let config: TrafficShapingExecutorGlobalConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.tcp_keepalive, Some(Duration::from_secs(30)));
        assert_eq!(config.http2_keep_alive_interval, None);

        let config: TrafficShapingExecutorGlobalConfig = serde_json::from_str(
            r#"{ "tcp_keepalive": null, "http2_keep_alive_interval": "10s" }"#,
        )
        .unwrap();
        assert_eq!(config.tcp_keepalive, None);
        assert_eq!(
            config.http2_keep_alive_interval,
            Some(Duration::from_secs(10))
        );
    }

    #[test]
    fn connection_settings_refuse_zero() {
        for field in ["max_connection_age", "http2_keep_alive_interval"] {
            let json = format!(r#"{{ "{field}": "0s" }}"#);
            let err = serde_json::from_str::<TrafficShapingExecutorGlobalConfig>(&json)
                .expect_err(field)
                .to_string();
            assert!(err.contains("must be more than 0s"), "{field}: {err}");
        }
    }

    #[test]
    fn tcp_keepalive_refuses_less_than_a_second() {
        for value in ["0s", "500ms"] {
            let json = format!(r#"{{ "tcp_keepalive": "{value}" }}"#);
            let err = serde_json::from_str::<TrafficShapingExecutorGlobalConfig>(&json)
                .expect_err(value)
                .to_string();
            assert!(err.contains("must be at least 1s"), "{value}: {err}");
        }
        let config: TrafficShapingExecutorGlobalConfig =
            serde_json::from_str(r#"{ "tcp_keepalive": "1s" }"#).unwrap();
        assert_eq!(config.tcp_keepalive, Some(Duration::from_secs(1)));
    }

    #[test]
    fn keep_alive_defaults_to_five_seconds() {
        let config: TrafficShapingRouterConfig =
            serde_json::from_str("{}").expect("empty config should deserialize");

        assert_eq!(config.keep_alive, Duration::from_secs(5));
    }

    #[test]
    fn keep_alive_accepts_human_readable_durations() {
        let config: TrafficShapingRouterConfig = serde_json::from_str(r#"{ "keep_alive": "80s" }"#)
            .expect("human readable duration should deserialize");

        assert_eq!(config.keep_alive, Duration::from_secs(80));
    }

    #[test]
    fn keep_alive_serializes_back_to_a_duration_string() {
        let config = TrafficShapingRouterConfig {
            keep_alive: Duration::from_secs(80),
            ..Default::default()
        };

        let serialized = serde_json::to_value(&config)
            .expect("config should serialize")
            .get("keep_alive")
            .cloned();

        assert_eq!(serialized, Some(serde_json::json!("1m 20s")));
    }

    #[test]
    fn compression_defaults_are_enabled_with_gzip_br_deflate() {
        let config: TrafficShapingRouterConfig =
            serde_json::from_str("{}").expect("empty config should deserialize");

        assert!(config.compression.response.enabled);
        assert_eq!(
            config.compression.response.algorithms,
            vec![
                super::CompressionAlgorithmConfig::Gzip,
                super::CompressionAlgorithmConfig::Zstd(super::ZstdCompressionConfig { level: 3 }),
                super::CompressionAlgorithmConfig::Br(super::BrotliCompressionConfig {
                    quality: 5
                }),
                super::CompressionAlgorithmConfig::Deflate,
            ]
        );

        assert!(config.compression.request.enabled);
        assert_eq!(
            config.compression.request.algorithms,
            vec![
                super::CompressionAlgorithm::Gzip,
                super::CompressionAlgorithm::Zstd,
                super::CompressionAlgorithm::Br,
                super::CompressionAlgorithm::Deflate,
            ]
        );
    }

    #[test]
    fn compression_min_size_defaults_to_one_kibibyte() {
        let config: TrafficShapingRouterConfig =
            serde_json::from_str("{}").expect("empty config should deserialize");

        assert_eq!(
            config.compression.response.min_size.to_bytes(),
            1024,
            "default min_size should be 1KiB"
        );
    }

    #[test]
    fn compression_algorithm_tokens_match_http_header_casing() {
        // `gzip`/`deflate`/`br` are parsed directly from `Accept-Encoding`/`Content-Encoding`
        // values, so the config's on-the-wire spelling must match those tokens exactly.
        let algorithms: Vec<super::CompressionAlgorithm> =
            serde_json::from_str(r#"["gzip", "deflate", "br", "zstd"]"#)
                .expect("lowercase algorithm tokens should deserialize");

        assert_eq!(
            algorithms,
            vec![
                super::CompressionAlgorithm::Gzip,
                super::CompressionAlgorithm::Deflate,
                super::CompressionAlgorithm::Br,
                super::CompressionAlgorithm::Zstd,
            ]
        );
    }

    #[test]
    fn compression_response_algorithms_co_locate_tuning_with_kind() {
        let config: TrafficShapingRouterConfig = serde_json::from_str(
            r#"{
                "compression": {
                    "response": {
                        "algorithms": [
                            { "kind": "gzip" },
                            { "kind": "br", "quality": 9 },
                            { "kind": "zstd", "level": 10 },
                            { "kind": "deflate" }
                        ]
                    }
                }
            }"#,
        )
        .expect("kind-tagged algorithms list should deserialize");

        assert_eq!(
            config.compression.response.algorithms,
            vec![
                super::CompressionAlgorithmConfig::Gzip,
                super::CompressionAlgorithmConfig::Br(super::BrotliCompressionConfig {
                    quality: 9
                }),
                super::CompressionAlgorithmConfig::Zstd(super::ZstdCompressionConfig { level: 10 }),
                super::CompressionAlgorithmConfig::Deflate,
            ]
        );
    }

    #[test]
    fn compression_response_algorithm_tuning_defaults_when_omitted() {
        let config: TrafficShapingRouterConfig = serde_json::from_str(
            r#"{ "compression": { "response": { "algorithms": [{ "kind": "br" }] } } }"#,
        )
        .expect("kind without tuning fields should deserialize using defaults");

        assert_eq!(
            config.compression.response.algorithms,
            vec![super::CompressionAlgorithmConfig::Br(
                super::BrotliCompressionConfig { quality: 5 }
            )]
        );
    }

    #[test]
    fn compression_rejects_brotli_quality_above_eleven() {
        let result: Result<TrafficShapingRouterConfig, _> = serde_json::from_str(
            r#"{ "compression": { "response": { "algorithms": [{ "kind": "br", "quality": 12 }] } } }"#,
        );

        assert!(
            result.is_err(),
            "brotli quality above 11 should be rejected at config load time"
        );
    }

    #[test]
    fn compression_accepts_brotli_quality_at_the_boundaries() {
        for quality in [0, 11] {
            let config: TrafficShapingRouterConfig = serde_json::from_str(&format!(
                r#"{{ "compression": {{ "response": {{ "algorithms": [{{ "kind": "br", "quality": {quality} }}] }} }} }}"#
            ))
            .unwrap_or_else(|err| panic!("quality {quality} should be valid: {err}"));

            assert_eq!(
                config.compression.response.algorithms,
                vec![super::CompressionAlgorithmConfig::Br(
                    super::BrotliCompressionConfig { quality }
                )]
            );
        }
    }

    #[test]
    fn compression_rejects_zstd_level_outside_one_to_twenty_two() {
        for level in [0, 23, -1] {
            let result: Result<TrafficShapingRouterConfig, _> = serde_json::from_str(&format!(
                r#"{{ "compression": {{ "response": {{ "algorithms": [{{ "kind": "zstd", "level": {level} }}] }} }} }}"#
            ));

            assert!(
                result.is_err(),
                "zstd level {level} is outside 1-22 and should be rejected at config load time"
            );
        }
    }

    #[test]
    fn compression_accepts_zstd_level_at_the_boundaries() {
        for level in [1, 22] {
            let config: TrafficShapingRouterConfig = serde_json::from_str(&format!(
                r#"{{ "compression": {{ "response": {{ "algorithms": [{{ "kind": "zstd", "level": {level} }}] }} }} }}"#
            ))
            .unwrap_or_else(|err| panic!("level {level} should be valid: {err}"));

            assert_eq!(
                config.compression.response.algorithms,
                vec![super::CompressionAlgorithmConfig::Zstd(
                    super::ZstdCompressionConfig { level }
                )]
            );
        }
    }

    #[test]
    fn compression_rejects_unknown_fields() {
        let result: Result<TrafficShapingRouterConfig, _> =
            serde_json::from_str(r#"{ "compression": { "response": { "unknown_field": true } } }"#);

        assert!(
            result.is_err(),
            "unknown fields under compression.response should be rejected"
        );
    }

    #[test]
    fn subgraph_compression_defaults_to_disabled_gzip() {
        let config: TrafficShapingConfig =
            serde_json::from_str("{}").expect("empty config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        let compression = resolved.subgraph_compression("accounts");
        assert!(!compression.request.enabled);
        assert_eq!(
            compression.request.algorithm,
            super::CompressionAlgorithmConfig::Gzip
        );
    }

    #[test]
    fn accept_encoding_defaults_to_publishing_gzip_deflate_br_zstd_in_order() {
        let config: TrafficShapingConfig =
            serde_json::from_str("{}").expect("empty config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        let compression = resolved.subgraph_compression("accounts");
        assert!(compression.response.accept_encoding.publish);
        assert_eq!(
            compression.response.accept_encoding.algorithms,
            vec![
                super::CompressionAlgorithm::Gzip,
                super::CompressionAlgorithm::Deflate,
                super::CompressionAlgorithm::Br,
                super::CompressionAlgorithm::Zstd,
            ]
        );
        assert_eq!(
            compression
                .response
                .accept_encoding
                .header_value()
                .as_deref(),
            Some("gzip, deflate, br, zstd"),
            "default Accept-Encoding value must match the router's pre-existing hard-coded value"
        );
    }

    #[test]
    fn accept_encoding_header_value_respects_configured_order() {
        let config: TrafficShapingConfig = serde_json::from_str(
            r#"{ "all": { "compression": { "response": { "accept_encoding": { "algorithms": ["zstd", "gzip"] } } } } }"#,
        )
        .expect("config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        let compression = resolved.subgraph_compression("accounts");
        assert_eq!(
            compression
                .response
                .accept_encoding
                .header_value()
                .as_deref(),
            Some("zstd, gzip"),
            "Accept-Encoding value must preserve the configured algorithm order"
        );
    }

    #[test]
    fn accept_encoding_header_value_is_none_when_publish_is_disabled() {
        let config: TrafficShapingConfig = serde_json::from_str(
            r#"{ "all": { "compression": { "response": { "accept_encoding": { "publish": false } } } } }"#,
        )
        .expect("config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        let compression = resolved.subgraph_compression("accounts");
        assert_eq!(compression.response.accept_encoding.header_value(), None);
    }

    #[test]
    fn accept_encoding_header_value_is_none_when_algorithms_list_is_empty() {
        let config: TrafficShapingConfig = serde_json::from_str(
            r#"{ "all": { "compression": { "response": { "accept_encoding": { "algorithms": [] } } } } }"#,
        )
        .expect("config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        let compression = resolved.subgraph_compression("accounts");
        assert_eq!(compression.response.accept_encoding.header_value(), None);
    }

    #[test]
    fn subgraph_compression_inherits_from_all_when_not_overridden() {
        let config: TrafficShapingConfig = serde_json::from_str(
            r#"{ "all": { "compression": { "request": { "enabled": true, "algorithm": { "kind": "zstd", "level": 5 } } } } }"#,
        )
        .expect("config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        let compression = resolved.subgraph_compression("accounts");
        assert!(compression.request.enabled);
        assert_eq!(
            compression.request.algorithm,
            super::CompressionAlgorithmConfig::Zstd(super::ZstdCompressionConfig { level: 5 })
        );
    }

    #[test]
    fn subgraph_compression_override_replaces_all_entirely_rather_than_merging() {
        let config: TrafficShapingConfig = serde_json::from_str(
            r#"{
                "all": { "compression": { "request": { "enabled": true, "algorithm": { "kind": "gzip" } } } },
                "subgraphs": { "accounts": { "compression": { "request": { "enabled": false } } } }
            }"#,
        )
        .expect("config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        let accounts = resolved.subgraph_compression("accounts");
        assert!(
            !accounts.request.enabled,
            "subgraph override should replace, not merge with, `all`"
        );

        // an unrelated subgraph without its own override still inherits from `all`
        let products = resolved.subgraph_compression("products");
        assert!(products.request.enabled);
    }

    #[test]
    fn aws_sigv4_is_off_by_default() {
        let config: TrafficShapingConfig =
            serde_json::from_str("{}").expect("config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        assert_eq!(resolved.subgraph_aws_sigv4("accounts"), None);
    }

    #[test]
    fn subgraph_aws_sigv4_replaces_all_and_can_turn_signing_off() {
        let config: TrafficShapingConfig = serde_json::from_str(
            r#"{
                "all": { "aws_sigv4": { "region": "eu-west-1", "service": "vpc-lattice-svcs", "payload": "unsigned" } },
                "subgraphs": {
                    "public": { "aws_sigv4": { "enabled": false } },
                    "gateway": { "aws_sigv4": { "region": "us-east-1", "service": "execute-api", "payload": "signed" } }
                }
            }"#,
        )
        .expect("config should deserialize");
        let resolved = SupergraphTrafficShapingConfig::from(&config);

        let accounts = resolved.subgraph_aws_sigv4("accounts").unwrap();
        assert_eq!(accounts.service.as_deref(), Some("vpc-lattice-svcs"));
        assert_eq!(
            accounts.payload,
            Some(super::AwsSigV4PayloadSigning::Unsigned)
        );
        assert_eq!(resolved.subgraph_aws_sigv4("public"), None);
        let gateway = resolved.subgraph_aws_sigv4("gateway").unwrap();
        assert_eq!(gateway.region.as_deref(), Some("us-east-1"));
        assert_eq!(gateway.payload, Some(super::AwsSigV4PayloadSigning::Signed));
    }

    #[test]
    fn aws_sigv4_rejects_unknown_fields_and_payload_modes() {
        for config in [
            r#"{ "all": { "aws_sigv4": { "region": "eu-west-1", "access_key_id": "AKID" } } }"#,
            r#"{ "all": { "aws_sigv4": { "payload": "streaming" } } }"#,
        ] {
            assert!(serde_json::from_str::<TrafficShapingConfig>(config).is_err());
        }
    }
}
