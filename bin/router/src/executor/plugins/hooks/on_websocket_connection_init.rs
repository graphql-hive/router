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
///   `CloseCode::Custom(CloseFrame::new(4429, "Too many connections")?)`.
/// - `end_with_graphql_error(error, status)` maps the HTTP status to a close code: `401` closes
///   with `4401` "Unauthorized", `403` with `4403` and the error message, any other `4xx` or
///   `5xx` status with `4000` plus the status and the error message, and anything else with
///   `4500` and the error message.
///
/// The code decides what the client does next. `graphql-ws` reconnects with a growing delay
/// after `4403`, `4408`, `4504`, `1001`, `1012`, `1013`, `1014` and any other code from `3000`
/// to `4999` that isn't in its list of terminal codes. It doesn't reconnect after `4400`,
/// `4401`, `4004`, `4406`, `4409`, `4429`, `4500` and the other `1xxx` codes. It resets its
/// retry delay when it gets `connection_ack`, so closing here, before the acknowledgement,
/// keeps the delay growing for a client that keeps being refused.
///
/// The hook has until the connection init timeout, counted from when the connection opened, to
/// finish. When it doesn't, the router drops the hook's future and closes the connection with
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
///     mut payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
/// ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
///     let token = payload
///         .connection_init_payload
///         .as_mut()
///         .and_then(|init| init.fields.remove("token"));
///     let Some(scopes) = self.scopes_for(token) else {
///         return payload.end_with_graphql_error(
///             GraphQLError::from_message_and_code("Forbidden", "FORBIDDEN"),
///             StatusCode::FORBIDDEN, // closes with 4403 "Forbidden"
///         );
///     };
///     if let Ok(mut write) = payload.request_context.write() {
///         write.authentication().set_authenticated(scopes);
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
    /// The context object that can be used to share data across different plugin hooks.
    /// It is unique per WebSocket connection, so what a plugin inserts here, or in
    /// `on_http_request` for the upgrade request, is there for every operation of the
    /// connection.
    ///
    /// [Learn more about the context data sharing in the docs](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#context-data-sharing)
    pub context: &'exec PluginContext,
    /// The authentication state set here, like
    /// `request_context.write()?.authentication().set_authenticated(scopes)`, applies to every
    /// operation of this connection, and `@authenticated` and `@requiresScopes` are checked
    /// against it. The JWT module's `require_authentication` still applies to every operation.
    pub request_context: RequestContextApi,
    /// The `payload` of the client's `connection_init` message, `None` when it sent none.
    ///
    /// The router keeps what the plugins leave here, so a plugin can change or remove fields,
    /// like a token it has read, before the router reads headers from it for the connection's
    /// operations.
    pub connection_init_payload: Option<ConnectionInitPayload>,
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
            .as_ref()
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
    /// The first close frame the router sent or received, `None` when the connection ended
    /// without one, like a client that disconnected or stopped answering pings.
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
