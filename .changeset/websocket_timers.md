---
hive-router: minor
---

# Configurable WebSocket timers

The router used to ping WebSocket clients every 5s and allow 10s of silence. It also waited 10s for a client's `connection_init` or a subgraph's `connection_ack`. These timers are now configurable, with the same defaults:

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

`heartbeat.interval` sets how often the router pings each client, starting when the connection opens. At each interval, the router disconnects clients that have sent neither a WebSocket ping nor a pong for longer than `heartbeat.timeout`. The timeout must be longer than the interval. `heartbeat: null` disables both the pings and the silence check, but not the `connection_init` timeout.

By default the router closes a silent connection with `1002`, which clients like `graphql-ws` treat as fatal. Set `on_timeout: terminate` to drop the connection without a close frame instead. Those clients can then retry after an abnormal closure.

`connection_ack_timeout` is how long the router waits for a subgraph to answer its `connection_init`, for all subgraphs or per subgraph. The router starts the subgraph heartbeat only after `connection_ack`, so its 10s silence timeout no longer cuts a longer handshake short.

Before, the router sent `4504` at the timeout but still accepted a `connection_ack` that arrived afterwards, and the operation then failed later on the closed connection. Now the operation fails at the timeout with `SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE`, and the next operation opens a new connection.

For Rust API users of the executor modules: `WebSocketTarget` has a new `connection_ack_timeout` field, `WsInitError` has a new `ConnectionAckTimeout` variant, `handshake_timeout` takes the timeout as an argument, and `WsClient::with_ack_timeout` sets the ack timeout of a client. `heartbeat` keeps its signature and the `HEARTBEAT_INTERVAL`, `HEARTBEAT_TIMEOUT` and `HANDSHAKE_TIMEOUT` constants stay.
