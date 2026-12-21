---
hive-router: major
---

# Send a failed WebSocket subscription as an `error` message

When a subscription failed after it started, the router sent the failure to WebSocket clients as a `next` message carrying the errors, followed by `complete`. That happened when the subgraph connection dropped, when executing the plan for an event failed, and when the subgraph ended the subscription with its own `error` message. Clients took it as an event and a normal end, and couldn't tell a failed subscription from a finished one without checking the error codes.

The router now sends these failures as the operation's `error` message, as the [GraphQL over WebSocket protocol](https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md#error) describes for errors during execution, the same way it already did when a subscription failed to start. `graphql-ws` and most other clients pass it to the subscription's error handler. The errors are the same as before, error masking included. A subgraph's `error` message keeps all of its errors, and never closes the connection, even with `websocket.close_on_retryable_error`, because a new connection would send the same operation.

```json
{"type":"error","id":"1","payload":[{"message":"Unexpected error","extensions":{"code":"SUBGRAPH_WEBSOCKET_CLIENT_FAILURE","service":"reviews"}}]}
```

The protocol sends nothing after an `error` message, so the router no longer sends `complete` after one. Before, it did so when a supergraph reload or shutdown ended a subscription.

GraphQL errors a subgraph returns in an event, and errors resolving fields of an event, are still sent in `next` messages next to the event's data. For SSE and multipart clients, a subgraph's own `error` message now arrives as `{"errors":[...]}` instead of `{"data":null,"errors":[...]}`. Other SSE and multipart responses and HTTP callback responses are unchanged.

When a subscription fails after it started, the router now records it as ended with reason `error` on every transport, and no longer counts the failure as a message sent to the client. Before, it recorded such a failure as `completed` and counted it as a sent message.

## Breaking changes for Rust API users

- `subscription_buffer::drain_into` and `subscription_buffer::buffered` now stop at the first `Err` and wait for room to forward it instead of dropping it when the buffer is full.
- The stream returned by `WsClient::subscribe` ends with `Err(WsClientError::Operation(errors))` when the server sends an `error` message, instead of a response carrying the errors. `WsClientError` has the new `Operation` variant.
