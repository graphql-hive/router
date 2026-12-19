---
hive-router: patch
---

# WebSocket clients get `1001` when the router shuts down

When the router stopped, its open WebSocket connections were dropped without a close frame. The HTTP server's graceful stop doesn't wait for connections that upgraded to WebSocket, so they ended as soon as the HTTP requests in flight were done. Clients only noticed once their own heartbeat or the TCP connection failed, and kept waiting on subscriptions that would never send again.

Now, as soon as the router starts to stop, every open WebSocket connection is closed with `1001` (going away), once, and nothing is sent after it. That includes connections that haven't sent `connection_init` yet, and it works with `websocket.heartbeat` turned off.

This changes default behaviour, and there is no option to restore the old one, since the old one was the same disconnect without the close frame. What you will notice: during a deployment, WebSocket clients reconnect to another instance right away. Subscriptions end without `complete`, so clients like `graphql-ws` resubscribe them after reconnecting.

Operations in flight on a WebSocket connection when the router stops are still cut off, as before: their results are not sent, and the `1001` follows instead. A client can't tell whether a mutation cut off this way was applied.

For Rust API users: `CloseCode` has a new `GoingAway` variant, `RouterSharedState` has a new `server_shutdown` token, and `cancel_on_server_stop` cancels it once an `ntex` server starts to stop, for embedders that run their own server.
