---
hive-router: minor
---

# Send a failed WebSocket subscription as an `error` message

When a subscription failed after it started, like when the subgraph connection dropped or executing the plan for an event failed, the router sent the failure to WebSocket clients as a `next` message carrying the errors, followed by `complete`. Clients took that as an event and a normal end, and couldn't tell a failed subscription from a finished one without checking the error codes.

The router now sends the failure as the operation's `error` message, as the [GraphQL over WebSocket protocol](https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md#error) describes for errors during execution, the same way it already does when a subscription fails to start. `graphql-ws` and most other clients pass it to the subscription's error handler. The errors are the same as before, error masking included, and no `complete` follows.

```json
{"type":"error","id":"1","payload":[{"message":"Unexpected error","extensions":{"code":"SUBGRAPH_WEBSOCKET_CLIENT_FAILURE","service":"reviews"}}]}
```

GraphQL errors a subgraph returns in an event, and errors resolving fields of an event, are still sent in `next` messages next to the event's data. SSE, multipart and HTTP callback subscriptions are unchanged.
