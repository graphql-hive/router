---
hive-router: patch
---

# Subgraph errors with a non-string `extensions.code` no longer drop the response

When a subgraph error had a `code` (or `service`) in `extensions` that wasn't a string, like `"code": 3002`, the router failed to read the whole subgraph response and returned `SUBREQUEST_MALFORMED_RESPONSE`, losing the subgraph's `data` and `errors`.

The GraphQL spec puts no limits on what goes in `extensions`, so the router now forwards such a value to the client as-is.
