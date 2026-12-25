---
hive-router: patch
---

# Isolate GraphQL Operations on the Same WebSocket

Each operation inherits the request context set during the HTTP upgrade and `on_websocket_connection_init`, including authentication. Changes to authorization, custom context keys and plugin data stay with that operation. Plugins can read connection entries with `get_ref`. `get_mut` only sees entries set by the operation itself.
