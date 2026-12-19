# Subscription Event Limit

This example shows how a plugin can replace the executor of a subscription. It completes every subscription after a set number of events.

## How to run?

```bash
cargo run --package subscription-event-limit-plugin-example
```

## Configuration

```yaml
subscriptions:
  enabled: true
plugins:
  subscription_event_limit:
    enabled: true
    config:
      max_events: 2
```

## What does the plugin do?

`on_subgraph_execute` runs once for a subscription, before the router subscribes to the subgraph. The executor in the payload is the one the subscription's events come from, so a plugin can wrap it, or swap it for its own `SubgraphExecutor`.

The plugin checks `payload.is_subscription`, which is `true` only when the router is about to call the executor's `subscribe`, and wraps the router's executor:

```rust
payload.executor = Arc::new(Box::new(EventLimitExecutor {
    inner: payload.executor,
    max_events: self.max_events,
}));
```

`EventLimitExecutor` subscribes with the router's executor and takes the first `max_events` events:

```rust
let events = self.inner.subscribe(execution_request, timeout).await?;
Ok(events.take(self.max_events).boxed())
```

Queries, mutations and the entity fetches that resolve each event keep the router's executor. The hook doesn't run for those per-event fetches at all.
