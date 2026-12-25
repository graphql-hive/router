---
hive-router: major
---

# Close WebSocket clients with a retryable code when reconnecting can help

When a WebSocket subscription failed because a subgraph connection dropped, a subgraph refused the client's credentials, or a supergraph reload ended a subscription, the router sent an `error` message, or a `next` followed by `complete`. `graphql-ws` and most other clients take either sequence as final, so the subscription stayed down until the application subscribed again.

With the new `close_on_retryable_error` option, the router closes the connection instead, with a code clients reconnect and resubscribe after. The option is off by default, so the router still sends these retryable failures as the operation's result.

```yaml
websocket:
  enabled: true
  close_on_retryable_error: true
```

The router closes with `4503` when a subscription's upstream connection drops, an HTTP callback heartbeat times out, a subgraph is unreachable, a supergraph reload ends a subscription, or no usable supergraph is loaded.

When a subgraph refuses a subscription (including the WebSocket upgrade) or a plugin or coprocessor ends an operation with a status at any stage before the plan runs, the router closes with `4503` for `408`, `429` or a `5xx` status. It closes with `4403` for `401` or `403` so the client can reconnect with new credentials (`graphql-ws` retries `4403` but gives up after `4401`). Once a query or mutation has run, a plugin changing the status or replacing the result does not trigger a close. Subgraph failures in queries and mutations stay in the GraphQL result.

A plugin's answer from `on_subgraph_execute` stands in for the subgraph's response, so its status doesn't trigger a close. When the hook replaces the executor of a subscription instead, failures from that executor follow the same rules as a subgraph's.

If the router's own HTTP call to the coprocessor fails, connection failures, timeouts, body read failures, `408`, `429` and `5xx` give `4503`, but `401` and `403` do not give `4403`.

A coprocessor that ended an operation at `graphql.analysis` without a body used to close the connection with `4500`. Now, unless the status triggers a retryable close, the router sends the status in the operation's `error` message and keeps the connection open. This also fixes bodyless responses with the option off.

A subgraph's close code from `4400` to `4599` is read as the HTTP status it stands for (`4403` is `403`). A subgraph going away (`1001`) gives `4503`.

Failures a new connection runs into again, like a `400`, a malformed SSE or multipart event, or an `error` message from the subgraph, are still sent as the result. The close reason names the error code after masking or the operation's status, and a debug log records each close.

Closing disconnects every operation on the connection, queries and mutations included, and clients resubscribe all of them. The router ignores new operations received after it sends the close. Queries and mutations that are already running still finish, so a mutation may run twice if the client retries it.

`graphql-ws` resets its retry count every time the router acknowledges a new connection. A failure that keeps happening after the connection is acknowledged, like a subgraph that stays down or a `429` that keeps being returned, therefore makes clients reconnect every few seconds for as long as it lasts, without the backoff growing and without ever giving up.
