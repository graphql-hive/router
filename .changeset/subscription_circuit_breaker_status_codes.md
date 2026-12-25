---
hive-router: major
---

# The circuit breaker now checks `error_status_codes` for subscription and WebSocket refusals

This is a bug fix that changes default behaviour.

For queries and mutations, the subgraph circuit breaker checks the status of a valid GraphQL response against `error_status_codes`. Refused subscriptions used to count as failures regardless of status, so a few clients with bad credentials could open the breaker for everyone.

Now the breaker also checks the status when a subgraph refuses a subscription or a query or mutation over WebSocket. It uses the HTTP status (including a refused upgrade) or subtracts `4000` from a `graphql-transport-ws` close code in `4400` to `4599`, so `4403` is `403` and `4503` is `503`. A setup failure without a status, like an unreachable subgraph, still counts as a failure.

Two close codes are exceptions: `4401` means the router subscribed before acknowledgement and `4429` means it sent `connection_init` twice. These are protocol violations by the router, not HTTP statuses. The breaker counts them as neither failures nor successes, regardless of `error_status_codes`.

The breaker only sees whether a subscription starts. A connection that drops after the subscription started never counts. Without connection reuse (`reuse_connections: false` under `traffic_shaping.all.websocket` or a subgraph), a WebSocket subscription connects after it is handed to the client, so its setup failures don't count either.

An unlisted status counts as a success. Many refusals can lower the failure rate enough to keep the breaker closed while other requests fail.

## What changes by default

The default list (`500`, `502`, `503`, `504`) no longer counts refusals such as `401`, `403`, `429` or `4403` as failures. To count credential refusals again, include their HTTP statuses:

```yaml
traffic_shaping:
  all:
    circuit_breaker:
      enabled: true
      error_status_codes: [401, 403, 500, 502, 503, 504]
```
