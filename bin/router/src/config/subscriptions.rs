use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::time::Duration;

use crate::config::primitives::absolute_path::AbsolutePath;
use crate::config::primitives::value_or_expression::ValueOrExpression;

/// Selects the transport for a named subscription event provider.
///
/// A subgraph whose subscription fields use `@eventStream` is an event subgraph. It has no
/// server behind it, but the router treats it as a regular, synthetic subgraph: it is planned,
/// buffered and deduplicated (unless it reads `$context`) like any other, plugins see its
/// subscription setup, and the `subscriptions` buffer settings and the `traffic_shaping` timeout
/// and circuit breaker for its subgraph name apply to it. It never uses `subscriptions.callback`
/// or `subscriptions.websocket`, because the provider is its transport.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum EventProviderConfig {
    /// Uses a provider registered by an enabled router plugin.
    #[non_exhaustive]
    Plugin {
        /// The name of the plugin that registers this provider during initialization.
        plugin: String,
    },
}

/// Determines which event to discard when a subgraph subscription buffer is full.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubgraphBufferOverflow {
    /// Discard the incoming event and keep the queued events.
    #[default]
    DropNewest,
    /// Discard the oldest queued event and keep the incoming event.
    DropOldest,
}

/// Subscription settings.
///
/// Event subgraphs, whose subscription fields use `@eventStream`, are synthetic subgraphs.
/// `enabled`, `broadcast_capacity`, `subgraph_buffer_capacity` and `subgraph_buffer_overflow`
/// apply to them like to any other subgraph. `callback` and `websocket` don't, because their
/// event provider is the transport.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SubscriptionsConfig {
    /// Enables/disables subscriptions. By default, the subscriptions are disabled.
    ///
    /// You can override this setting by setting the `SUBSCRIPTIONS_ENABLED` environment variable to `true` or `false`.
    #[serde(default)]
    pub enabled: bool,
    /// The capacity of the broadcast channel used to fan out subscription events to all active listeners.
    ///
    /// Each active subscription has its own broadcast channel. This value controls how many events
    /// can be buffered in that channel before slow consumers start lagging. If a consumer falls too
    /// far behind and the buffer is full, it will skip the missed messages and continue from the
    /// oldest event still available in the broadcast channel.
    ///
    /// Subscription events are typically low-frequency, so the default of 32 is sufficient for most
    /// use cases. Increase this value if you expect bursts of events or have slow consumers that
    /// need more headroom to catch up.
    ///
    /// Defaults to 32.
    #[serde(default = "default_broadcast_capacity")]
    pub broadcast_capacity: usize,
    /// The capacity of the per-subscription buffer between a subgraph and the router's
    /// processing pipeline.
    ///
    /// Each subscription has one buffer, whether it uses HTTP streaming, WebSocket, HTTP
    /// callbacks or an event subgraph. The router processes one event at a time. While it
    /// fetches entities for that event, new events wait in this buffer. Event subgraphs
    /// buffer messages before decoding them.
    ///
    /// A larger capacity absorbs longer bursts at the cost of memory and potentially staler
    /// events. A smaller capacity drops events sooner. When the buffer fills, the router
    /// applies `subgraph_buffer_overflow` without stopping the subscription.
    ///
    /// Defaults to 1024.
    #[serde(
        default = "default_subgraph_buffer_capacity",
        deserialize_with = "deserialize_capacity"
    )]
    #[schemars(with = "NonZeroUsize")]
    pub subgraph_buffer_capacity: usize,
    /// Determines which event to drop when the subgraph buffer is full.
    ///
    /// - `drop_newest` (default) discards the incoming event and keeps the queued events.
    /// - `drop_oldest` discards the oldest queued event to make room for the incoming event.
    ///
    /// For latest-only delivery of snapshots, use `drop_oldest` with `subgraph_buffer_capacity: 1`.
    /// This keeps only the latest pending event without cancelling any entity fetch in progress.
    /// For event subgraphs, the latest message across all channels of the subscription wins,
    /// not the latest message per channel.
    ///
    /// After processing, the router broadcasts results to clients. A slow client can still miss
    /// older results if it falls behind the separate buffer controlled by `broadcast_capacity`.
    #[serde(default)]
    pub subgraph_buffer_overflow: SubgraphBufferOverflow,
    /// Configuration for subgraphs using the HTTP Callback protocol.
    /// Event subgraphs ignore it, their event provider is the transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<CallbackConfig>,
    /// Configuration for subgraphs using WebSocket protocol.
    /// Event subgraphs ignore it, their event provider is the transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket: Option<WebSocketConfig>,
}

