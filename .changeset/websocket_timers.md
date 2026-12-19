---
hive-router: minor
---

# Configurable WebSocket timers

The WebSocket heartbeat, the `connection_init` timeout for clients and the `connection_ack` timeout for subgraphs were fixed at 5s, 10s and 10s. They can now be set, and the defaults stay the same:

```yaml
websocket:
  enabled: true
  connection_init_timeout: 10s
  heartbeat:
    interval: 5s
    timeout: 10s
    on_timeout: close
traffic_shaping:
  all:
    websocket:
      connection_ack_timeout: 10s
  subgraphs:
    reviews:
      websocket:
        connection_ack_timeout: 30s
```

`connection_init_timeout` is how long a client has to send `connection_init` before the router closes the connection with `4408`.

`heartbeat` sets how often the router pings each client (`interval`) and how long a client may send neither a ping nor a pong (`timeout`, checked at each ping, so a silent client is dropped between `timeout` and `timeout` plus `interval`). A silent client is closed with `1002` by default, which `graphql-ws` and some other clients treat as final and never reconnect after. With `on_timeout: terminate` the router drops the connection without a close frame instead, which those clients see as an abnormal closure and reconnect after. `heartbeat: null` turns the pings off.

`connection_ack_timeout` is how long the router waits for a subgraph to answer its `connection_init`, for all subgraphs or per subgraph. Before, the router sent `4504` at the timeout but still accepted a `connection_ack` that arrived afterwards, and the operation then failed later on the closed connection. Now the operation fails at the timeout with `SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE`, and the next operation opens a new connection.

For Rust API users of the executor modules: `WebSocketTarget` has a new `connection_ack_timeout` field, `WsInitError` has a new `ConnectionAckTimeout` variant, `handshake_timeout` takes the timeout as an argument, and `WsClient::with_ack_timeout` sets the ack timeout of a client. `heartbeat` keeps its signature and the `HEARTBEAT_INTERVAL`, `HEARTBEAT_TIMEOUT` and `HANDSHAKE_TIMEOUT` constants stay.
