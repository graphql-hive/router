---
hive-router: patch
---

# WebSocket clients get `1001` when the router shuts down

When the router stopped, the HTTP server could drop upgraded connections as soon as the last HTTP request finished. WebSocket clients had to wait for a heartbeat or TCP failure to discover the disconnect.

During graceful shutdown, the router sends `1001` (going away) to open WebSocket connections, even before `connection_init` or with `websocket.heartbeat` turned off. It waits for the close handshake, not for operations to finish. The WebSocket close timeout and `http.shutdown_timeout` bound this wait. A forced shutdown or an expired deadline can still cut the connection before the close frame arrives.

This behavior is always on. Clients can reconnect as soon as they receive `1001`. Active subscriptions end without `complete`, so clients like `graphql-ws` can resubscribe after reconnecting.

Once shutdown starts, the router ignores new `subscribe` messages, including queries and mutations. No results are sent after the close frame. A client still can't tell whether an in-flight mutation was applied.

For Rust API users: `CloseCode` has a new `GoingAway` variant and `RouterSharedState` has a new `server_shutdown` token. If you run your own `ntex` server, use `cancel_on_server_stop` to cancel that token when the server starts stopping. The router's `LongLivedClientLimitService` middleware keeps upgraded connections in the graceful shutdown wait even when the client limit is disabled.