impl Default for SubscriptionsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            broadcast_capacity: default_broadcast_capacity(),
            subgraph_buffer_capacity: default_subgraph_buffer_capacity(),
            subgraph_buffer_overflow: Default::default(),
            callback: None,
            websocket: None,
        }
    }
}

/// Configuration for the HTTP Callback subscription mode.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CallbackConfig {
    /// The public URL that subgraphs will use to send callback messages to this router.
    ///
    /// Your public_url must match the server address combined with the router's path.
    /// Meaning, if your server is `http://localhost:4000` and the path is `/callback`,
    /// your `public_url` should be `http://localhost:4000/callback`.
    ///
    /// Can be a static URL string or a VRL expression. Expressions are useful for
    /// service discovery in horizontally scaled deployments where the URL can be
    /// read from an environment variable:
    ///
    /// ```yaml
    /// public_url:
    ///   expression: 'env("ROUTER_PUBLIC_URL")'
    /// ```
    pub public_url: ValueOrExpression<String>,
    /// The path of the router's callback endpoint.
    /// Must be an absolute path starting with `/`. Defaults to `/callback`.
    #[serde(default = "default_callback_path")]
    pub path: AbsolutePath,
    /// The interval at which the subgraph must send heartbeat messages.
    /// If set to 0, heartbeats are disabled. Defaults to 5 seconds.
    #[serde(
        default = "default_heartbeat_interval",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub heartbeat_interval: Duration,
    /// The IP address and port the router will listen on for subscription callbacks.
    /// When set, the router will start a dedicated HTTP server bound to this address
    /// for receiving callback messages from subgraphs, separate from the main GraphQL server.
    /// When not set, the callback handler is registered on the main server.
    ///
    /// Example: `0.0.0.0:4001`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<SocketAddr>,
    /// The list of subgraph names that use the HTTP callback protocol.
    #[serde(default)]
    pub subgraphs: HashSet<String>,
}

fn default_broadcast_capacity() -> usize {
    32
}

fn default_subgraph_buffer_capacity() -> usize {
    1024
}

fn deserialize_capacity<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<usize, D::Error> {
    NonZeroUsize::deserialize(deserializer).map(NonZeroUsize::get)
}

fn default_callback_path() -> AbsolutePath {
    AbsolutePath::try_from("/callback").expect("default callback path is valid")
}

fn default_heartbeat_interval() -> Duration {
    Duration::from_secs(5)
}

/// Configuration for the WebSocket subscription mode.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Default)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct WebSocketConfig {
    /// The default configuration that will be applied to all subgraphs using
    /// WebSocket protocol, unless overridden by a specific subgraph configuration.
    ///
    /// When specified, all subgraphs (not claimed by `callback`) will use the WebSocket protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all: Option<WebSocketSubgraphConfig>,
    /// Optional per-subgraph configurations that will override the default configuration for specific subgraphs.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub subgraphs: HashMap<String, WebSocketSubgraphConfig>,
}

/// WebSocket configuration for a specific subgraph or the default for all subgraphs.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Default)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct WebSocketSubgraphConfig {
    /// Determines the URL path to use for the subscription endpoint:
    ///
    /// - For WebSocket connections, the URL will be `ws://<subgraph-url><path>`.
    /// - If `path` is not set, the default subgraph URL is used, with the scheme adjusted to `ws`
    ///   for WebSocket connections where applicable.
    ///
    /// Note to always provide the absolute path starting with a `/`, e.g., `/ws`.
    ///
    /// For example, if the subgraph URL is `http://example.com/graphql` and the path is set to `/ws`,
    /// the resulting WebSocket URL will be `ws://example.com/ws`.
    #[serde(default)]
    pub path: Option<AbsolutePath>,
}

/// Buffer settings shared by all subgraph subscription transports.
#[derive(Clone, Copy)]
pub struct SubgraphBufferConfig {
    pub capacity: usize,
    pub overflow: SubgraphBufferOverflow,
}

/// Subscription settings used by subgraph executors for one supergraph.
#[derive(Clone)]
#[non_exhaustive]
pub struct SupergraphSubscriptionsConfig {
    pub callback_subgraphs: HashSet<String>,
    pub websocket: Option<WebSocketConfig>,
    pub subgraph_buffer: SubgraphBufferConfig,
}

impl Default for SupergraphSubscriptionsConfig {
    fn default() -> Self {
        Self::from(&SubscriptionsConfig::default())
    }
}

