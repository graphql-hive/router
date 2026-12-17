---
hive-router: patch
---

# Close deduplicated subscriptions when the last client disconnects

With `traffic_shaping.router.dedupe.enabled`, the router kept the upstream subscription open after all clients disconnected. The router now closes it when the last client leaves. A client reconnecting during cleanup starts a new subscription instead of joining one that is closing.
