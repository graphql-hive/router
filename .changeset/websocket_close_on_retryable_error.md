---
hive-router: major
---

# Close WebSocket clients with a retryable code when reconnecting can help

When a WebSocket operation failed because a subgraph connection dropped, a subgraph refused the client's credentials, or a supergraph reload ended a subscription, the router sent the failure as the operation's result. `graphql-ws` and most other clients take that as final, so the subscription stayed down until the application subscribed again.

With the new `close_on_retryable_error` option, the router closes the connection instead, with a code clients reconnect and resubscribe after. It is off by default, and without it failures are still sent as the operation's result.

```yaml
websocket:
  enabled: true
  close_on_retryable_error: true
```

The router closes with `4503` when a subgraph connection drops, can't be established or the subgraph can't be reached, when a supergraph reload ends a subscription or no usable supergraph is loaded, and when a subgraph, plugin or coprocessor answers `408`, `429` or a `5xx` status. It closes with `4403` when a subgraph answers `401` or `403`, including when it refuses the WebSocket upgrade with one, or a plugin or coprocessor ends the operation with one, so the client can reconnect with new credentials (`graphql-ws` retries `4403` but gives up after `4401`). A subgraph's own close code is read as the HTTP status it stands for (`4403` is `403`), except `4401`, which means the router broke the protocol and closes with `4503`. Failures a new connection runs into again, like a `400` or an `error` message from the subgraph, are still sent as the result. The close reason names the failure's error code, as error masking leaves it, and a debug log records each close.

Closing ends every operation on the connection, queries and mutations included, and clients resubscribe all of them. A mutation that was still running when the connection closed may run again if the client retries it.

`graphql-ws` resets its retry count every time the router acknowledges a new connection. A failure that keeps happening after the connection is acknowledged, like a subgraph that stays down or a `429` that keeps being returned, therefore makes clients reconnect every few seconds for as long as it lasts, without the backoff growing and without ever giving up.

## Breaking changes for Rust API users

- A subscription's body stream, `PlanSubscriptionOutput::body`, now yields `SubscriptionItem`: an event, or the `SubscriptionFailure` that ended the subscription.
- `SubscriptionEvent::Error` is now a struct variant with `errors` and `retryable_close`.
- `SubgraphExecutorError::WebSocketHandshakeFailure` has a third field with the subgraph's close code, and `SubgraphExecutorError::WebSocketConnectFailure` a third field with the HTTP status the subgraph refused the upgrade with.
- `WsInitError::ConnectionClosedBeforeAck`, `WsClientError::ConnectionClosed` and `FrameNotParsedToText::Closed` carry the peer's close code.
- `CloseCode` has a new `ServiceUnavailable` variant.
