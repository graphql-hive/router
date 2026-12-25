use std::sync::Arc;

use ntex::http::HeaderMap;

pub use crate::executor::executors::graphql_transport_ws::{CloseCode, CloseFrame};
use crate::executor::{
    executors::graphql_transport_ws::ConnectionInitPayload,
    plugin_context::{PluginContext, RouterHttpRequest},
    plugin_trait::{
        EndHookPayload, EndHookResult, FromGraphQLErrorToResponse, StartHookPayload,
        StartHookResult,
    },
    request_context::RequestContextPluginApi,
    response::graphql_error::GraphQLError,
};

type RequestContextApi = RequestContextPluginApi<super::OnWebSocketConnectionInit>;

/// Runs once per WebSocket connection, when the client sends `connection_init` and before the
/// router acknowledges it with `connection_ack`.
///
/// Plugins run in order on the same payload. `proceed()` lets the connection through to the
/// next plugin, and the router acknowledges it once every plugin proceeded. Ending the hook
/// closes the connection with a [`CloseCode`] instead, without a `connection_ack`, and the
/// remaining plugins don't run:
///
/// - `end_with_response(close)` closes with that code, for example
///   `CloseCode::Custom(CloseFrame::new(4429, "Too many connections").expect("a sendable close code"))`.
/// - `end_with_graphql_error(error, status)` maps the HTTP status to a close code: `401` closes
///   with `4401` "Unauthorized", `403` with `4403` and the error message, any other `4xx` or
///   `5xx` status with `4000` plus the status and the error message, and anything else with
///   `4500` and the error message.
///
/// These closes happen before acknowledgement, regardless of `websocket.close_on_retryable_error`.
/// After acknowledgement, that option makes a `401` or `403` refusal during subscription
/// setup close the connection with `4403` so the client can retry with new credentials.
///
/// Inbound deduplication compares the operation and selected headers, not plugin authentication,
/// so clients with different scopes can share a response. If you set authentication, call
/// `add_inbound_dedupe_partition` in `on_graphql_params` with a hash of what makes responses
/// differ, such as the user's ID or scopes.
///
/// By default, `graphql-ws` retries `4403`, `4408`, `4504` and `1013` with randomized exponential
/// backoff, up to five retries. It treats `4400`, `4401`, `4429` and `4500` as fatal. Receiving
/// `connection_ack` resets its retry count.
///
/// The hook has until `websocket.connection_init_timeout`, counted from when the connection
/// opened, to finish. Otherwise the router drops the hook's future and closes the connection with
/// `4504` "Connection acknowledgement timeout", which `graphql-ws` retries. `4408` stays the
/// code for a client that didn't send `connection_init` in time. The router also drops the
/// future when the client disconnects while the hook runs, so code after an `await` might never
/// run: release what the hook holds in a `Drop` implementation or an `on_end` callback.
///
/// `on_end` callbacks run once the connection is closed, however it ends, in the reverse order
/// of the plugins that registered them. They also run when a later plugin closes the
/// connection, when the hook times out or when the client disconnects before the
/// acknowledgement. A close an `on_end` callback ends with is ignored, since the connection is
/// already gone.
///
/// Example:
/// ```
/// async fn on_websocket_connection_init<'exec>(
///     &'exec self,
///     payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
/// ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
///     let token = payload
///         .connection_init_payload
///         .and_then(|init| init.fields.get("token"));
///     let Some(scopes) = self.scopes_for(token) else {
///         return payload.end_with_graphql_error(
///             GraphQLError::from_message_and_code("Forbidden", "FORBIDDEN"),
///             StatusCode::FORBIDDEN, // closes with 4403 "Forbidden"
///         );
///     };
///     let written = payload.request_context.write().map(|mut write| {
///         write.authentication().set_authenticated(scopes);
///     });
///     if written.is_err() {
///         return payload.end_with_response(CloseCode::InternalServerError(None));
///     }
///     payload.on_end(|end| {
///         tracing::info!(acknowledged = end.acknowledged, code = ?end.close.as_ref().map(CloseFrame::code));
///         end.proceed()
///     })
/// }
/// ```
pub struct OnWebSocketConnectionInitStartHookPayload<'exec> {
    /// The HTTP request that upgraded the connection to a WebSocket.
    ///
    /// Example:
    /// ```
    ///  let origin = payload.router_http_request.headers.get("origin");
    /// ```
    pub router_http_request: &'exec RouterHttpRequest<'exec>,
    /// Operations on this connection can use `get_ref` to read entries inserted here or in
    /// `on_http_request` for the upgrade request. Treat these entries as read-only connection
    /// state.
    ///
    /// [Learn more about the context data sharing in the docs](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#context-data-sharing)
    pub context: &'exec PluginContext,
    /// Every operation on this connection sees the authentication state set here for
    /// `@authenticated` and `@requiresScopes`. The JWT module's `require_authentication` still
    /// applies to each operation.
    pub request_context: RequestContextApi,
    /// The read-only `payload` the client sent in `connection_init`, or `None` if it sent none.
    /// Its fields become operation headers according to `websocket.headers`. To change what
    /// subgraphs receive, store data in the plugin context here and read it in
    /// `on_subgraph_execute` to set the subgraph request headers.
    pub connection_init_payload: Option<&'exec ConnectionInitPayload>,
    /// Sent to the client as the `payload` of `connection_ack` when set. The router sends
    /// `{"type":"connection_ack"}` without a payload when it's `None`.
    pub connection_ack_payload: Option<sonic_rs::Object>,
}

