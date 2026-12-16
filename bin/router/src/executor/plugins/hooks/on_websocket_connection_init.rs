use ntex::http::HeaderMap;

use crate::executor::{
    executors::graphql_transport_ws::ConnectionInitPayload,
    plugin_context::{PluginContext, RouterHttpRequest},
    request_context::RequestContextPluginApi,
};
use crate::pipeline::websocket_server::parse_headers_from_connection_init_payload;

type RequestContextApi = RequestContextPluginApi<super::OnWebSocketConnectionInit>;

/// Runs once per WebSocket connection, when the client sends `connection_init` and before the
/// router acknowledges it with `connection_ack`.
///
/// The connection initialisation timeout keeps running while the hook runs, so a hook that
/// doesn't finish in time closes the connection with `4408`, like a client that never sent
/// `connection_init`.
pub struct OnWebSocketConnectionInitHookPayload<'exec> {
    /// The HTTP request that upgraded the connection to a WebSocket.
    ///
    /// Example:
    /// ```ignore
    ///  let origin = payload.router_http_request.headers.get("origin");
    /// ```
    pub router_http_request: &'exec RouterHttpRequest<'exec>,
    /// The context object that can be used to share data across different plugin hooks.
    /// It is unique per WebSocket connection and shared by every operation the client sends on
    /// it, so what a plugin inserts here is there for all of them.
    ///
    /// [Learn more about the context data sharing in the docs](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#context-data-sharing)
    pub context: &'exec PluginContext,
    /// The request context of the connection, shared by every operation the client sends on it.
    /// What a plugin writes here, like `request_context.write()?.authentication().set_authenticated(scopes)`,
    /// applies to all of them.
    pub request_context: RequestContextApi,
    /// The `payload` of the client's `connection_init` message, `None` when it sent none.
    ///
    /// The router keeps what the plugins leave here, so a plugin can change or remove fields
    /// before the router reads headers from it for the connection's operations.
    pub connection_init_payload: Option<ConnectionInitPayload>,
}

impl<'exec> OnWebSocketConnectionInitHookPayload<'exec> {
    /// The headers the router reads from the `connection_init` payload: its `headers` object
    /// when it has one, all its fields otherwise. Values that aren't strings, numbers or booleans
    /// are left out.
    ///
    /// Whether the router propagates them to the connection's operations depends on the
    /// `websocket.headers` configuration.
    pub fn connection_init_headers(&self) -> HeaderMap {
        parse_headers_from_connection_init_payload(self.connection_init_payload.as_ref())
    }
}

pub enum OnWebSocketConnectionInitHookResult {
    /// Continue with the next plugin, and acknowledge the connection when no plugin closes it.
    Proceed,
    /// Close the connection with this close code and reason, without acknowledging it. The
    /// remaining plugins don't run.
    ///
    /// Use a code from `4000` to `4999`, like `4403` for a forbidden connection. Clients decide
    /// from the code whether and when to reconnect. A code that can't be sent in a close frame
    /// is sent as `4500`, and a reason longer than a close frame allows (123 bytes) is cut short.
    Close { code: u16, reason: String },
}

impl OnWebSocketConnectionInitHookResult {
    /// Close the connection with this close code and reason, without acknowledging it.
    pub fn close(code: u16, reason: impl Into<String>) -> Self {
        Self::Close {
            code,
            reason: reason.into(),
        }
    }
}
