---
hive-router: major
---

# Configurable WebSocket timers, and `1001` on shutdown

The WebSocket heartbeat and handshake timers were fixed at 5s, 10s and 10s. They can now be set:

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
```

- `connection_init_timeout` is how long a client has to send `connection_init`, `4408` closes it otherwise.
- `heartbeat` sets how often the router pings each client and how long a silent client stays connected. By default a silent client is closed with `1002`, which some clients, `graphql-ws` among them, never reconnect after. `on_timeout: terminate` drops the connection without a close frame instead, so they reconnect.
- `connection_ack_timeout` is how long the router waits for a subgraph's `connection_ack`, per subgraph or for all of them. Before, the router closed the connection at the timeout but still took a late `connection_ack`, and the operation failed later with a closed connection. Now the operation fails at the timeout.

When the router shuts down, open WebSocket connections are now closed with `1001` (going away), so clients reconnect to another instance right away. Before, they were dropped without a close frame.

For Rust API users: `WebSocketTarget` has a new `connection_ack_timeout` field, `WsInitError` has a new `AcknowledgementTimeout` variant, and the `heartbeat` and `handshake_timeout` helpers take their settings as arguments. The `HEARTBEAT_INTERVAL`, `HEARTBEAT_TIMEOUT` and `HANDSHAKE_TIMEOUT` constants stay, as the defaults.
