---
hive-router: major
---

# The subscription circuit breaker now respects `error_status_codes`

This is a bug fix that changes default behaviour.

For queries and mutations, the subgraph circuit breaker counts a subgraph response as a failure only when `error_status_codes` lists its status, so a `403` answer does not open the breaker. Subscriptions did not follow that rule: every subscription the subgraph refused counted as a failure. A few clients with bad credentials, refused with `401` or `403` over HTTP, when upgrading to WebSocket, or with the `4403` close code over WebSocket, could open the breaker, and every other client's subscriptions to that subgraph were then rejected with `SUBGRAPH_CIRCUIT_BREAKER_REJECTED` until it reset.

Now a refused subscription, or a query or mutation refused over WebSocket, counts the same way as a response: by its HTTP status, or by the status its `graphql-transport-ws` close code stands for (the router reads codes from `4400` to `4599` as `4000` plus an HTTP status, so `4403` is `403` and `4503` is `503`). A setup failure without a status, like an unreachable subgraph, still counts as a failure.

Two close codes are exceptions: `4401` means the router subscribed before acknowledgement and `4429` means it sent `connection_init` twice. These are protocol violations by the router, not HTTP statuses. The breaker counts them as neither failures nor successes, regardless of `error_status_codes`.

The breaker only sees whether a subscription starts. A connection that drops after the subscription started never counts. Without connection reuse (`reuse_connections: false` under `traffic_shaping.all.websocket` or a subgraph), a WebSocket subscription connects after it is handed to the client, so its setup failures don't count either.

A refusal with an unlisted status counts as a success, just like a response with that status. Many refusals therefore lower the failure rate the breaker sees, and can keep it closed while the other subscriptions to that subgraph fail.

## What changes by default

With the default `error_status_codes` (`500`, `502`, `503`, `504`), a subgraph answering a subscription with a status outside the list, like `401`, `403` or `429`, or closing it with a code that stands for one, like `4403`, no longer counts as a breaker failure. To count refusals again, list their statuses, which also covers the close codes that stand for them:

```yaml
traffic_shaping:
  all:
    circuit_breaker:
      enabled: true
      error_status_codes: [401, 403, 500, 502, 503, 504]
```
