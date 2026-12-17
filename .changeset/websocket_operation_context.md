---
hive-router: patch
---

# Isolate GraphQL operations on the same WebSocket

Each operation inherits the context set during the WebSocket upgrade. Changes to authentication, authorization, custom context keys and plugin data no longer leak into concurrent or later operations on the same connection.
