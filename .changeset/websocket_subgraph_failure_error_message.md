---
hive-router: major
---

# Report WebSocket Subscription Failures With an `error` Message or a Retryable Close

When a subscription failed after it started, the router sent the failure to WebSocket clients as a `next` message carrying the errors, followed by `complete`. That happened when the subgraph connection dropped, when executing the plan for an event failed, and when the subgraph ended the subscription with a WebSocket `error` message or an HTTP callback `complete` with errors. Clients took it as an event and a normal end, and couldn't tell a failed subscription from a finished one without checking the error codes.

When reconnecting can help, as with a dropped subgraph connection, the router now closes the WebSocket by default so clients can reconnect and resubscribe. A retryable failure of one operation disconnects every operation on that connection. Set `websocket.close_on_retryable_error` to `false` to keep the connection open and receive the failure as the operation's `error` message instead.

For other failures, the router now sends the operation's `error` message, as the [GraphQL over WebSocket protocol](https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md#error) describes for errors during execution. `graphql-ws` and most other clients pass it to the subscription's error handler. The router preserves error masking and all the errors from a subgraph's `error` message or HTTP callback `complete`. These subgraph errors only end the operation because reconnecting would send the same request.

For example, with `websocket.close_on_retryable_error: false`, a dropped subgraph connection produces this message:

```json
{"type":"error","id":"1","payload":[{"message":"Unexpected error","extensions":{"code":"SUBGRAPH_WEBSOCKET_CLIENT_FAILURE","service":"reviews"}}]}
```

The router used to send `error` followed by `complete` when a supergraph reload ended a subscription. It now closes the connection with `4503` by default. With retryable closes disabled, it sends only `error`, which ends the operation under the protocol.

GraphQL errors a subgraph returns in an event, and errors resolving fields of an event, are still sent in `next` messages next to the event's data. For SSE and multipart clients, a subgraph's WebSocket `error`, an HTTP callback `complete` with errors and a callback heartbeat timeout now arrive as `{"errors":[...]}` instead of `{"data":null,"errors":[...]}`. Other payloads keep their previous format.

A full subscription buffer no longer drops the error that ends a subscription, including when an HTTP callback completes with errors.

When a subscription fails after it started, including when a callback completes with errors or its heartbeat times out, the router now records the client subscription as ended with reason `error` on every transport, and no longer counts the failure as a message sent to the client. Before, it recorded such a failure as `completed` and counted it as a sent message.
