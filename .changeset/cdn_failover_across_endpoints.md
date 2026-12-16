---
hive-console-sdk: patch
hive-router: patch
---

# Faster failover to the CDN mirror

With several CDN endpoints configured, the router used to spend every retry on the first endpoint before it asked the next one. With the supergraph's default of 10 retries and exponential backoff, a dead primary could hold up the mirror for minutes.

Retries now go round the whole list: each endpoint gets one try, in order, and only then does the router wait and start again. A dead primary costs one failed request before the mirror answers. This applies to fetching the supergraph and persisted documents from the Hive CDN.
