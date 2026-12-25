---
hive-router: major
---

# Plugins can accept or close WebSocket connections at `connection_init`

A new `on_websocket_connection_init` hook runs once per WebSocket connection, when the client sends `connection_init` and before the router sends `connection_ack`. A plugin can read the client's `connection_init` payload, set a `connection_ack` payload, set state for every operation on the connection, close the connection instead of acknowledging it, and register an `on_end` callback that runs once the connection is closed.

The client's payload is read-only. Its fields become operation headers according to `websocket.headers`. To send a different header to subgraphs, store the user in the plugin context and read it in `on_subgraph_execute`:

```rust
async fn on_websocket_connection_init<'exec>(
    &'exec self,
    payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
) -> OnWebSocketConnectionInitStartHookResult<'exec> {
    let token = payload
        .connection_init_payload
        .and_then(|init| init.fields.get("token"))
        .and_then(|token| token.as_str());
    let Some(user) = self.user_for(token) else {
        return payload.end_with_graphql_error(
            GraphQLError::from_message_and_code("Forbidden", "FORBIDDEN"),
            StatusCode::FORBIDDEN, // closes with 4403 "Forbidden", without an acknowledgement
        );
    };
    let written = payload.request_context.write().map(|mut write| {
        write.authentication().set_authenticated(user.scopes.iter().cloned());
    });
    if written.is_err() {
        return payload.end_with_response(CloseCode::InternalServerError(None));
    }
    payload.context.insert(user);
    payload.on_end(|end| {
        tracing::info!(acknowledged = end.acknowledged, code = ?end.close.as_ref().map(CloseFrame::code));
        end.proceed()
    })
}

async fn on_subgraph_execute<'exec>(
    &'exec self,
    mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
) -> OnSubgraphExecuteStartHookResult<'exec> {
    if let Some(user) = payload.context.get_ref::<User>() {
        payload.execution_request.headers.insert("x-user-id", user.id.into());
    }
    payload.proceed()
}
```

The router reuses WebSocket connections to subgraphs by default, and only the operation that opens one sends its headers. If a subgraph uses WebSockets, also add the user to `execution_request.connection_fingerprint`, as the `websocket_connection_init` plugin example does, or turn `reuse_connections` off for it.

Closing before the acknowledgement lets clients back off between rejected connection attempts. By default, `graphql-ws` retries `4403`, `4408`, `4504` and `1013` with randomized exponential backoff, up to five retries. It treats `4400`, `4401`, `4429` and `4500` as fatal. Receiving `connection_ack` resets its retry count.

A plugin can close the connection with a `CloseCode`. `end_with_graphql_error` maps HTTP status `401` to `4401` "Unauthorized", `403` to `4403`, any other `4xx` or `5xx` to `4000` plus the status, and anything else to `4500`. Except for `401`, the reason is the error message. For other codes, use `CloseCode::Custom(CloseFrame)`. `CloseFrame::new(code, reason)` rejects codes a server cannot send. If a plugin reuses a client-only close code from a received frame in `CloseCode::Custom`, the router sends `4500` instead.

Every operation on the connection sees the authentication state the hook set for `@authenticated` and `@requiresScopes`. The JWT module's `require_authentication` still applies to each operation.

Inbound deduplication compares the operation and selected headers, not plugin authentication, so clients with different scopes can share a response. If your plugin sets authentication, call `add_inbound_dedupe_partition` in `on_graphql_params` with a hash of what makes responses differ, such as the user's ID or scopes.

The hook can read plugin context entries from `on_http_request` for the upgrade request. Operations can use `get_ref` to read entries inserted by either hook. Treat these entries as read-only connection state. When a plugin sets `connection_ack_payload`, the acknowledgement carries it as its `payload`.

The hooks have until `websocket.connection_init_timeout`, counted from when the connection opened, to finish. When they don't, the router drops their future and closes the connection with `4504` "Connection acknowledgement timeout", which `graphql-ws` retries. If the connection starts closing while a hook runs, even with a close frame without a code, the router cancels the pending hook, skips the remaining hooks and sends no acknowledgement. A client disconnect also cancels the hooks, so a slow hook doesn't hold the connection's `max_long_lived_clients` slot after the client is gone. The `on_end` callbacks of plugins that already returned run in reverse plugin order and report whether the router acknowledged the connection. `close` is the first close frame with a code the router recorded, sent or received. This includes `1001` on shutdown and `1002` when `websocket.heartbeat.on_timeout` is `close`. Heartbeat termination and disconnects without a recorded close report `None`.

The router ignores all messages on a connection whose subprotocol it refused, so a client can't bypass the hooks by ignoring the `4406` close. A `connection_init` that arrives after the timeout close is never acknowledged either. Without a plugin that sets an acknowledgement payload, the router sends `{"type":"connection_ack"}` when it accepts a connection.
