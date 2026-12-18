---
hive-router: major
---

# Close WebSocket clients with a retryable code when reconnecting can help

When a WebSocket operation failed because a subgraph connection dropped, a subgraph refused the credentials, or a supergraph reload ended a subscription, the router sent the failure as the operation's result. `graphql-ws` and most other clients take that as final, so the subscription stayed down until the application resubscribed it.

With `close_on_retryable_error` enabled, the router closes the connection instead, with a code clients reconnect and resubscribe after:

```yaml
websocket:
  enabled: true
  close_on_retryable_error: true
```

- `4503` when a subgraph connection drops, can't be established or the subgraph can't be reached, when a reload ends a subscription, or when a subgraph, plugin or coprocessor answers `429` or a `5xx` status.
- `4403` when a subgraph refuses the connection with `4401` or `4403`, or a subgraph, plugin or coprocessor answers `401` or `403`.
- `1001` when a subgraph closes its connection with `1001`.

Closing ends every operation on the connection, and clients resubscribe all of them. It is off by default, failures are still sent as the operation's result.

For Rust API users: a subscription's body stream now yields a `Result`, its last item is a `SubscriptionFailure` when the subscription failed, and `SubscriptionEvent` has a `Failed` variant for it. `WsInitError::ConnectionClosedBeforeAck`, `WsClientError::ConnectionClosed`, `FrameNotParsedToText::Closed` and `SubgraphExecutorError::WebSocketHandshakeFailure` carry the peer's close code.
