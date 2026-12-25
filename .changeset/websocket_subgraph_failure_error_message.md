---
hive-router: major
---

# Report a Failed WebSocket Subscription With an `error` Message

When a subgraph connection drops, executing the plan for an event fails, or an HTTP callback misses its heartbeat, the router sends WebSocket clients the operation's `error` message unless `websocket.close_on_retryable_error` triggers a retryable close. `graphql-ws` and most other clients pass the [protocol's `error` message](https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md#error) to the subscription's error handler.

The router preserves all errors from a subgraph's `error` message or HTTP callback `complete`, applies error masking and sends them as `error`. These failures do not trigger a retryable close because a new connection would send the same operation.

```json
{"type":"error","id":"1","payload":[{"message":"Unexpected error","extensions":{"code":"SUBGRAPH_WEBSOCKET_CLIENT_FAILURE","service":"reviews"}}]}
```

An `error` ends the operation without a `complete`, including when a supergraph reload ends a subscription. GraphQL errors a subgraph returns in an event, and errors resolving fields of an event, go in `next` messages alongside the event's data.

For SSE and multipart clients, a subgraph's WebSocket `error`, an HTTP callback `complete` with errors and a callback heartbeat timeout arrive as `{"errors":[...]}` without a `data` field.

When a subscription buffer is full, the terminal error waits for space, including when an HTTP callback completes with errors.

On every transport, the router records a subscription that fails after it starts with end reason `error`. Only events count as messages sent to the client.
