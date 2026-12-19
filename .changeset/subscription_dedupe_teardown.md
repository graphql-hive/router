---
hive-router: patch
---

# Deduplicated subscriptions close their upstream when the last client leaves

With `traffic_shaping.router.dedupe.enabled: true`, a deduplicated subscription kept its upstream subgraph subscription open after every client had disconnected or sent `complete`. It stayed open until a supergraph reload or a restart, and later identical subscriptions joined the leaked upstream.

The router now closes the upstream subscription as soon as its last client leaves, the same as without deduplication. A client subscribing while that cleanup is in progress starts a new upstream subscription instead of joining the one that is closing.
