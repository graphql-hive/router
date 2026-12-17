---
hive-router: minor
hive-connectors: patch
---

# Event-driven subscriptions

The router can now resolve subscription fields directly from events. An event subgraph declares which fields each message supplies. It needs no GraphQL server. The `hive-connectors` mapping API supports event selections, input analysis and channel rendering.

```graphql
extend schema
  @link(
    url: "https://specs.apollo.dev/federation/v2.7"
    import: ["@key", "@shareable", "@composeDirective"]
  )
  @link(
    url: "https://specs.graphql-hive.com/events/v0.1"
    import: ["@subscribe", "EventFormat", "JSONSelection"]
  )
  @composeDirective(name: "@subscribe")

scalar JSONSelection
enum EventFormat { JSON MSGPACK }

directive @subscribe(
  provider: String!
  channels: [String!]!
  format: EventFormat = JSON
  selection: JSONSelection!
) on FIELD_DEFINITION

type Subscription {
  quote(instrumentId: ID!): Quote
    @subscribe(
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

```yaml
subscriptions:
  enabled: true
websocket:
  enabled: true
event_providers:
  bus: { kind: memory }
```

- Providers are named at the top level. A reference to an unknown provider prevents the new supergraph from activating.
- `memory` is the only provider in this release. It is for in-process tests, not a production message broker. The `testing` feature exposes `SubgraphExecutorMap::publish_event` to publish bytes without a network endpoint. Messages are not replayed. If a subscriber falls behind the memory provider's 128-message channel buffer, it skips lost messages and continues with the oldest available message.
- Slow downstream fetches can fill `subscriptions.subgraph_buffer_capacity`. By default, the router drops incoming messages without ending the subscription. Each drop increments `hive.router.subscriptions.subgraphs.dropped_messages_total` for the `events` transport.
- For snapshots, set `subscriptions.subgraph_buffer_overflow: drop_oldest` and `subscriptions.subgraph_buffer_capacity: 1` to keep only the latest pending message across all channels of a subscription.
- Clients use the existing subscription transports. Do not link the Apollo Connect spec in an event subgraph. `@connect` still does not support subscriptions.

## Behavior

- Channel templates and `selection` use the Connect v0.4 mapping language. `$args` contains the subscription field arguments and `$context` reads custom request context keys, for example those set by a coprocessor. In `selection`, `$` is the decoded JSON (default) or MessagePack event.
- Only root field arguments feed `$args`. A nested argument such as `quote(currency:)` cannot select a channel. Use a root argument or `$context` instead.
- Read `$context` through a statically named key such as `$context.userId`. Reading the whole context or computing a key, for example `$context->get($args.key)`, prevents the supergraph from loading. Subscriptions that read context are not deduplicated across clients because the analysis stage can still change those values.
- Each template renders independently. Null or invalid expressions skip the channel. One list expression can produce several channels, one per non-null scalar item. Messages from all channels arrive on one subscription.
- The router checks that the selection can produce the fields the event subgraph declares on the return type. Use `selection: "$"` for messages that already match the schema. Map `__typename` for abstract types.
- Events that cannot be decoded or mapped are skipped. The router logs a debug message without the payload and increments `hive.router.subscriptions.subgraphs.dropped_events_total` for the subgraph.

## Provider metrics

Metrics under `hive.router.event_providers.*` use `event_provider.name`, never channel names.

- `channels.active` counts distinct channels. `listeners.active` counts each subscription once per channel. Divide listeners by channels to get average fan-out.
- `messages.received_total` counts messages before fan-out. `messages.dropped_total` counts losses per listener by `reason`. For `memory`, `reason=lagged` counts messages skipped when a listener falls behind the channel buffer.
- `subscribe.duration` and `unsubscribe.duration` measure seconds by `outcome` (`success` or `error`).
- `connected` (1 or 0) and `reconnects_total` apply only to providers with a connection. The `memory` provider emits neither.

## Errors

Subscription setup failures use the router's standard error response. Errors from an established stream include the event subgraph name in `extensions.service`.

| `extensions.code` | When |
| --- | --- |
| `EVENT_SUBSCRIPTION_NO_CHANNELS` | No channel rendered. |
| `EVENT_SUBSCRIPTION_TOO_MANY_CHANNELS` | More than 100 distinct channels rendered for one subscription. |
| `EVENT_SUBSCRIPTION_MULTIPLE_LISTS` | More than one expression in a template returned a list. Statically known cases fail at load time. |
| `EVENT_PROVIDER_ERROR` | The provider could not subscribe or its stream failed. The subscription ends. |
