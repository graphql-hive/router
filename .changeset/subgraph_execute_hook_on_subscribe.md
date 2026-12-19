---
hive-router: major
---

# `on_subgraph_execute` runs when the router sets up a subscription

`on_subgraph_execute` used to run only for query and mutation fetches, so a plugin couldn't add a header to a subscription request, refuse a subscription, or serve its events from somewhere else. Now it also runs once when the router subscribes to the subgraph a subscription starts with, never for each event. It sees the same request state as a query does, over WebSocket, SSE and multipart alike, and the new `is_subscription` field on the payload is `true` for this call.

A plugin can change the request, like its headers. It can replace `executor`, and the router then calls that executor's `subscribe` and resolves the rest of the plan for each of its events:

```rust
async fn on_subgraph_execute<'exec>(
    &'exec self,
    mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
) -> OnSubgraphExecuteStartHookResult<'exec> {
    if payload.is_subscription {
        payload.executor = self.subscription_executor.clone();
    }
    payload.proceed()
}
```

Or it can answer with `end_with_response` (or `end_with_graphql_error`): the router doesn't contact the subgraph, resolves the answer with the rest of the plan, sends it as the subscription's only event and completes. The subscription's error count, which usage reporting and the request summary read, includes its errors. End callbacks run over such an answer; when the subscription goes on to the executor they don't run, since a callback takes one response and a subscription has many.

If your plugin implements `on_subgraph_execute`, it now also runs for subscriptions, so check that what it does fits them. Tell them apart with `payload.is_subscription`, not with the operation kind in the request context: over a client WebSocket that context is shared by every operation on the connection, so a query running next to a subscription can read the subscription's kind.

What the hook doesn't cover:

- The fetches to other subgraphs that resolve each event, or a plugin's answer, don't run `on_subgraph_execute`. A plugin that authenticates subgraph requests authenticates the subscription, not those fetches.
- `on_subgraph_http_request` still doesn't run when the router subscribes.
- When the router can't resolve the subgraph's endpoint or build its subscription executor, the subscription fails before the hook runs, so a plugin can't stand in for that executor.

With a subgraph subscribed over WebSocket and `reuse_connections` on (the default), subscriptions share a subgraph connection when their connection fingerprint matches. The fingerprint covers the method, the path, the client headers selected by `traffic_shaping.router.dedupe.headers` (all of them by default) and the schema, and the router computes it before the hook runs. Headers the hook sets reach the subgraph in the `connection_init` of the subscription that opens a connection; later subscriptions with the same fingerprint reuse that connection as it was opened. A plugin that sets per-identity headers can give each identity its own connections by setting `execution_request.connection_fingerprint` to `ConnectionFingerprint::from_hash` of the current fingerprint and the identity. Otherwise, turn reuse off for that subgraph:

```yaml
traffic_shaping:
  subgraphs:
    reviews:
      websocket:
        reuse_connections: false
```

With inbound deduplication on (`traffic_shaping.router.dedupe.enabled: true`), identical subscriptions share one leader. The hook runs once, for the leader, and every joiner shares what it decided: a refusal, the headers it set or the executor it chose. Partition deduplication per identity with `add_inbound_dedupe_partition` in `on_http_request`, `on_graphql_params` or `on_graphql_validation` when that matters.

For custom builds: `SubgraphExecutorMap::subscribe` takes the plugin request state, like `execute`, and a subgraph name that lives as long as the request. It returns a `SubgraphSubscription`, either the event `Stream` or a plugin's `Response`, instead of the stream. `OnSubgraphExecuteStartHookPayload` has the new public field `is_subscription`.
