use std::time::Duration;

use schemars::JsonSchema;
use serde::{de, Deserialize, Serialize};

use crate::config::{
    primitives::{absolute_path::AbsolutePath, http_header::HttpHeaderName},
    traffic_shaping,
};

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct WebSocketConfig {
    /// Enables/disables WebSocket connections.
    ///
    /// By default, WebSockets are disabled.
    ///
    /// You can override this setting by setting the `WEBSOCKET_ENABLED` environment variable to `true` or `false`.
    #[serde(default)]
    pub enabled: bool,

    /// The path to use for the WebSocket endpoint on the router.
    ///
    /// Note to always provide the absolute path starting with a `/`, e.g., `/ws`.
    ///
    /// By default, the WebSocket endpoint will be available at the `http.graphql_endpoint` (defaults to `/graphql`)
    /// if no path is specified and the clients will connect using `ws://<router-url>/<graphql_endpoint>`.
    #[serde(default)]
    pub path: Option<AbsolutePath>,

    /// Configuration for handling headers for WebSocket connections.
    #[serde(default)]
    pub headers: WebSocketHeadersConfig,

    /// Accepts the `permessage-deflate` extension (RFC 7692) offered by WebSocket clients.
    ///
    /// When a client offers the extension, text and binary messages are compressed in both
    /// directions. Clients that do not offer it are not affected.
    ///
    /// Compression trades CPU and memory for bandwidth. Each compressed connection allocates its
    /// own compressor and decompressor, which use about 420KiB together.
    ///
    /// By default, the extension is not accepted.
    #[serde(default)]
    pub permessage_deflate: bool,

    /// By default, when reconnecting can fix an operation's failure, the router closes the
    /// WebSocket connection. A retryable failure of one operation disconnects every operation
    /// on that connection, including queries and mutations.
    ///
    /// Set this to `false` to receive the failure as the operation's result and keep the
    /// connection open for other operations. Consider this when:
    ///
    /// - The client does not reconnect automatically. Apollo iOS and Apollo Kotlin do not
    ///   reconnect by default. Enable reconnection in the client or set this to `false` so
    ///   one retryable failure does not end every operation on the app's connection.
    /// - The client shares the connection with mutations. `graphql-ws` resends running
    ///   mutations after reconnecting, which can run them twice.
    /// - A subscription is always refused with a retryable status or its subgraph stays
    ///   down. Each retry can interrupt the other operations on the connection.
    ///
    /// `graphql-ws` treats an `error` message or a `next` followed by `complete` as final.
    /// It reconnects and resubscribes after these close codes:
    ///
    /// - `4503` when a subscription's upstream connection drops, an HTTP callback heartbeat
    ///   times out, a subgraph is unreachable, a supergraph reload ends a subscription, or no
    ///   usable supergraph is loaded.
    /// - `4503` for `408`, `429` or a `5xx` status, and `4403` for `401` or `403` so the client
    ///   can reconnect with new credentials. `graphql-ws` gives up after `4401`, but retries
    ///   `4403`.
    ///
    /// This setting applies after `connection_ack`. Before acknowledgement, a plugin can
    /// refuse the connection in `on_websocket_connection_init` regardless of this setting.
    /// There, `end_with_graphql_error` maps `401` to `4401` and `403` to `4403`.
    ///
    /// The status rules apply when a subgraph refuses a subscription (including the WebSocket
    /// upgrade) or a plugin or coprocessor ends an operation before the plan runs. Once a
    /// query or mutation has run, a plugin changing the status or replacing the result does
    /// not trigger a retryable close. A non-JSON result closes the connection with `4500`.
    /// Subgraph failures in queries and mutations stay in the GraphQL result.
    ///
    /// The same rules apply when `on_subgraph_execute` answers subscription setup, even if
    /// the answer includes data, or when the hook replaces the subscription executor and
    /// that executor fails. A plugin's answer to a query, mutation or entity fetch does not
    /// trigger a close.
    ///
    /// If the router's own HTTP call to the coprocessor fails, connection failures, timeouts,
    /// body read failures, `408`, `429` and `5xx` give `4503`, but `401` and `403` do not give `4403`.
    ///
    /// A subgraph's close code from `4400` to `4599` is read as the status it stands for
    /// (`4403` is `403`). A subgraph going away (`1001`) gives `4503`. The router sends
    /// `1001` on graceful shutdown regardless of this setting.
    ///
    /// Failures a new connection runs into again, like a `400` or an `error` message from the
    /// subgraph, are still sent as the result. The close reason names the error code or status.
    ///
    /// The router ignores new operations after sending the close, but running queries and
    /// mutations can finish even though the client is disconnected.
    ///
    /// `graphql-ws` resets its retry count on every acknowledged connection, so a failure that
    /// keeps happening after that, like a subgraph that stays down or a `429` that keeps being
    /// returned, makes `graphql-ws` reconnect every few seconds for as long as it lasts.
    #[serde(default = "default_close_on_retryable_error")]
    pub close_on_retryable_error: bool,

    /// How long the client has to send `connection_init` and the router's
    /// `on_websocket_connection_init` hooks have to finish, counted from when the connection opens.
    ///
    /// If the client doesn't send `connection_init` in time, the router closes the connection
    /// with `4408`, as the GraphQL over WebSocket protocol requires. If the message arrived
    /// but the hooks haven't finished by the deadline, the router closes with `4504`.
    ///
    /// Defaults to 10 seconds.
    #[serde(
        default = "default_connection_init_timeout",
        deserialize_with = "deserialize_required_nonzero_duration",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub connection_init_timeout: Duration,

    /// How the router checks that connected clients are still there.
    ///
    /// The router sends a WebSocket ping frame to every client connection every `interval`, and
    /// disconnects a client that sent neither a pong nor a ping frame for longer than `timeout`.
    /// The check runs at each ping, so such a client is disconnected between `timeout` and
    /// `timeout` plus `interval` after it went silent.
    ///
    /// ```yaml
    /// websocket:
    ///   enabled: true
    ///   heartbeat:
    ///     interval: 15s
    ///     timeout: 30s
    ///     on_timeout: terminate
    /// ```
    ///
    /// `null` turns the heartbeat off: the router sends no pings and keeps silent clients
    /// connected until the connection itself fails. Leave it on unless something in front of
    /// the router already checks clients, since pings also keep load balancers from dropping
    /// idle connections.
    ///
    /// On by default: a ping every 5 seconds, and a close with `1002` after 10 seconds of
    /// silence.
    #[serde(
        default = "default_heartbeat",
        deserialize_with = "deserialize_heartbeat"
    )]
    pub heartbeat: Option<WebSocketHeartbeatConfig>,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: None,
            headers: WebSocketHeadersConfig::default(),
            permessage_deflate: false,
            close_on_retryable_error: default_close_on_retryable_error(),
            connection_init_timeout: default_connection_init_timeout(),
            heartbeat: default_heartbeat(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
pub struct WebSocketHeartbeatConfig {
    /// How often the router pings each client.
    ///
    /// Defaults to 5 seconds.
    #[serde(
        default = "default_heartbeat_interval",
        deserialize_with = "deserialize_required_nonzero_duration",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub interval: Duration,

    /// How long a client can go without sending a pong or ping frame before the router
    /// disconnects it, checked at each ping. Must be longer than `interval`.
    ///
    /// Defaults to 10 seconds.
    #[serde(
        default = "default_heartbeat_timeout",
        deserialize_with = "deserialize_required_nonzero_duration",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub timeout: Duration,

    /// How the router disconnects a client that missed the heartbeat `timeout`.
    #[serde(default)]
    pub on_timeout: WebSocketHeartbeatTimeoutAction,
}

impl Default for WebSocketHeartbeatConfig {
    fn default() -> Self {
        Self {
            interval: default_heartbeat_interval(),
            timeout: default_heartbeat_timeout(),
            on_timeout: WebSocketHeartbeatTimeoutAction::default(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WebSocketHeartbeatTimeoutAction {
    /// Sends a close frame with the `1002` (protocol error) code. This is the default.
    ///
    /// Some clients treat `1002` as fatal and stop reconnecting, `graphql-ws` among them.
    #[default]
    Close,
    /// Drops the connection without a close frame, the way RFC 6455 fails a connection.
    ///
    /// The client sees an abnormal closure (`1006`), which clients like `graphql-ws` reconnect
    /// after. A client that stopped answering pings is often not reading at all, so it wouldn't
    /// see a close frame anyway.
    Terminate,
}

/// How long a client has to send `connection_init`, unless `connection_init_timeout` sets
/// another.
pub const DEFAULT_CONNECTION_INIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the router pings each client, unless `heartbeat.interval` sets another.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// How long a client can stay silent, unless `heartbeat.timeout` sets another.
pub const DEFAULT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);

// use the same retry policy whether the field or the whole websocket block is omitted
fn default_close_on_retryable_error() -> bool {
    true
}

fn default_connection_init_timeout() -> Duration {
    DEFAULT_CONNECTION_INIT_TIMEOUT
}

fn default_heartbeat() -> Option<WebSocketHeartbeatConfig> {
    Some(WebSocketHeartbeatConfig::default())
}

fn default_heartbeat_interval() -> Duration {
    DEFAULT_HEARTBEAT_INTERVAL
}

fn default_heartbeat_timeout() -> Duration {
    DEFAULT_HEARTBEAT_TIMEOUT
}

/// A duration that can't be left out with `null` and refuses `0s`, which would ping nonstop or
/// disconnect right away.
fn deserialize_required_nonzero_duration<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: de::Deserializer<'de>,
{
    traffic_shaping::deserialize_nonzero_duration(deserializer)?
        .ok_or_else(|| de::Error::custom("must be a duration, not null"))
}

/// `null` turns the heartbeat off. A timeout that isn't longer than the interval would
/// disconnect every client at the first ping.
fn deserialize_heartbeat<'de, D>(
    deserializer: D,
) -> Result<Option<WebSocketHeartbeatConfig>, D::Error>
where
    D: de::Deserializer<'de>,
{
    let heartbeat = Option::<WebSocketHeartbeatConfig>::deserialize(deserializer)?;
    if heartbeat.is_some_and(|heartbeat| heartbeat.timeout <= heartbeat.interval) {
        return Err(de::Error::custom(
            "heartbeat timeout must be longer than the heartbeat interval",
        ));
    }
    Ok(heartbeat)
}

#[derive(Default, Deserialize, Serialize, JsonSchema, Debug)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum WebSocketHeadersSource {
    /// Do not accept headers sent by the client, neither from the connection init payload
    /// nor from the operation extensions.
    ///
    /// Headers listed in `upgrade` are still taken from the upgrade request.
    None,
    /// Accept headers from the connection init payload. This is the default.
    ///
    /// For example, if the client sends a connection init message like:
    ///
    /// ```json
    /// {
    ///   "type": "connection_init",
    ///   "payload": {
    ///     "Authorization": "Bearer abc123"
    ///   }
    /// }
    /// ```
    ///
    /// The headers will be extracted and considered for the WebSocket connection to the subgraph
    /// respecting the header propagation rules as well as validating against any
    /// JWT rules defined in the configuration.
    ///
    /// Note that there is no `headers` field in the payload, so all fields in the payload
    /// will be treated as headers when this option is enabled.
    #[default]
    Connection,
    /// Accept headers from the `headers` field from the GraphQL operation extensions.
    ///
    /// For example, if the connected client sends a GraphQL operation like:
    ///
    /// ```json
    /// {
    ///   "query": "{ topProducts { name } }",
    ///   "extensions": {
    ///     "headers": {
    ///       "Authorization": "Bearer abc123"
    ///     }
    ///   }
    /// }
    /// ```
    ///
    /// The headers will be extracted and considered for the subgraph respecting the header
    /// propagation rules as well as validating against any JWT rules defined in the configuration.
    Operation,
    /// Accept headers from both the connection init payload and the operation extensions.
    ///
    /// Headers from the operation extensions will take precedence over those from the connection init
    /// payload when both are provided.
    Both,
}

#[derive(Default, Deserialize, Serialize, JsonSchema, Debug)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct WebSocketHeadersConfig {
    /// The source(s) from which to accept headers for WebSocket connections.
    // defaulted so configs setting only `upgrade` or `persist` still load with `connection`
    #[serde(default)]
    pub source: WebSocketHeadersSource,
    /// Whether to persist merged headers for the duration of the WebSocket connection
    /// when using the `both` source (headers are accepted from multiple sources).
    ///
    /// Only has effect when `source` is set to `both`.
    ///
    /// This is useful when dealing with authentication using tokens that expire, where the
    /// initial connection might use one token, but subsequent operations might need to
    /// provide updated tokens in the operation extensions and then use that for further authentication.
    ///
    /// For example:
    ///
    /// 1. Client connects with connection init payload containing an Authorization header with a token.
    /// 2. Client sends a subscription operation with an updated Authorization header in the operation extensions.
    /// 3. If `persist` is enabled, the updated Authorization header will be stored and used for subsequent operations.
    #[serde(default)]
    pub persist: bool,
    /// Names of headers taken from the HTTP upgrade request that opened the WebSocket
    /// connection and added to the headers of every operation on that connection.
    ///
    /// The upgrade request is a regular HTTP request, so its headers can be set by trusted
    /// infrastructure, like the `X-Real-IP` header set by a reverse proxy. The listed headers are
    /// taken only from the upgrade request: values with the same name sent by the client in the
    /// connection init payload or in the operation extensions are discarded, regardless of the
    /// `source` setting. A listed header that is missing from the upgrade request is therefore
    /// missing from the operation too.
    ///
    /// The headers are visible to the per-operation stages (plugins, coprocessor stages, JWT
    /// authentication, expressions) and respect the header propagation rules, just like the
    /// headers of a regular HTTP request.
    ///
    /// For example:
    ///
    /// ```yaml
    /// websocket:
    ///   enabled: true
    ///   headers:
    ///     upgrade:
    ///       - x-real-ip
    /// ```
    #[serde(default)]
    pub upgrade: Vec<HttpHeaderName>,
}

impl WebSocketHeadersConfig {
    pub fn accepts_connection_headers(&self) -> bool {
        matches!(
            self.source,
            WebSocketHeadersSource::Connection | WebSocketHeadersSource::Both
        )
    }
    pub fn accepts_operation_headers(&self) -> bool {
        matches!(
            self.source,
            WebSocketHeadersSource::Operation | WebSocketHeadersSource::Both
        )
    }
}
