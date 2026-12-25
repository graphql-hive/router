---
hive-router: minor
---

# Configurable WebSocket timers

The router supports configurable WebSocket timers. These are the defaults, with an example override for the `reviews` subgraph:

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

`connection_init_timeout` starts when the connection opens. It covers both the wait for the client's `connection_init` (close code `4408`) and the router's `on_websocket_connection_init` hooks (`4504`).

`heartbeat.interval` sets how often the router pings each client, starting when the connection opens. At each interval, the router disconnects clients that have sent neither a WebSocket ping nor a pong for longer than `heartbeat.timeout`. The timeout must be longer than the interval. `heartbeat: null` disables both the pings and the silence check, but not the `connection_init` timeout.

By default the router closes a silent connection with `1002`, which clients like `graphql-ws` treat as fatal. Set `on_timeout: terminate` to drop the connection without a close frame instead. Those clients can then retry after an abnormal closure.

`connection_ack_timeout` is how long the router waits for a subgraph to answer its `connection_init`, for all subgraphs or per subgraph. The router starts the subgraph heartbeat only after `connection_ack`, so the 10s silence timeout does not cut a longer handshake short.

If the subgraph misses the deadline, the router sends `4504` to the subgraph. The next operation opens a new subgraph connection.

For a WebSocket subscription, the router used to send `SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE` to the client. It now closes the client connection with `4503` by default, so one subscription's timeout disconnects every operation on that connection. Set `websocket.close_on_retryable_error` to `false` to receive the operation error and keep the connection open.
