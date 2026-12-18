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

The subgraph circuit breaker now reads the status in a failed subscription setup the same way it reads a response on the execute path: it counts the failure only when `error_status_codes` lists that status, and a `graphql-transport-ws` close code stands for the status it encodes (`4403` is `403`). With the default list, a subgraph refusing credentials with `401`, `403`, `4401` or `4403` no longer opens the breaker, so a few clients with bad tokens can't make the router reject every other client's subscriptions. Failures without a status, like an unreachable subgraph, still count. Add `401` or `403` to `error_status_codes` to count refusals again.

For Rust API users: a subscription's body stream now yields a `Result`, its last item is a `SubscriptionFailure` when the subscription failed, and `SubscriptionEvent` has a `Failed` variant for it. `WsInitError::ConnectionClosedBeforeAck`, `WsClientError::ConnectionClosed`, `FrameNotParsedToText::Closed` and `SubgraphExecutorError::WebSocketHandshakeFailure` carry the peer's close code, and `SubgraphExecutorError::subgraph_status` returns the status a failure carries.
