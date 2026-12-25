---
hive-router: major
---

# Close WebSocket Connections by Default When Reconnecting Can Help

When a WebSocket subscription failed because a subgraph connection dropped, a subgraph refused the client's credentials, or a supergraph reload ended a subscription, the router sent an `error` message, or a `next` followed by `complete`. `graphql-ws` treats either sequence as final, so the subscription stayed down until the application subscribed again.

The router now closes the WebSocket connection by default with a code that makes `graphql-ws` reconnect and resubscribe. A retryable failure of one operation disconnects every operation on that connection, including queries and mutations.

Set `websocket.close_on_retryable_error` to `false` to receive the failure as the operation's result and keep the connection open. Consider this when:

- Your client does not reconnect automatically. Apollo iOS and Apollo Kotlin do not reconnect by default. Enable reconnection in the client or set this option to `false` so one retryable failure does not end every operation on the app's connection.
- You send mutations over the same connection. The router ignores new operations after sending the close, but queries and mutations already running can finish. `graphql-ws` resends running mutations after reconnecting, which can run them twice.
- A subscription is always refused with a retryable status or its subgraph stays down. Each retry can interrupt the other operations on the connection.

```yaml
websocket:
  enabled: true
  close_on_retryable_error: false
```

The router closes with `4503` when a subscription's upstream connection drops, an HTTP callback heartbeat times out, a subgraph is unreachable, a supergraph reload ends a subscription, or no usable supergraph is loaded.

When a subgraph refuses a subscription (including the WebSocket upgrade) or a plugin or coprocessor ends an operation with a status at any stage before the plan runs, the router closes with `4503` for `408`, `429` or a `5xx` status. It closes with `4403` for `401` or `403` so the client can reconnect with new credentials (`graphql-ws` retries `4403` but gives up after `4401`). Once a query or mutation has run, a plugin changing the status or replacing the result does not trigger a retryable close. A non-JSON result closes the connection with `4500`. Subgraph failures in queries and mutations stay in the GraphQL result.

This option applies after `connection_ack`. It does not affect a plugin's decision to refuse the connection in `on_websocket_connection_init`. The hook's `on_end` callback reports the retryable close code and reason, including when a running subscription fails.

When a plugin answers subscription setup in `on_subgraph_execute`, its status follows the same rules as a subgraph refusal, even if the answer includes data. SSE and multipart clients still receive the answer as the only event, followed by completion. A plugin's answer to a query, mutation or entity fetch does not trigger a close. When the hook replaces the executor of a subscription, failures from that executor follow the same rules as a subgraph's.

If the router's own HTTP call to the coprocessor fails, connection failures, timeouts, body read failures, `408`, `429` and `5xx` give `4503`, but `401` and `403` do not give `4403`.

A coprocessor that ended an operation at `graphql.analysis` without a body used to close the connection with `4500`. Now, unless the status triggers a retryable close, the router sends the status in the operation's `error` message and keeps the connection open. This also fixes bodyless responses with the option off.

A subgraph's close code from `4400` to `4599` is read as the HTTP status it stands for (`4403` is `403`). A subgraph going away (`1001`) gives `4503`.

Failures a new connection runs into again, like a `400`, a malformed SSE or multipart event, or an `error` message from the subgraph, are still sent as the result. The close reason names the error code after masking or the operation's status, and a debug log records each close.

A persistent failure after acknowledgement, like a subgraph that stays down or a `429` that keeps being returned, makes `graphql-ws` reconnect every few seconds for as long as it lasts. Each acknowledgement resets the retry count, so the delay never grows.
