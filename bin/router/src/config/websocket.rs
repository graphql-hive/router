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

    /// How long a client has to send `connection_init` after the WebSocket connection opens.
    ///
    /// A client that doesn't send it in time is disconnected with the `4408` close code, as the
    /// GraphQL over WebSocket protocol requires.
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
            connection_init_timeout: default_connection_init_timeout(),
            heartbeat: default_heartbeat(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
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
#[non_exhaustive]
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{WebSocketConfig, WebSocketHeartbeatConfig, WebSocketHeartbeatTimeoutAction};

    fn heartbeat(config: &WebSocketConfig) -> WebSocketHeartbeatConfig {
        config.heartbeat.expect("the heartbeat is on")
    }

    fn parse_error(json: &str) -> String {
        serde_json::from_str::<WebSocketConfig>(json)
            .expect_err(json)
            .to_string()
    }

    #[test]
    fn timers_default_to_the_previous_hardcoded_values() {
        let config: WebSocketConfig = serde_json::from_str("{}").unwrap();

        assert_eq!(config.connection_init_timeout, Duration::from_secs(10));
        assert_eq!(heartbeat(&config), WebSocketHeartbeatConfig::default());
        assert_eq!(heartbeat(&config).interval, Duration::from_secs(5));
        assert_eq!(heartbeat(&config).timeout, Duration::from_secs(10));
        assert_eq!(
            heartbeat(&config).on_timeout,
            WebSocketHeartbeatTimeoutAction::Close
        );
    }

    /// The embedded router and `HiveRouterConfig::default()` build the config through `Default`,
    /// the config file through serde. Both must give the same timers.
    #[test]
    fn default_impl_matches_serde_defaults() {
        let from_serde: WebSocketConfig = serde_json::from_str("{}").unwrap();
        let from_default = WebSocketConfig::default();

        assert_eq!(
            from_default.connection_init_timeout,
            from_serde.connection_init_timeout
        );
        assert_eq!(from_default.heartbeat, from_serde.heartbeat);
        assert_eq!(
            serde_json::to_value(&from_default).unwrap(),
            serde_json::to_value(&from_serde).unwrap()
        );
    }

    #[test]
    fn timers_accept_human_readable_durations() {
        let config: WebSocketConfig = serde_json::from_str(
            r#"{
                "connection_init_timeout": "3s",
                "heartbeat": { "interval": "12s", "timeout": "500ms 23s", "on_timeout": "terminate" }
            }"#,
        )
        .unwrap();

        assert_eq!(config.connection_init_timeout, Duration::from_secs(3));
        assert_eq!(heartbeat(&config).interval, Duration::from_secs(12));
        assert_eq!(heartbeat(&config).timeout, Duration::from_millis(23_500));
        assert_eq!(
            heartbeat(&config).on_timeout,
            WebSocketHeartbeatTimeoutAction::Terminate
        );

        let config: WebSocketConfig =
            serde_json::from_str(r#"{ "heartbeat": { "on_timeout": "close" } }"#).unwrap();
        assert_eq!(
            heartbeat(&config).on_timeout,
            WebSocketHeartbeatTimeoutAction::Close
        );
    }

    #[test]
    fn huge_durations_parse_or_fail_cleanly() {
        let config: WebSocketConfig = serde_json::from_str(
            r#"{ "connection_init_timeout": "1000years", "heartbeat": { "timeout": "1000years" } }"#,
        )
        .unwrap();
        assert!(config.connection_init_timeout > Duration::from_secs(31_000_000_000));

        let err = parse_error(r#"{ "connection_init_timeout": "99999999999999999999years" }"#);
        assert!(err.contains("expected a duration"), "{err}");
    }

    #[test]
    fn a_partial_heartbeat_keeps_the_other_defaults() {
        let config: WebSocketConfig =
            serde_json::from_str(r#"{ "heartbeat": { "timeout": "1m" } }"#).unwrap();

        assert_eq!(heartbeat(&config).interval, Duration::from_secs(5));
        assert_eq!(heartbeat(&config).timeout, Duration::from_secs(60));
    }

    #[test]
    fn null_turns_the_heartbeat_off() {
        let config: WebSocketConfig = serde_json::from_str(r#"{ "heartbeat": null }"#).unwrap();
        assert_eq!(config.heartbeat, None);

        let json = serde_json::to_value(&config).unwrap();
        assert!(json["heartbeat"].is_null(), "{json}");
        let round_trip: WebSocketConfig = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip.heartbeat, None);
    }

    #[test]
    fn timers_refuse_zero() {
        for json in [
            r#"{ "connection_init_timeout": "0s" }"#,
            r#"{ "heartbeat": { "interval": "0s" } }"#,
            r#"{ "heartbeat": { "timeout": "0s" } }"#,
        ] {
            let err = parse_error(json);
            assert!(err.contains("must be more than 0s"), "{json}: {err}");
        }
    }

    #[test]
    fn timers_refuse_null() {
        for json in [
            r#"{ "connection_init_timeout": null }"#,
            r#"{ "heartbeat": { "interval": null } }"#,
        ] {
            let err = parse_error(json);
            assert!(
                err.contains("must be a duration, not null"),
                "{json}: {err}"
            );
        }
    }

    #[test]
    fn heartbeat_timeout_must_be_longer_than_the_interval() {
        for json in [
            r#"{ "heartbeat": { "interval": "10s" } }"#,
            r#"{ "heartbeat": { "interval": "5s", "timeout": "4s" } }"#,
        ] {
            let err = parse_error(json);
            assert!(
                err.contains("heartbeat timeout must be longer than the heartbeat interval"),
                "{json}: {err}"
            );
        }
    }

    #[test]
    fn heartbeat_refuses_unknown_on_timeout_and_keys() {
        let err = parse_error(r#"{ "heartbeat": { "on_timeout": "kill" } }"#);
        assert!(err.contains("unknown variant `kill`"), "{err}");

        let err = parse_error(r#"{ "heartbeat": { "intervall": "1s" } }"#);
        assert!(err.contains("unknown field `intervall`"), "{err}");
    }

    #[test]
    fn timers_serialize_back_to_duration_strings() {
        let config: WebSocketConfig = serde_json::from_str("{}").unwrap();
        let json = serde_json::to_value(&config).unwrap();

        assert_eq!(json["connection_init_timeout"], "10s");
        assert_eq!(json["heartbeat"]["interval"], "5s");
        assert_eq!(json["heartbeat"]["timeout"], "10s");
        assert_eq!(json["heartbeat"]["on_timeout"], "close");
    }
}
