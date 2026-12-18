---
hive-router: minor
---

# Close WebSocket clients with a retryable code when reconnecting can help

When a WebSocket operation failed because a subgraph connection dropped, a subgraph refused the client's credentials, or a supergraph reload ended a subscription, the router sent the failure as the operation's result. `graphql-ws` and most other clients take that as final, so the subscription stayed down until the application subscribed again.

With the new `close_on_retryable_error` option, the router closes the connection instead, with a code clients reconnect and resubscribe after. It is off by default, and without it failures are still sent as the operation's result.

```yaml
websocket:
  enabled: true
  close_on_retryable_error: true
```

The router closes with `4503` when a subgraph connection drops, can't be established or the subgraph can't be reached, when a supergraph reload ends a subscription or no usable supergraph is loaded, and when a subgraph, plugin or coprocessor answers `408`, `429` or a `5xx` status. It closes with `4403` when a subgraph answers `401` or `403`, or a plugin or coprocessor ends the operation with one, so the client can reconnect with new credentials (`graphql-ws` retries `4403` but gives up after `4401`). A subgraph's own close code is read as the HTTP status it stands for (`4403` is `403`), except `4401`, which means the router broke the protocol and closes with `4503`. Failures a new connection runs into again, like a `400`, are still sent as the result. The close reason names the failure's error code, as error masking leaves it, and a debug log records each close.

Closing ends every operation on the connection, queries and mutations included, and clients resubscribe all of them. A `429` closes too, so clients reconnect into the rate limit, though `graphql-ws` waits longer before every retry.

For Rust API users: a subscription's body stream now yields `SubscriptionItem`, an event or the `SubscriptionFailure` that ended it, and `SubscriptionEvent` has a `Failed` variant for that failure. `SubscriptionEvent::Error` carries how to close a WebSocket client, and `SubscriptionEvent` is now `#[non_exhaustive]`.
