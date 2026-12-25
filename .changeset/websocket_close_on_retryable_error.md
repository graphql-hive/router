---
hive-router: major
---

# Close WebSocket Clients With a Retryable Code When Reconnecting Can Help

By default, the router sends subscription failures as the operation's `error` message. `graphql-ws` and most other clients take that as final, so the subscription stays down until the application subscribes again.

Enable `close_on_retryable_error` to close the connection instead when reconnecting can help. Clients can then reconnect and resubscribe.

```yaml
websocket:
  enabled: true
  close_on_retryable_error: true
```

The router closes with `4503` when a subscription's upstream connection drops, an HTTP callback heartbeat times out, a subgraph is unreachable, a supergraph reload ends a subscription, or no usable supergraph is loaded.

When a subgraph refuses a subscription (including the WebSocket upgrade) or a plugin or coprocessor ends an operation with a status at any stage before the plan runs, the router closes with `4503` for `408`, `429` or a `5xx` status. It closes with `4403` for `401` or `403` so the client can reconnect with new credentials (`graphql-ws` retries `4403` but gives up after `4401`). Once a query or mutation has run, a plugin changing the status or replacing the result does not trigger a close. Subgraph failures in queries and mutations stay in the GraphQL result.

A response from `on_subgraph_execute` answers a subgraph fetch, so its status does not trigger a close. If the hook replaces the subscription executor, the same retry rules apply to failures from that executor.

If the router's own HTTP call to the coprocessor fails, connection failures, timeouts, body read failures, `408`, `429` and `5xx` give `4503`, but `401` and `403` do not give `4403`.

If a coprocessor ends an operation at `graphql.analysis` without a body, the router sends the status in the operation's `error` message and keeps the connection open unless the status triggers a retryable close.

A subgraph's close code from `4400` to `4599` is read as the HTTP status it stands for (`4403` is `403`). A subgraph going away (`1001`) gives `4503`.

Failures a new connection runs into again, like a `400`, a malformed SSE or multipart event, or an `error` message from the subgraph, are still sent as the result. The close reason names the error code after masking or the operation's status, and a debug log records each close.

A retryable close disconnects every operation on the connection. The router ignores new operations after sending the close, but running queries and mutations can finish. A client that retries a mutation may run it twice.

`graphql-ws` resets its retry count every time the router acknowledges a new connection. A failure that keeps happening after the connection is acknowledged, like a subgraph that stays down or a `429` that keeps being returned, therefore makes clients reconnect every few seconds for as long as it lasts, without the backoff growing and without ever giving up.
