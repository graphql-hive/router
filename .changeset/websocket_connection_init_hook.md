---
hive-router: minor
---

# Plugins can accept or close WebSocket connections at `connection_init`

A new `on_websocket_connection_init` hook runs once per WebSocket connection, when the client sends `connection_init` and before the router sends `connection_ack`. A plugin can read and change the `connection_init` payload, close the connection without acknowledging it, and set state for every operation on the connection:

```rust
async fn on_websocket_connection_init<'exec>(
    &'exec self,
    payload: &mut OnWebSocketConnectionInitHookPayload<'exec>,
) -> OnWebSocketConnectionInitHookResult {
    let Some(user) = read_user(payload.connection_init_payload.as_ref()) else {
        return OnWebSocketConnectionInitHookResult::close(4403, "Forbidden");
    };
    if let Ok(mut write) = payload.request_context.write() {
        write.authentication().set_authenticated(user.scopes);
    }
    OnWebSocketConnectionInitHookResult::Proceed
}
```

Before, the router acknowledged every connection right away, and a plugin could only refuse each operation after the acknowledgement. Clients like `graphql-ws` reset their retry delay when they get `connection_ack`, so connections that were acknowledged and then closed made them reconnect after their shortest delay, again and again. Closed before the acknowledgement, their delay grows with every attempt as usual.

The plugin context and the request context are per connection, so what the hook sets there, like `set_authenticated`, is seen by every later hook and by `@authenticated` and `@requiresScopes` on all operations of that connection, and of no other. The connection init timeout keeps running while the hook runs: a hook that doesn't finish in time closes the connection with `4408`, like a client that never sent `connection_init`.

Without a plugin that implements the hook, connections are acknowledged as before.
