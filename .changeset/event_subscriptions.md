---
hive-router: minor
---

# Event-Driven Subscriptions

The router can resolve subscription fields directly from events. An event subgraph declares which fields each message supplies. It needs no GraphQL server.

```graphql
extend schema
  @link(
    url: "https://specs.apollo.dev/federation/v2.7"
    import: ["@key", "@shareable", "@composeDirective"]
  )
  @link(
    url: "https://specs.graphql-hive.com/events/v0.1"
    import: ["@eventStream", "EventFormat", "JSONSelection"]
  )
  @composeDirective(name: "@eventStream")

scalar JSONSelection
enum EventFormat { JSON MSGPACK }

directive @eventStream(
  provider: String!
  channels: [String!]!
  format: EventFormat = JSON
  selection: JSONSelection!
) on FIELD_DEFINITION

type Subscription {
  quote(instrumentId: ID!): Quote
    @eventStream(
      provider: "bus"
      channels: ["quote:{$args.instrumentId}", "user:{$context.userId}"]
      format: MSGPACK
      selection: "$.payload { id price }"
    )
}

type Quote @key(fields: "id", resolvable: false) {
  id: ID!
  price: String @shareable
}
```

Compose this subgraph with a subgraph that can resolve `Quote` by `id`. For example, the main subgraph can declare:

```graphql
type Quote @key(fields: "id") {
  id: ID!
  price: String @shareable
  name: String
}
```

For `subscription { quote(instrumentId: 7) { price name } }`, each event supplies `price`. If the message omits `price`, the result is `null`, even though the main subgraph also declares it. The router fetches `name` from the main subgraph for each event, using the mapped `id`.

## Configuration

This local-only example requires a router binary that registers the `event_provider_http_server` plugin. Its HTTP publisher has no authentication. Keep it on loopback. The publisher enforces `limits.max_request_body_size` and returns HTTP 408 if reading the entire body exceeds `traffic_shaping.router.body_read_timeout` (zero disables the timeout).

```yaml
http: { host: 127.0.0.1 }
subscriptions:
  enabled: true
websocket:
  enabled: true
event_providers:
  bus: { kind: plugin, plugin: event_provider_http_server }
plugins:
  event_provider_http_server:
    enabled: true
    config: {}
```

- Providers are named at the top level. `kind: plugin` binds the name to a router plugin. The plugin's settings live under `plugins`, as usual.
- Before initializing plugins, the router checks that each provider names a configured, enabled plugin. Startup also fails if the plugin does not register the provider.
- Providers live for the lifetime of the router. Reloads and plugin-selected supergraphs share the same instances. A reference to an unknown provider prevents the new supergraph from activating.
- Slow downstream fetches can fill `subscriptions.subgraph_buffer_capacity`. By default, the router drops incoming messages without ending the subscription. Each drop increments `hive.router.subscriptions.subgraphs.dropped_messages_total` for the `events` transport.
- For snapshots, set `subscriptions.subgraph_buffer_overflow: drop_oldest` and `subscriptions.subgraph_buffer_capacity: 1` to keep only the latest pending message across all channels of a subscription.
- An event subgraph is a synthetic subgraph. `subscriptions.broadcast_capacity`, `subgraph_buffer_capacity`, `subgraph_buffer_overflow` and the `traffic_shaping` timeout and circuit breaker for its name apply to it like to any subgraph. `subscriptions.callback` and `subscriptions.websocket` don't, because the provider is its transport.
- Clients use the standard subscription transports. Do not link the Apollo Connect spec in an event subgraph. `@connect` does not support subscriptions.

## Behavior