impl<'exec> OnWebSocketConnectionInitStartHookPayload<'exec> {
    /// The headers the router reads from the `connection_init` payload: its `headers` object
    /// when it has one, all its fields otherwise. Values that aren't strings, numbers or booleans
    /// are left out.
    ///
    /// Whether the router propagates them to the connection's operations depends on the
    /// `websocket.headers` configuration.
    pub fn connection_init_headers(&self) -> HeaderMap {
        self.connection_init_payload
            .map(ConnectionInitPayload::headers)
            .unwrap_or_default()
    }
}

impl<'exec> StartHookPayload<OnWebSocketConnectionInitEndHookPayload, CloseCode>
    for OnWebSocketConnectionInitStartHookPayload<'exec>
{
}

/// The `on_end` callbacks outlive the hook, they run when the connection closes, so they can't
/// borrow from it.
pub type OnWebSocketConnectionInitStartHookResult<'exec> = StartHookResult<
    'static,
    OnWebSocketConnectionInitStartHookPayload<'exec>,
    OnWebSocketConnectionInitEndHookPayload,
    CloseCode,
>;

/// Passed to the `on_end` callbacks once the connection is closed, by either side.
pub struct OnWebSocketConnectionInitEndHookPayload {
    /// The connection's plugin context, the one the hook got.
    pub context: Arc<PluginContext>,
    pub request_context: RequestContextApi,
    /// Whether the router acknowledged the connection with `connection_ack`.
    pub acknowledged: bool,
    /// The first close frame with a code the router recorded, sent or received. This includes
    /// `1001` on shutdown, `1002` when `websocket.heartbeat.on_timeout` is `close`, and
    /// `4403` or `4503` when a retryable failure ends a running subscription.
    /// Terminating the connection without a close frame leaves this `None`.
    pub close: Option<CloseFrame>,
}

impl EndHookPayload<CloseCode> for OnWebSocketConnectionInitEndHookPayload {}

pub type OnWebSocketConnectionInitEndHookResult =
    EndHookResult<OnWebSocketConnectionInitEndHookPayload, CloseCode>;

impl FromGraphQLErrorToResponse for CloseCode {
    /// `401` closes with `4401` "Unauthorized", `403` with `4403`, any other `4xx` or `5xx`
    /// status with `4000` plus the status, and anything else with `4500`. The reason is the
    /// error message, except for `4401`.
    fn from_graphql_error_to_response(error: GraphQLError, status_code: http::StatusCode) -> Self {
        match status_code {
            http::StatusCode::UNAUTHORIZED => Self::Unauthorized,
            http::StatusCode::FORBIDDEN => Self::Forbidden(error.message),
            http::StatusCode::INTERNAL_SERVER_ERROR => {
                Self::InternalServerError(Some(error.message))
            }
            status if status.is_client_error() || status.is_server_error() => {
                // 4400 to 4599, all codes a server can send
                CloseFrame::new(4000 + status.as_u16(), error.message)
                    .map_or(Self::InternalServerError(None), Self::Custom)
            }
            _ => Self::InternalServerError(Some(error.message)),
        }
    }
}
