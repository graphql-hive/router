---
hive-router: major
---

# Plugins can accept or close WebSocket connections at `connection_init`

A new `on_websocket_connection_init` hook runs once per WebSocket connection, when the client sends `connection_init` and before the router sends `connection_ack`. It follows the start and end shape of the other hooks: a plugin gets the payload, can read and change the `connection_init` payload, set a `connection_ack` payload, set state for every operation of the connection, close the connection instead of acknowledging it, and register an `on_end` callback that runs once the connection is closed.

```rust
async fn on_websocket_connection_init<'exec>(
    &'exec self,
    mut payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
) -> OnWebSocketConnectionInitStartHookResult<'exec> {
    let token = payload
        .connection_init_payload
        .as_mut()
        .and_then(|init| init.fields.remove("token"));
    let Some(scopes) = self.scopes_for(token) else {
        return payload.end_with_graphql_error(
            GraphQLError::from_message_and_code("Forbidden", "FORBIDDEN"),
            StatusCode::FORBIDDEN, // closes with 4403 "Forbidden", without an acknowledgement
        );
    };
    let written = payload.request_context.write().map(|mut write| {
        write.authentication().set_authenticated(scopes);
    });
    if written.is_err() {
        return payload.end_with_response(CloseCode::InternalServerError(None));
    }
    payload.on_end(|end| {
        tracing::info!(acknowledged = end.acknowledged, code = ?end.close.as_ref().map(CloseFrame::code));
        end.proceed()
    })
}
```

Previously, plugins could only refuse operations after the router acknowledged the connection. Closing before the acknowledgement lets clients back off between rejected connection attempts. By default, `graphql-ws` retries `4403`, `4408`, `4504` and `1013` with randomized exponential backoff, up to five retries. It treats `4400`, `4401`, `4429` and `4500` as fatal. Receiving `connection_ack` resets its retry count.

A plugin can close the connection with a `CloseCode`. `end_with_graphql_error` maps HTTP status `401` to `4401` "Unauthorized", `403` to `4403`, any other `4xx` or `5xx` to `4000` plus the status, and anything else to `4500`. Except for `401`, the reason is the error message. For other codes, use `CloseCode::Custom(CloseFrame)`. `CloseFrame::new(code, reason)` rejects codes a server cannot send. Reusing a client-only close code from an end callback sends `4500` instead. The router now truncates close reasons longer than 123 bytes at a UTF-8 character boundary.

Every operation on the connection sees the authentication state the hook set for `@authenticated` and `@requiresScopes`. The JWT module's `require_authentication` still applies to each operation. Inbound deduplication now separates requests by the authentication status and scopes a plugin or coprocessor set before the deduplication check, even when their headers match.

The hook can read plugin context entries from `on_http_request` for the upgrade request. Operations can use `get_ref` to read entries inserted by either hook. Treat these entries as read-only connection state. When a plugin sets `connection_ack_payload`, the acknowledgement carries it as its `payload`.

The hooks have until the connection init timeout, counted from when the connection opened, to finish. When they don't, the router drops their future and closes the connection with `4504` "Connection acknowledgement timeout", which `graphql-ws` retries. `4408` keeps meaning that the client didn't send `connection_init` in time. If the client sends a close frame while the hooks run, even without a close code, the router skips the acknowledgement. The router also drops the hooks' future when the client disconnects first, so a slow hook never keeps the connection's resources, like its `max_long_lived_clients` slot, after the client is gone. `on_end` callbacks run in reverse plugin order and report whether the router acknowledged the connection. `close` is the first close frame with a code the router recorded, sent or received. This includes `1001` on shutdown and `1002` when `websocket.heartbeat.on_timeout` is `close`. Heartbeat termination and disconnects without a recorded close report `None`.

Hooks don't run on a connection whose subprotocol the router refused. Without a plugin that implements the hook, connections are acknowledged as before and `connection_ack` is unchanged.

## Breaking change

`CloseCode`, the public enum of the close frames the router sends to GraphQL over WebSocket peers, has a new `Custom(CloseFrame)` variant. Code that matches on `CloseCode` exhaustively needs an arm for it. `DynRouterPlugin` gets the new hook as a method with a default, so code that implements that trait directly keeps compiling.
