---
hive-router: major
---

# Close WebSocket clients with a retryable code when reconnecting can help

When a WebSocket subscription failed because a subgraph connection dropped, a subgraph refused the client's credentials, or a supergraph reload ended a subscription, the router sent the failure as the operation's result. `graphql-ws` and most other clients take that as final, so the subscription stayed down until the application subscribed again.

With the new `close_on_retryable_error` option, the router closes the connection instead, with a code clients reconnect and resubscribe after. It is off by default, and without it failures are still sent as the operation's result.

```yaml
websocket:
  enabled: true
  close_on_retryable_error: true
```

The router closes with `4503` when a subscription's upstream connection drops or its subgraph is unreachable, a supergraph reload ends a subscription, or no usable supergraph is loaded.

When a subgraph refuses a subscription (including the WebSocket upgrade) or a plugin or coprocessor ends any operation with a status, the router closes with `4503` for `408`, `429` or a `5xx` status. It closes with `4403` for `401` or `403` so the client can reconnect with new credentials (`graphql-ws` retries `4403` but gives up after `4401`). Subgraph failures in queries and mutations stay in the GraphQL result.

A subgraph's close code from `4400` to `4599` is read as the HTTP status it stands for (`4403` is `403`), except for `4401` and `4429`. Both mean the router broke the protocol and give `4503`. A subgraph going away (`1001`) also gives `4503`. The router sends `1001` on graceful shutdown regardless of this setting.

Failures a new connection runs into again, like a `400` or an `error` message from the subgraph, are still sent as the result. The close reason names the failure's error code, as error masking leaves it, and a debug log records each close.

Closing ends every operation on the connection, queries and mutations included, and clients resubscribe all of them. A mutation that was still running when the connection closed may run again if the client retries it.

`graphql-ws` resets its retry count every time the router acknowledges a new connection. A failure that keeps happening after the connection is acknowledged, like a subgraph that stays down or a `429` that keeps being returned, therefore makes clients reconnect every few seconds for as long as it lasts, without the backoff growing and without ever giving up.

## Breaking changes for Rust API users

- A subscription's body stream, `PlanSubscriptionOutput::body`, now yields `SubscriptionItem`: an event, or the `SubscriptionFailure` that ended the subscription.
- `SubscriptionEvent::Error` is now a struct variant with `errors` and `retryable_close`.
- `SubgraphExecutorError::WebSocketHandshakeFailure` has a third field with the subgraph's close code, and `SubgraphExecutorError::WebSocketConnectFailure` a third field with the HTTP status the subgraph refused the upgrade with.
- `WsInitError::ConnectionClosedBeforeAck`, `WsClientError::ConnectionClosed` and `FrameNotParsedToText::Closed` carry the peer's close code.
- `CloseCode` has a new `ServiceUnavailable` variant.