- Channel templates and `selection` use the Connect v0.4 mapping language. `$args` contains the subscription field arguments and `$context` reads custom request context keys, for example those set by a coprocessor. In `selection`, `$` is the decoded JSON (default) or MessagePack event.
- Only root field arguments feed `$args`. A nested argument such as `quote(currency:)` cannot select a channel. Use a root argument or `$context` instead.
- Read `$context` through a statically named key such as `$context.userId`. Reading the whole context or computing a key, for example `$context->get($args.key)`, prevents the supergraph from loading. Subscriptions that read context are not deduplicated across clients because the analysis stage can still change those values.
- Each template renders independently. Null or invalid expressions skip the channel. One list expression can produce several channels, one per non-null scalar item. Messages from all channels arrive on one subscription.
- The router checks that the selection can produce the fields the event subgraph declares on the return type. Use `selection: "$"` for messages that already match the schema. Map `__typename` for abstract types.
- Events that cannot be decoded or mapped are skipped. The router logs a debug message without the payload and increments `hive.router.subscriptions.subgraphs.dropped_events_total` for the subgraph.

## Delivery

The provider receives all rendered channels in one subscription. Channel names are literal, even when client arguments contain wildcard characters. Each router replica needs its own copy of the events. A shared Kafka consumer group or JetStream durable consumer spreads messages across replicas instead.

With `traffic_shaping.router.dedupe.enabled`, identical subscriptions can share one provider call. The router checks the original `@eventStream` definition for `$context` before `on_subgraph_execute` runs. If a plugin rewrites channels by identity, partition deduplication by identity or disable it. Otherwise clients can share the first client's channel.

A WebSocket client's `complete` or the subgraph request timeout can cancel provider setup. Delivery is best effort. See `plugin_examples/event_provider_http_server` for a working example.

## Provider Metrics

When a telemetry meter is configured, the router records metrics under `hive.router.event_providers.*` with `event_provider.name`, never channel names. Providers need no instrumentation. Metrics count upstream subscriptions, so clients sharing a deduplicated subscription count once.

- `channels.active` counts distinct channels. `listeners.active` counts each subscription once per channel. Divide listeners by channels to get average fan-out.
- `messages.received_total` counts each message delivered to a subscription after provider fan-out, before the router buffers or decodes it.
- `subscribe.duration` measures seconds spent setting up the subscription by `result` (`success` or `error`). Canceled setup counts as an error.
- `unsubscribe.duration` measures seconds spent dropping the provider stream. It has no `result` label and doesn't cover asynchronous broker cleanup.

## Errors

A supergraph whose `@eventStream` field references an undeclared provider fails to load with `Unknown event provider '<provider>' for subgraph '<subgraph>'`. If a reload fails, the active runtime keeps serving requests. For a plugin-selected supergraph, the build failure returns `SUPERGRAPH_RUNTIME_ERROR` over HTTP and closes a WebSocket with `4500`.

Over WebSocket, a failed event subscription ends with `error` and no `complete`. Provider errors during setup or streaming leave the connection open. Setup timeouts, circuit breaker rejections and schema reloads close the whole connection with `4503` instead, unless `websocket.close_on_retryable_error` is `false`.

The subgraph timeout and circuit breaker guard setup only. A provider that fails to subscribe counts against the breaker. Invalid inputs and failures after setup do not. Errors from an established stream include the event subgraph name in `extensions.service` and are subject to error masking.

| `extensions.code` | When |
| --- | --- |
| `EVENT_SUBSCRIPTION_NO_CHANNELS` | No channel rendered. |
| `EVENT_SUBSCRIPTION_TOO_MANY_CHANNELS` | More than 100 distinct channels rendered for one subscription. |
| `EVENT_SUBSCRIPTION_MULTIPLE_LISTS` | More than one expression in a template returned a list. Statically known cases fail at load time. |
| `EVENT_PROVIDER_ERROR` | The provider could not subscribe or its stream failed. The subscription ends. |
| `EVENT_INVALID_OPERATION` | The event subgraph received something other than a single subscription field. |
| `EVENT_CONTEXT_UNAVAILABLE` | The router could not read the request context. |
| `SUBGRAPH_REQUEST_TIMEOUT` | The provider did not finish setup before the subgraph timeout. |
| `SUBGRAPH_CIRCUIT_BREAKER_REJECTED` | The circuit breaker of the event subgraph is open. |
| `SUBGRAPH_TIMEOUT_EXPRESSION_RESOLUTION_FAILURE` | The timeout expression of the event subgraph failed. |
| `SUBSCRIPTION_SCHEMA_RELOAD` | A reload retired the subscription's schema. |
