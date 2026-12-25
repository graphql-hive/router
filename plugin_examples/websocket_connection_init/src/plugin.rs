use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

use hive_router::{
    async_trait,
    executor::executors::common::ConnectionFingerprint,
    http::StatusCode,
    plugins::{
        hooks::{
            on_graphql_params::{OnGraphQLParamsStartHookPayload, OnGraphQLParamsStartHookResult},
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            on_subgraph_execute::{
                OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
            },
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
    /// The user each token authenticates.
    tokens: HashMap<String, User>,
}

#[derive(Clone, Deserialize, Hash)]
struct User {
    id: u64,
    scopes: Vec<String>,
}

fn hash_of(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Authenticates WebSocket connections from the token in their `connection_init` payload,
/// before the router acknowledges them. A connection without a token is closed with `4401`,
/// one with an unknown token with `4403`.
pub struct WebSocketTokenAuthPlugin {
    tokens: HashMap<String, User>,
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
        payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
    ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
        // the hook can read the token even with websocket.headers.source set to none
        let token = payload
            .connection_init_payload
            .and_then(|init| init.fields.get(TOKEN_FIELD));
        let Some(token) = token.and_then(|token| token.as_str()) else {
            // 4401: `graphql-ws` clients don't reconnect without credentials
            return payload.end_with_graphql_error(
                GraphQLError::from_message_and_code("Missing token", "UNAUTHENTICATED"),
                StatusCode::UNAUTHORIZED,
            );
        };
        let Some(user) = self.tokens.get(token) else {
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
                .set_authenticated(user.scopes.iter().cloned());
        });
        if let Err(err) = written {
            tracing::error!(error = ?err, "failed to write the request context");
            return payload.end_with_graphql_error(
                GraphQLError::from_message_and_code("Internal error", "INTERNAL_ERROR"),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }

        // every operation on this connection needs the same user
        payload.context.insert(user.clone());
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

    async fn on_graphql_params<'exec>(
        &'exec self,
        payload: OnGraphQLParamsStartHookPayload<'exec>,
    ) -> OnGraphQLParamsStartHookResult<'exec> {
        // hash both id and scopes, then release the context read before writing the partition
        let partition = payload
            .context
            .get_ref::<User>()
            .map(|user| hash_of(&*user));
        if let Some(partition) = partition {
            payload.add_inbound_dedupe_partition(partition);
        }
        payload.proceed()
    }

    async fn on_subgraph_execute<'exec>(
        &'exec self,
        mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
    ) -> OnSubgraphExecuteStartHookResult<'exec> {
        // the same header applies to query fetches and subscription setup
        if let Some(user) = payload.context.get_ref::<User>() {
            let request = &mut payload.execution_request;
            request.headers.insert("x-user-id", user.id.into());
            // a reused websocket to the subgraph keeps the headers it was opened with, so
            // each user needs their own
            request.connection_fingerprint = request.connection_fingerprint.map(|fingerprint| {
                ConnectionFingerprint::from_hash(hash_of((fingerprint, user.id)))
            });
        }
        payload.proceed()
    }
}
