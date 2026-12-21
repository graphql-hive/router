---
hive-router: patch
---

# WebSocket clients get `1001` when the router shuts down

During graceful shutdown, the router sends `1001` (going away) to open WebSocket connections, even before `connection_init` or with `websocket.heartbeat` turned off. It sends the close frame without waiting for in-flight operations and allows up to 5s for the client's reply. In-flight handlers can still delay worker shutdown, which is bounded by `http.shutdown_timeout`. A forced shutdown or an expired deadline can still cut the connection before the close frame arrives.

This behavior is always on. Clients can reconnect as soon as they receive `1001`. Active subscriptions end without `complete`, so clients like `graphql-ws` can resubscribe after reconnecting.

Once shutdown starts, the router ignores new `subscribe` messages, including queries and mutations. No results are sent after the close frame. A client still can't tell whether an in-flight mutation was applied.

The router truncates GraphQL over WebSocket close reasons to at most 123 bytes without splitting a UTF-8 character.
