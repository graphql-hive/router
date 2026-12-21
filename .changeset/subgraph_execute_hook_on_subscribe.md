---
hive-router: major
---

# `on_subgraph_execute` runs when the router sets up a subscription

`on_subgraph_execute` used to run only for query and mutation fetches, so a plugin couldn't add a header to a subscription request, refuse a subscription, or serve its events from somewhere else. Now it also runs once when the router subscribes to the subgraph a subscription starts with, never for each event. It sees the same request state as a query does, over WebSocket, SSE and multipart alike.

The new `is_subscription` field on the payload is `true` for this call, when the router is about to call the executor's `subscribe`, and `false` when it calls `execute` for a query, mutation or entity fetch.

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

Or it can answer with `end_with_response` (or `end_with_graphql_error`): the router doesn't contact the subgraph, resolves the answer with the rest of the plan, sends it as the subscription's only event and completes. The answer's errors count towards the request's error count, which usage reporting, the request summary and the `hive.router.graphql.errors_total` metric read. End callbacks run over such an answer; when the subscription goes on to the executor they don't run, since a callback takes one response and a subscription has many.

If your plugin implements `on_subgraph_execute`, it now also runs for subscriptions, so check that what it does fits them and use `payload.is_subscription` to tell them apart.

What the hook doesn't cover:

- The fetches to other subgraphs that resolve each event, or a plugin's answer, don't run `on_subgraph_execute`. A plugin that authenticates subgraph requests authenticates the subscription, not those fetches.
- `on_subgraph_http_request` still doesn't run when the router subscribes.
- When the router can't resolve the subgraph's endpoint or build its subscription executor, the subscription fails before the hook runs, so a plugin can't stand in for that executor.

With a subgraph subscribed over WebSocket and `reuse_connections` on (the default), operations to the same subgraph endpoint share a connection when their connection fingerprint matches. The router computes the fingerprint from the client request before the hook runs, so headers the hook sets reach the subgraph only in the `connection_init` of the operation that opens a connection; later operations with the same fingerprint reuse that connection as it was opened. A plugin that sets per-identity headers can give each identity its own connections by setting `execution_request.connection_fingerprint` to `ConnectionFingerprint::from_hash` of the current fingerprint and the identity. Otherwise, turn reuse off for that subgraph:

```yaml
traffic_shaping:
  subgraphs:
    reviews:
      websocket:
        reuse_connections: false
```

With inbound deduplication on (`traffic_shaping.router.dedupe.enabled: true`), identical subscriptions share one leader. The hook runs once, for the leader, and every client that joins shares what it decided: the headers it set, the executor it chose, or its answer, which each of them receives as its only event. Partition deduplication per identity with `add_inbound_dedupe_partition` in `on_http_request`, `on_graphql_params` or `on_graphql_validation` when that matters.
