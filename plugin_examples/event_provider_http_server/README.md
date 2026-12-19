# HTTP Event Provider Plugin Example

This plugin turns HTTP POSTs into GraphQL subscription events. It runs in the router
process and needs no broker. Use it locally only: the publish endpoint is not
authenticated, and messages only reach subscribers on the same router replica.

## Try it

Run `cargo run` from `plugin_examples/event_provider_http_server`. The included
`router.config.yaml` loads the composed [events fixture](../../bin/router/src/query_planner/tests/fixtures/events/events.graphql).
Its `updates` field declares the mapping:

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
Percent-encode the provider and channel in the path: `quote:a%20b` publishes to
the channel `quote:a b`. The included config only listens on `127.0.0.1`.
If you get `404` just after subscribing, retry once the subscription is ready.

## How it works

```yaml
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
- `subscribe` receives all rendered, deduplicated channels at once, once per
  upstream subscription. With inbound deduplication, clients sending the same
  subscription share one call. Each literal
  name identifies one Tokio broadcast channel. Each subscriber gets its own
  receiver, and `select_all` merges them into one stream. A lagging receiver
  skips lost messages and continues with the oldest of the 128 retained messages.
- Setup does not await anything. The returned stream owns the receivers from
  the start. Dropping it, even before the first poll, releases the receivers
  and removes channels with no listeners. The router records provider metrics.
- When adapting this to a broker, never treat client-derived names as patterns.
  Connect lazily or in a background task, roll back partial subscriptions on
  cancellation, and reconnect inside the provider. A stream error ends the
  subscription. Each router replica needs its own delivery. Use `on_shutdown`
  for asynchronous cleanup.

Run `cargo test` in this directory for the HTTP-to-WebSocket round trip.
