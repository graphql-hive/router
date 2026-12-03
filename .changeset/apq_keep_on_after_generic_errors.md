---
hive-router: patch
node-addon: patch
---

# Subgraph timeouts no longer turn off Automatic Persisted Queries

When a hash-only request failed with a generic error, such as a subgraph timeout, and the full query sent next worked, APQ was turned off for that subgraph for 5 minutes. A one-off error looked like a subgraph without APQ.

Now only `PERSISTED_QUERY_NOT_SUPPORTED` turns APQ off. Other errors still send the query again in full, and APQ stays on. Enable `automatic_persisted_queries` only for subgraphs that support APQ, since a subgraph without it would get every query twice.
