---
hive-router: minor
---

# Choose which subscription events to drop when the subgraph buffer fills

By default, the router drops incoming events when it cannot keep up with a subgraph. Set `subscriptions.subgraph_buffer_overflow` to `drop_oldest` to discard the oldest queued event instead.

For snapshot streams, combine `drop_oldest` with `subscriptions.subgraph_buffer_capacity: 1`. While the router fetches entities for one event, it keeps only the latest pending snapshot. This applies to HTTP streaming, WebSocket, HTTP callbacks and event subgraphs.

HTTP callbacks now use `subgraph_buffer_capacity` (default: 1024) instead of a fixed buffer of 16 messages. A full buffer no longer drops terminal transport errors.
