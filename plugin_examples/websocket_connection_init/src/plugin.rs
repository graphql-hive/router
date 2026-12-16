use hive_router::{
    async_trait,
    plugins::{
        hooks::{
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            on_websocket_connection_init::{
                OnWebSocketConnectionInitHookPayload, OnWebSocketConnectionInitHookResult,
            },
        },
        plugin_trait::RouterPlugin,
    },
    sonic_rs::JsonValueTrait,
    tracing,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct RequireConnectionInitFieldConfig {
    /// The field every `connection_init` payload must have, as a non-empty string.
    pub required_field: String,
}

/// Closes WebSocket connections whose `connection_init` payload lacks a field, before the router
/// acknowledges them.
pub struct RequireConnectionInitFieldPlugin {
    required_field: String,
}

#[async_trait]
impl RouterPlugin for RequireConnectionInitFieldPlugin {
    type Config = RequireConnectionInitFieldConfig;

    fn plugin_name() -> &'static str {
        "websocket_connection_init"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        let config = payload.config()?;
        payload.initialize_plugin(Self {
            required_field: config.required_field,
        })
    }

    async fn on_websocket_connection_init<'exec>(
        &'exec self,
        payload: &mut OnWebSocketConnectionInitHookPayload<'exec>,
    ) -> OnWebSocketConnectionInitHookResult {
        let has_field = payload
            .connection_init_payload
            .as_ref()
            .and_then(|init| init.fields.get(&self.required_field))
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.is_empty());

        if !has_field {
            tracing::warn!(
                field = %self.required_field,
                "closing a websocket connection without the required connection_init field"
            );
            // the client never gets a `connection_ack`
            return OnWebSocketConnectionInitHookResult::close(4403, "Forbidden");
        }

        OnWebSocketConnectionInitHookResult::Proceed
    }
}
