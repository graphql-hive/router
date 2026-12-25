---
hive-router: minor
---

# Choose Which Subscription Events to Drop When the Subgraph Buffer Fills

By default, the router drops incoming events when it cannot keep up with a subgraph. Set `subscriptions.subgraph_buffer_overflow` to `drop_oldest` to discard the oldest queued event instead.

For snapshot streams, combine `drop_oldest` with `subscriptions.subgraph_buffer_capacity: 1`. While the router fetches entities for one event, it keeps only the latest pending snapshot. This applies to HTTP streaming, WebSocket, HTTP callbacks and event subgraphs.

HTTP callbacks use `subscriptions.subgraph_buffer_capacity` too. It defaults to 1024 and must be greater than zero.
