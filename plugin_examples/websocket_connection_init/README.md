# WebSocket Connection Init

This example plugin closes WebSocket connections whose `connection_init` payload lacks a field, using the `on_websocket_connection_init` hook. The hook runs once per connection, before the router acknowledges it with `connection_ack`, so a rejected client never gets the acknowledgement.

## How to run?

```bash
cargo run --package websocket-connection-init-plugin-example
```

## Accepting or closing the connection

The hook gets the `connection_init` payload the client sent, and returns `Proceed` to let the connection through or `Close` with a close code and reason:

```rust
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
        return OnWebSocketConnectionInitHookResult::close(4403, "Forbidden");
    }

    OnWebSocketConnectionInitHookResult::Proceed
}
```

What the hook writes to `payload.context` or `payload.request_context` is shared by every operation the client sends on the connection, and the router keeps the changes the hook makes to `payload.connection_init_payload`.
