---
hive-router: patch
node-addon: patch
---

# Subgraph requests are deduplicated per subgraph

Two subgraphs with the same URL could share one request when they sent the same query, variables and headers at the same time. They can be configured to send it differently, for example with another TLS client certificate, so one subgraph could get the answer to the other's request. Deduplication now only shares a request between requests to the same subgraph, as the `on_subgraph_http_request` hook already describes.
