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
    if let Ok(mut write) = payload.request_context.write() {
        write.authentication().set_authenticated(scopes);
    }
    payload.on_end(|end| {
        tracing::info!(acknowledged = end.acknowledged, code = ?end.close.as_ref().map(CloseFrame::code));
        end.proceed()
    })
}
```

Before, the router acknowledged every connection right away, and a plugin could only refuse each operation after the acknowledgement. Clients like `graphql-ws` reset their retry delay when they get `connection_ack`, so connections that were acknowledged and then closed made them reconnect after their shortest delay, again and again. Closed before the acknowledgement, their delay grows with every attempt as usual.

The hook ends with a `CloseCode`. `end_with_graphql_error` maps the HTTP status to a close code: `401` closes with `4401`, `403` with `4403`, any other `4xx` or `5xx` status with `4000` plus the status, and anything else with `4500`, with the error message as the reason. Any other code a server may send goes through the new `CloseCode::Custom(CloseFrame)`, where `CloseFrame::new(code, reason)` refuses codes RFC 6455 doesn't let a server send. `graphql-ws` retries `4403`, `4408`, `4504` and `1013`, and stops for good after `4400`, `4401` and `4500`, so the code is how a plugin tells clients whether to come back.

The authentication state and plugin context the hook sets apply to every operation of this connection, and of no other, so `@authenticated` and `@requiresScopes` are checked against them. The JWT module's `require_authentication` still applies to each operation. The hook also sees what `on_http_request` put in the plugin context for the upgrade request. When a plugin sets `connection_ack_payload`, the acknowledgement carries it as its `payload`.

The hooks have until the connection init timeout, counted from when the connection opened, to finish. When they don't, the router drops their future and closes the connection with `4504` "Connection acknowledgement timeout", which `graphql-ws` retries. `4408` keeps meaning that the client didn't send `connection_init` in time. The router also drops the hooks' future when the client disconnects first, so a slow hook never keeps the connection's resources, like its `max_long_lived_clients` slot, after the client is gone. `on_end` callbacks run in reverse plugin order however the connection ends, with whether it was acknowledged and the first close frame sent or received.

Hooks don't run on a connection whose subprotocol the router refused. Without a plugin that implements the hook, connections are acknowledged as before and `connection_ack` is unchanged.

## Breaking change

`CloseCode`, the public enum of the close frames the router sends to GraphQL over WebSocket peers, has a new `Custom(CloseFrame)` variant. Code that matches on `CloseCode` exhaustively needs an arm for it. `DynRouterPlugin` gets the new hook as a method with a default, so code that implements that trait directly keeps compiling.
