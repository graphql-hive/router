# HTTP Event Provider Plugin Example

This plugin turns HTTP POSTs into GraphQL subscription events. It runs in the router
process and needs no broker. Use it locally only: the publish endpoint is not
authenticated, and messages only reach subscribers on the same router replica.

## Try it

Run `cargo run` from `plugin_examples/event_provider_http_server`. The included
`router.config.yaml` loads the composed [supergraph](../../bin/router/src/query_planner/tests/fixtures/events/supergraph.graphql).
The [event subgraph](../../bin/router/src/query_planner/tests/fixtures/events/events.graphql) declares the mapping for `updates`:

```graphql
updates(ids: [ID!]): Quote
  @eventStream(provider: "bus", channels: ["quote:{$args.ids}"], selection: "$")
```

Start this subscription over `graphql-transport-ws` at `ws://localhost:4000/graphql`:

```graphql
subscription {
  updates(ids: [7, 8]) { id price }
}
```

In another terminal, publish one JSON message:

```sh
curl -i http://localhost:4000/event-provider/bus/quote:7 \
  -H 'Content-Type: application/json' --data-binary '{"id":7,"price":"4.20"}'
```

The subscription receives `{"data":{"updates":{"id":"7","price":"4.20"}}}`.
Publishing to `quote:8` reaches the same subscription. The router decodes the
raw body as JSON or MessagePack according to the field's `format`, not the HTTP
content type. The example only selects fields supplied by the event, so the
fixture's other subgraph does not need to be running.

`POST /event-provider/{provider}/{channel}` returns `202` if a listener was
present, not a guarantee that the client processed the event. It returns `404`
for an unknown provider or a channel with no listeners. There is no replay.
The endpoint returns `413` if the body exceeds `limits.max_request_body_size`
and `408` if reading the entire body takes longer than
`traffic_shaping.router.body_read_timeout`. A zero timeout disables the deadline.
Percent-encode the provider and channel in the path: `quote:a%20b` publishes to
the channel `quote:a b`. The included config only listens on `127.0.0.1`.
If you get `404` just after subscribing, retry once the subscription is ready.

## How it works

```yaml
http: { host: 127.0.0.1 }
event_providers:
  bus: { kind: plugin, plugin: event_provider_http_server }
plugins:
  event_provider_http_server:
    enabled: true
    config: {}
```

- [main.rs](src/main.rs) registers the plugin with the router. In
  [plugin.rs](src/plugin.rs), `on_plugin_init` creates one independent bus for
  each name in `payload.event_provider_names()`. The plugin keeps a handle to
  publish messages, and the router keeps the provider across supergraph reloads.
  The router checks that the named plugin is configured and enabled before
  initialization and that it registered each provider afterward. If the plugin
  disables itself or fails to initialize, the router discards its providers and
  never starts the tasks it registered with `payload.register_background_task`.
- `hive_router::plugins::event_provider` exports the provider types and `BoxStream`.
  The router calls `subscribe` once per upstream subscription with all rendered,
  deduplicated channels. Each literal name identifies one Tokio broadcast
  channel. Each subscriber gets its own receiver, and `select_all` merges the
  receivers into one stream. A lagging receiver skips lost messages and continues
  with the oldest of the 128 retained messages.
- Inbound deduplication is opt-in (`traffic_shaping.router.dedupe.enabled`).
  Identical subscriptions can share one call unless the original `@eventStream`
  reads `$context`. The router decides this before `on_subgraph_execute`. If a
  plugin rewrites channels by identity, use `add_inbound_dedupe_partition` in
  `on_graphql_params` as in [dedupe_partition](../dedupe_partition), or disable
  inbound deduplication. Otherwise clients can share the first client's channel.
- Setup does not await anything. The returned stream owns the receivers from
  the start. Dropping it, even before the first poll, releases the receivers
  and removes channels with no listeners. With a telemetry meter, the router
  records provider metrics by `event_provider.name`, never channel. Only
  `subscribe.duration` adds a `result` label (`success` or `error`).
  `unsubscribe.duration` measures the synchronous stream drop.
- When adapting this to a broker, never treat client-derived names as patterns.
  Connect lazily or in a background task. Roll back partial subscriptions if a
  WebSocket client sends `complete` or the subgraph timeout cancels setup.
  Reconnect inside the provider. A stream error ends the subscription. Over
  WebSocket the client gets `error` without `complete` and the connection stays
  open, so clients don't reconnect on their own.
  Each router replica needs its own delivery. Use `on_shutdown`
  for asynchronous cleanup.

Run `cargo test` in this directory for channel cleanup, lag recovery, the body
read timeout and the HTTP-to-WebSocket round trip. The bus tests use
`EventSubscription::new(&channels, "events")` and `EventMessage::payload()`
without starting a router.