impl From<&SubscriptionsConfig> for SupergraphSubscriptionsConfig {
    fn from(config: &SubscriptionsConfig) -> Self {
        Self {
            callback_subgraphs: config
                .callback
                .as_ref()
                .map(|callback| callback.subgraphs.clone())
                .unwrap_or_default(),
            websocket: config.websocket.clone(),
            subgraph_buffer: SubgraphBufferConfig {
                capacity: config.subgraph_buffer_capacity,
                overflow: config.subgraph_buffer_overflow,
            },
        }
    }
}

impl SupergraphSubscriptionsConfig {
    /// Returns the subscription protocol for the given subgraph.
    pub fn get_protocol_for_subgraph(&self, subgraph_name: &str) -> SubscriptionProtocol {
        if self.callback_subgraphs.contains(subgraph_name) {
            return SubscriptionProtocol::HTTPCallback;
        }
        if let Some(ref websocket) = self.websocket {
            if websocket.all.is_some() || websocket.subgraphs.contains_key(subgraph_name) {
                return SubscriptionProtocol::WebSocket;
            }
        }
        SubscriptionProtocol::HTTP
    }

    /// Returns the WebSocket path for the given subgraph, if configured.
    pub fn get_websocket_path(&self, subgraph_name: &str) -> Option<&str> {
        self.websocket.as_ref().and_then(|ws| {
            ws.subgraphs
                .get(subgraph_name)
                .and_then(|s| s.path.as_ref().map(|p| p.as_str()))
                .or_else(|| {
                    ws.all
                        .as_ref()
                        .and_then(|a| a.path.as_ref().map(|p| p.as_str()))
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subgraph_buffer_capacity_must_be_positive() {
        assert!(
            serde_json::from_str::<SubscriptionsConfig>(r#"{"subgraph_buffer_capacity":0}"#)
                .is_err()
        );
        let config: SubscriptionsConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.subgraph_buffer_capacity, 1024);
        assert_eq!(
            config.subgraph_buffer_capacity,
            SubscriptionsConfig::default().subgraph_buffer_capacity
        );
    }

    #[test]
    fn subgraph_buffer_overflow_defaults_to_drop_newest() {
        let config: SubscriptionsConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(
            config.subgraph_buffer_overflow,
            SubgraphBufferOverflow::DropNewest
        );
        let config: SubscriptionsConfig = serde_json::from_str(
            r#"{"subgraph_buffer_capacity":1,"subgraph_buffer_overflow":"drop_oldest"}"#,
        )
        .unwrap();
        let buffer = SupergraphSubscriptionsConfig::from(&config).subgraph_buffer;
        assert_eq!(buffer.capacity, 1);
        assert_eq!(buffer.overflow, SubgraphBufferOverflow::DropOldest);
    }

    #[test]
    fn callback_path_must_be_absolute() {
        let err = serde_json::from_str::<CallbackConfig>(
            r#"{"public_url": "http://localhost:4000/callback", "path": "callback"}"#,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("path must be absolute (start with /)"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn callback_path_absolute_is_accepted() {
        let config = serde_json::from_str::<CallbackConfig>(
            r#"{"public_url": "http://localhost:4000/callback", "path": "/callback"}"#,
        )
        .unwrap();
        assert_eq!(config.path.as_str(), "/callback");
    }

    #[test]
    fn callback_path_defaults_to_absolute() {
        let config = serde_json::from_str::<CallbackConfig>(
            r#"{"public_url": "http://localhost:4000/callback"}"#,
        )
        .unwrap();
        assert_eq!(config.path.as_str(), "/callback");
    }
}

/// The selected protocol for the subscriptions towards subgraphs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubscriptionProtocol {
    /// Uses any HTTP streaming protocol that the subgraph accepts. Supported protocols are:
    /// - Server-Sent Events (SSE). Respecting only the "distinct connection mode" of the GraphQL over SSE specification. See: https://github.com/graphql/graphql-over-http/blob/main/rfcs/GraphQLOverSSE.md#distinct-connections-mode.
    /// - Apollo Multipart HTTP. Implements the Apollo's Multipart HTTP specification. See: https://www.apollographql.com/docs/graphos/routing/operations/subscriptions/multipart-protocol.
    /// - GraphQL Incremental Delivery. Implements the official GraphQL Incremental Delivery specification. See: https://github.com/graphql/graphql-over-http/blob/main/rfcs/IncrementalDelivery.md.
    #[default]
    HTTP,
    /// Uses GraphQL over WebSocket (graphql-transport-ws subprotocol).
    WebSocket,
    /// Uses the HTTP Callback protocol for subscriptions.
    /// See: https://www.apollographql.com/docs/graphos/routing/operations/subscriptions/callback-protocol
    HTTPCallback,
}
