---
hive-router: major
---

# Circuit Breaker Status Codes for Subscription and WebSocket Refusals

When a subgraph refuses a subscription or a query or mutation over WebSocket, the circuit breaker checks the status against `error_status_codes`, just as it does for a GraphQL response. It uses the HTTP status (including a refused upgrade) or subtracts `4000` from a `graphql-transport-ws` close code in `4400` to `4599`, so `4403` is `403` and `4503` is `503`.

The same rules apply to an executor selected by `on_subgraph_execute`. A plugin that answers the request itself bypasses the breaker. A setup failure without a status, like an unreachable subgraph, counts as a failure. A timeout waiting for a local request slot counts as neither a success nor a failure.

The breaker only sees whether a subscription starts. A connection that drops after the subscription started never counts. Without connection reuse (`reuse_connections: false` under `traffic_shaping.all.websocket` or a subgraph), a WebSocket subscription connects after it is handed to the client, so its setup failures don't count either.

An unlisted status counts as a success. Many refusals can lower the failure rate enough to keep the breaker closed while other requests fail.

## Default Status Codes

The default list (`500`, `502`, `503`, `504`) excludes refusals such as `401`, `403`, `429` or `4403`, so a few clients with bad credentials cannot open the breaker for everyone. To count credential refusals as failures, include their HTTP statuses:

```yaml
traffic_shaping:
  all:
    circuit_breaker:
      enabled: true
      error_status_codes: [401, 403, 500, 502, 503, 504]
```
