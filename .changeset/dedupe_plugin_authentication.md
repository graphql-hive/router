---
hive-router: patch
---

# Inbound deduplication keeps clients with different plugin-set permissions apart

With `traffic_shaping.router.dedupe` enabled, a client could get a response or subscription events that were authorized for another client, including `@authenticated` and `@requiresScopes` fields it may not read. Deduplication is off by default.

This could happen when a plugin or coprocessor set the authentication and nothing else in the deduplication key told the clients apart. For example, when `dedupe.headers` leaves out the header the plugin authenticates with, or when a plugin authenticates a WebSocket connection from a cookie of its upgrade request that isn't listed in `websocket.headers.upgrade`.

The authentication status and scopes a plugin or coprocessor sets before deduplication are now part of the key. Requests with the same status and scopes still share a response, so if responses differ per user, call `add_inbound_dedupe_partition` with a hash of the user's identity. Authentication set in `on_graphql_analysis` or at the `graphql.analysis` stage comes after deduplication and isn't part of the key.
