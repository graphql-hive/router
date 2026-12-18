use std::collections::{HashMap, HashSet};
use std::time::Instant;

use hive_router::{
    async_trait,
    http::StatusCode,
    plugins::{
        hooks::{
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            on_websocket_connection_init::{
                CloseFrame, OnWebSocketConnectionInitStartHookPayload,
                OnWebSocketConnectionInitStartHookResult,
            },
        },
        plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload},
    },
    sonic_rs::JsonValueTrait,
    tracing, GraphQLError,
};
use serde::Deserialize;

/// The field of the `connection_init` payload that carries the token.
const TOKEN_FIELD: &str = "token";

#[derive(Deserialize)]
pub struct WebSocketTokenAuthConfig {
    /// The scopes of each token a client can send.
    pub tokens: HashMap<String, HashSet<String>>,
}

/// Authenticates WebSocket connections from the token in their `connection_init` payload,
/// before the router acknowledges them. A connection without a token is closed with `4401`,
/// one with an unknown token with `4403`.
pub struct WebSocketTokenAuthPlugin {
    tokens: HashMap<String, HashSet<String>>,
}

#[async_trait]
impl RouterPlugin for WebSocketTokenAuthPlugin {
    type Config = WebSocketTokenAuthConfig;

    fn plugin_name() -> &'static str {
        "websocket_token_auth"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        let config = payload.config()?;
        payload.initialize_plugin(Self {
            tokens: config.tokens,
        })
    }

    async fn on_websocket_connection_init<'exec>(
        &'exec self,
        mut payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
    ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
        // removed from the payload, so the router doesn't send it to subgraphs as a header
        let token = payload
            .connection_init_payload
            .as_mut()
            .and_then(|init| init.fields.remove(TOKEN_FIELD));
        let Some(token) = token.as_ref().and_then(|token| token.as_str()) else {
            // 4401: `graphql-ws` clients don't reconnect without credentials
            return payload.end_with_graphql_error(
                GraphQLError::from_message_and_code("Missing token", "UNAUTHENTICATED"),
                StatusCode::UNAUTHORIZED,
            );
        };
        let Some(scopes) = self.tokens.get(token) else {
            // 4403 "Unknown token": `graphql-ws` clients retry, with a growing delay
            return payload.end_with_graphql_error(
                GraphQLError::from_message_and_code("Unknown token", "FORBIDDEN"),
                StatusCode::FORBIDDEN,
            );
        };

        // `@authenticated` and `@requiresScopes` are checked against this, for every
        // operation of the connection
        let written = payload.request_context.write().map(|mut write| {
            write
                .authentication()
                .set_authenticated(scopes.iter().cloned());
        });
        if let Err(err) = written {
            tracing::error!(error = ?err, "failed to write the request context");
            return payload.end_with_graphql_error(
                GraphQLError::from_message_and_code("Internal error", "INTERNAL_ERROR"),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }

        let opened = Instant::now();
        payload.on_end(move |end| {
            tracing::info!(
                acknowledged = end.acknowledged,
                code = end.close.as_ref().map(CloseFrame::code),
                duration = ?opened.elapsed(),
                "authenticated websocket connection closed"
            );
            end.proceed()
        })
    }
}
