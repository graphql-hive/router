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

Or it can answer with `end_with_response` (or `end_with_graphql_error`): the router doesn't contact the subgraph, resolves the answer with the rest of the plan, sends it as the subscription's only event and completes. The answer's errors count towards each client's usage report and request summary. The router also records them in `hive.router.graphql.errors_total`, once per execution. End callbacks run over such an answer; when the subscription goes on to the executor they don't run, since a callback takes one response and a subscription has many.

Over a client WebSocket, every operation on the connection shares the request context and plugin context. Don't infer the operation from either context. Use `payload.is_subscription` for this particular executor call. If you partition requests or authorize clients based on context, use one identity per client WebSocket.

What the hook doesn't cover:

- The fetches to other subgraphs that resolve each event, or a plugin's answer, don't run `on_subgraph_execute`. A plugin that authenticates subgraph requests authenticates the subscription, not those fetches.
- `on_subgraph_http_request` still doesn't run when the router subscribes.
- When the router can't resolve the subgraph's endpoint or build its subscription executor, the subscription fails before the hook runs, so a plugin can't stand in for that executor.

With `reuse_connections` on (the default), operations to the same subgraph WebSocket target (subgraph, resolved WebSocket URL, compression and `connection_ack` timeout) can share a connection when their fingerprints match. Before the hook, the router computes the fingerprint by hashing the method, path, client headers selected by `traffic_shaping.router.dedupe.headers` and the loaded supergraph's instance ID. For client WebSocket operations it uses `POST`, the WebSocket path and headers from `connection_init` by default, plus configured upgrade headers; `websocket.headers.source` can also select operation headers.

Only the operation opening a connection sends its headers in `connection_init`. The pool lookup happens after the hook, so a plugin can keep identities on separate connections. In the hook, hash the initial fingerprint together with the identity and set `execution_request.connection_fingerprint` using `ConnectionFingerprint::from_hash`. Otherwise, turn reuse off for that subgraph:

```yaml
traffic_shaping:
  subgraphs:
    reviews:
      websocket:
        reuse_connections: false
```

With inbound deduplication on (`traffic_shaping.router.dedupe.enabled: true`), identical subscriptions share one leader. Only the leader runs the hook, so clients share the headers and executor it chooses. If the hook answers instead, the leader and every client that joined while setup was in flight receive the answer once. Later requests run the hook again. Partition deduplication per identity with `add_inbound_dedupe_partition` in `on_http_request`, `on_graphql_params` or `on_graphql_validation` when that matters.
