---
hive-router: major
---

# `on_subgraph_execute` runs for subscriptions

`on_subgraph_execute` used to run only for queries and mutations, so a plugin couldn't change how the router subscribes to a subgraph. Now it also runs for subscriptions, once when the router subscribes to the subgraph, never for each event. It sees the same request state as for a query, over WebSocket, SSE and multipart alike: the request's headers, the plugin context and the request context, with what earlier hooks stored in them. Over WebSocket, that includes what `on_http_request` stored for the connection.

A plugin can change the subscription request, like its headers, or replace the executor so the events come from its own `SubgraphExecutor`:

```rust
async fn on_subgraph_execute<'exec>(
    &'exec self,
    mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
) -> OnSubgraphExecuteStartHookResult<'exec> {
    payload.executor = self.subscription_executor.clone();
    payload.proceed()
}
```

The router calls the executor's `subscribe`, and resolves the rest of the plan for each event, as it does for the subgraph's events.

A response from `end_with_response` stands in for the subgraph's, as it does for a query: it's the subscription's only event, then the subscription completes. End callbacks run over it. When the subscription goes on to the executor, end callbacks don't run, a callback takes one response and a subscription has many.

Plugins that don't implement `on_subgraph_execute` see no change. One that does now runs for subscriptions too, so check that what it does fits them. The operation's kind, from `payload.request_context.read()`, tells a subscription apart.

For Rust API users: `SubgraphExecutorMap::subscribe` takes the plugin request state, like `execute`, and a subgraph name that lives as long as the request.
