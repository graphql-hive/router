# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.15](https://github.com/graphql-hive/router/compare/hive-router-v0.0.14...hive-router-v0.0.15) - 2025-10-27

### <!-- 0 -->New Features

- *(router)* added support for label overrides with `@override` ([#518](https://github.com/graphql-hive/router/pull/518))
- *(config)* configuration override using env vars, enable/disable graphiql via config ([#519](https://github.com/graphql-hive/router/pull/519))

### <!-- 1 -->Bug Fixes

- *(query-planner, router)* fix introspection for federation v1 supergraph ([#526](https://github.com/graphql-hive/router/pull/526))

### <!-- 2 -->Refactoring

- *(error-handling)* add context to `PlanExecutionError` ([#513](https://github.com/graphql-hive/router/pull/513))

## [0.0.13](https://github.com/graphql-hive/router/compare/hive-router-v0.0.12...hive-router-v0.0.13) - 2025-10-23

### Added

- *(router)* support `hive` as source for supergraph ([#400](https://github.com/graphql-hive/router/pull/400))

### Fixed

- *(router)* use 503 instead of 500 when router is not ready ([#512](https://github.com/graphql-hive/router/pull/512))
- *(executor)* error logging in HTTP executor ([#498](https://github.com/graphql-hive/router/pull/498))
- *(executor)* handle subgraph errors with extensions correctly ([#494](https://github.com/graphql-hive/router/pull/494))
- *(ci)* fail when audit tests failing ([#495](https://github.com/graphql-hive/router/pull/495))
- *(executor)* project scalars with object values correctly ([#492](https://github.com/graphql-hive/router/pull/492))
- *(query-planner)* inline nested fragment spreads ([#502](https://github.com/graphql-hive/router/pull/502))

### Other

- Remove mimalloc override feature and use v3 ([#497](https://github.com/graphql-hive/router/pull/497))
- Add affectedPath to GraphQLErrorExtensions ([#510](https://github.com/graphql-hive/router/pull/510))
- Handle empty responses from subgraphs and failed entity calls ([#500](https://github.com/graphql-hive/router/pull/500))
- Rename default config file to router.config ([#493](https://github.com/graphql-hive/router/pull/493))

## [0.0.12](https://github.com/graphql-hive/router/compare/hive-router-v0.0.11...hive-router-v0.0.12) - 2025-10-16

### Added

- *(router)* Subgraph endpoint overrides ([#488](https://github.com/graphql-hive/router/pull/488))
- *(router)* jwt auth ([#455](https://github.com/graphql-hive/router/pull/455))
- *(router)* CORS support ([#473](https://github.com/graphql-hive/router/pull/473))
- *(router)* CSRF prevention for browser requests ([#472](https://github.com/graphql-hive/router/pull/472))
- *(executor)* include subgraph name and code to the errors ([#477](https://github.com/graphql-hive/router/pull/477))
- *(executor)* normalize flatten errors for the final response ([#454](https://github.com/graphql-hive/router/pull/454))

### Fixed

- *(router)* fix graphiql autocompletion, and avoid serializing nulls for optional extension fields ([#485](https://github.com/graphql-hive/router/pull/485))
- *(router)* improve csrf and other configs  ([#487](https://github.com/graphql-hive/router/pull/487))
- *(router)* allow null value for nullable scalar types while validating variables ([#483](https://github.com/graphql-hive/router/pull/483))

## [0.0.11](https://github.com/graphql-hive/router/compare/hive-router-v0.0.10...hive-router-v0.0.11) - 2025-10-08

### Added

- *(router)* Advanced Header Management ([#438](https://github.com/graphql-hive/router/pull/438))

### Fixed

- *(executor)* ensure variables passed to subgraph requests ([#464](https://github.com/graphql-hive/router/pull/464))

## [0.0.10](https://github.com/graphql-hive/router/compare/hive-router-v0.0.9...hive-router-v0.0.10) - 2025-10-05

### Other

- *(deps)* update actions-rust-lang/setup-rust-toolchain digest to 1780873 ([#466](https://github.com/graphql-hive/router/pull/466))

## [0.0.9](https://github.com/graphql-hive/router/compare/hive-router-v0.0.8...hive-router-v0.0.9) - 2025-09-09

### Fixed

- *(executor)* handle fragments while resolving the introspection ([#411](https://github.com/graphql-hive/router/pull/411))

### Other

- update Cargo.lock dependencies

## [0.0.8](https://github.com/graphql-hive/router/compare/hive-router-v0.0.7...hive-router-v0.0.8) - 2025-09-04

### Fixed

- *(executor)* added support for https scheme and https connector ([#401](https://github.com/graphql-hive/router/pull/401))

## [0.0.7](https://github.com/graphql-hive/router/compare/hive-router-v0.0.6...hive-router-v0.0.7) - 2025-09-02

### Fixed

- *(config)* use `__` (double underscore) as separator for env vars ([#397](https://github.com/graphql-hive/router/pull/397))

## [0.0.6](https://github.com/graphql-hive/router/compare/hive-router-v0.0.5...hive-router-v0.0.6) - 2025-09-02

### Fixed

- *(hive-router)* fix docker image issues  ([#394](https://github.com/graphql-hive/router/pull/394))

## [0.0.5](https://github.com/graphql-hive/router/compare/hive-router-v0.0.4...hive-router-v0.0.5) - 2025-09-01

### Other

- update Cargo.lock dependencies

## [0.0.4](https://github.com/graphql-hive/router/compare/hive-router-v0.0.3...hive-router-v0.0.4) - 2025-09-01

### Other

- *(deps)* update release-plz/action action to v0.5.113 ([#389](https://github.com/graphql-hive/router/pull/389))
## 0.7.0 (2026-12-25)

### Breaking Changes

#### `on_subgraph_execute` runs when the router sets up a subscription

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

Or it can answer with `end_with_response`, `end_with_graphql_error` or `end_with_graphql_errors`. The router resolves the answer with the rest of the plan without contacting the subscription's subgraph. It sends the answer as the subscription's only event and completes.

For WebSocket clients, a final status of `401` or `403` closes the connection with `4403` instead, and `408`, `429` or `5xx` closes it with `4503`, even if the answer includes data. This is on by default and disconnects every operation on the connection. Set `websocket.close_on_retryable_error` to `false` to receive the event instead.

The router masks the answer's errors like subgraph errors. They count towards each client's usage report and request summary. The router also records them in `hive.router.graphql.errors_total`, once per execution. End callbacks run over such an answer; when the subscription goes on to the executor they don't run, since a callback takes one response and a subscription has many.

Over a client WebSocket, every operation on the connection shares the request context and plugin context. Don't infer the operation from either context. Use `payload.is_subscription` for this particular executor call. If you partition requests or authorize clients based on context, use one identity per client WebSocket.

What the hook doesn't cover:

- The fetches to other subgraphs that resolve each event, or a plugin's answer, don't run `on_subgraph_execute`. A plugin that authenticates subgraph requests authenticates the subscription, not those fetches.
- `on_subgraph_http_request` still doesn't run when the router subscribes.
- When the router can't resolve the subgraph's endpoint or build its subscription executor, the subscription fails before the hook runs, so a plugin can't stand in for that executor.

With `reuse_connections` on (the default), operations with matching WebSocket targets and connection fingerprints can share a connection. The router computes the fingerprint before the hook, using the headers selected by `traffic_shaping.router.dedupe.headers`. For client WebSockets, `websocket.headers` determines where those headers come from. Only the operation opening a connection sends its headers in `connection_init`. The pool lookup happens after the hook, so a plugin that sets per-identity headers can keep identities on separate connections by setting `execution_request.connection_fingerprint` to `ConnectionFingerprint::from_hash` of the current fingerprint and the identity. Otherwise, turn reuse off for that subgraph:

```yaml
traffic_shaping:
  subgraphs:
    reviews:
      websocket:
        reuse_connections: false
```

With inbound deduplication on (`traffic_shaping.router.dedupe.enabled: true`), identical subscriptions share one leader. Only the leader runs the hook, so clients share the headers and executor it chooses. If the hook answers instead, the leader and every client that joined during setup share that answer. A WebSocket client can receive a close while an SSE client receives the event. Later requests run the hook again. Partition deduplication per identity with `add_inbound_dedupe_partition` in `on_http_request`, `on_graphql_params` or `on_graphql_validation` when that matters.

#### The circuit breaker now checks `error_status_codes` for subscription and WebSocket refusals

This is a bug fix that changes default behaviour.

For queries and mutations, the subgraph circuit breaker checks the status of a valid GraphQL response against `error_status_codes`. Refused subscriptions used to count as failures regardless of status, so a few clients with bad credentials could open the breaker for everyone.

Now the breaker also checks the status when a subgraph refuses a subscription or a query or mutation over WebSocket. It uses the HTTP status (including a refused upgrade) or subtracts `4000` from a `graphql-transport-ws` close code in `4400` to `4599`, so `4403` is `403` and `4503` is `503`. A setup failure without a status, like an unreachable subgraph, still counts as a failure, but a timeout waiting for a local request slot doesn't, because the request never reached the subgraph.

The same rules apply to an executor a plugin sets in `on_subgraph_execute`. A plugin that answers the request itself bypasses the breaker.

The breaker only sees whether a subscription starts. A connection that drops after the subscription started never counts. Without connection reuse (`reuse_connections: false` under `traffic_shaping.all.websocket` or a subgraph), a WebSocket subscription connects after it is handed to the client, so its setup failures don't count either.

An unlisted status counts as a success. Many refusals can lower the failure rate enough to keep the breaker closed while other requests fail.

### What changes by default

The default list (`500`, `502`, `503`, `504`) no longer counts refusals such as `401`, `403`, `429` or `4403` as failures. To count credential refusals again, include their HTTP statuses:

```yaml
traffic_shaping:
  all:
    circuit_breaker:
      enabled: true
      error_status_codes: [401, 403, 500, 502, 503, 504]
```

#### Close WebSocket Connections by Default When Reconnecting Can Help

When a WebSocket subscription failed because a subgraph connection dropped, a subgraph refused the client's credentials, or a supergraph reload ended a subscription, the router sent an `error` message, or a `next` followed by `complete`. `graphql-ws` treats either sequence as final, so the subscription stayed down until the application subscribed again.

The router now closes the WebSocket connection by default with a code that makes `graphql-ws` reconnect and resubscribe. A retryable failure of one operation disconnects every operation on that connection, including queries and mutations.

Set `websocket.close_on_retryable_error` to `false` to receive the failure as the operation's result and keep the connection open. Consider this when:

- Your client does not reconnect automatically. Apollo iOS and Apollo Kotlin do not reconnect by default. Enable reconnection in the client or set this option to `false` so one retryable failure does not end every operation on the app's connection.
- You send mutations over the same connection. The router ignores new operations after sending the close, but queries and mutations already running can finish. `graphql-ws` resends running mutations after reconnecting, which can run them twice.
- A subscription is always refused with a retryable status or its subgraph stays down. Each retry can interrupt the other operations on the connection.

```yaml
websocket:
  enabled: true
  close_on_retryable_error: false
```

The router closes with `4503` when a subscription's upstream connection drops, an HTTP callback heartbeat times out, a subgraph is unreachable, a supergraph reload ends a subscription, or no usable supergraph is loaded.

When a subgraph refuses a subscription (including the WebSocket upgrade) or a plugin or coprocessor ends an operation with a status at any stage before the plan runs, the router closes with `4503` for `408`, `429` or a `5xx` status. It closes with `4403` for `401` or `403` so the client can reconnect with new credentials (`graphql-ws` retries `4403` but gives up after `4401`). Once a query or mutation has run, a plugin changing the status or replacing the result does not trigger a retryable close. A non-JSON result closes the connection with `4500`. Subgraph failures in queries and mutations stay in the GraphQL result.

This option applies after `connection_ack`. It does not affect a plugin's decision to refuse the connection in `on_websocket_connection_init`. The hook's `on_end` callback reports the retryable close code and reason, including when a running subscription fails.

When a plugin answers subscription setup in `on_subgraph_execute`, its status follows the same rules as a subgraph refusal, even if the answer includes data. SSE and multipart clients still receive the answer as the only event, followed by completion. A plugin's answer to a query, mutation or entity fetch does not trigger a close. When the hook replaces the executor of a subscription, failures from that executor follow the same rules as a subgraph's.

If the router's own HTTP call to the coprocessor fails, connection failures, timeouts, body read failures, `408`, `429` and `5xx` give `4503`, but `401` and `403` do not give `4403`.

A coprocessor that ended an operation at `graphql.analysis` without a body used to close the connection with `4500`. Now, unless the status triggers a retryable close, the router sends the status in the operation's `error` message and keeps the connection open. This also fixes bodyless responses with the option off.

A subgraph's close code from `4400` to `4599` is read as the HTTP status it stands for (`4403` is `403`). A subgraph going away (`1001`) gives `4503`.

Failures a new connection runs into again, like a `400`, a malformed SSE or multipart event, or an `error` message from the subgraph, are still sent as the result. The close reason names the error code after masking or the operation's status, and a debug log records each close.

A persistent failure after acknowledgement, like a subgraph that stays down or a `429` that keeps being returned, makes `graphql-ws` reconnect every few seconds for as long as it lasts. Each acknowledgement resets the retry count, so the delay never grows.

#### WebSocket `complete` cancels operations at any stage

The router used to ignore a client's `complete` until a subscription or deferred response started streaming. Now, as soon as the router processes `complete` over `graphql-transport-ws`, it cancels the operation, even during hooks, coprocessor calls, preparation, planning or execution. It sends no further results for that operation. Other clients sharing the work through deduplication still get their results.

**A mutation can stop partway through.** Subgraphs may finish work they already received, and changes they made aren't rolled back. Disconnecting without sending `complete` still doesn't cancel running queries or mutations.

The router drops pending plugin hook futures, so code after an `await` and `on_end` callbacks may not run.

Reusing a running operation's id closes the connection with `4409`, even during setup. You can reuse the id as soon as you send or receive `complete`.

#### Plugins can accept or close WebSocket connections at `connection_init`

A new `on_websocket_connection_init` hook runs once per WebSocket connection, when the client sends `connection_init` and before the router sends `connection_ack`. A plugin can read the client's `connection_init` payload, set a `connection_ack` payload, set state for every operation on the connection, close the connection instead of acknowledging it, and register an `on_end` callback that runs once the connection is closed.

The client's payload is read-only. Its fields become operation headers according to `websocket.headers`. To send a different header to subgraphs, store the user in the plugin context and read it in `on_subgraph_execute`:

```rust
async fn on_websocket_connection_init<'exec>(
    &'exec self,
    payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
) -> OnWebSocketConnectionInitStartHookResult<'exec> {
    let token = payload
        .connection_init_payload
        .and_then(|init| init.fields.get("token"))
        .and_then(|token| token.as_str());
    let Some(user) = self.user_for(token) else {
        return payload.end_with_graphql_error(
            GraphQLError::from_message_and_code("Forbidden", "FORBIDDEN"),
            StatusCode::FORBIDDEN, // closes with 4403 "Forbidden", without an acknowledgement
        );
    };
    let written = payload.request_context.write().map(|mut write| {
        write.authentication().set_authenticated(user.scopes.iter().cloned());
    });
    if written.is_err() {
        return payload.end_with_response(CloseCode::InternalServerError(None));
    }
    payload.context.insert(user);
    payload.on_end(|end| {
        tracing::info!(acknowledged = end.acknowledged, code = ?end.close.as_ref().map(CloseFrame::code));
        end.proceed()
    })
}

async fn on_subgraph_execute<'exec>(
    &'exec self,
    mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
) -> OnSubgraphExecuteStartHookResult<'exec> {
    if let Some(user) = payload.context.get_ref::<User>() {
        payload.execution_request.headers.insert("x-user-id", user.id.into());
    }
    payload.proceed()
}
```

The router reuses WebSocket connections to subgraphs by default, and only the operation that opens one sends its headers. If a subgraph uses WebSockets, also add the user to `execution_request.connection_fingerprint`, as the `websocket_connection_init` plugin example does, or turn `reuse_connections` off for it.

Closing before the acknowledgement lets clients back off between rejected connection attempts. By default, `graphql-ws` retries `4403`, `4408`, `4504` and `1013` with randomized exponential backoff, up to five retries. It treats `4400`, `4401`, `4429` and `4500` as fatal. Receiving `connection_ack` resets its retry count.

A plugin can close the connection with a `CloseCode`. `end_with_graphql_error` maps HTTP status `401` to `4401` "Unauthorized", `403` to `4403`, any other `4xx` or `5xx` to `4000` plus the status, and anything else to `4500`. Except for `401`, the reason is the error message. For other codes, use `CloseCode::Custom(CloseFrame)`. `CloseFrame::new(code, reason)` rejects codes a server cannot send. If a plugin reuses a client-only close code from a received frame in `CloseCode::Custom`, the router sends `4500` instead.

Every operation on the connection sees the authentication state the hook set for `@authenticated` and `@requiresScopes`. The JWT module's `require_authentication` still applies to each operation.

Inbound deduplication compares the operation and selected headers, not plugin authentication, so clients with different scopes can share a response. If your plugin sets authentication, call `add_inbound_dedupe_partition` in `on_graphql_params` with a hash of what makes responses differ, such as the user's ID or scopes.

The hook can read plugin context entries from `on_http_request` for the upgrade request. Operations can use `get_ref` to read entries inserted by either hook. Treat these entries as read-only connection state. When a plugin sets `connection_ack_payload`, the acknowledgement carries it as its `payload`.

The hooks have until `websocket.connection_init_timeout`, counted from when the connection opened, to finish. When they don't, the router drops their future and closes the connection with `4504` "Connection acknowledgement timeout", which `graphql-ws` retries. If the connection starts closing while a hook runs, even with a close frame without a code, the router cancels the pending hook, skips the remaining hooks and sends no acknowledgement. A client disconnect also cancels the hooks, so a slow hook doesn't hold the connection's `max_long_lived_clients` slot after the client is gone. The `on_end` callbacks of plugins that already returned run in reverse plugin order and report whether the router acknowledged the connection. `close` is the first close frame with a code the router recorded, sent or received. This includes `1001` on shutdown and `1002` when `websocket.heartbeat.on_timeout` is `close`. Heartbeat termination and disconnects without a recorded close report `None`.

The router ignores all messages on a connection whose subprotocol it refused, so a client can't bypass the hooks by ignoring the `4406` close. A `connection_init` that arrives after the timeout close is never acknowledged either. Without a plugin that sets an acknowledgement payload, the router sends `{"type":"connection_ack"}` when it accepts a connection.

#### Report WebSocket Subscription Failures With an `error` Message or a Retryable Close

When a subscription failed after it started, the router sent the failure to WebSocket clients as a `next` message carrying the errors, followed by `complete`. That happened when the subgraph connection dropped, when executing the plan for an event failed, and when the subgraph ended the subscription with a WebSocket `error` message or an HTTP callback `complete` with errors. Clients took it as an event and a normal end, and couldn't tell a failed subscription from a finished one without checking the error codes.

When reconnecting can help, as with a dropped subgraph connection, the router now closes the WebSocket by default so clients can reconnect and resubscribe. A retryable failure of one operation disconnects every operation on that connection. Set `websocket.close_on_retryable_error` to `false` to keep the connection open and receive the failure as the operation's `error` message instead.

For other failures, the router now sends the operation's `error` message, as the [GraphQL over WebSocket protocol](https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md#error) describes for errors during execution. `graphql-ws` and most other clients pass it to the subscription's error handler. The router preserves error masking and all the errors from a subgraph's `error` message or HTTP callback `complete`. These subgraph errors only end the operation because reconnecting would send the same request.

For example, with `websocket.close_on_retryable_error: false`, a dropped subgraph connection produces this message:

```json
{"type":"error","id":"1","payload":[{"message":"Unexpected error","extensions":{"code":"SUBGRAPH_WEBSOCKET_CLIENT_FAILURE","service":"reviews"}}]}
```

The router used to send `error` followed by `complete` when a supergraph reload ended a subscription. It now closes the connection with `4503` by default. With retryable closes disabled, it sends only `error`, which ends the operation under the protocol.

GraphQL errors a subgraph returns in an event, and errors resolving fields of an event, are still sent in `next` messages next to the event's data. For SSE and multipart clients, a subgraph's WebSocket `error`, an HTTP callback `complete` with errors and a callback heartbeat timeout now arrive as `{"errors":[...]}` instead of `{"data":null,"errors":[...]}`. Other payloads keep their previous format.

A full subscription buffer no longer drops the error that ends a subscription, including when an HTTP callback completes with errors.

When a subscription fails after it started, including when a callback completes with errors or its heartbeat times out, the router now records the client subscription as ended with reason `error` on every transport, and no longer counts the failure as a message sent to the client. Before, it recorded such a failure as `completed` and counted it as a sent message.

### Features

#### Configurable WebSocket timers

The router supports configurable WebSocket timers. These are the defaults, with an example override for the `reviews` subgraph:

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
  subgraphs:
    reviews:
      websocket:
        connection_ack_timeout: 30s
```

`connection_init_timeout` starts when the connection opens. It covers both the wait for the client's `connection_init` (close code `4408`) and the router's `on_websocket_connection_init` hooks (`4504`).

`heartbeat.interval` sets how often the router pings each client, starting when the connection opens. At each interval, the router disconnects clients that have sent neither a WebSocket ping nor a pong for longer than `heartbeat.timeout`. The timeout must be longer than the interval. `heartbeat: null` disables both the pings and the silence check, but not the `connection_init` timeout.

By default the router closes a silent connection with `1002`, which clients like `graphql-ws` treat as fatal. Set `on_timeout: terminate` to drop the connection without a close frame instead. Those clients can then retry after an abnormal closure.

`connection_ack_timeout` is how long the router waits for a subgraph to answer its `connection_init`, for all subgraphs or per subgraph. The router starts the subgraph heartbeat only after `connection_ack`, so the 10s silence timeout does not cut a longer handshake short.

If the subgraph misses the deadline, the router sends `4504` to the subgraph. The next operation opens a new subgraph connection.

For a WebSocket subscription, the router used to send `SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE` to the client. It now closes the client connection with `4503` by default, so one subscription's timeout disconnects every operation on that connection. Set `websocket.close_on_retryable_error` to `false` to receive the operation error and keep the connection open.

### Fixes

#### Report the input type of an empty input object in usage reports

An empty input object, passed as a literal (`filter: {}`) or, with `process_variables`, as a variable value, reported no input type. Hive Console could then show "No usage" for a schema change that breaks these operations, such as the input type becoming an enum or a required input field being added. Usage reports now include the input type, matching `@graphql-hive/core`. An operation whose only use of a type is an empty object gets a new hash in Hive Console Insights.

#### WebSocket clients get `1001` when the router shuts down

During graceful shutdown, the router sends `1001` (going away) to open WebSocket connections, even before `connection_init` or with `websocket.heartbeat` turned off. It sends the close frame without waiting for in-flight operations and allows up to 5s for the client's reply. In-flight handlers can still delay worker shutdown, which is bounded by `http.shutdown_timeout`. A forced shutdown or an expired deadline can still cut the connection before the close frame arrives.

This behavior is always on. Clients can reconnect as soon as they receive `1001`. Active subscriptions end without `complete`, so clients like `graphql-ws` can resubscribe after reconnecting.

Once shutdown starts, the router ignores new `subscribe` messages, including queries and mutations. No results are sent after the close frame. A client still can't tell whether an in-flight mutation was applied.

The router truncates GraphQL over WebSocket close reasons to at most 123 bytes without splitting a UTF-8 character.

## 0.6.2 (2026-12-19)

### Features

#### The default build no longer compiles `ring`

A `hive-router` built with its default features (`aws-lc-rs`) still had [`ring`](https://docs.rs/ring) in it, next to AWS-LC. Three dependencies asked for it with a feature of their own. Now each build has one crypto backend: AWS-LC with the default features, `ring` with `default-features = false, features = ["ring"]`. A CI check covers both.

What changed to get there:

- **The router's HTTP clients** (Hive Console CDN and usage reporting, JWKS, Apollo GraphOS) took `reqwest` with a `ring` fallback, for a process with no rustls crypto provider installed. They now take it without a backend and use the installed provider, as the rest of the router's TLS does. The router's binary installs one at startup, and an embedded router already refuses to build without one. A custom binary has to call `init_rustls_crypto_provider()` (or install another provider) before `router_entrypoint`, as the plugin system's setup does. `router_entrypoint` now checks for it, and fails with the new `RouterInitError::NoCryptoProvider` when there's none. Before, a binary built with the default features started without one and panicked when it loaded its first supergraph: its rustls had two backends to pick from. A binary built with `ring` alone could run without the call, as rustls picks its only backend by itself. It gets the error now too, so add the call.
- **The OTLP gRPC exporter** took its TLS with `ring`. It now takes it without a backend.
- **Expressions lose three VRL functions**: `http_request`, `dns_lookup` and `reverse_dns`. VRL's network functions depend on a `reqwest` that compiles `ring` in, so they're turned off. An expression that calls one of them is now an invalid expression: the router logs VRL's `undefined function` diagnostic and refuses it, as it does for any expression that doesn't compile. The rest of the VRL standard library is unchanged.

### `hive-console-sdk`

The SDK has a new feature, `ring`, on by default. It keeps what the SDK did before: its HTTP clients fall back to `ring` when the process has installed no rustls crypto provider.

Without it, the SDK compiles no crypto backend, and the application has to install a provider before it creates a client (creating one panics otherwise):

```toml
hive-console-sdk = { version = "0.3", default-features = false }
```

The three VRL functions above are gone from the SDK's expressions too.

### Fixes

#### The `graphql.operation` span of an embedded router is an `internal` span

A router embedded in an application (`RouterBuilder`, with `spans(true)`) marked the `graphql.operation` span of each `Router::execute` call as a `server` span, as the router's HTTP server does. No request crosses a process boundary there: the application owns the server span of the request it serves, so a trace had two server spans for one request, or a server span with no request behind it.

The span's `otel.kind` is now `internal` for operations run with `Router::execute`. Its name, its attributes and its place in the trace are unchanged, and so are the spans of the router's HTTP and WebSocket servers.

#### An embedded router stops quietly when its Tokio runtime stops

A router embedded in an application (`RouterBuilder`) runs its background work on one thread of its own, on top of the application's Tokio runtime. When that runtime stopped while the router was still running, as when `main` returns without a call to `Router::shutdown`, that thread panicked with `A Tokio 1.x context was found, but it is being shutdown`: it polled a timer of a runtime that was gone. The panic changed nothing, as the process was on its way out, but it could print at every exit.

The router thread now stops when the runtime does. The runtime's shutdown waits for it to get there: a millisecond or two when the thread is idle, longer when it's in the middle of something (loading a supergraph, say), and `http.shutdown_timeout` at most, for each router on the runtime.

A router thread that's busy for longer than that is left behind, and the panic is still possible there: the runtime stops, and what the thread polls next that uses a timer panics with the same message. The router logs a warning when it gives up waiting.

A router that stops this way doesn't shut down gracefully: its telemetry and usage reports aren't flushed, and the plugins' `on_shutdown` doesn't run. It logs a warning that says so. Call `Router::shutdown` before the runtime stops to get those.

A `Router` that outlives its runtime is shut down, as after `Router::shutdown`: `is_ready()` returns `false` and `execute()` fails with `ExecuteError::ShutDown`, also when it's called from another runtime.

#### `insta` is a dev-dependency only

`insta` was listed under both `[dependencies]` and `[dev-dependencies]` of `hive-router`, but only tests use it. It is now a dev-dependency only, so projects that depend on the `hive-router` crate no longer compile `insta` and its dependencies.

#### Deduplicated subscriptions close their upstream when the last client leaves

With `traffic_shaping.router.dedupe.enabled: true`, a deduplicated subscription kept its upstream subgraph subscription open after every client had disconnected or sent `complete`. It stayed open until a supergraph reload or a restart, and later identical subscriptions joined the leaked upstream.

The router now closes the upstream subscription as soon as its last client leaves, the same as without deduplication. A client subscribing while that cleanup is in progress starts a new upstream subscription instead of joining the one that is closing.

## 0.6.1 (2026-12-17)

### Features

#### Demand control: configurable default costs and abstract type costing, and `@listSize` precedence

### `default_costs`

The costs used where the schema has no `@cost` can now be set. The defaults are the costs used so far:

```yaml
demand_control:
  default_costs:
    mutation: 10     # added once for every mutation sent to a subgraph, estimated cost only
    scalar: 0        # every scalar returned, `String`, `Int`, `Float`, `Boolean` and `ID` included
    enum: 0          # every enum value returned
    input_object: 1  # every input object passed as an argument
```

They apply to both the estimated and the actual cost, except `mutation`, which only adds to the estimate. `__typename` is always free.

### `@listSize` with both `slicingArguments` and `assumedSize`

A slicing argument the request gives now sets the list size, and `assumedSize` is used only when it gives none. Before, `assumedSize` won even when the request asked for fewer items, like `first: 5`.

A slicing argument the request leaves out, or passes as a variable it doesn't send, takes its schema default, like `items(first: Int = 10)`, and counts as given. So does a nested one, like `page.first` with `input Page { first: Int = 100 }` and `page: {}`. A list slicing argument given a single value, which GraphQL reads as a list of one, has a size of 1.

`requireOneSlicingArgument` (`true` unless set) is now checked on these fields too, on lists whose items cost nothing, like `[String!]!` with the default scalar cost, and on lists inside a list of size 0: a request has to give exactly one of the slicing arguments, or it's rejected. Set `requireOneSlicingArgument: false` to let a request give none, and cost the list as `assumedSize`.

### `abstract_types`

How fragments on a union or interface are costed can now be chosen, for both the estimated and the actual cost:

```yaml
demand_control:
  abstract_types: max # `sum` by default
```

- `sum` (default, the behavior so far): every fragment adds its fields, and a field selected twice counts twice.
- `max`: an object is of one concrete type, so the selection costs as much as its costliest type. A field selected both on the interface and in a fragment, like `type` in `geoLocation { type ... on Point { type coordinates } }`, is one field of the response and counts once.

With `max`,

```graphql
{
  payload {
    ... on StoreCreated { nameAllLocales { locale value } }
    ... on StoreNameSet { nameAllLocales { locale value } }
  }
}
```

counts `nameAllLocales` once, not twice.

### Union and interface type costs

A field returning a union or an interface now costs as much as the costliest of its types that has a `@cost`, like `CostlyA` in `union Result = CostlyA | Other` with `type CostlyA @cost(weight: 100)`. Types without `@cost` don't count, and it's 1 when none has one. Before, it was always 1. It applies to both modes and to both the estimated and the actual cost.

### Breaking changes

- A request that leaves out the slicing arguments of a `@listSize` field with both `slicingArguments` and `assumedSize` used to be costed as `assumedSize`. With `requireOneSlicingArgument` `true`, which it is unless set, it's now rejected. Set `requireOneSlicingArgument: false` on fields that should keep accepting it.
- A field returning a union or an interface whose types have a `@cost` costs more than before, see above.

### Fixes

- The actual cost of a fragment skipped with `@include(if:)` or `@skip(if:)` no longer counts its fields.

## 0.6.0 (2026-12-16)

### Breaking Changes

#### Plugins see subgraph responses with an empty body

When a subgraph answered with an empty body, the router failed the request before the `on_end` callbacks of `on_subgraph_http_request` ran. Plugins only saw a `SUBGRAPH_RESPONSE_BODY_EMPTY` error, without the HTTP status, so they couldn't tell an empty `400` from an empty `200` or `500`.

Now the body is checked after those callbacks, the same way the content-type and JSON checks already were. `on_end` gets the status, headers and the empty body of every response the subgraph sent, and a plugin can replace the response with `end_with_response`. When no plugin does, the request still fails with `SUBGRAPH_RESPONSE_BODY_EMPTY`.

If your plugin reads the body in `on_end`, it can now be empty.

Other effects:

- With request deduplication on, requests waiting on the same in-flight request now share its empty response. Before, each of them sent the request again, one after another.
- An empty body with a `Content-Encoding` header is no longer decompressed, so it fails with `SUBGRAPH_RESPONSE_BODY_EMPTY` instead of `SUBGRAPH_RESPONSE_DECOMPRESSION_FAILURE`.
- A response with an invalid content-type is now recorded on the HTTP client metrics, with `error.type=SUBREQUEST_MALFORMED_RESPONSE`. Before, it was left out.

### Fixes

#### Subgraph errors with a non-string `extensions.code` no longer drop the response

When a subgraph error had a `code` (or `service`) in `extensions` that wasn't a string, like `"code": 3002`, the router failed to read the whole subgraph response and returned `SUBREQUEST_MALFORMED_RESPONSE`, losing the subgraph's `data` and `errors`.

The GraphQL spec puts no limits on what goes in `extensions`, so the router now forwards such a value to the client as-is.

## 0.5.0 (2026-12-15)

### Breaking Changes

#### Plugins can authenticate requests for `@authenticated` and `@requiresScopes`

A plugin can now set who sent a request, for requests it authenticates itself, like a session cookie it decrypts. `@authenticated` and `@requiresScopes` are checked against what it sets, without a JWT:

```rust
fn on_http_request<'req>(
    &'req self,
    payload: OnHttpRequestHookPayload<'req>,
) -> OnHttpRequestHookFuture<'req> {
    Box::pin(async move {
        if let Some(session) = read_session(&payload.router_http_request) {
            if let Ok(mut write) = payload.request_context.write() {
                write.authentication().set_authenticated(session.scopes);
            }
        }
        payload.proceed()
    })
}
```

`set_authenticated(scopes)` and `set_unauthenticated()` are available in `on_http_request`, `on_graphql_params`, `on_graphql_parse`, `on_graphql_validation` and `on_graphql_analysis`. What a plugin sets replaces what the `jwt` module found for that request. The `jwt` module's own settings, like `require_authentication`, still apply.

A coprocessor can do the same from its context patch, at the `router.request`, `graphql.request` or `graphql.analysis` stage:

```json
{
  "version": 1,
  "control": "continue",
  "context": {
    "hive::authentication::jwt_status": true,
    "hive::authentication::jwt_scopes": ["read:price"]
  }
}
```

`jwt_status` takes a boolean or `null`, `jwt_scopes` an array of strings or `null`. Both used to be refused as forbidden mutations.

### Breaking: `@authenticated` and `@requiresScopes` are enforced without the `jwt` module

They used to be skipped when the `jwt` module was off. Now a request that nothing authenticated is anonymous: fields with `@authenticated` or `@requiresScopes` are denied for it. To keep skipping them when the `jwt` module is off:

```yaml
authorization:
  directives:
    skip_authentication_rules_without_jwt: true
```

`@policy` is enforced either way, as before.

## 0.4.0 (2026-12-14)

### Breaking Changes

#### Run the router inside another application

The router can now run inside another application, such as an Axum server, without its own HTTP server. `Router::builder(config).build()` starts it on the application's Tokio runtime, and `Router::execute` runs a GraphQL operation through the router's pipeline:

```rust
// once per process, see "Startup, readiness and shutdown"
hive_router::init_rustls_crypto_provider();

let router = hive_router::Router::builder(config)
    .plugins(PluginRegistry::new().register::<MyPlugin>())
    .build()
    .await?;

let response = router
    .execute(
        ExecutionRequest::new("query User($id: ID!) { user(id: $id) { name } }")
            .variable("id", "1")
            .headers(headers),
    )
    .await?;

// when the application shuts down
router.shutdown().await;
```

`Router` is `Clone + Send + Sync`, and `execute` returns a `Send` future, so it can be called from any handler. The new `embedded_axum` example serves GraphQL from an Axum server this way.

### What runs for an operation

`execute` runs the same pipeline as an HTTP request to the router's GraphQL endpoint, from the GraphQL params on:

- Client identification, from the passed headers
- JWT authentication, from the passed headers
- Plugin hooks, from `on_graphql_params` on: parse, validation, analysis, query plan, execute, subgraph execute, subgraph HTTP request and `on_graphql_error`
- Coprocessor stages `graphql.request`, `graphql.analysis` and `graphql.response`
- Persisted documents, including `require_id` (see [Persisted documents](#persisted-documents))
- Parsing, validation (including operation limits) and normalization, with their caches
- Introspection policy and authorization
- Progressive override
- Query planning and execution against the subgraphs, including demand control
- Header propagation and response header rules
- The router's `request_timeout`
- Inbound request deduplication
- Usage reporting and metrics

The response is what an HTTP client would get, in the GraphQL over HTTP format (`application/graphql-response+json`): its status, headers and body. Pipeline errors, such as validation errors, failed authorization or a timeout, are part of the response, with the same status the HTTP server uses. `execute` returns an error only after `shutdown`, or when a plugin ends the operation with a streamed body.

Plugins and coprocessors see the operation as a `POST` to the configured GraphQL endpoint.

### What doesn't run

These belong to the router's HTTP server, so the application handles them:

- CORS
- CSRF prevention
- Content negotiation (the response is always `application/graphql-response+json`)
- Request body reading, decompression and size limits
- HTTP server metrics, the health and readiness endpoints, and the landing page
- The `on_http_request` plugin hook, so a plugin's `set_supergraph` doesn't apply (see [Choosing the supergraph](#choosing-the-supergraph))
- Coprocessor stages `router.request` and `router.response`

### Persisted documents

`persisted_documents` applies as it does over HTTP. With `require_id`, an operation sent as text gets the `PERSISTED_DOCUMENT_ID_REQUIRED` error response, so an application that passes its clients' operations on keeps its safelist.

`ExecutionRequest::document_id` runs a persisted document:

```rust
let response = router
    .execute(ExecutionRequest::document_id("sha256:abc123").variable("id", "1"))
    .await?;
```

The router looks the id up in the configured storage. The configured `selectors` don't apply to it: they say where an HTTP request carries the id, and here the application names it. An id in `extensions`, such as `persistedQuery.sha256Hash`, is found through the selectors, as over HTTP.

### Choosing the supergraph

An operation runs against the router's configured supergraph. `ExecutionRequest::supergraph` runs it against another one, a `Supergraph` or a snapshot of it:

```rust
let supergraph = Supergraph::from_sdl("variant-a", &sdl, SupergraphOptions::default())?;

let response = router
    .execute(ExecutionRequest::new(query).supergraph(&supergraph))
    .await?;
```

Over HTTP, a plugin picks a supergraph per request with `set_supergraph` in `on_http_request`. That hook doesn't run in-process, so the application picks it instead. Keep the `Supergraph` alive for as long as operations should use it, as a plugin does.

With `supergraph.source: plugin`, the router has no supergraph of its own: every operation needs one, and one without it gets `503 Service Unavailable`.

### Tracing

The router creates no spans of its own by default. `RouterBuilder::spans(true)` turns them on:

```rust
let router = hive_router::Router::builder(config).spans(true).build().await?;
```

- The spans are the ones the HTTP server creates for an operation: the operation, its parsing, validation, planning and execution, and each subgraph request.
- They go to the application's `tracing` subscriber, with the target `hive-router`, under the span that's current when `execute` is called.
- The setting belongs to that router. It doesn't change the tracing of other routers in the process.

Requests to subgraphs and coprocessors continue a trace, with spans on or off:

- The trace of the current span, when the router can read it. That needs the application to use the router's versions of `opentelemetry` and `tracing-opentelemetry`.
- Otherwise, the trace the passed headers name: `traceparent`, or whichever format `telemetry.tracing.propagation` enables. This works with any OpenTelemetry version, and without OpenTelemetry.

So an application that wants subgraph spans under its own span, whatever its versions, injects its current trace context into the headers it passes to `execute`.

### Not supported yet

- Subscriptions. They get an error response.
- `@defer`. An in-process response is a single one, so an operation that defers something gets a `406` error response (`DEFER_TRANSPORT_NOT_SUPPORTED`) before anything runs.
- Queries and mutations to a subgraph over WebSocket. A supergraph is refused when one of its subgraphs takes subscriptions over WebSocket (`subscriptions.websocket`) and resolves to `traffic_shaping` `websocket.execute_mode: websocket`. The setting alone is fine when no subgraph ends up with it, or when a subgraph overrides it with `http`. A configured supergraph that's refused isn't loaded: the error is logged, the one before it keeps serving, and when there's none the router stays not ready. One passed with the operation gets a `500` response (`SUPERGRAPH_RUNTIME_ERROR`), with the reason in the logs.
- Plugin hooks that call `ntex::rt::spawn`. Hooks run on the application's runtime, so this panics. Background tasks plugins register aren't affected.
- Trace exporters and the Prometheus endpoint. They're skipped with a warning.

### Startup, readiness and shutdown

- The application installs the process's rustls crypto provider before `build`, which returns an error when there's none. `hive_router::init_rustls_crypto_provider()` installs the one the crate is built with, which is AWS-LC by default and the one the router's binary uses, and an application can install another instead. The router doesn't pick one, because there's one per process.
- `build` returns once plugins are initialized and background tasks are running. The router's startup and background work (supergraph polling, JWKS refresh, usage reporting, and plugin background tasks) run on one thread the router owns, which runs an ntex runtime on the application's Tokio runtime. No second Tokio runtime is created.
- The configured supergraph loads in the background after `build` returns. `Router::is_ready` reports when it has. Until then, `execute` responds with `503 Service Unavailable` and a `Retry-After` header, as the HTTP server does, unless the operation brings its own supergraph. With `supergraph.source: plugin` there's nothing to load, so the router is ready once `build` returns.
- `shutdown` refuses new operations, waits for the running ones to finish, then stops the background tasks, flushes telemetry and runs the plugins' `on_shutdown`. Running operations get `http.shutdown_timeout` to finish, as requests to the HTTP server do. Dropping the last `Router` clone stops the router without waiting for it.
- The router doesn't install a tracing subscriber or global OpenTelemetry providers. Its logs go to the application's subscriber, and its metrics are still exported. For spans, see [Tracing](#tracing).

The HTTP server now starts and stops through the same code as an embedded router, so its behavior doesn't change.

Closes https://github.com/graphql-hive/router/issues/1964

### Features

#### Build the router with `ring` in place of AWS-LC

The `hive-router` crate now has a feature for each crypto backend of rustls, named as rustls names them:

- `aws-lc-rs`: AWS-LC. It's on by default, so a build that doesn't touch the features is the one it was.
- `ring`: [`ring`](https://docs.rs/ring).

To build without AWS-LC, turn the default features off and `ring` on:

```toml
hive-router = { version = "0.3", default-features = false, features = ["ring"] }
```

That build has no `aws-lc-rs` and no `aws-lc-sys` in it.

The features decide which backends are compiled into the router, and which one `init_rustls_crypto_provider()` installs. The router's TLS (the subgraph and coprocessor clients, WebSocket connections to subgraphs, the OTLP and Zipkin exporters, S3 storage) keeps using the provider the process installed, whichever it is. Two things follow the feature itself: the signing of S3 requests, and the SHA-256 of persisted queries sent to subgraphs.

- With both features on, which happens when another crate of the application depends on `hive-router` with its defaults, AWS-LC is the one used.
- With neither, the crate doesn't compile, and says which features to pick from. `default-features = false` by itself built before, as the crate had no default features, and now needs one of the two next to it.

The router's binary and Docker image don't change: they're built with the default.

#### Parse a config without the environment

`parse_yaml_config` applies the environment variable overrides (`PORT`, `LOG_LEVEL`, `HIVE_CDN_ENDPOINT` and the others) on top of the config it's given, as the router does for a config file. An application that embeds the router, or a test, may have those variables set for something else, and they changed the config it passed, or made it fail to parse.

The new `HiveRouterConfig::parse_yaml` takes a flag for the overrides, and one for the `from_env` placeholders a config has:

```rust
use hive_router::config::HiveRouterConfig;

// only what the YAML says, with its `from_env` placeholders resolved
let config = HiveRouterConfig::parse_yaml(yaml, false, true)?;
```

| `with_env_overrides` | `with_from_env` | The config is |
| --- | --- | --- |
| `true` | `true` | what `parse_yaml_config(yaml)` gives, whose behavior doesn't change |
| `false` | `true` | the YAML, with its `from_env` placeholders resolved |
| `false` | `false` | the YAML as it's written |

With the placeholders off, a plugin gets the placeholder in its config as it's written, and a field of the router's own that holds one fails to parse.

### Fixes

#### Persisted documents in Hive take `HIVE_CDN_ENDPOINT` and `HIVE_CDN_KEY` with the other overrides

Persisted documents kept in Hive (`persisted_documents.storage.type: hive`) read `HIVE_CDN_ENDPOINT` and `HIVE_CDN_KEY` from the environment when the router started, whatever the config said about the environment. A config parsed without the environment variable overrides still got its endpoint and key replaced by them.

The two variables are now applied with the other overrides, when the config is loaded. A config file and `parse_yaml_config` get them as before, and they still win over `endpoint` and `key` in the config. A config parsed with the overrides off keeps its own.

A config that isn't loaded with `load_config` or parsed with one of the parse functions, such as one deserialized directly, doesn't get the two variables for persisted documents any more, as it never got the other overrides.

## 0.3.27 (2026-12-09)

### Features

#### Adaptive concurrency limit for operations

The router now caps how many operations execute at once, and adjusts the cap to how long operations take to run. It's off by default; set `min` to turn it on:

```yaml
traffic_shaping:
  router:
    concurrency_limit:
      min: 64
      max: 1024
      queue:
        max_wait: 5s
        max_size: 10000
      reject_status: 503
```

- The limit starts at `min` and grows, up to `max` if set, while operations wait and their run time stays close to its usual level. When run time climbs past 5x that, it shrinks back toward `min`. When traffic drops, it drifts back toward `min`, but never below twice what's running. After 5 s without any operation it starts over at `min`.
- An operation over the limit waits in line. Leave `queue` out to wait until `request_timeout`, set `max_wait` / `max_size` to bound the line, or set `queue: false` to reject right away.
- A rejected operation gets `reject_status` (503 or 429), the `ROUTER_OVERLOADED` error code and a `Retry-After` header, set to about when the line will have drained.

## 0.3.26 (2026-12-04)

### Fixes

#### Supergraphs with a `@provides` through a narrowed field load again

A field can return an interface in the supergraph and one of its object types in a subgraph, recorded as `@join__field(graph: A, type: "Book")`. When a `@provides` of that subgraph selected such a field further down, like `provides: "item { title }"`, the planner read it with the interface, which the subgraph doesn't have, and panicked while loading the supergraph. No operation could be planned.

Now a subgraph's field set is read with the types that subgraph has, and what it provides under such a field is used for planning, so those fields are read from it without another request.

#### `@requires` fields plan through a subgraph that can resolve them

A field with `@requires` is read with an entity call into its subgraph. When the type's key there is `resolvable: false`, that call can't be made, yet the planner could still pick that subgraph for the field and fail with "Failed to find Satisfiable Key", even when another subgraph had the field.

Now such a field is only planned through subgraphs an entity call can go into, so the operation plans through the other subgraph.

## 0.3.25 (2026-12-03)

### Fixes

#### Subgraph timeouts no longer turn off Automatic Persisted Queries

When a hash-only request failed with a generic error, such as a subgraph timeout, and the full query sent next worked, APQ was turned off for that subgraph for 5 minutes. A one-off error looked like a subgraph without APQ.

Now only `PERSISTED_QUERY_NOT_SUPPORTED` turns APQ off. Other errors still send the query again in full, and APQ stays on. Enable `automatic_persisted_queries` only for subgraphs that support APQ, since a subgraph without it would get every query twice.

## 0.3.24 (2026-12-02)

### Fixes

#### Update `jsonwebtoken` to 12

The JWT plugin uses `jsonwebtoken` 12, which brings these behaviors:

- Tokens with unknown `crit` header extensions are rejected.
- `sub`, `iss` and `aud` claims are type checked more strictly.

Projects that embed the router and use `jsonwebtoken` themselves should use version 12 too, to avoid ending up with two copies of it and its crypto dependencies.

## 0.3.23 (2026-12-02)

### Features

#### `@defer` support

The router can now send parts of a response later with `@defer`. It's off by default:

```yaml
defer:
  enabled: true
```

Off, a supergraph that defines `@defer` itself gets it ignored, the way it was before: one response with every field.

The primary part goes out as soon as its data is there. Each deferred fragment follows once its own data is in, so a fast one doesn't wait for a slow one.

**Transport**

- Responses go out as `multipart/mixed`, SSE or WebSocket messages.
- The format is `incrementalSpec=v0.2` (`pending`, `incremental`, `completed`). A client that asks for `multipart/mixed;deferSpec=20220824`, like Apollo Client 3, gets the older format. Each format goes by the `q` of the most specific entry it matches, so `q=0` on one turns off that format only.
- A client that only accepts `application/json` gets a `406` with `DEFER_TRANSPORT_NOT_SUPPORTED`, before anything is fetched.
- `@defer(if: false)`, or an `if` variable that's `false`, gives a regular response. An `if` variable that isn't sent counts as `true`.

**Fetching**

- Deferred fields get fetches of their own. They start as soon as their inputs are in and never hold back the primary part.
- That works for fields of the subgraph the primary part already calls too, when the fragment is on an entity: the router goes back to that subgraph through the type's `@key`. On a type that isn't an entity there, with no `@key` or only `@key(resolvable: false)`, those fields are fetched with the primary part, and only their delivery waits.
- A nested `@defer` goes out after the fragment it's nested in.
- A client that goes away, or a WebSocket `complete`, stops the deferred work: fetches that haven't started never do.

**Data and errors**

- A deferred fragment leaves out the fields that already went out for the same object.
- A field runs once, however many parts ask for it, at the root or below: a deferred fragment reads the objects of the primary part, of the deferred fragment it's nested in, or of a sibling one, so the deferred data never lands on objects from another call, like another order of a list. A part that reads a sibling's goes out once the sibling's data is in.
- Subgraph extensions that come in after the primary part go out with the next part.
- A `null` from a deferred fragment can't take away data another part delivers. When a non-null field fails and the `null` would land on a field the primary part or another fragment sends too, the fragment fails instead: it's `completed` with its errors and no data.
- Fields that authorization rejects come out `null` in deferred parts too. The authorization errors go out with the primary part.

**Limits**

- `limits.max_defers` caps the `@defer`s in one operation, 4 by default, counted the way they're planned. A fragment's `@defer`s count once for every place it's spread, and a `@defer` with a variable `if` is planned both ways, so the `@defer`s inside it count twice. Going over it fails validation with `MAX_DEFERS_EXCEEDED`, `null` turns the limit off.
- `traffic_shaping.router.request_timeout` covers every part over HTTP. Past it, the fragments still pending end with the timeout error.
- No `@defer` in subscriptions (`DEFER_IN_SUBSCRIPTION`) or on the root selection set of a mutation. A literal `@defer(if: false)` is fine there, it never defers. Labels are static strings that don't repeat in the document.
- A response with `@defer` is always `Cache-Control: no-store`. Its headers go out with the primary part, so headers from subgraphs that only deferred fragments call aren't passed on.
- Requests with `@defer` aren't deduplicated.

**Plugins, telemetry and query plans**

- `on_execute` end callbacks run once, before the primary part, with the new `has_next: true` on their payload. `on_graphql_error` runs for every part, but only the primary part's errors can change the status code.
- The usage report, the "graphql request completed" log line and the HTTP server metrics come after the last part, or when the client goes away, with the errors of every part. `http.server.response.body.size` counts every part.
- The `http.server`, `graphql.operation` and `graphql.execute` spans stay open until the last part, and the deferred subgraph calls are in the same trace, under `graphql.execute`. `http.server` gets `hive.defer.end_reason`: `completed`, or `client_disconnect` when the client left first.
- An exposed query plan shows deferred work in a `Defer` node, with a `Deferred` block per `@defer`. With `@defer(if:)` it shows the fragment both ways, deferred and not, each behind a variable the router sets (`$_d0`, `$_d1`, ...).

**For code that uses the router as a library**

- `InlineFragmentSelection` in `query_planner::ast` has a new `defer` field, so code that builds it with a struct literal needs `defer: None`.
- `PlanNode::Defer`, `DeferNode`, `DeferPrimary`, `DeferredNode` and `DeferDependency` are back, in the node addon's types too: an exposed plan with `@defer` has a `Defer` node now.
- `FetchNode` and `BatchFetchNode` have a `defer` field, the deferred part they fetch for, missing for the primary part. The node addon's types have it too.
- The node addon plans and projects an operation with `@defer` as one response, as if the `@defer`s weren't there.

**Two fixes for every operation**

- A client that only accepts `multipart/mixed` or `text/event-stream` gets a regular response as a single part, with the status code it would have as JSON, instead of a `415` after the operation ran.
- `Accept` is matched the way HTTP says: type, subtype and parameter names are case-insensitive, and the most specific entry decides, so `multipart/mixed;q=0, */*` doesn't get `multipart/mixed`. When nothing in it can be sent, the response is `406` with `NOT_ACCEPTABLE`, not `415` with `UNSUPPORTED_CONTENT_TYPE`, which stays for a request body the router can't read. That includes a client that only accepts the multipart subscription protocol (`subscriptionSpec`) sending a query.
- Conditional fragments at the root of a subgraph query go out without a type condition (`... @include(if: $x) { ... }`), so subgraphs that name their root type something other than `Query` accept them.

### Fixes

#### Subgraph request deduplication works with more than one variable

When a subgraph request had two or more variables, their order changed from one request to the next. Two identical requests then looked different, so they were almost never deduplicated. Variables are now always sent in the same order (sorted by name), so identical requests share one subgraph call.

## 0.3.22 (2026-12-01)

### Features

#### Query planner items nothing used are gone

The planner never builds a `Defer` node, so `PlanNode::Defer`, `DeferNode`, `DeferPrimary`, `DeferredNode` and `DeferDependency` are gone, from the node addon's types too. The plan's JSON is the same.

Other public Rust items nothing in the router used are gone or changed:

- `PlanNode::as_fetch`, `as_sequence`, `as_parallel`, `as_flatten`, `as_subscription`, `as_defer`, `flatten_sequence`, `flatten_parallel` and `is_fetching_node`. Match on `PlanNode` instead.
- `QueryTree::merge_trees` and `FetchGraph::bfs`.
- `Graph::root_query_node`, `root_mutation_node` and `root_subscription_node`. `Graph::query_root`, `mutation_root` and `subscription_root` hold the root nodes.
- `FederationRules::parse_provides` and `parse_requires`.
- `planner::fetch::state` with `SingleTypeFetchStep` and `MultiTypeFetchStep`: `FetchGraph`, `FetchStepData` and `FetchStepSelections` have no type parameter now. `FetchGraph::to_multi_type` is `end_build`, and `into_multi_type` on steps and selections is gone.
- `SubgraphState::entity_type_names`, `SubgraphDefinition::is_entity_type`, `SubgraphField::is_list`, the `join_types` of subgraph object, interface, enum and union types, `SubgraphEnumType::values` with `SubgraphEnumValueType`, and `SubgraphUnionType::types`. `SubgraphDefinitionSource` is a name and a definition.
- `AuthenticatedDirective`, `RequiresScopesDirective`, `PolicyDirective`, `CostDirective` and `ListSizeDirective` don't implement `Ord` and `PartialOrd`.
- `QueryPlannerOptions::max_aliases_per_request` returns `usize`, `usize::MAX` when there's no limit.
- `minify_operation` takes the subgraph the operation goes to, `None` for the supergraph's types only. A fragment it pulls out is named after the type its fields return in that subgraph.
- `Edge::AbstractMove` and `Edge::Selfie` hold a `&str` borrowed from the supergraph instead of a `String`.
- `WalkOperationError::NoPathsFound` holds an `Unreachable`, a field with the type it was asked on or a selection as written, instead of a `String`. The message is the same.
- `Planner::supergraph` is a method, not a public field. The planner's graph borrows from it, so it can't be swapped.

### Fixes

#### Faster query planning

Planning large queries is up to three times faster. Fields that several types of an interface or union share are planned once for all of them, an entity call for every type at the same spot is made once, and a search for how to reach a field is reused when it starts from the same place.

Some plans list the same fetches in a different order.

#### Merged entity calls keep the outer `@skip`/`@include`

When two entity calls to the same subgraph merged, the merged call only kept the `@skip`/`@include` conditions both had. In `first { price { price } } first @skip(if: $skip) { price @include(if: $include) { a: price } }` the `$skip` was dropped, so with `$skip: true` the subgraph was still asked for `a`. Each side's own conditions now stay on its fields.

Two calls for the same objects under different outer conditions only share a request when the one that runs less often reads nothing the other doesn't. Otherwise a field fetched only under the outer condition, like one a `@requires` needs, would go out as `null` when that condition is false.

#### Mutation and subscription fields run once, in order

- Each mutation and subscription field runs in one subgraph, the rest of its selection comes through entity calls. A shareable mutation field could run in several subgraphs, and a `@key` on `Mutation` could run it again.
- A mutation field finishes, entity calls included, before the next one starts.
- A field selected twice under one response key runs once.
- A mutation stops once a field makes `data` `null`: a non-null field that fails, or a non-null field under it that does. The fields after it don't run, the same as in a GraphQL server running the whole operation.

#### `@override` is followed when a field returns a root type

A field that returns `Query` lets a query go back to the root in any subgraph, like `admin { scope { version } }`. When that field was moved to another subgraph with `@override`, the plan still asked the old subgraph for it, on its way back to `Query`. Now it asks the subgraph the field was moved to, and for a progressive `@override(label: ...)` the one the request goes to.

#### Query planner fixes

- A field one subgraph narrows, like `media: [Book]` where another has `[Media]`, holds only the types every subgraph the operation can reach returns there. A fragment on another type reads `__typename` only.
- A fetch only names types its subgraph has. A fragment on an interface or union the subgraph doesn't define goes on the type the field holds there, or on the interface it returns there when it holds several, `@skip`/`@include` included, and a fragment the planner pulls out to share a selection is named after the type in that subgraph.
- A conditional fragment under a narrowed field keeps its fields, and one that normalization leaves empty no longer fails planning.
- A field on an interface without a key reaches data in another subgraph through the types that implement it, instead of failing with `NoPathsFound`.
- Entity calls whose fields only differ in order share one alias, and a provided field the supergraph doesn't mark `external` no longer makes the planner panic.
- A field that reads `@context` under a field with `@skip`/`@include` no longer fails planning when getting the context takes another fetch.
- Errors the planner used to turn into a wrong answer or a panic are returned.

#### Plans with fewer requests

- A fetch made only for what a `@requires` field needs is dropped when another fetch already returns the same data. The `@requires` call still waits for the fetch that returns its key.
- The trip a key or `@requires` needs to another subgraph counts toward a plan's cost, so the planner prefers a subgraph that already has the fields.

Some plans have one wave and one request fewer.

#### Required fields come from a subgraph that resolves them for that type

An `@interfaceObject` field with `@requires` needs the required fields for each type of the interface. When the interface's subgraph has the field but one of its types marks it `@external` there, the plan still asked that subgraph for it, for objects of that type too, and got nothing back. Now those objects get the field from a subgraph that resolves it for their type, like a query asking for the field on the interface does.

#### Required fields follow `@override` on the interface's types

An `@interfaceObject` field with `@requires` needs the required fields for each type of the interface. When one of those types has the field moved to another subgraph with `@override`, the plan still read it from the interface in the old subgraph for objects of that type. Now it follows the override. A progressive `@override(label: ...)` on a type of an interface was also ignored when a query read the field through the interface, `{ accounts { title } }` or `... on Admin { title }`. Now the field comes from whichever subgraph the request goes to.

#### Refactor: the operation pipeline is `Send`

The future that runs a GraphQL operation, from parsing to execution, is now `Send`. It no longer holds the ntex HTTP request or an ntex response across an await, so it can run on a multi-threaded Tokio runtime. This prepares for running the router in-process from another server. Nothing changes for HTTP or WebSocket clients.

Related https://github.com/graphql-hive/router/issues/1964

#### Refactor: WebSocket operations run the same pipeline as HTTP ones

Operations sent over WebSocket now go through the same code as operations sent over HTTP, from parsing to execution. That fixes three ways the WebSocket path had drifted:

- The coprocessor `graphql.request` stage now runs for WebSocket operations. Its header and body mutations apply, and a `break` ends the operation with the coprocessor's body, or with an error carrying the status when the break has no body.
- A plugin that ends an operation from `on_graphql_parse` or `on_graphql_validation` now sends its own response to WebSocket clients, instead of an "Unexpected early response" error.
- The request context now carries the operation's name and type, and the progressive override labels left to resolve, as it does for HTTP.

For custom builds that construct coprocessor stage inputs directly: `GraphqlRequestInput::new` now takes a `MutableRequestState` (method, URI and headers) instead of the HTTP request and a separate header map.

## 0.3.21 (2026-11-26)

### Fixes

#### Fewer subgraph requests for entity calls

Entity calls to the same subgraph that run in different waves now share one request when that doesn't add a wave to the plan. A moved call can start later than before, since a batch waits for everything its calls wait for. With `entity_reuse` on, a call that could copy entities from another one is never merged with it.

Compared with before, 126 plans make fewer subgraph requests, and none make more or take more waves.

## 0.3.20 (2026-11-25)

### Fixes

#### Less CPU spent per request in the GraphQL endpoint

The request handler future is boxed, so it isn't copied around on every request. About 6.5 µs (~2%) less router CPU per request.

#### Turn off `max_connections_per_host` by setting it to `0`

`traffic_shaping.max_connections_per_host` caps how many requests the router sends at once to one subgraph host, and defaults to `100`. There was no way to turn the cap off: setting it to `0` left no slots at all, so every subgraph request waited until it failed with `SUBGRAPH_REQUEST_SLOT_TIMEOUT`.

Now `0` removes the cap. Requests to a subgraph never wait for a slot, so they don't show up in the `hive.router.subgraph.requests.pending` and `hive.router.subgraph.request.slot_wait.duration` metrics. The pool of idle connections to each host, which normally keeps up to `max_connections_per_host` of them, has no size limit either; `pool_idle_timeout` still closes the ones that stay unused.

```yaml
traffic_shaping:
  max_connections_per_host: 0
```

Closes https://github.com/graphql-hive/router/issues/1959

#### Faster query planner graph build

Building the query planner's graph from a supergraph is faster, which shortens router startup and supergraph reloads. On a supergraph with 745 subgraphs it went from 276 ms to 121 ms. The planner gets the same graph, so query plans don't change.

#### Multipart subscription events reach clients without waiting for the next one

The router wrote the boundary before each part of a `multipart/mixed` subscription response and nothing after it, so a part only ended when the next one began. Clients that hand a part on once the boundary closing it arrives, such as Apollo Kotlin, got each event only when the next event or the 10-second heartbeat came. Each part is now sent together with the boundary that closes it. The response body is the same byte for byte; only the moment each boundary is sent changed.

#### Query plans with fewer subgraph requests, planned faster

The query planner now picks a plan by how many rounds of subgraph requests run one after another, then by how many requests it makes. When choosing how to get a field, it looks at what the plan already fetches, so fields that one request can serve together share it more often.

Compared with before:

- 142 plans make fewer subgraph requests in the same number of rounds.
- 13 plans need fewer rounds. 5 of those make one more request to save a round.
- 2 operations that failed with "Failed to find Satisfiable Key" now get a plan.
- 1 plan makes one more request in the same number of rounds.

Planning also takes 17–41% less time on the planner benchmarks, for example 4.57 s to 2.72 s and 634 ms to 378 ms on two large operations.

#### Stop reusing an HTTP/2 subgraph connection after a request on it times out

Over HTTP/1, a timed-out subgraph request closes its connection. Over HTTP/2 only the request was canceled, and the connection kept getting new requests, likely to the same stuck instance. Now the router stops reusing it: requests already on it finish, and new ones open a fresh connection. Other cancellations, like the client going away, leave the connection alone.

#### Root `__typename` is answered without a subgraph request

`{ __typename }` and `... on Mutation { __typename }` used to be sent to a subgraph, even though the router writes the root type's name into the response by itself. The router now leaves root `__typename` out of subgraph requests, so an operation that only asks for it makes no request at all, and root fetches no longer carry it. Subscriptions still send it, since they have to select their one field from a subgraph.

This doesn't go through introspection, so it works when introspection is disabled.

#### Less CPU spent on disabled log levels

The router's log filters are combined into one, so `debug!` and `trace!` calls are skipped early when the log level is higher. About 3% less router CPU per request at `log.level: error`.

#### Waiting for a subgraph slot counts toward the request timeout

`request_timeout` used to start only once a request got a slot under `traffic_shaping.max_connections_per_host`. When one subgraph instance hung and its requests took every slot, all other requests to that subgraph waited until the router's own `traffic_shaping.router.request_timeout` (60s by default) failed the whole client request, with no data from the other subgraphs either.

Now the wait counts toward `request_timeout`, and a request that can't get a slot in time fails with the new `SUBGRAPH_REQUEST_SLOT_TIMEOUT` error code, and the router can still return data from the other subgraphs. Seeing it means the subgraph is slow or `max_connections_per_host` is too low. The circuit breaker ignores these requests, since they never reached the subgraph.

The same budget covers deduplicated requests: a request waiting on an identical one in flight gives up at its own timeout, and if it takes over after that one fails, it only gets the time it has left.

#### `request_timeout` covers reading the subgraph's response body

`traffic_shaping.all.request_timeout` used to stop once the subgraph's response headers arrived. A subgraph that sent its headers and then stalled in the middle of the body kept the request waiting, and held its `max_connections_per_host` slot, until the router's own `request_timeout` failed the whole client request.

The headers and the body now share one deadline, and a stalled body fails with `SUBGRAPH_REQUEST_TIMEOUT`.

#### Replace old subgraph connections, and detect dead ones

Three new settings under `traffic_shaping.all`:

```yaml
traffic_shaping:
  all:
    max_connection_age: 30s
    tcp_keepalive: 30s
    http2_keep_alive_interval: 10s
```

- `max_connection_age` (off by default) retires a connection at roughly this age, up to 10% earlier so they don't all reconnect at once. Busy connections never go idle, so without it they stay on the same subgraph instance; behind a Kubernetes Service that keeps traffic on a failing pod. The age is checked when a request on the connection gets its response: from then on the connection takes no new requests, and the next one opens a new connection, resolving DNS again.
- `tcp_keepalive` (30s by default, `null` turns it off) sends TCP keepalive probes after this much silence and closes the connection after 3 unanswered, so a vanished host is noticed in about 2 minutes. At least `1s`, in whole seconds. Subgraph connections had no TCP keepalive before.
- `http2_keep_alive_interval` (off by default) sends HTTP/2 pings and closes a connection whose ping isn't answered within 20s. The subgraph process has to answer, so this also catches a hung one.

`max_connection_age` and `http2_keep_alive_interval` don't accept `0s`.

#### Metric for subgraph requests waiting on `max_connections_per_host`

`traffic_shaping.max_connections_per_host` caps how many requests the router sends at once to one subgraph host. When that limit was reached, further requests waited for a free slot, and nothing showed how many were waiting.

The new `hive.router.subgraph.requests.pending` metric counts the subgraph requests that are waiting for a slot right now. It has the `subgraph.name`, `server.address` and `server.port` labels. Subgraphs served from the same host share the limit, so add up their series to see that host's queue.

A request counts while it waits, and stops counting once it gets a slot, times out (`SUBGRAPH_REQUEST_SLOT_TIMEOUT`) or is cancelled. Requests that find a free slot are never counted. A value that stays above `0` means the subgraph is slow or `max_connections_per_host` is too low.

Closes https://github.com/graphql-hive/router/issues/1958

#### Metric for how long subgraph requests wait on `max_connections_per_host`

When `traffic_shaping.max_connections_per_host` is reached, requests to that subgraph host wait for a free slot, and that wait counts toward `request_timeout`. Nothing showed how long those waits took.

The new `hive.router.subgraph.request.slot_wait.duration` histogram (in seconds) records each wait once it ends. It has the `subgraph.name`, `server.address` and `server.port` labels, and a `result` label for how the wait ended:

- `acquired`: the request got a slot and was sent to the subgraph.
- `timeout`: `request_timeout` ran out first, and the request failed with `SUBGRAPH_REQUEST_SLOT_TIMEOUT`.
- `cancelled`: the router's own `request_timeout` fired while the request was waiting, so the router dropped it.

Requests that find a free slot don't wait, so they aren't recorded. Long `acquired` waits, or any `timeout` waits, mean the subgraph is slow or `max_connections_per_host` is too low.

## 0.3.19 (2026-11-20)

### Features

#### Automatic Persisted Queries to subgraphs

The router can send subgraph requests as Automatic Persisted Queries (APQ): only the SHA-256 hash of the query goes over the wire, in `extensions.persistedQuery`. When a subgraph doesn't know the hash yet (`PERSISTED_QUERY_NOT_FOUND`), the router sends the request again with the query, so the subgraph can store it. When a subgraph answers with `PERSISTED_QUERY_NOT_SUPPORTED`, or fails the hash-only request but answers the same query sent in full (a server without APQ, like GraphQL Yoga without the APQ plugin), the router sends the query instead and stops using APQ for that subgraph for 5 minutes, then tries again, so a subgraph that gets APQ later (or an old replica hit during a rollout) doesn't turn it off for good. A hash-only request that fails for another reason (auth, overload) is sent once more as a plain query, and when that fails too, APQ stays on. Mutations skip that extra try, since an error doesn't prove a mutation didn't run, and only retry on `PERSISTED_QUERY_NOT_FOUND` and `PERSISTED_QUERY_NOT_SUPPORTED`. So a subgraph without APQ that only gets mutations needs APQ turned off in the config.

It's off by default. Turn it on for all subgraphs, and override it per subgraph:

```yaml
traffic_shaping:
  all:
    automatic_persisted_queries: true
  subgraphs:
    reviews:
      automatic_persisted_queries: false
```

Only queries and mutations sent over HTTP use APQ, subscriptions don't. A plugin that changes the query should do it in `on_subgraph_execute`, so the hash covers the changed query. A plugin that rewrites the request body in `on_subgraph_http_request` needs APQ off for that subgraph.

## 0.3.18 (2026-11-20)

### Fixes

#### Faster query planning for large queries

Planning large queries does less work, with the same plans as before.

- Normalizing an operation copies less. On our largest test query, it makes 6.6M allocations instead of 9.1M and peaks at 212 MiB instead of 305 MiB.
- Optimizing the fetch graph skips checks that can't lead to a merge. On the same query, the fetch graph builds in 1.30 s instead of 1.96 s.

#### `@requires` with a key field from another subgraph

A `@requires` field whose subgraph is keyed by a field the entity's original subgraph doesn't have can now be planned. The key is read from a fetch that has it.

#### Send the router's own `Accept` header on subgraph requests

The router now sends `Accept: application/graphql-response+json, application/json;q=0.9` on regular subgraph requests, after header propagation. Before, it sent no `Accept` of its own, so a propagated client `Accept` reached the subgraph unchanged. A client sending `Accept: text/event-stream` made subgraphs that negotiate on `Accept` answer with an event stream, which the router then rejected with `SUBREQUEST_MALFORMED_RESPONSE`. Subscription requests keep their existing `Accept`.

## 0.3.17 (2026-11-19)

### Fixes

#### `omitFromResponse` in query plans

A required field that is left out of the response is now marked `omitFromResponse` in the query plan's JSON, in camelCase like every other field, instead of `omit_from_response`.

#### Spread new connections over all HTTP workers

The HTTP server now hands new client connections to its workers in turn. Before, it sent each connection to the less busy of two random workers. When many connections opened at once, a worker that had just been busy looked busy for all of them and could get none, so it sat idle while the other workers queued requests. With 4 workers and 50 connections opened together, one worker regularly got no connections at all.

## 0.3.16 (2026-11-18)

### Fixes

#### Raise the open files limit on start

On start, the router now raises its soft open files limit up to the hard limit. It logs the old and new limits, or a warning if the raise fails.

## 0.3.15 (2026-11-17)

### Features

#### Add `validation` configuration options to control input validation.

Input object variables containing unknown fields are rejected by default.

The new `validation.disable_unknown_input_fields_validation` option allows unknown fields in variables and forwards them to subgraphs unchanged. All other validation rules remain enforced, including required fields, type checks, and `@oneOf` constraints. Unknown fields are excluded from `@oneOf` field counting, and inline input values are still validated.

```yaml
validation:
  disable_unknown_input_fields_validation: true
```

The existing `ROUTER_DISABLE_INT_VALUE_RANGE_VALIDATION` environment variable also gains a configuration equivalent. The environment variable remains supported and takes precedence over the config file.

```yaml
validation:
  disable_int_value_range_validation: true
```

### Fixes

#### Copy entities already in the response

An entity fetch often asks for entities an earlier fetch already put in the response. With entity reuse on, the fetch copies those into place and leaves them out of the request. When it has every entity, the subgraph isn't called at all. Off by default:

```yaml
traffic_shaping:
  entity_reuse: true
```

Or with the `ROUTER_TRAFFIC_SHAPING_ENTITY_REUSE=true` environment variable.

A fetch copies only from the fetches it waits for. It may also wait for an earlier fetch to the same subgraph that asked for the same fields, when that gives it something to copy. It never copies once the request has an error, in mutations, fields a subgraph only has through `@provides`, or entities whose representation has a missing or null field. Fetches with `@fromContext` arguments, input or output rewrites don't copy.

Closes #1730

## 0.3.14 (2026-11-16)

### Features

#### Run each subgraph fetch as soon as the fetches it reads from are done.

A query plan lists fetches in waves, and every fetch of a wave used to wait for the whole wave before it. In `{ topProducts { upc inStock reviews { author { name } } } }`, the authors only need the reviews, but they also waited for the `inStock` call, so a slow inventory subgraph held them up. Plans now keep which fetches each fetch reads from, and the router starts every fetch the moment those are in. Root mutation fields still run one after another, entity calls included.

### Fixes

#### Send an entity to its subgraph when the client uses the name of one of its key fields for something else.

In `{ t { x: id  id: y } }`, the client's `id` is a different field, so the router fetches the key `id` under an internal alias. The check for a complete key looked at `id` in the response instead, found nothing there before the entity call, and left the entity out, so `y` came back `null`. With `{ t { x: id  id: x  y } }`, the answer depended on which root fetch finished first. The check now looks at the key the representation actually read.

A required field that the planner aliased is also read only from that alias now. When it was missing, the router used to send whatever sat under the field's name instead, like the client's `price(currency: USD)` as the `price(currency: EUR)` a `@requires` asked for.

#### Set client response headers from the `on_execute` end hook

`OnExecuteEndHookPayload` has `insert_response_header`, `append_response_header`, `get_response_header` and `remove_response_header` for the client response headers aggregated during execution. The headers are written after all end callbacks run, so plugin values win over the computed `cache-control`, except that mutations and responses with GraphQL errors (including errors added in end hooks) always get `no-store, no-cache, must-revalidate`, and they are part of the shared response, so requests deduplicated by inbound request deduplication receive them too even though they never run `on_execute`.

```rust
payload.on_end(|mut payload| {
    payload.insert_response_header(
        HeaderName::from_static("cache-control"),
        HeaderValue::from_static("no-store"),
    );
    payload.proceed()
})
```

Closes #1688

#### Smaller cached query plans for queries with many fragments

Cached query plans for queries that reuse fragments are much smaller and faster to build. On our largest test query, a plan went from 19.8 MB to 0.78 MB and builds 24x faster. Very large queries that used to fall back to the slower response parser now use the fast one.

## 0.3.13 (2026-11-12)

### Features

#### Extract hard-coded field argument values into variables, so operations that differ only in those values share one query plan.

`{ user(id: "1") { name } }` and `{ user(id: "2") { name } }` are now planned once, as `query($_v0: ID!) { user(id: $_v0) { name } }`, instead of once per id. That keeps a client looping over IDs from pushing every other plan out of the plan cache. Subgraphs receive the values as variables instead of inline.

It's on by default. To opt out:

```yaml
query_planner:
  arguments_to_variables: false
```

#### Upgrade to ntex 4

The router runs on ntex 4.8.0 instead of ntex 3. Users of the prebuilt binary or the Docker image do not need to change anything: the configuration, the HTTP and websocket APIs and VRL expressions are unchanged.

Custom plugins and custom router binaries built on the `hive-router` crate need the migration steps below. Code that uses ntex APIs directly through `hive_router::ntex`, such as building responses, writing ntex services or using ntex test helpers, follows the upstream [ntex 3 to 4 migration guide](https://github.com/ntex-rs/ntex/blob/main/ntex/migration_3to4.md).

### BREAKING: Request URLs use `ntex::url::Url`

ntex 4 represents request URLs with `ntex::url::Url` instead of `http::Uri`, and `ntex::http::Uri` no longer exists. The following APIs expose the new type:

- `RouterHttpRequest::uri` and `RouterHttpRequest::match_info` (`Path<ntex::url::Url>`)
- `ClientRequestDetails::url`, `MutableClientRequestDetails::url` and `ClientRequestDetailsView::url()`
- the coprocessor `MutableRequestState::uri`
- the `url` argument of `execute_planned_request`
- `HttpServerSpanRequest::uri()`
- `OnHttpRequestHookPayload::router_http_request.uri()`

`Url::path()` and `Url::query()` return wrapper types that do not deref to `str`, so string methods need `.as_str()`. Comparing them with a string literal and formatting them with `Display` work without changes.

```diff
-use hive_router::http::Uri;
+use hive_router::ntex::url::Url;

-if payload.router_http_request.uri.path().starts_with("/admin") {
+if payload.router_http_request.uri.path().as_str().starts_with("/admin") {

-let query: Option<&str> = payload.router_http_request.uri.query();
+let query: Option<&str> = payload.router_http_request.uri.query().map(|q| q.as_str());
```

`RouterHttpRequest::path` and `RouterHttpRequest::query_string` are still plain `&str` and avoid the new type entirely.

```diff
-let path = payload.router_http_request.uri.path();
-let query = payload.router_http_request.uri.query().unwrap_or("");
+let path = payload.router_http_request.path;
+let query = payload.router_http_request.query_string;
```

`host()`, `port_u16()` and `scheme_str()` keep their signatures. `port()` returns a different `Port` type, so use `port_u16()` when only the number is needed.

```diff
-let port = details.url().port().map(|p| p.as_u16());
+let port = details.url().port_u16();
```

APIs that still take an `http::Uri`, such as `reqwest` or `hyper`, need an explicit conversion. It can fail and it drops the fragment.

```diff
-let uri: http::Uri = details.url().clone();
+let uri = http::Uri::try_from(details.url()).unwrap_or_default();
```

Tests that build a `RouterHttpRequest` by hand create the URL with the new type.

```diff
-let uri: http::Uri = "http://example.com/graphql".parse().unwrap();
-let path: Path<http::Uri> = Path::new(uri.clone());
+let uri: ntex::url::Url = "http://example.com/graphql".parse().unwrap();
+let path: Path<ntex::url::Url> = Path::new(uri.clone());
```

### BREAKING: `on_http_request` payload type

`OnHttpRequestHookPayload::router_http_request` is a `WebRequest<()>` instead of a `WebRequest<DefaultError>`. Plugins that name the type in their own functions have to update it.

```diff
-use hive_router::ntex::web::{DefaultError, WebRequest};
+use hive_router::ntex::web::WebRequest;

-fn fingerprint(req: &WebRequest<DefaultError>) -> u64 {
+fn fingerprint(req: &WebRequest<()>) -> u64 {
```

### BREAKING: ntex timers are not `Send`

ntex timers such as `ntex::time::sleep` belong to the thread that created them, so their futures are not `Send`. A `BackgroundTask::run` future must be `Send`, so background tasks of plugins wait with tokio timers instead.

```diff
-use hive_router::ntex;
+use hive_router::tokio;

 async fn run(&self, token: CancellationToken) {
     loop {
-        ntex::time::sleep(self.interval).await;
+        tokio::time::sleep(self.interval).await;
```

### `on_end` callbacks on websocket connections run when the socket closes

The websocket handler serves the whole connection inside the request, so a websocket upgrade request finishes only when the socket closes. For such a request, the `on_end` callback returned from `on_http_request` runs after the connection closes, and changes it makes to the response are never sent, because the handshake was already answered.

Plugins that measure request durations, keep in-flight counters or set response headers on the websocket path see different results. Logic that has to run at the handshake belongs in `on_http_request` itself.

### Timers never fire early

ntex 4 timers fire at or after their deadline, up to one 16ms tick late, while ntex 3 timers could fire early. Periodic work such as supergraph polling runs at the configured interval or slightly later, never sooner.

#### WebSocket `permessage-deflate`

The router supports the `permessage-deflate` extension (RFC 7692) on WebSocket connections from clients and to subgraphs. When both sides agree on the extension, messages are compressed in both directions. A side that does not support it declines the extension and the connection continues uncompressed.

It is disabled by default. Compression trades CPU and memory for bandwidth, each compressed connection uses about 420KiB for its compressor and decompressor.

The router accepts the extension from clients with `websocket.permessage_deflate`:

```yaml
websocket:
  enabled: true
  permessage_deflate: true
```

The router offers the extension to WebSocket-enabled subgraphs with `traffic_shaping.all.websocket.permessage_deflate`, and it can be overridden per subgraph:

```yaml
traffic_shaping:
  all:
    websocket:
      permessage_deflate: true
  subgraphs:
    payments:
      websocket:
        permessage_deflate: false
```

Closes #1864

#### WebSocket operations can use headers from the upgrade request

Headers of a WebSocket operation come from the client, either from the `connection_init` payload or from the operation extensions. Headers set by trusted infrastructure on the HTTP upgrade request, like the `X-Real-IP` header set by a reverse proxy, never reached the per-operation stages.

The new `websocket.headers.upgrade` option lists the headers taken from the upgrade request and added to every operation on the connection:

```yaml
websocket:
  enabled: true
  headers:
    upgrade:
      - x-real-ip
```

The listed headers are taken only from the upgrade request. Values with the same name sent by the client in the `connection_init` payload or in the operation extensions are discarded, so the client cannot spoof them. The headers are visible to plugins, coprocessor stages, JWT authentication and expressions, and respect the header propagation rules.

Additionally, the `coprocessor.stages.router.request` documentation now states that for WebSocket connections the hook runs once on the upgrade request, and that the context entries it sets are visible to the per-operation stages of every operation on the connection.

Closes #1679

### Fixes

- The actual cost of demand control now counts `@cost` on input object fields when the input object comes from a variable, the same as it already did for inline values. It used to count them as 0, so the actual cost came out lower than the estimated cost.

#### Conditional `@requires` inputs stay with their condition

A `@requires` field under `@skip`/`@include` next to an unconditional field of the same entity, like `permissions @skip(if: $skip)` next to `basicPermissions`, no longer turns the unconditional field into `null` when the condition is off. Entity calls only merge when each side's input is there whenever the merged call runs.

#### Fields missing from the response under `@include`/`@skip`

- An abstract field selected again under `@include`/`@skip` keeps its fields with the condition off. The subgraph is now asked for the `__typename` the response needs to tell the types apart, not only under the condition.
- A field under a fragment on every type its parent can be, like `... on Query @include(if: $a) { feed { id } }` next to `feed { id }`, no longer goes missing from the response.

#### Interface entity calls only send the types they ask for

An entity call through an interface key, like `Animal @key(fields: "id")`, sent every implementation, even when everything it asked for was under `... on Dog` and `... on Cat`. Birds went to the subgraph with nothing to resolve.

- Such calls now only send the types the selection asks for, each with its own `__typename` (`"Dog"`, not `"Animal"`). Data from an `@interfaceObject` is sent as before.
- An entity is no longer sent as `__typename` alone, which no subgraph can resolve, unless one of its keys is `__typename` alone.

#### Keep `@include`/`@skip` conditions on entity calls

The query planner could lose a condition on its way down to an entity call, so the call ran with the condition off and the subgraph resolved entities nobody asked for. This happened with a fragment condition when a child has a condition of its own, and with batched calls under a type condition, for the types the path doesn't name.

A same-type fragment's condition now also moves to its inner fragments, so those entities are looked up once instead of twice.

A conditional same-type fragment under an interface that's an `@interfaceObject` elsewhere no longer fails planning with `NoPathsFound`.

#### Persisted documents file watching follows symlinks

The persisted documents file watcher reloads the manifest when its path goes through a symlinked directory, such as the temp directory on macOS. File system events on macOS report resolved paths, so the watcher matches events against both the configured and the canonicalized manifest path.

#### Entity calls keep the conditions they were planned under

An entity call under nested `@include`/`@skip`, like `orders @include(if: $a) { ... on Order @include(if: $b) { name } }`, only kept the innermost condition and relied on the call above it for the rest. When another branch fetched the same objects, or the call merged with an unconditional sibling, it ran with the outer condition off. Every call now keeps all the conditions it was planned under.

#### Send the key of the right subgraph to a `@requires` field

The entity call for a `@requires` field sent the key of whichever subgraph came first, not one of the subgraph that has the field. With `Item @key(fields: "group { id }")` in one subgraph and `Item @key(fields: "group { tag }")` in the one with the field, the call sent `group { id }`, so the subgraph couldn't find the item. It now sends that subgraph's own key.

#### Keep `null` list items in `@requires` representations

A list a `@requires` reads, like `similar: [Book]` in `@requires(fields: "similar { id }")`, lost its `null` items on the way to the subgraph. `[null, {id: "2"}, null, {id: "3"}]` arrived as `[{id: "2"}, {id: "3"}]`, so a resolver that counts the items or reads their positions got the wrong answer. Every item now keeps its place, and one with nothing to send is sent as `null`.

#### - Reduce synchronization overhead when cloning supergraph snapshots and generating request IDs.

- Skip external wait tracking when the corresponding telemetry metrics are disabled
- Enable `TCP_NODELAY` for subgraph HTTP connections
- Serialize GraphQL variables directly into request buffers, avoiding intermediate allocations
- Speed up response projection and object lookups with optimized field name comparisons

Closes https://github.com/graphql-hive/router/issues/1781

#### Faster reading of subgraph responses

The router now reads each subgraph response with the shape of the query it sent. It knows which fields to expect and in what order, so it skips most of the work a general JSON parser does. Responses it isn't sure about are read the old way, so the results and errors stay the same. In our benchmark the router uses about 7% less CPU per request.

#### Query planner, projection and demand control fixes

- Entities inside lists of lists (`[[Product]]`, `[[[Product]]]`) are resolved. They used to come back as `null` without an error.
- An object inside a representation that misses a selected field is sent as `null` instead of without that field.
- A conditional fragment on a union field's own union type, like `... on Component @skip(if: $v)`, no longer fails with `NoPathsFound`.
- The same `@fromContext` field selected twice in one entity call shares one context variable, instead of sending one response key with two different arguments, which the subgraph rejects.
- Demand control applies `@include`/`@skip` on inline fragments when estimating cost.
- Demand control counts the fields of a conditional fragment on an interface or union, like `... on Product @include(if: $v)`, in the actual cost. They were left out.
- Demand control counts every object of a list of lists, like `[[Product]]`, and its fields in the actual cost, instead of one per inner list.

## 0.3.12 (2026-11-03)

### Fixes

#### Batch conditional entity fetches

Entity fetches under `@include`/`@skip` used to go out as separate requests. They're now batched with the other entity fetches to the same subgraph, so operations with many conditional fields send far fewer requests.

A fetch whose condition is false sends no entities, and if every fetch in the batch is off, no request is sent. Demand control only counts the fetches that run.

## 0.3.11 (2026-11-03)

### Features

#### Support `https://` coprocessor URLs

`coprocessor.url` now accepts `https://` endpoints, and a new `coprocessor.tls` block configures how the router connects to them. It takes the same settings as `traffic_shaping.subgraphs.<name>.tls`: a custom CA (`cert_file`), a client certificate for mTLS (`client_auth`), and `insecure_skip_ca_verification`.

```yaml
coprocessor:
  url: https://coprocessor.internal:8443/hook
  protocol: http2
  tls:
    cert_file: ./certs/coprocessor-ca.pem
    client_auth:
      cert_file: ./certs/router.pem
      key_file: ./certs/router.key
```

- Without a `tls` block, the coprocessor's certificate is verified against the system's root certificates. `coprocessor.tls` does not inherit `traffic_shaping.all.tls`.
- `protocol: http1` and `protocol: http2` are supported over `https://`. `http2` was previously rejected; it now requires an `https://` endpoint, and `h2c` requires `http://` or `unix://`.
- Setting `tls` on an `http://` or `unix://` endpoint fails at startup.
- The per-stage `timeout` includes the TLS handshake when a new connection is opened.

Closes https://github.com/graphql-hive/router/issues/1731

#### Size HTTP server workers to the container's CPU limit

`http.workers` (and `ROUTER_HTTP_WORKERS`) now accepts `cpuset` and `container`, in addition to an explicit number of workers.

- `cpuset` (default, unchanged behavior): one worker per logical CPU the process is allowed to run on (its CPU affinity mask, which follows the cgroup cpuset on Linux). CPU limits are not taken into account, so in Kubernetes this is usually the number of CPUs of the node.
- `container`: like `cpuset`, but also capped by the container's CPU limit (the cgroup CPU quota), rounded down, with a minimum of `1`. For example, a `1500m` CPU limit results in a single worker.
- A positive integer: an explicit number of workers, as before.

```yaml
http:
  workers: container
```

Closes https://github.com/graphql-hive/router/issues/1561

### Fixes

#### Faster entity merging

When entities come back from a subgraph, the router now finds where each one goes by its position in the request, instead of looking up the hash of its representation. Entities are also deduplicated with a faster hash, so hashing one entity takes 35–53% less time. Responses don't change.

#### Plan `@requires` that ask for one nested field with other arguments

Planning no longer fails with "Response key 'averagePrice' would hold two different fields" when two `@requires` need the same nested field with other arguments, like `category { averagePrice(currency: "USD") }` and `category { averagePrice(currency: "EUR") }` ([#1829](https://github.com/graphql-hive/router/issues/1829)). The router fetches both, the second under an alias, and sends each to the field that needs it.

Closes #1829

## 0.3.10 (2026-11-02)

### Features

- Add an opt-in `ROUTER_DISABLE_INT_VALUE_RANGE_VALIDATION` environment variable to disable GraphQL `Int` range validation.

#### `traffic_shaping.http_client_mode` with a per-worker option

Every worker of the router runs its own single-threaded runtime, but all of them shared one HTTP client and connection pool to subgraphs. A connection opened on one worker got picked up by requests on the others, so a subgraph response often had to wake up another thread.

With `http_client_mode: per_worker`, each worker gets its own client, so a request stays on its worker from start to end. In our benchmark, the router used 9.5% less CPU per request. Each worker keeps its own idle connections, so more connections can stay open, while `max_connections_per_host` still caps the requests in flight.

`shared` is the default and keeps one client for all workers.

```yaml
traffic_shaping:
  http_client_mode: per_worker
```

#### Don't send a fetch whose fields are all skipped

A fetch whose fields are all switched off by `@include`/`@skip` on different variables, like `details @include(if: $d)` and `inventory @include(if: $i)` with both off, is no longer sent ([#1733](https://github.com/graphql-hive/router/issues/1733)). It used to go out with nothing to resolve, and the subgraph still loaded each entity.

`FetchNode` in the query plan gets an optional `runIf`, a list of condition groups. The fetch runs when any of them holds, and always when it's missing. Each group has `includeIf` and `skipIf` variable names, and holds when every `includeIf` variable is `true` and no `skipIf` one is. Demand control only costs a fetch when it runs.

`runIf` also has the `@include`/`@skip` around the fetch, so query plans no longer have `Condition` nodes. A fetch under `... @include(if: $a)` is now `Fetch(service: "b", if: $a)` instead of `Include(if: $a) { Fetch(service: "b") }`. Anything else that executes these plans has to check `runIf`.

A fetch that can never run, like one under `... @skip(if: $a) { ... @include(if: $a) { ... } }`, is left out of the plan, so `runIf` is never empty. When that leaves no fetch at all, the plan has no node.

A fetch with a `runIf` isn't batched with other entity calls for now.

Closes #1733

### Fixes

- Add validation options to control `Int` value range validation.

#### Break response compression ties by the configured `algorithms` order

When a client accepted several algorithms with the same q-value, the router picked whichever the client listed first, so the order of `traffic_shaping.router.compression.response.algorithms` never acted as the documented tie-breaker. Cloudflare, for example, fetches the origin with `Accept-Encoding: gzip, br`, so the router always answered with gzip, even with `br` first in `algorithms`.

The listed order in `Accept-Encoding` carries no preference (RFC 9110 §12.5.3), so equally acceptable algorithms are now ranked by the `algorithms` order. Client q-values still take precedence.

```yaml
traffic_shaping:
  router:
    compression:
      response:
        algorithms:
          - kind: br
          - kind: gzip
```

With this config, `Accept-Encoding: gzip, br` now gets a Brotli response, and a gzip-only client still gets gzip.

#### Error paths point at what the client asked for

A subgraph error inside a field the router fetched for itself, like a `@requires` value under `_internal_qp_alias_0`, or a raw `_entities` path, had a path the client never asked for. Error paths now stop at the closest value the client asked for, and an error with no such value has no path.

#### Union members only ask for their own entity fields

Union members only ask for their own fields of a shared entity type, instead of every member's fields for every entity.

Closes https://github.com/graphql-hive/router/issues/1732

## 0.3.9 (2026-10-29)

### Fixes

#### Accept empty `@requiresScopes` and `@policy` groups

Fixed an issue where the router refused to load a supergraph with an empty group in `@requiresScopes` or `@policy`, such as `@requiresScopes(scopes: [[]])` or `@policy(policies: [])`, so every request failed. Composition accepts these values, and the router now treats them as no requirement.

Closes https://github.com/graphql-hive/router/issues/1792

## 0.3.8 (2026-10-29)

### Features

#### `hive_router anonymize` command

Anonymizes a supergraph and its operations with a secret key, so you can share them without revealing the schema.

```bash
hive_router anonymize keygen > anon.key
hive_router anonymize supergraph --key-file anon.key supergraph.graphql > anonymous.graphql
hive_router anonymize operation --key-file anon.key operation.graphql > anonymous-operation.graphql
```

Every type, field, argument, enum value, subgraph name, string and number goes through keyed BLAKE3, so the output is a valid supergraph that plans the same way, and nobody can reverse it without the key. The same key always gives the same names, so operations can be anonymized later on their own, without touching the supergraph again.

### Fixes

#### Faster fetch graph building and batching in the query planner

- Find a fetch step to reuse by its subgraph, input type, response path and condition, instead of checking every child of the parent step.
- Compare response paths without type conditions without copying them.
- Check whether two fetch steps can be batched before the more expensive ancestor check.

## 0.3.7 (2026-10-28)

### Fixes

#### Fix an empty conditional fragment in subgraph requests

Fixed an issue where the query planner could generate empty fragments when batching requests with `@include` or `@skip` directives, causing subgraphs to reject the query.

#### Borrow supergraph values instead of copying them

The query planner now borrows type names, field names and selections from the supergraph instead of owning copies of them. This means fewer allocations and lower memory use.

#### Speed up building the query planner graph

- Parse each `@key`, `@requires` and `@provides` selection once and share it between edges.
- Cache subgraph nodes while building the graph.
- Compute the possible types of each abstract type once and reuse them during normalization.
- Index which subgraphs resolve each root field once, instead of looking it up for every field.
- Skip types that can't have entity moves or outgoing edges, and handle enum leaves more cheaply.

#### Avoid duplicate graph edges and speed up supergraph decomposition

- A type that repeats `@join__type` for the same subgraph (once per `@key`) no longer adds duplicate edges to the query planner graph.
- Supergraph decomposition groups join types and enum values by subgraph in a single pass, instead of scanning every definition once per subgraph. This was slow for supergraphs with hundreds of subgraphs.

#### Faster hashing and path cloning in the query planner

- Use `ahash` for the query planner's hash maps and sets.
- Share merge path segments, so cloning a path is cheap.
- Borrow possible-type sets from the supergraph when merging batched fetch steps, instead of cloning them on every merge.

#### Speed up the query planner walker and fetch graph

- Look for indirect paths only when there's an entity or interface-object move to follow, and work out the target subgraphs only when that lookup runs.
- Share path lists between work items instead of cloning them, and follow inline fragments with a single direct path.
- Merge leaves and siblings faster, and price a merged plan by measuring only the nodes the merge adds.
- Group fetch steps by a key before batching multi-type fetches, so only steps that could be batched get compared.

#### Fix planning of interface fields resolvable in several subgraphs

When a field returning an interface could be resolved by more than one subgraph, and its selection had more than one inline fragment, the query planner stopped using entity jumps for every field of that interface. If the selection also needed fields from other subgraphs, planning failed with `NoPathsFound`. Those fields can now be fetched from the subgraphs that provide them.

#### Track a single union member after narrowing union paths

When several subgraphs can resolve a field that returns a union, the query planner narrows the candidate paths down to the members those subgraphs share. Each remaining path stands for one union member, but it used to keep the whole shared member set. So the planner could still follow fragments on the other shared members through it. Each path now keeps only its own member.

## 0.3.6 (2026-10-23)

### Features

#### Batch contextual entity fetches and cap aliases per subgraph request

Entity fetches with different `@fromContext` argument values now combine distinct context-value groups into one subgraph request using aliased `_entities` fields, instead of sending one request per group. Each alias receives only its group's representations and contextual arguments. Responses and error paths are mapped back to the original client response shape.

The new `max_aliases_per_request` traffic-shaping option caps how many aliased `_entities` fields one subgraph request may carry. It's not set by default, and can be set globally or per subgraph.

```yaml
traffic_shaping:
  all:
    max_aliases_per_request: 15
  subgraphs:
    reviews:
      max_aliases_per_request: 5
```

The cap applies to both places where the router adds aliases:

- **Query planning.** Compatible entity fetches to the same subgraph are batched into a `BatchFetch` with one alias per fetch shape. Without a cap batches are never split, same as before. With a cap, a batch with more aliases than the cap is split into several `BatchFetch` nodes that run in parallel. A leftover single fetch stays a regular fetch.
- **Contextual argument groups.** Without a cap, all groups of a fetch go in one request. With a cap, groups are split into additional requests rather than failing the operation. For example, a regular entity fetch with 12 distinct context-value groups and a cap of `5` sends three requests containing 5, 5, and 2 groups. A single group keeps the original query unchanged. In a batched fetch every group repeats all batch aliases, so each request carries `cap / batch aliases` groups, at least one.

Higher values reduce request overhead at the cost of larger query payloads. Lower values help accommodate subgraph alias or query-complexity limits, such as graphql-armor's max-aliases rule. The number of contextual argument groups depends on the response data, so a subgraph with such a limit should always have this option set. Aliases from the client's own query are not counted. Set this option to `1` (or `0`) to send one `_entities` field per request.

Both limits are decided while planning: the planner splits batches and records how many context groups fit in one request on each fetch, so execution only splits the groups it finds in the data. Plugins that build `SupergraphOptions` themselves set the limit through the new `QueryPlannerOptions::max_aliases_per_request` (`Option<usize>`) and `subgraph_max_aliases_per_request` fields, which are filled from `traffic_shaping` when converting from the router config. The query planner's default is also no cap, so query plans produced by the node addon don't split batches either.

#### Support Federation `@context` / `@fromContext`

Contextual arguments are resolved per entity from the nearest ancestor that sets the context and sent as `__context_{n}` variables. Entities whose ancestors hold different values are grouped per distinct value set, and the groups are sent as aliased `_entities` fields within the `max_aliases_per_request` limit. Query plan JSON gets `contextRewrites` on `Fetch` nodes and `BatchFetch` aliases, and a `Parent` path segment.

Fields with a non-null contextual argument are not batched into `BatchFetch` or combined into multi-type fetches. Mutation fields with contextual results finish their context-dependent fetches before the next root field runs.

Closes https://github.com/graphql-hive/router/issues/1655

### Fixes

#### Reduce temporary allocations during AST traversal

Avoid allocating strings for temporary names when hashing query-plan ASTs and rebuilding nullified operations.

#### Respect direct-only navigation when checking key fragments

Inline fragment checks now honor `use_only_direct_edges`. When the planner checks whether an entity key can be satisfied using only direct edges, fragment branches can no longer use indirect paths through other subgraphs to appear satisfiable.

For example, consider a fragment requirement:

```graphql
... on Tagged {
  tag {
    id
  }
}
```

Suppose reaching `Tagged` requires an indirect path:

```text
Current node in subgraph A -> entity in subgraph B -> Tagged
```

Previously, the fragment check could use that path even with `use_only_direct_edges: true`, incorrectly accepting the key as locally satisfiable. Now it rejects that candidate unless a direct path exists or the current type already matches `Tagged`. Checks that allow indirect edges retain their existing behavior.

#### Reduce memory usage at startup and during request execution

Reduce memory allocations and copying, lowering both idle memory usage and per-request overhead.

- Render the Laboratory page lazily, avoiding unnecessary memory usage when Laboratory is not accessed.
- Transfer response bodies to ntex without copying their buffers.
- Read subgraph HTTP responses incrementally to allow Hyper to reuse its read buffers.
- Reduce cloning during response merging by borrowing source values and moving entities into their final destination.
- Allocate JSON objects and arrays with exact capacities during deserialization.
- Avoid allocating type names during authorization metadata traversal.
- Reduce allocations in subgraph endpoint storage, request summaries, JSON logging, and request deduplication hashing.

#### Match union type conditions when resolving requirements and contexts

The query planner now recognizes that a fragment on a union applies to any object type that belongs to that union, in addition to matching exact types and implemented interfaces. This prevents applicable fragment branches from being discarded when resolving requirements or contextual selections.

For example:

```graphql
union SearchResult = User | Product

type User {
  id: ID!
}

type Product {
  id: ID!
}
```

Given this selection:

```graphql
... on SearchResult {
  ... on User {
    id
  }
}
```

When the current type is `User`, the outer `SearchResult` condition now matches because `User` is a union member. Previously, that condition did not match.

## 0.3.5 (2026-10-13)

### Features

#### Read deadlines for request headers and body

A client could send the request headers and then send the body slowly, or never. The router kept its socket and buffers until `traffic_shaping.router.request_timeout`, with no limit on how many such requests it held, and enough of them got the router OOM-killed.

Two new options bound how long the router waits for an incoming request:

- `header_read_timeout`: time to receive the complete request headers. When exceeded, the connection is closed. Rounded up to whole seconds.
- `body_read_timeout`: time to receive the complete request body, from the moment the router starts reading it. When exceeded, the request is rejected with `408 Request Timeout` (`PAYLOAD_READ_TIMEOUT`) and the connection is closed.

Both default to `10s`, and `0s` disables them.

```yaml
traffic_shaping:
  router:
    header_read_timeout: 10s
    body_read_timeout: 10s
```

This also fixes how the existing timeouts behaved:

- The header deadline was `request_timeout` plus one second (61s by default), so raising `request_timeout` for slow operations also let clients take that long to send headers. It is now independent, and clients that take longer than `10s` to send headers are disconnected.
- A stalled body used up `request_timeout` and got `504 Gateway Timeout` (`GATEWAY_TIMEOUT`), which blamed the upstream for a slow client. It now gets a `408` once `body_read_timeout` runs out, as long as that is shorter than `request_timeout`.
- The coprocessor `router.request` stage with `include_body` reads the body before `request_timeout` starts, so that read had no deadline at all. `body_read_timeout` now applies to it.

`header_read_timeout` runs before `request_timeout` starts, so the two add up.

`body_read_timeout` runs within `request_timeout`, so it only takes effect when it is shorter, except in the coprocessor `router.request` stage.

If clients upload large bodies over slow connections, consider to raise `body_read_timeout`.

Closes https://github.com/graphql-hive/router/issues/1690

## 0.3.4 (2026-10-12)

### Features

#### Refresh the remote JWKS when a token's `kid` is unknown

A token signed with a freshly rotated key was rejected until the next `polling_interval` tick. With `refresh_on_unknown_kid` set on a remote JWKS provider, an unknown `kid` re-fetches the JWKS right away. The value is the minimum time between two such re-fetches, so concurrent misses share one fetch and arbitrary `kid`s cannot hammer the endpoint. It must be at least `1s`. Disabled by default.

```yaml
jwt:
  jwks_providers:
    - source: remote
      url: https://auth.example.com/.well-known/jwks.json
      refresh_on_unknown_kid: 30s
```

### Fixes

#### Fix `@requires` fields from an entity resolved to `null`

When the subgraph providing a `@requires` field returned `null` for the entity, the router could skip the call that needed that field, and silently drop data.

```graphql
type FavoritesPage @key(fields: "__typename") {
  petCount: Int # from `favorites`
  searchBox: SearchBox! @requires(fields: "petCount") # from `search`
}
```

```graphql
query {
  favoritesPage {
    searchBox {
      placeholder
    }
  }
}
```

Before: `favorites` answered `_entities: [null]`, so the page had no `petCount`. The router left the page out of the call to `search`, `searchBox` was missing, and being non-null, it turned the whole page into `null`, without an error:

```json
{ "data": { "favoritesPage": null } }
```

After: an entity is left out only when none of its keys in that subgraph is complete, as the subgraph can't find it then. A missing `@requires` field is sent as `null`, so `search` gets `{ "__typename": "FavoritesPage", "petCount": null }`:

```json
{ "data": { "favoritesPage": { "searchBox": { "placeholder": "Find a pet" } } } }
```

With a key other than `__typename`, the entity was already sent, without the field. It now has the field, set to `null`.

Closes https://github.com/graphql-hive/router/issues/1669

## 0.3.3 (2026-10-08)

### Fixes

#### Make query plan cache keys more robust

The query plan cache now uses a 128-bit BLAKE3 digest over an injective encoding of the operation. This guarantees that distinct operations always map to distinct cache keys.

## 0.3.2 (2026-10-06)

### Features

#### Expose coerced variables in `on_graphql_analysis`

`OnGraphqlAnalysisHookPayload` now has two methods for reading the operation's variables after defaults and input coercion:

- `coerced_variable(name)` returns the value of a single variable.
- `coerced_variables()` returns all variables.

The raw values in `graphql_params` only hold what the client sent, so a variable the client left out is missing there even when the operation declares a default. These methods return the value that execution uses.

Closes https://github.com/graphql-hive/router/issues/1650

### Fixes

#### Fix batched calls running when their fragment's condition is false

Two calls to the same subgraph under the same conditional fragment can be batched into one. The batched call lost the fragment's condition, so it ran even when the condition was false.

```graphql
query ($a: Boolean!, $b: Boolean!) {
  users {
    reviews {
      product {
        upc
        ... on Product @include(if: $a) {
          notes # comes from subgraph `products`
          price @include(if: $b) # comes from subgraph `products`
        }
      }
    }
  }
}
```

Before, the call to `products` ran every time:

```
Flatten(path: "users.@.reviews.@.product|[Product]") {
  Fetch(service: "products") { ... on Product { ... on Product @include(if: $b) { price } ... on Product @include(if: $a) { notes } } }
}
```

After, it only runs when `$a` is true (condition is kept):

```
Include(if: $a) {
  Flatten(path: "users.@.reviews.@.product|[Product]") {
    Fetch(service: "products") { ... on Product { ... on Product @include(if: $b) { price } ... on Product @include(if: $a) { notes } } }
  }
}
```

`reviews` only sends the `__typename` that `products` needs when `$a` is true. With `$a: false`, the call went out without `__typename`, so `products` rejected the whole request, and every other field in that request came back `null`.

#### Fix a client alias with the same name as a key field

When a query used a key field's name as an alias for another field, like `id: name`, that field's value replaced the key. Later requests that needed the key then sent the wrong value, for example the user's name as their `id`.

```graphql
query ($x: Boolean!) {
  userInA {
    id: name
    aName @include(if: $x) # needs `name`, looked up by the user's `id`
  }
}
```

Before, the call for `aName` read `id` after `id: name` had overwritten it:

```graphql
## a
userInA { __typename id }
## b
... on User { id: name }
## a, for aName
... on User { __typename name id }
```

After, the key is kept under a name of its own:

```graphql
## a
userInA { __typename _internal_qp_alias_0: id }
## a, for aName
... on User { __typename name id: _internal_qp_alias_0 }
```

#### Fix `@requires` fields under a conditional fragment on `Query`

A query with two or more `@requires` fields under a conditional fragment on the root type failed to plan.

```graphql
query ($x: Boolean!) {
  ... on Query @include(if: $x) {
    userInB {
      aName
      cName
    }
  }
}
```

Before: `MissingPathInSelection("|[Query] @include(if: $x).userInB", "Query")`. Moving the first `@requires` call into the root request removed the `... on Query @include(if: $x)` fragment that the second one needed.

After: the query plans correctly and does not error.

#### Fewer subgraph requests for fields under `@include` and `@skip`

A call to another subgraph planned under `@include` or `@skip` always went out as a request of its own, so it could be skipped as a whole. Now it can go into a request to the same subgraph that is sent anyway: one for the same objects, or the one it gets its objects from. Its fields go under `... on T @include(if: $x)`, and the subgraph skips them when the condition is false. No variable value leads to more requests than before.

For example, in this operation:

```graphql
query ($includeRank: Boolean!) {
  cage {
    listings {
      rank @include(if: $includeRank)
    }
  }
}
```

Before, `search` was called twice: once for the listings, and once more, under `$includeRank`, for each listing's `pet`.

After, `pet` is part of the first call, and the condition goes inside the operation:

```graphql
... on Cage {
  listings {
    __typename
    id
    ... on Listing @include(if: $includeRank) { pet { __typename id } }
  }
}
```

#### Fix fields with different arguments, aliases or conditions counted as the same

To decide whether a request already has a field, for example a key or a field a `@requires` needs, the router compared only field names. So it treated these as the same:

| Request has               | Counted as also having, before | After |
| ------------------------- | ------------------------------ | ----- |
| `price(currency: "GBP")`  | `price(currency: "EUR")`       | no    |
| `price(currency: "GBP")`  | `gbp: price(currency: "GBP")`  | no    |
| `a @include(if: $x)`      | `a @include(if: $y)`, or `a`   | no    |
| `... on Cat { whiskers }` | `... on Dog { whiskers }`      | no    |

A request that was still needed could then be dropped as a duplicate, or another request could count on a field it didn't have.

The comparison now fully checks the alias, the arguments, the conditions and the fragments.

#### Fix `@include` dropped from a field after a conditional call to another subgraph

When a field under `@include(if: $x)` needed another subgraph, a later field with the same condition in the same request lost its `@include`.

The subgraph then resolved it even when `$x` was false. The same happened with a conditional fragment like `... on Query @include(if: $x)`.

```graphql
query ($withDetails: Boolean!, $term: String!) {
  record(id: "1") @include(if: $withDetails) {
    ... on User {
      id
      email
      invoices
    } # `invoices` comes from `billing`
  }
  listed: catalog {
    search(term: $term, kind: "item") @include(if: $withDetails) {
      ... on Item {
        id
        label
      }
    }
  }
}
```

Before, `accounts` got `search` without its condition:

```graphql
listed: catalog { search(kind: "item", term: $term) { ... } }
```

After:

```graphql
listed: catalog { search(kind: "item", term: $term) @include(if: $withDetails) { ... } }
```

Closes https://github.com/graphql-hive/router/issues/1647

#### Ensure mutation run in sequence across subgraphs

The fields of a mutation have to run one after another. The router started the next field as soon as the previous field's own request was done, without waiting for the other requests that field needed, like an entity call to another subgraph.

```graphql
mutation {
  create: addProduct(input: { name: "new", price: 599.99 }) {
    # c
    isExpensive # comes from another subgraph
  }
  count: add(num: 1) #c
}
```

Before, `count` ran at the same time as the `isExpensive` call for `create`, because they originated from different subgraphs:

```
Sequence {
  Fetch(service: "a") { create: addProduct(...) }
  Parallel {
    Fetch(service: "c") { count: add(num: 1) }
    Flatten(path: "create") { Fetch(service: "b") { isExpensive } }
  }
}
```

After, `count` waits for it:

```
Sequence {
  Fetch(service: "a") { create: addProduct(...) }
  Flatten(path: "create") { Fetch(service: "b") { isExpensive } }
  Fetch(service: "c") { count: add(num: 1) }
}
```

Consecutive fields that go to the same subgraph are still sent together in one request, in order, if applicable.

#### Fix calls under nested conditions running when an outer condition is false

A call to another subgraph, planned under several conditional fragments or fields, only checked the innermost condition. With an outer condition false and the inner one true, the router could still call the subgraph, for fields the client had skipped.

```graphql
query ($a: Boolean!, $b: Boolean!) {
  userInA {
    id
    ... on User @include(if: $a) {
      ... on User @include(if: $b) {
        name # comes from subgraph `b`
      }
    }
  }
}
```

Before, the call to `b` only checked `$b`:

```
Include(if: $b) {
  Flatten(path: "userInA|[User]|[User]") { Fetch(service: "b") { ... on User { name } } }
}
```

After, it checks both:

```
Include(if: $a) {
  Include(if: $b) {
    Flatten(path: "userInA|[User]|[User]") { Fetch(service: "b") { ... on User { name } } }
  }
}
```

#### Fix `null` for a fragment inside a conditional fragment on an interface

A fragment on an object type inside a conditional fragment on an interface, like `... on Node @include(if: $y) { ... on Cat { eur } }`, lost its own type when the router put the response together. So a field resolved through an `@interfaceObject` came back as `null`.

```graphql
query ($y: Boolean!) {
  things {
    ... on Node @include(if: $y) {
      ... on Cat { eur }
    }
  }
}
```

With `$y: true`, before:

```json
{ "data": { "things": [{ "eur": null }, {}] } }
```

After:

```json
{ "data": { "things": [{ "eur": 1100 }, {}] } }
```

#### Fix `@requires` nested inside another `@requires`

A `@requires` field inside the result of another `@requires` field failed to plan when the outer one needed fields from two different subgraphs.

With `checkup @requires(fields: "weight age")`, where `weight` and `age` come from two subgraphs, and `grade @requires(fields: "fee")` on `Checkup`:

```graphql
query {
  pet {
    checkup {
      grade
    }
  }
}
```

Before: `NonSingleParent(2)` (internal) error, so the router answered with `QUERY_PLAN_BUILD_FAILED`. The planner expected the request for `checkup` to wait for one other request, but it waits for two.

After: the query plans correctly.

Closes https://github.com/graphql-hive/router/issues/1310

#### Fix an error for an operation whose fields are all skipped

When `@skip(if: true)` or `@include(if: false)` removed every field of a query or a mutation, the router answered with an error instead of an empty result.

```graphql
query {
  topProducts @skip(if: true) {
    name
  }
}
```

Before: HTTP 500 with `QUERY_PLAN_BUILD_FAILED`, because there was nothing to plan.

After: HTTP 200 with `{ "data": {} }`.

Closes https://github.com/graphql-hive/router/issues/1189

#### Fix `MissingStep` when several fields need the same `@requires` chain

Queries asking for several fields that rely on the same chain of `@requires` fields, directly, through fragments or under aliases, could fail with `QUERY_PLAN_BUILD_FAILED`. The planner combines requests in several rounds, and a later round could still point at a request that an earlier round had already combined into another one.

```graphql
query {
  product {
    requestedA: canAffordWithAndWithoutDiscount
  }
  ... on Query {
    product {
      canAffordWithAndWithoutDiscount
    }
  }
  ... on Query {
    product {
      ... {
        ... on Product {
          requestedB: canAffordWithAndWithoutDiscount
        }
      }
      canAfford
    }
  }
}
```

Before: `failed to build fetch graph: MissingStep(...)`. After: the query plans correctly.

#### Fix invalid subgraph requests from temporary field names

Sometimes the router sends a field to a subgraph under a temporary name, like `_internal_qp_alias_0`, and restores the real name in the response.

For example, when the subgraph declares the field with a different type on two object types. Two problems could make the subgraph reject the request:

- The router compared only the outer type, so `[Item]` and `Item` could end up under one name.
- It checked only the fields right next to the renamed one. So it could reuse a temporary name that was already taken elsewhere in the same object, by another renamed field or by the client.

```graphql
query {
  i {
    _internal_qp_alias_0: __typename
    ... on TypeA {
      strField
    }
    ... on TypeB {
      strField
    }
  }
}
```

Before, two different fields went out under one name:

```graphql
_internal_qp_alias_0: __typename
... on TypeB { _internal_qp_alias_0: strField }
```

After:

```graphql
_internal_qp_alias_0: __typename
... on TypeB { _internal_qp_alias_1: strField }
```

If the planner would still put two different fields under one name, planning now fails with an error instead of sending an invalid request.

#### Fix `@requires` dropping an object that only has `__typename`

When a subgraph needed a nested object through `@requires`, the router sent the object's `__typename` only together with another of its fields. An object of a type that none of the selection's fragments are for has nothing else to send, so the router dropped it: the field went missing, or the list lost the item.

```graphql
type Listing @key(fields: "id") {
  id: ID!
  pet: Animal @external
  rank: Float
    @requires(
      fields: "pet { __typename ... on Dog { tricks } ... on Cat { whiskers } }" # Pet can be a Bird, Dog, or Cat
    )
}
```

For a listing whose pet is a `Bird`, before, `ranking` got the listing without its pet:

```json
{ "__typename": "Listing", "id": "l3" } # `pet` is fully missing here
```

After:

```json
{ "__typename": "Listing", "pet": { "__typename": "Bird" }, "id": "l3" } # now it's here, only with __typename
```

In a list, like `pets { __typename ... on Dog { tricks } ... on Cat { whiskers } }`, a Bird is now kept in its place instead of being removed.

The same goes when the selection doesn't ask for `__typename`, like `pet { ... on Dog { tricks } ... on Cat { whiskers } }`: the Bird is sent as `{ "__typename": "Bird" }`, the way the Dog and the Cat get their `__typename` too.

An object that misses a selected field is still left out, so an entity without its key isn't sent.

Closes https://github.com/graphql-hive/router/issues/1308

#### Fix `@requires` that reads fields of an interface's types

A `@requires` reading fields of specific types behind an interface, like `pet { __typename ... on Dog { tricks } ... on Cat { whiskers } }` where `pet` is an `Animal`, failed with `QUERY_PLAN_BUILD_FAILED`.

The router looked up the cats and the dogs separately, then combined the two lookups and treated the result as covering every pet. But a pet can also be a `Bird`. So the combined lookup was then merged with the lookup for every `Animal`, which put `whiskers` and `tricks` on `Animal`, where they don't exist.

```graphql
query {
  listings {
    rank
  }
}
```

Before: `No field found for name 'whiskers' in type 'Animal'`, or `UnexpectedMissingDefinition("Animal")` with `@include` on `rank`. After: the query plans, and `catalog` gets each `pet` once.

Closes https://github.com/graphql-hive/router/issues/1308
Closes https://github.com/graphql-hive/router/issues/1309

#### Fix `@requires` through a union losing its fields

When a `@requires` selected fields through a union, the router kept the union members of the other subgraphs instead of the current one. The required fields were dropped, and the subgraph got an invalid request.

For `price @requires(fields: "book { ... on Media { ... on Book { title } } }")` and this query:

```graphql
query {
  products {
    price
  }
}
```

Before, `catalog` was asked for `book` without any fields:

```graphql
{ products { __typename id book } }
```

After:

```graphql
{ products { __typename id book { title } } }
```

#### Fix wrong values for `@requires` fields with arguments

When `@requires` fields needed the same field with different arguments, like `price(currency: "GBP")` for `gbp` and `price(currency: "EUR")` for `eur`, the router fetched one of them under a temporary name.

It picked these names one request at a time, so a field could be fetched under one name and read under another. The subgraph then computed its field from the wrong value.

In this example:

```graphql
query {
  things {
    ... on Cat {
      gbp
    }
    eur
  }
}
```

Before, `pricing` computed `eur` for cats from `price`, which held the GBP price:

```graphql
## shop
... on Cat { price(currency: "GBP") _internal_qp_alias_0: price(currency: "EUR") }
## what pricing read
... on Cat { price }
```

After, it reads the EUR price:

```graphql
## what pricing reads
... on Cat { price: _internal_qp_alias_0 }
```

The router now picks these names once for the whole query, for each place in the response.

#### Fix a crash when one field has different arguments under different types

Asking for the same field with different arguments under two types crashed the router's worker, and the client got no response.

```graphql
query {
  storefront {
    departments {
      ... on Aquatics {
        photo {
          thumbnail(width: 100)
        }
      }
      ... on Reptiles {
        photo {
          thumbnail(width: 200)
        }
      }
    }
  }
}
```

Before: `panicked at ... Unexpected conflict`.

In the example above, the router combined the two `Photo` lookups into one, and the two `thumbnail` fields can't be combined. After: the two lookups stay separate, and they still go out in one request.

Closes https://github.com/graphql-hive/router/issues/1311

## 0.3.1 (2026-10-01)

### Fixes

#### Configure the plugin-selected supergraph runtime cache

Set the maximum number of plugin-selected supergraph runtimes retained in the router's shared FIFO cache:

```yaml
cache:
  router:
    plugin_supergraph_runtimes: 20
```

The default is 10. Set `plugin_supergraph_runtimes: 0` to disable caching for plugin-selected runtimes; each selection then builds a new runtime. The configured supergraph runtime is separate and does not count toward this limit.

You can also configure the value with `ROUTER_CACHE_PLUGIN_SUPERGRAPH_RUNTIMES=0` (or another non-negative integer). The environment override takes precedence over the config file.

The cache grows as runtimes are added rather than allocating space for the configured limit at startup, so a large limit does not reserve memory before it is needed.

#### Supergraph options can inherit from router config

Plugins can now use `SupergraphOptions::try_from(&HiveRouterConfig)` to inherit the router's graph-bound settings instead of copying each field manually. The router uses the same conversion when building its configured supergraph.

For example, the router passes an `OnPluginInitPayload` to the plugin's `on_plugin_init` hook. Its `router_config()` method provides read-only access to the router configuration. This plugin loads a `supergraph.graphql` file alongside its source, inherits the router settings, and overrides one field:

```rust
use std::sync::Arc;

use hive_router::{
    async_trait,
    plugins::{
        hooks::{
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            on_supergraph_load::{Supergraph, SupergraphOptions},
        },
        plugin_trait::RouterPlugin,
    },
};

pub struct PreviewPlugin {
    supergraph: Arc<Supergraph>,
}

##[async_trait]
impl RouterPlugin for PreviewPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "preview"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        let mut options = SupergraphOptions::try_from(payload.router_config())?;
        options.traffic_shaping.all.forward_operation_name = true;

        let supergraph = Arc::new(Supergraph::from_sdl(
            "preview",
            include_str!("supergraph.graphql"),
            options,
        )?);

        payload.initialize_plugin(Self { supergraph })
    }
}
```

The conversion inherits query planner options, subgraph traffic shaping, subgraph URL overrides, headers, override labels, demand control, subscription transports, error masking, persisted documents, and the Hive telemetry target. Plugins can then modify individual fields before constructing their supergraph and retain its `Arc<Supergraph>` while it remains selectable.

The Hive telemetry target is resolved, including any configured expression. This makes the conversion fallible, so it uses `TryFrom` rather than `From`; `?` propagates resolution errors from the plugin initialization hook.

Cache overrides remain unset, so the plugin's supergraph inherits the router's `cache.supergraph` limits. Plugins can still override individual cache limits through `options.cache`.

## 0.3.0 (2026-09-28)

### Breaking Changes

#### Validate input object variables

Variable values of input object types are now validated before the operation runs, as the GraphQL spec requires. Before, any value was accepted and forwarded to the subgraphs as-is.

The Router now rejects an input object variable when:

- the value is not an object: `Expected value of type "ReviewInput" to be an object, found: "great".`
- a required field is missing (a non-null field without a default value): `Expected value of type "ReviewInput" to include required field "stars", found: { comment: "great" }.`
- it contains a field the type doesn't define: `Expected value of type "ReviewInput" not to include unknown field "rating", found: { stars: 5, rating: 5 }.`
- a field's value is invalid for its type. The error points to the field, including inside nested objects and lists: `Variable "$review" has invalid value at .tags[1]: String cannot represent a non string value: 1`

Field default values are still applied by the subgraph: the Router forwards the object as sent. The ensures the subgraph has the ability to identify a non-provided variable.

#### Validate `@oneOf` input object variables

Variable values of `@oneOf` input object types are now validated before the operation runs. A value must set exactly one field, and that field must not be `null`. Before, any value was accepted and forwarded to the subgraphs.

For example, `{"input": {}}`, `{"input": {"a": "abc", "b": 123}}` and `{"input": {"a": null}}` are now rejected with:

```
Variable "$input" has invalid value: Within OneOf Input Object type "OneOfInput", exactly one field must be specified, and the value for that field must be non-null.
```

This also applies to `@oneOf` objects nested in other input objects or lists, and to variable default values.

Closes https://github.com/graphql-hive/router/issues/1390

### Fixes

#### Avoid duplicate built-in directive definitions in introspection

Supergraphs that already define a built-in directive, like `@oneOf` (emitted by composition whenever a subgraph uses it), no longer end up with that directive defined twice in the consumer schema.

#### Allow `@deprecated` on arguments in introspection results

The router's built-in `@deprecated` definition now includes the `ARGUMENT_DEFINITION` location, as the GraphQL spec requires.

#### Accept `variables=null` in GET requests

A GET request with `variables=null` in the query string no longer fails with `400 Failed to parse GraphQL variables JSON`. Like `"variables": null` in a POST body, it now means the operation has no variables, so their default values apply.

#### Validate the range of `Int` literals

`ValuesOfCorrectType` validation rule now rejects `Int` literals outside the 32-bit range, for example `query ($v: Int = 2147483648)`, with `Int cannot represent non 32-bit signed integer value: 2147483648`.

#### Fix type conditions on a list of an `@interfaceObject`

Queries with a type condition on a list of an `@interfaceObject`, like `friends { ... on User { name } }`, no longer fail with `No paths found for selection item`.

#### Faster Processing of Large Subgraph Responses

The Router no longer sorts the fields of every object in a subgraph response. Objects now keep the order the subgraph sent them in, and the Router finds each field by checking the next one first, since responses follow the order of the query.

This removes a sort per object and a search per field. In our test with a single subgraph returning a 2.8MB response, the time the Router spends on each request dropped by about 10%, and throughput increased by about 5%.

#### Validate list literals in more positions

Validation now checks the items of a list literal whose type is a non-null list. For example, `query ($v: [Color]! = [PURPLE])` is rejected when `PURPLE` is not a `Color` value. Before, those items were not checked, so an invalid default was only caught when it was used, or was sent to the subgraph unchecked.

A list literal in a position that doesn't expect a list, like `query ($v: Color = [RED])` or `query ($v: Int = [1])`, is now rejected with a `ValuesOfCorrectType` error. Custom scalars still accept any literal, as described by the GraphQL specification.

#### Validate `@oneOf` literals and variables

Validation now enforces the GraphQL spec's rules for `@oneOf` input objects in operations:

- `ValuesOfCorrectType` rejects a `@oneOf` literal that doesn't set exactly one field (`OneOf Input Object "OneOfInput" must specify exactly one key.`), or sets it to `null` (`Field "OneOfInput.a" must be non-null.`). This covers arguments and variable default values.
- `VariablesInAllowedPosition` rejects a nullable variable used as the field of a `@oneOf` literal, such as `query ($a: String) { field(input: { a: $a }) }`, even when the variable has a default value (`Variable "$a" is of type "String" but must be non-nullable to be used for OneOf Input Object "OneOfInput".`).

#### Keep `@provides` fields on the path that provides them

Fields made available by `@provides` could leak to another field returning the same type, like `Store.orders` getting the fields `User.orders` provides. The planner then skipped a fetch it needed. Provided fields now only count on the path of the field that provides them.

#### Fix extra fetches for `@requires` after an entity hop

- `@requires` after an entity hop no longer adds an extra fetch to the same subgraph ([#1539](https://github.com/graphql-hive/router/issues/1539)).
- Aliased `@requires` fields with different arguments (like `price(currency: USD)` and `price(currency: EUR)`) now get the right values after an entity hop.

Closes https://github.com/graphql-hive/router/issues/1539

#### Use `@provides` fields for `@requires`

When the fields a `@requires` needs are made available by a `@provides` on the way, the field is now fetched together with them, from the same subgraph. Previously the planner ignored the provided fields and made extra `_entities` calls to get them again.

#### Fix `@requires` on an object of the same type nested in an entity call

A `@requires` field on an object nested inside an entity of the same type, like `user { other { label } }` where both `user` and `other` are a `User`, no longer fails with `MissingPathInSelection`.

#### Stricter and more complete coercion of scalar variables

Scalar variable values are now checked and validation using the following rules:

- `Int` accepts only 32-bit integers. A value like `2147483648` is now rejected with `Int cannot represent non 32-bit signed integer value: 2147483648`, instead of being forwarded to the subgraph.
- `ID` now accepts integers as well as strings, as the GraphQL spec requires. This also fixes operations like `query ($id: ID = 1)`, which failed whenever `$id` was omitted.
- `Float` now accepts every JSON number, including integers larger than `9223372036854775807`.
- `Int` and `ID` still reject JSON numbers written as floats, like `1.0` or `1e3`. Error messages now print these values with their `.0` (`Int cannot represent non-integer value: 1.0`).

#### Fix progressive `@override` on fields returning a union

When a field returning a union was progressively overridden (`@override(from: ..., label: ...)`), the overriding subgraph was still used when the label was off. The label is now respected, like it is for other fields.

#### Variable Coercion Errors Follow the GraphQL Spec

Errors for invalid variable values now use the graphql-js wording, name the variable, and point to the invalid list item. For example, `$input: [String!]` given `[0, 1]` now returns:

```
Variable "$input" has invalid value at [0]: String cannot represent a non string value: 0
```

Values in these messages are printed the way graphql-js prints them (for example `[1]`), not as internal router values. Errors caused by a variable's default value say `has invalid default value`.

#### Variable definitions can now have a description

As allowed by the September 2025 GraphQL spec (`query ("The user ID" $id: ID!) { ... }`)

## 0.2.19 (2026-09-23)

### Features

#### Router overhead metrics

Two new histograms report how much of a request's latency is the router's own work versus time spent waiting on external services:

- `hive.router.request.overhead.duration` - the request duration (`http.server.request.duration`) minus the time the request spent waiting on external services. This is the latency the router adds on top of your upstreams: parsing, validation, planning, response merging, plugins.
- `hive.router.request.external_wait.duration` - the time the request spent waiting on at least one external service.

The following are considered "external" and count as waiting:

- Persisted document fetches from the Hive CDN on a cache miss also count as waiting

- Subgraph calls 

- Co-processor calls

They are not recorded for streamed responses (subscriptions, incremental delivery), whose subgraph waits continue after the response headers are sent.

With explicit histogram buckets (the default), `hive.router.request.overhead.duration` uses fine-grained boundaries from 100µs to 1s instead of the shared `seconds` buckets, since router overhead is typically sub-millisecond.

Closes https://github.com/graphql-hive/router/issues/1579

### Fixes

#### Export numeric span attributes as integers

Some span attributes were exported as strings, even though the OpenTelemetry semantic conventions define them as integers. Filters that compare numbers, such as tail-sampling policies or TraceQL queries like `span.http.response.status_code >= 500`, did not match these attributes.

The following attributes are now exported as integers:

- `http.response.status_code`
- `http.request.body.size` and `http.response.body.size`
- `server.port`, `client.port` and `network.peer.port`
- `hive.graphql.error.count`
- `cost.estimated` and `cost.actual`

`error.type` on HTTP spans is now always the bare status code as a string, such as `"500"`, as the semantic conventions require. Previously it was sometimes an integer, and 5xx responses recorded the full reason phrase, such as `"500 Internal Server Error"`.

## 0.2.18 (2026-09-21)

### Fixes

#### Use Less Memory for Response Projection Plans

The Router now stores response projection plans in a more compact form.

This reduces the memory used when the Router handles many different queries. In our memory test, each new query used about 20% less memory.

## 0.2.17 (2026-09-18)

### Features

#### Configurable cache TTL and TTI

In-memory caches now support time-based expiry alongside `max_entries`:

```yaml
cache:
  router:
    parsing:
      max_entries: 1000
      time_to_live: 30m
      time_to_idle: 5m
  supergraph:
    validation:
      max_entries: 1000
      time_to_idle: 5m
    normalization:
      max_entries: 1000
      time_to_idle: 5m
    query_plans:
      max_entries: 1000
      time_to_idle: 5m
```

Both `time_to_live` and `time_to_idle` are optional and disabled by default, preserving the existing LRU-only behavior.

- `time_to_live` expires an entry after a fixed duration from its creation or last update, even if it is frequently accessed.
- `time_to_idle` expires an entry after it has not been read or updated for the configured duration.

When both are configured, the entry expires as soon as either condition is met.

Plugins can override each expiry setting independently for every supergraph variant.
Any expiry left unspecified inherits its value from the router configuration.
Overriding one setting does not affect the others.
To explicitly disable an expiry configured at the router level, set that expiry to `None`.

```rust
let mut options = SupergraphOptions::default();
options.cache.query_plans.set_time_to_idle(Some(Duration::from_secs(300)));
options.cache.query_plans.set_time_to_live(None);
```

## 0.2.16 (2026-09-17)

### Features

#### Configurable cache limits

In-memory cache limits are now configurable:

```yaml
cache:
  router:
    parsing:
      max_entries: 1000
  supergraph:
    validation:
      max_entries: 1000
    normalization:
      max_entries: 1000
    query_plans:
      max_entries: 1000
```

`cache.router` applies once per router process, while `cache.supergraph` applies to each served supergraph variant.

Plugins creating additional supergraph variants can override their cache limits with `SupergraphOptions::cache`:

```rust
let mut options = SupergraphOptions::default();
options.cache.query_plans.set_max_entries(100);
```

Unset values inherit from `cache.supergraph` config or the default values.

#### Named supergraphs, surfaced in logs, traces and metrics

Every `Supergraph` now carries a human-readable `name`. The supergraph loaded from the router configuration (`supergraph.source`) is named `default`. Plugins that construct their own supergraphs - for example to serve a different schema variant per tenant or feature flag - give each one a name, and that name is what the router reports when describing which supergraph handled a request.

#### Plugin API

`Supergraph::from_sdl` and `Supergraph::from_document` take the name as a new, required first argument:

```rust
// before
let variant = Supergraph::from_document(document, options)?;

// after
let variant = Supergraph::from_document("my-supergraph", document, options)?;
```

##### Logging

The request summary line (`router::request` target) reports the name of the supergraph that processed the request:

- **Added** `supergraph_name` - the selected supergraph's name, e.g. `"default"` or the name a plugin chose. It is absent when the request was rejected before a supergraph was selected.
- **Removed** `supergraph_identifier` - the internal numeric id previously printed in its place. It was not stable across restarts or reloads and was never meaningful to operators.

Example (JSON format):

```json
{"level":"INFO","target":"router::request","operation_type":"query","status_code":200,"supergraph_name":"default","duration_ms":12,...}
```

##### Traces

The `graphql.operation` span gains the attribute:

- `hive.supergraph.name` - the selected supergraph's name.

It is recorded as soon as the supergraph is selected, for both HTTP and WebSocket (`graphql-ws`) operations.

Only the operation span carries it; child spans (parse, validate, plan, subgraph calls) are unchanged and can be attributed to a supergraph through their parent.

##### Metrics

A `supergraph.name` label is added to:

- `http.server.request.duration`
- `hive.router.graphql.errors_total`

Both now break down by supergraph, so a deployment serving several schema variants from one router can chart latency and error rates per variant.

For `http.server.request.duration` the label is omitted on requests that failed before a supergraph was selected (e.g. malformed HTTP requests).

For `hive.router.graphql.errors_total` it is omitted for errors raised before selection.

Closes https://github.com/graphql-hive/router/issues/1565

## 0.2.15 (2026-09-16)

### Features

#### Add `process_variables` to Hive Console usage reporting

By default, usage reports mark every field of an input-object variable's declared type as used, because the SDK cannot know which fields a client actually sends.

With `telemetry.hive.usage_reporting.process_variables: true`, the router reads request's raw variables (taken before coercion) with its usage report, and the usage report lists only the input fields present in the payload.

In either mode, the variable values are never sent to Hive Console, only schema coordinates.

Defaults to `false`;

Closes https://github.com/graphql-hive/router/issues/1488

### Fixes

#### Mark HTTP 200 GraphQL errors as failed telemetry spans

GraphQL responses can contain errors while still returning an HTTP 200 status. These responses previously left `graphql.operation` spans without an error status and marked the root `http.server` span as successful. Observability platforms could therefore report a 0% service error rate even while the router was returning GraphQL errors.

The router now sets the OpenTelemetry status to `Error` on both the `graphql.operation` span and the root `http.server` span when the GraphQL response contains errors. This allows tracing backends such as Datadog to include these requests in operation-level and service-level error rates without requiring a custom plugin.

Successful 1xx, 2xx, and 3xx root HTTP spans now leave their OpenTelemetry status unset instead of explicitly setting it to `Ok`. This follows the [OpenTelemetry HTTP semantic conventions](https://opentelemetry.io/docs/specs/semconv/http/http-spans/#status) and prevents a successful HTTP status from overwriting an error detected while processing the GraphQL response. HTTP 5xx responses continue to set the span status to `Error` and record the status code as `error.type`.

A GraphQL response can contain multiple errors with different codes and types, so the router does not assign a single aggregate `error.type` to the root or operation span. Individual error details continue to be recorded as span events.

This change does not alter the handling of manually supplied `datadog.error` attributes. The Datadog exporter receives the standard OpenTelemetry error status and maps it to Datadog's native span error flag.

## 0.2.14 (2026-09-15)

### Fixes

#### Reduce memory retained by cached query and projection plans

Planner data is built using growable collections and then stored in caches, which can leave unused vector capacity allocated. The router now recursively shrinks data structures before caching them.

In tested queries, it resulted in a 50% reduction in retained heap memory.

## 0.2.13 (2026-09-15)

### Fixes

#### Datadog tracing now honors `parent_based_sampler`

The Datadog tracing exporter now respects `telemetry.tracing.collect.parent_based_sampler` when deciding whether to inherit the sampling decision from an incoming trace.

Previously, this setting only affected the OpenTelemetry sampling path. Datadog always inherited the sampling decision carried by a remote parent context, which meant that `parent_based_sampler: false` was effectively ignored when Datadog tracing was enabled. For example, an incoming W3C `traceparent` marked as sampled could cause Datadog to retain the trace even when the router was configured with `sampling: 0.0`.

With this change, the two settings now have consistent and explicit behavior for Datadog:

- When `parent_based_sampler: true`, Datadog continues to honor the incoming parent's sampling decision. A sampled remote parent remains sampled.
- When `parent_based_sampler: false`, the router does not allow the incoming sampled flag to decide whether Datadog retains the trace. Datadog instead evaluates the trace using its configured sampling policy, including `telemetry.tracing.collect.sampling`, Datadog sampling rules, and Datadog rate limits.

For example:

```yaml
telemetry:
  tracing:
    collect:
      sampling: 0.0
      parent_based_sampler: false
    exporters:
      - kind: datadog
```

If a request arrives with a sampled parent:

```text
traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01
```

Datadog now ignores only the inherited sampling decision and applies the configured `0.0` sampling rate. The detailed trace is therefore not retained. Datadog still receives the request statistics needed for accurate all-request metrics, including hit and error counts.

Trace continuity is preserved while making the new decision. The incoming trace ID, parent span ID, remote-parent relationship, and trace state continue to propagate through the router. Only the inherited sampled state is deferred so that Datadog's own sampler can make the final decision.

This behavior applies only when an enabled Datadog exporter is present and `parent_based_sampler` is false. OpenTelemetry exporters and Datadog configurations that enable parent-based sampling retain their existing behavior.

## 0.2.12 (2026-09-14)

### Fixes

#### Error paths in subgraph responses use fewer allocations

When a subgraph returns errors, the router builds a GraphQL error path while walking the response.

Previously, each step cloned the whole path built so far and then added one more segment. That meant repeated allocations as the path got deeper.

The router now reuses one path while walking the response. It pushes a segment when going deeper and pops it when going back. 
The path is only cloned when an error actually needs to keep it.

#### Cached query plans no longer keep parsed subgraph operations

Cached query plans used to keep both the string and its parsed document for every subgraph fetch. Execution only needs the string

#### Smaller query plan nodes in the plan cache

PlanNode is an enum, so every variant takes as much space as its largest variant. 
Some of the variants have a subgraph fetch, and those were much larger than the rest. 
They are now boxed.

#### Entity `requires` selections use less memory

A fetch stores the fields it needs to build an entity representation. These selections used to be
stored as a tree, where each item was 160 bytes and had its own vectors and strings.

They are now stored as a flat array of 24-byte nodes. Nodes refer to each other by index and share
one table of names. This works well because the selection is built once and only read after that.

A stored fetch itself grows from 208 to 224 bytes. The new format needs two boxed slices and a
length instead of one vector.

#### Response paths in query plans use a simpler stored form

Response paths are built once with the query plan and only read after that, so they now use boxed
slices and boxed strings instead of `Vec`, `String`, and `BTreeSet<String>`.

This makes the stored path types smaller and gives them a simpler owned representation. Type
conditions are still sorted and deduplicated so equivalent paths compare, hash, and serialize the
same way.

#### Subgraph request text is stored as a boxed string

The text of a subgraph request is built once when the plan is built, and never added to after that. It was stored in a `String`, which can hold more memory than the text needs.

The text is now stored as a boxed string, which holds exactly the bytes it needs.

## 0.2.11 (2026-09-10)

### Features

#### Add native Datadog tracing

Adds native Datadog tracing through the Datadog Agent while preserving the Router's existing OpenTelemetry instrumentation, propagation, and lifecycle handling. The Datadog-backed provider supports Router resources and span limits, native sampling rules and rate limits, all-request APM statistics, and mixed OTLP, stdout, and Hive exporters.

Configure the integration with the new `datadog` tracing exporter.

```yaml
telemetry:
  tracing:
    collect:
      # detailed traces are sampled, but request, error, and latency
      # statistics still cover all recorded requests
      sampling: 0.01
    exporters:
      - kind: datadog
        endpoint: http://datadog-agent:8126
```

#### BREAKING: Make query plans read-only in plugins

Plugins can still inspect generated query plans in `on_query_plan`, but can no longer replace the plan that the router executes.

### Fixes

#### Improve restrictive `Cache-Control` merging

The router now preserves and safely merges standard `Cache-Control` directives instead of discarding an entire subgraph value when it contains a directive that was not previously modeled. This prevents restrictions such as `no-store` or `private` from being lost when they appear alongside another standard directive.

The merge now supports `s-maxage`, `stale-while-revalidate`, and `stale-if-error` by selecting the minimum applicable duration. `s-maxage` is merged with awareness that shared caches prefer it over `max-age`, so mixed directives cannot extend the effective shared-cache lifetime.

`private` now overrides `public` without being escalated to `no-store, no-cache`. Other directives are retained, allowing results such as `private, max-age=50` to remain available to private caches while still preventing shared-cache storage.

The router also preserves `proxy-revalidate`, `must-understand`, and `no-transform` when any subgraph sets them. `immutable` is preserved only when every subgraph sets it, like `public`. Qualified `no-cache="field"` and `private="field"` forms are treated as their more restrictive unqualified forms.

Unknown directives, missing or non-numeric duration values, and other malformed directives now conservatively produce `no-store, no-cache` instead of allowing the affected subgraph value to be ignored.

Closes https://github.com/graphql-hive/router/issues/1373

#### Query costs could use the wrong plan with progressive `@override`

The demand control cost formula was cached using only the operation hash. The query plan uses a larger cache key. It also includes the override context and any operation changes made by plugins.
Because of this, two requests could use different query plans but still share the same cost formula. Whichever formula was created first was reused, including how the cost was split between subgraphs.

The cost formula is now stored together with the query plan it was created from. This makes sure a formula is only used with the correct plan. The separate formula cache has been removed.

Queries that differ only by introspection fields still share the same formula because they also share the same query plan.

### Removed

The `cost.formula_cache_hit` attribute has been removed from operation spans. It was never recorded, and the separate formula cache no longer exists. The existing plan cache hit attribute already provides this information.

## 0.2.10 (2026-09-09)

### Features

#### Contribute inbound dedupe partitions from the validation hook

The `add_inbound_dedupe_partition` setter is now also available on the
`on_graphql_validation` hook's payload, alongside the existing setters on
`on_http_request` and `on_graphql_params`.

Closes https://github.com/graphql-hive/router/issues/1507

### Fixes

#### Faster response and entity projection with fewer allocations

Projecting subgraph responses into client responses, and projecting representations, is now faster and allocates less.

- Type-name resolution during projection is lazy and shared across sibling fields and list items instead of being cloned per node
- `__typename` lookups in `requires` projection and hashing happen at most once per object
- Repeated field lookups across list items reuse saved positions through a small stack-backed cache (heap-backed only for selections wider than 16 fields)

The `projection_lists`, `projection_nested_lists`, and `requires_loops` benchmarks show list projection running ~25-45% faster on typical selections, with no heap allocation for common short lists.

## 0.2.9 (2026-09-08)

### Features

#### Log response compression details in the request summary

The request access log / summary log line (`router::request`) now reports how the client-facing response was compressed:

- `response_compression` - the algorithm the response was compressed with (`gzip`, `deflate`, `br`, or `zstd`).
- `response_bytes` - the compressed size, in bytes, actually sent over the wire. This sits next to the existing `payload_bytes`, which remains the uncompressed size, so the two make the achieved compression ratio visible.

```json
{
  "target": "router::request",
  "operation_type": "query",
  "status_code": 200,
  "payload_bytes": 4096,
  "response_compression": "gzip",
  "response_bytes": 512
}
```

Both fields are omitted when the response is sent uncompressed (compression disabled, the
client didn't advertise a supported `Accept-Encoding`, or the payload was below
`traffic_shaping.router.compression.response.min_size`).

Closes https://github.com/graphql-hive/router/issues/1513

### Fixes

#### Reliably reload a supergraph file mounted from a Kubernetes `ConfigMap`

Fixes intermittent `Failed to read supergraph file: No such file or directory` errors (and stale schemas) when the supergraph is loaded from a file mounted from a Kubernetes `ConfigMap` with polling enabled.

The file supergraph poller additionally retries transient `NotFound`/`ESTALE` errors that can occur if a read races with the atomic swap, and detects content changes by any modification-time difference (not only newer timestamps), so a rolled-back revision is still picked up.

Closes https://github.com/graphql-hive/router/issues/1516

#### Treat `identity` subgraph `Content-Encoding` as uncompressed

When a subgraph responds with `Content-Encoding: identity` (the RFC 9110 token for "no encoding") or an empty `Content-Encoding` value, the router now passes the body through unchanged instead of failing the fetch with a `SUBGRAPH_RESPONSE_DECOMPRESSION_FAILURE` error. This matches how a missing `Content-Encoding` header is handled. Unrecognized compression algorithms still surface a clean decompression error.

Closes https://github.com/graphql-hive/router/issues/1511

## 0.2.8 (2026-09-07)

### Features

#### Configurable `Accept-Encoding` header sent to subgraphs

The router previously always advertised `Accept-Encoding: gzip, deflate, br, zstd` to every
subgraph, with no way to disable it or change the advertised algorithms/order. This is now
configurable under `traffic_shaping.*.compression.response.accept_encoding`:

```yaml
traffic_shaping:
  all:
    compression:
      response:
        accept_encoding:
          publish: true # default true
          algorithms: # order matters - some subgraphs pick the first one they support
            - zstd
            - gzip
            - br
            - deflate
  subgraphs:
    accounts:
      compression:
        response:
          accept_encoding:
            publish: false
```

`publish` controls whether the header is sent at all (default: `true`, matching prior behavior).

`algorithms` controls which encodings are advertised and in what order (default: `gzip, deflate,
br, zstd`, matching the router's previous hard-coded value). An empty `algorithms` list behaves
like `publish: false`.

This only affects what the router asks for - it always transparently decompresses any of `gzip`,
`deflate`, `br`, or `zstd` it receives back from a subgraph, regardless of this setting.

Closes https://github.com/graphql-hive/router/issues/1500

### Fixes

#### Close quiet upstream subscriptions after client disconnects

The router now closes an upstream subscription as soon as its final downstream client disconnects, even when the upstream emits no further events.

Closes https://github.com/graphql-hive/router/issues/1494

## 0.2.7 (2026-09-04)

### Features

#### HTTP compression between the client and the router

Adds `traffic_shaping.router.compression`, controlling response compression (router → client)
and request decompression (client → router). 

`gzip`, `deflate`, `br` (Brotli), and `zstd` are all supported in both directions.

The following defaults are set: 

```yaml
traffic_shaping:
  router:
    compression:
      response:
        enabled: true
        algorithms:
          - kind: gzip
          - kind: zstd
            level: 3
          - kind: br
            quality: 5
          - kind: deflate
        min_size: 1KiB
      request:
        enabled: true
        algorithms: [gzip, zstd, br, deflate]
```

Response compression is negotiated against the client's `Accept-Encoding`.

Request decompression is applied based on the client's `Content-Encoding`.

Both directions default to enabled, with `gzip`, `zstd`, `br`, and `deflate` all allowed.

Closes https://github.com/graphql-hive/router/issues/315

#### Add `headers` to remote JWKS providers

`jwt.jwks_providers` with `source: remote` now accepts a `headers` map, applied to the JWKS fetch.

```yaml
jwt:
  jwks_providers:
    - source: remote
      url: http://idp.identity.svc.cluster.local/oauth/v2/keys
      headers: # new 
        Host: auth.example.com
      polling_interval: "15m"
```

A JWKS endpoint behind a gateway that expects an API key or a custom auth header is now also reachable, without a proxy in front of the router.

Closes https://github.com/graphql-hive/router/issues/1475

#### HTTP compression between the router and subgraphs

Implements HTTP compression for router ↔ subgraph calls. `gzip`, `deflate`, `br` (Brotli), and `zstd` are supported.

```yaml
traffic_shaping:
  all:
    compression:
      request:
        enabled: false
        algorithm:
          kind: gzip
  subgraphs:
    accounts:
      compression:
        request:
          enabled: true
          algorithm:
            kind: zstd
            level: 5
```

Compressing outbound requests to a subgraph is opt-in and off by default, since compressing
unconditionally could break a subgraph that doesn't decompress. 

A per-subgraph override fully replaces the `all` default rather than merging field-by-field.

Decompressing subgraph responses is always on and unconfigured, so the router transparently decompresses any subgraph response carrying a
recognized `Content-Encoding` regardless of the outbound setting.

The router now also always advertises `Accept-Encoding: gzip, deflate, br, zstd` to every subgraph, independent of whether outbound compression is enabled.

Closes https://github.com/graphql-hive/router/issues/315

### Fixes

#### Fix: `@oneOf` built-in directive declared with non-spec locations in introspection

The router's introspection response declared `@oneOf` as `on OBJECT | INTERFACE | UNION` instead of the spec-correct `on INPUT_OBJECT`.

Closes https://github.com/graphql-hive/router/issues/1479

## 0.2.6 (2026-09-02)

### Fixes

#### Fix: custom-plugin support for `@policy` decisions

Added support for making `@policy` decisions in custom-plugin `on_graphql_analysis` hooks. 

Plugin `on_graphql_analysis` hooks now run before authorization enforcement, the same way a coprocessor already did, so a plugin can decide `@policy` grants just like a coprocessor can.

## 0.2.5 (2026-09-01)

### Features

#### Custom authorization rules with the `@policy` directive

Adds support for the federation `@policy` directive, letting a coprocessor decide custom
authorization rules the router can't evaluate on its own.

`@policy(policies: [[...]])` takes an OR of AND groups, the same shape as `@requiresScopes`, and is
enforced independently of `@authenticated`/`@requiresScopes` - it stays active even without JWT
configured, and when several directives sit on a field all of them must be satisfied.

The router publishes every policy the operation depends on to
`hive::authorization::required_policies` before the `graphql.analysis` coprocessor stage; the coprocessor decides by
overwriting entries with `true`/`false`. Anything left `null`, or missing from the answer, is
denied and handled like any other unauthorized field, via
`authorization.directives.unauthorized.mode`.


Example coprocessor answer for the `graphql.analysis` stage:

```json
{
  "version": 1,
  "control": "continue",
  "context": {
    "hive::authorization::required_policies": {
      "read_profile": true
    }
  }
}
```

Closes https://github.com/graphql-hive/router/issues/1134

#### Add `hive.router.request_dedupe.joined_total` counter metric

Adds observability for the router's inbound request deduplication (`traffic_shaping.router.dedupe`).

| Metric                                      | Labels                   | Unit        | Description                                                                                     |
| -------------------------------------------- | ------------------------- | ----------- | -------------------------------------------------------------------------------------------------- |
| `hive.router.request_dedupe.joined_total`   | `graphql.operation.type` | `{request}` | Number of inbound requests that joined an already in-flight deduplicated request instead of executing their own |

The counter increments once per client request (HTTP or WebSocket) that was coalesced into an in-flight leader request, labeled by `graphql.operation.type` (`query` or `subscription`, the only operation kinds eligible for inbound dedupe). It stays at zero when router-level dedupe is disabled, or when every request executes independently.

Closes https://github.com/graphql-hive/router/issues/1469

### Fixes

#### Change `from_env` config fallback log lines from `warn` to `info` level

These logs indicate that a config value fell back to its environment variable, its default, or errored on a missing value — none of which are actually warnings.

Using `info` keeps this visible at the default log level without alarming users.

Fixes https://github.com/graphql-hive/router/issues/1470

## 0.2.4 (2026-09-01)

### Fixes

#### Fix graph construction failing for any supergraph where a `@provides` fieldset contains `__typename` (e.g. `@provides(fields: "item { __typename label }")`).

Fixes https://github.com/graphql-hive/router/issues/1455

#### Upgrade `ntex` internal crates to latest

Bumps `ntex-server` to `3.11.2` (and its `ntex-net`/`ntex-rt`/`ntex-error` siblings to matching latest versions), dropping the pins introduced in #1445.

`ntex-server` `3.11.0`/`3.11.1` made graceful signal handling opt-in and defaulted it off, with no way for `ntex::web::HttpServer` to opt back in — a real `SIGTERM` force-dropped in-flight requests and ignored `http.shutdown_timeout` entirely. `3.11.2` restores the previous behavior, so the router no longer needs to hold these crates back at `3.10.4`/`3.14.1`/`3.16.1`.

## 0.2.3 (2026-08-30)

### Features

#### Allow plugins to contribute a partition to the inbound (router-level) request dedupe key

Plugins can now call `add_inbound_dedupe_partition(u64)` to add custom partition to the router's inbound
query/subscription dedupe fingerprint. Requests with different partitions are never deduped
into the same in-flight response.

The method is only exposed on the `on_http_request` and `on_graphql_params` hook payloads, since
those are the only hooks that run before the router computes the fingerprint — calling it from a
later hook would silently have no effect, so it isn't offered there.

```rust
async fn on_graphql_params<'exec>(
    &'exec self,
    payload: OnGraphQLParamsStartHookPayload<'exec>,
) -> OnGraphQLParamsStartHookResult<'exec> {
    let partition = compute_partition_from_identity(&payload);
    payload.add_inbound_dedupe_partition(partition);
    payload.proceed()
}
```

This is useful when the built-in `traffic_shaping.router.dedupe.headers` allowlist is not enough
— for example, partitioning by an authenticated user extracted from a `Cookie` header without
hashing the full cookie data.

Closes https://github.com/graphql-hive/router/issues/1443

#### Add `jwt.forward_claims_to_upstream_extensions.include_claims` to forward only specific JWT claims to subgraphs

Previously, enabling `forward_claims_to_upstream_extensions` always forwarded the entire JWT payload under `extensions.<field_name>`. You can now restrict this to a list of root-level claim keys:

```yaml
jwt:
  forward_claims_to_upstream_extensions:
    enabled: true
    field_name: jwt
    include_claims:
      - sub
      - org_id
```

If `include_claims` is not set, all claims are forwarded as before.

Closes https://github.com/graphql-hive/router/issues/642

### Fixes

#### Emit a request summary log line for requests rejected early by a plugin's `on_http_request` hook (e.g. a malformed project key or missing authorization), not just requests that reach the GraphQL handler.

Previously, a plugin ending the request from `on_http_request` skipped the handler entirely, and the handler was the only place that emitted the summary log line - so no `router::request` line was ever printed for these requests, making them invisible to access logs.

Fixes https://github.com/graphql-hive/router/issues/1448

## 0.2.2 (2026-08-26)

### Fixes

#### Restore graceful HTTP server shutdown after the ntex-server 3.11 upgrade.

ntex-server 3.11 made graceful signal handling opt-in and defaults it to false,
while `ntex::web::HttpServer` exposes no way to opt in. This caused `SIGTERM` to
force-drop workers immediately and bypass the configured `http.shutdown_timeout`.

Hold `ntex-server` at 3.10.4, together with `ntex-net` 3.14.1 and `ntex-rt`
3.16.1, so that `SIGTERM` drains in-flight requests again. All three move
together because ntex-rt 3.17 changed the `Signal` enum in a way 3.10.4 cannot
build against, and ntex-net 3.15 requires that newer ntex-rt.

## 0.2.1 (2026-08-25)

### Features

#### Allow overriding the HTTP server keep-alive timeout

Adds a new `traffic_shaping.router.keep_alive` configuration option (and `ROUTER_HTTP_KEEP_ALIVE` environment variable) to control how long the HTTP server waits for a follow-up request on an idle keep-alive connection before closing it.

This was previously fixed at ntex's 5 second default, with no Hive Router setting to change it. Behind a reverse proxy whose idle timeout is longer than 5 seconds, the router would close the socket first. The proxy then reused a connection the server had already dropped.

```yaml
traffic_shaping:
  router:
    keep_alive: 80s
```

When the router sits behind a reverse proxy, set this above that proxy's idle timeout so the proxy closes first.

#### Allow overriding the HTTP server graceful shutdown timeout

Adds a new `http.shutdown_timeout` configuration option (and `ROUTER_HTTP_SHUTDOWN_TIMEOUT` environment variable) to control how long the HTTP server waits for in-flight requests to complete after receiving `SIGTERM`, before remaining workers are force-dropped.

This was previously fixed at ntex's 30 second default, which is unrelated to `traffic_shaping.router.request_timeout`. A router configured to allow requests longer than 30 seconds would drop those requests mid-flight on every rolling deploy, even when the surrounding platform was willing to wait. The default stays at 30 seconds, so existing behaviour is unchanged.

```yaml
http:
  shutdown_timeout: 90s

traffic_shaping:
  router:
    request_timeout: 85s
```

Set it above `traffic_shaping.router.request_timeout` so the longest request the router accepts can still finish during a drain. In orchestrated environments the platform's own grace period (for example Kubernetes' `terminationGracePeriodSeconds`) must in turn exceed `http.shutdown_timeout`, otherwise the process is killed before the drain completes.

#### Expose read-only router config to the plugin system

Plugins can now access the fully resolved router configuration during `on_plugin_init` via `payload.router_config()`, in addition to their own scoped plugin config.

```rust
fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
    let graphql_path = payload.router_config().graphql_path();
    // use router-wide settings to initialize the plugin...
    payload.initialize_plugin_with_defaults()
}
```

This lets plugins adapt their behavior based on router-wide settings.

Closes https://github.com/graphql-hive/router/issues/1437

### Fixes

#### Upgrade `ntex` dependencies

Bumps `ntex` to 3.12.3 (and its `ntex-*` sibling crates to matching versions) to pick up an upstream fix (ntex-rs/ntex#933, released in ntex 3.10.1) for a dispatcher bug where an idle keep-alive connection's timer was shadowed whenever a request-header read timeout was also configured.

#### Fix authorized fields being nulled out when a sibling fragment rejects a field of the same response key.

Given:

```graphql
union Media = Book | Movie

type Book @requiresScopes(scopes: [["a", "b"]]) {
  title: String
}

type Movie @requiresScopes(scopes: [["c", "d"]]) {
  title: String
}
```

A token granted only `a` + `b` (fully satisfying `Book`, not `Movie`) querying:

**Before:** rejected fields were tracked only by their flattened response-key path
(`media.title`), with no notion of which fragment they came from. `Book.title` and
`Movie.title` collapsed into the same entry, so rejecting `Movie`'s `title` nulled
out `Book`'s too, even though it was correctly authorized on its own.

```graphql
{
  media {
    ... on Book { title }    # a + b - granted
    ... on Movie { title }   # c + d - not granted
  }
}
```

**After:** inline fragments are also tracked as type conditions, so sibling
fragments selecting the same field name are tracked independently:

```graphql
{
  media {
    ... on Book { title }    # kept
    ... on Movie { title }   # rejected
  }
}
```

#### Fix `@requiresScopes`/`@authenticated` on union members being combined into a single

all-or-nothing rule for the whole union, instead of being checked independently per member.

Given:

```graphql
union Media = Book | Movie

type Book @requiresScopes(scopes: [["a", "b"]]) {
  title: String
}

type Movie @requiresScopes(scopes: [["c", "d"]]) {
  title: String
}

type Query {
  media: Media!
}
```

Before this fix, we required the following scopes for each field in the given query:

```graphql
{
  media { # a + b + c +d 
    __typename # a + b + c +d ((inherited from media's gate))
    ... on Book { title } # a + b (but it wasn't reachable because "media" validation gated it with a+b+c+d)
    ... on Movie { title } # c + d (but it wasn't reachable because "media" validation gated it with a+b+c+d)
  }
}
```

And with the fix, now: 

```graphql
{
  media { # none
    __typename # none
    ... on Book { title } # a + b
    ... on Movie { title } # c + d
  }
}
```

#### Fix the router process aborting on supergraph hot-reload when `telemetry.hive.usage_reporting` is enabled.

Retiring a supergraph drops the previous generation's Hive usage-reporting agent.

That agent used to flush on drop via a blocking bridge (`block_in_place`) that is only valid on a multi-threaded `tokio` runtime.
The router runs on ntex's current-thread runtime, so this always panicked, and since the panic happened inside a `Drop` impl, it escalated to a full process abort (`panic in a destructor during cleanup`) instead of just failing the reload.

The agent now uses a non-blocking flush, best-effort operation instead.

Fixes https://github.com/graphql-hive/router/issues/1439

#### `from_env` now supports list/array fields using `,` as the delimiter

A `from_env` placeholder whose `default` is a list is now resolved by splitting the environment
variable's value on `,` into one item per entry, instead of being kept as a single literal string
that would then fail to deserialize (or silently become a one-item list).

```yaml
cors:
  policies:
    - origins:
        from_env: CORS_ALLOWED_ORIGINS
        default:
          - http://localhost:3000
          - http://localhost:4000
```

## 0.2.0 (2026-08-19)

### Breaking Changes

#### Merge the `hive-router-query-planner`, `hive-router-plan-executor`, `hive-router-config`, and `hive-router-internal` crates into the main `hive-router` crate. They are no longer published as separate crates on crates.io.

**If you just run the router (binary or Docker image), or write plugins against the `hive-router` crate: nothing changes for you.** The plugin API (`hive_router::plugins::*`, `RouterPlugin`, hooks, and everything re-exported at the crate root) is unaffected.

**If you depend directly on one of the four merged crates**, you'll need to switch to depending on `hive-router` instead and update your imports:

| Before                                    | After                              |
| ------------------------------------------ | ----------------------------------- |
| `hive-router-query-planner` (Cargo dep)    | `hive-router`                       |
| `hive_router_query_planner::...`           | `hive_router::query_planner::...`   |
| `hive-router-plan-executor` (Cargo dep)    | `hive-router`                       |
| `hive_router_plan_executor::...`           | `hive_router::executor::...`        |
| `hive-router-config` (Cargo dep)           | `hive-router`                       |
| `hive_router_config::...`                  | `hive_router::config::...`          |

`hive-router-internal` has no public replacement — it was never meant for use outside of the router itself, and is now a private module.

The four crates' existing published versions on crates.io are untouched, but they won't receive any further releases.

## 0.1.2 (2026-08-18)

### Features

#### Track per-subgraph call durations on the request summary

The request summary now tracks `subgraph_calls_duration`, a map of subgraph name to the durations of every call made to it during the request. 

This is available to custom plugins via `get_current_summary()`, alongside the existing subgraph tracking fields.

### Fixes

#### Fix JWT audience validation rejecting tokens when `audiences` is not configured.

Previously, any token containing an `aud` claim was rejected with a 403 error even though audience validation is documented to be skipped when `audiences` is left empty.

#### Support `{ from_env: "VAR" }` for any primitive config value

Any primitive field in the router config (strings, numbers, booleans, and the existing "either/or" fields like retry toggles or single-or-multiple lists) can now be set from an environment variable instead of a literal value:

```yaml
http:
  port:
    from_env: PORT
```

If the referenced environment variable is not set, the field falls back to its default (or fails validation as usual for required fields), and a warning is logged once the router's logger has started up.

You may also add an inline fallback can also be given with `default`, which is used instead of the field's own default when the environment variable is unset:

```yaml
http:
  port:
    from_env: PORT
    default: 4000
```

## 0.1.1 (2026-08-16)

### Features

#### Isolate plugin-selected supergraph configuration

Plugin-selected supergraphs no longer inherit graph-bound settings from the router's configured supergraph. Requests, WebSocket connections, persisted-document resolution, subgraph execution, usage reports, and Hive traces now use the options attached to the selected `Supergraph` snapshot.

Persisted-document reloaders and Hive usage agents now use separate background-task groups scoped to the selected supergraph runtime. Cancelling a runtime waits for any active Hive flush and explicitly flushes the remaining report buffer before removing its worker. Router shutdown also waits for these graceful background tasks to finish.

### Migration

Configured supergraphs require no YAML changes. The router continues deriving their graph-bound options from the existing configuration.

Plugins that construct supergraph variants must import `SupergraphOptions`, provide the graph-bound settings each variant needs, and retain the owner while it remains selectable:

```rust
use std::sync::Arc;

use hive_router::plugins::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};

let mut options = SupergraphOptions::default();
options.traffic_shaping.all.forward_operation_name = true;
options.error_masking.redacted_error_message = "Variant error".to_string();
options.hive_target = Some("organization/project/variant".to_string());

let variant = Arc::new(Supergraph::from_sdl(sdl, options)?);
```

Move any existing `QueryPlannerOptions` into `SupergraphOptions::query_planner`. Also copy every graph-specific setting the variant previously inherited from router configuration, including subgraph traffic shaping, URL overrides, headers, override labels, demand control, subscription transports, error masking, persisted documents, and its Hive target. Omitted fields use `SupergraphOptions::default()` and no longer inherit values from the configured supergraph.

### Fixes

#### Add persisted documents support to WebSocket operations

WebSocket `subscribe` payloads can now omit the GraphQL query and provide a persisted document ID through their extensions. The router resolves the document before parsing, validation, and execution.

Persisted-document extraction, ID enforcement, resolution, metrics, and missing-ID logging use the supergraph selected for the WebSocket connection. This prevents an operation from resolving a document from one supergraph's manifest and executing it against another supergraph.

#### Fix `http.route` lable value in metrics

The `http.route` label value in metrics was set to the effective route path, instead of the route template.

In setups with `http.graphql_endpoint` is used, or when persisted documents are used over HTTP paths, this led to high cardinality in metrics.

Thanks [praguevara](https://github.com/praguevara) for contributing.

#### Fix `http.route` lable value in traces

The `http.route` span attribute was set to the effective route path, instead of the route template. 

The [OTEL specification for HTTP spans](https://opentelemetry.io/docs/specs/semconv/http/http-spans/#http-server) describes the `http.router` field as:

> The matched route template for the request. This MUST be low-cardinality and include all static path segments, with dynamic path segments represented with placeholders.

Thanks [praguevara](https://github.com/praguevara) for contributing.

#### Refactor internal `HiveRouterConfig`

`HiveRouterConfig` can now be treated as `'&static` (by calling `.into_static()`). This makes the work with the config struct easier, as it can be used directly without worrying about lifetimes, and without cloning.

#### Run GraphQL parameters hooks for WebSocket operations

WebSocket `subscribe` payloads now run the `on_graphql_params` start hook and its registered end callbacks before parsing, validation, and execution. The start hook receives the synthetic WebSocket operation request and the already-decoded parameters in `OnGraphQLParamsStartHookPayload.graphql_params`.

When a hook ends preparation with an early response, the router sends the response's GraphQL body as a WebSocket `next` message followed by `complete`. HTTP-only response metadata, including its status and headers, cannot be represented by the GraphQL over WebSocket protocol and is not forwarded.

#### Stop cancellation from interrupting an active usage flush

The usage agent now observes cancellation while waiting for the next flush interval instead of checking only after the full interval has elapsed. Cancellation remains pending while an active flush completes, preventing a drained report batch from being lost when its send future is interrupted.

#### Bind graph-specific configuration to `Supergraph`

`Supergraph::from_sdl` and `Supergraph::from_document` now accept `SupergraphOptions` instead of `QueryPlannerOptions`. The immutable options snapshot includes planner, executor, subgraph subscription, persisted-document, error-masking, and Hive target settings.

### Migration

Import `SupergraphOptions` with `Supergraph`:

```rust
use hive_router::plugins::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};
```

Replace the query-planner options argument with a complete supergraph options value:

```diff
-use hive_router::plugins::hooks::on_supergraph_load::Supergraph;
+use hive_router::plugins::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};
 use hive_router::query_planner::planner::QueryPlannerOptions;

 let query_planner = QueryPlannerOptions {
     experimental_abstract_type_folding: true,
 };
-let supergraph = Supergraph::from_sdl(sdl, query_planner)?;
+let supergraph = Supergraph::from_sdl(
+    sdl,
+    SupergraphOptions {
+        query_planner,
+        ..SupergraphOptions::default()
+    },
+)?;
```

Callers that used `Default::default()` can migrate directly:

```rust
use hive_router::plugins::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};

let supergraph = Supergraph::from_sdl(sdl, SupergraphOptions::default())?;
```

## 0.1.0 (2026-08-13)

### Breaking Changes

#### Fix missing demand control metrics names

Previously added metrics names were missing the `hive.router.demand_control.` prefix. This has been fixed in this change. 

Here's a list of the metrics that have been fixed:

- `cost.estimated` -> `hive.router.demand_control.cost.estimated`
- `cost.actual` -> `hive.router.demand_control.cost.actual`
- `cost.delta` -> `hive.router.demand_control.cost.delta`

### Fixes

#### Allow `async fn` in the `on_http_request` plugin hook

`RouterPlugin::on_http_request` now returns `OnHttpRequestHookFuture<'req>` instead of `OnHttpRequestHookResult<'req>` directly, so plugins can `await` inside - for example calling an upstream auth or feature-flag service - before the rest of the request pipeline runs.

The hook still runs on the same worker thread it started on and is never moved across threads, so the returned future does not need to be `Send`.

Update any plugin that overrides `on_http_request` to return a boxed future:

```rust
// Before
fn on_http_request<'req>(
    &self,
    payload: OnHttpRequestHookPayload<'req>,
) -> OnHttpRequestHookResult<'req> {
    self.record_request(&payload);
    payload.proceed()
}

// After
fn on_http_request<'req>(
    &'req self,
    payload: OnHttpRequestHookPayload<'req>,
) -> OnHttpRequestHookFuture<'req> {
    Box::pin(async move {
        self.record_request(&payload);
        payload.proceed()
    })
}
```

If the body reads `self` inside the `async move` block, `&self` needs to become `&'req self` - the future now holds that borrow for its own lifetime `'req`, so the borrow has to be able to live at least that long.

Plugins that don't override `on_http_request` are unaffected.

See `plugin_examples/async_http_fetch` for an example that awaits an upstream HTTP call before proceeding.

## 0.0.89 (2026-08-12)

### Features

#### Multiplex and reuse WebSocket subgraph connections

The router can now multiplex GraphQL operations over shared `graphql-transport-ws` subgraph connections.

Subscriptions with the same subgraph and inbound connection identity reuse one initialized connection instead of opening one WebSocket per operation. Different operations retain independent streams while sharing the physical connection.

Queries and mutations can also reuse a connection opened by a subscription:

```yaml
subscriptions:
  enabled: true
  websocket:
    subgraphs:
      reviews:
        path: /reviews/ws

traffic_shaping:
  all:
    websocket:
      reuse_connections: true
      execute_mode: reuse_existing
```

With this configuration:

1. A subscription initializes the pooled `reviews` connection.
2. Matching subscriptions multiplex over it.
3. Matching queries and mutations use it while it remains initialized.
4. A query or mutation uses HTTP when the connection is missing, expired, or still initializing.

Use WebSocket for every operation by selecting `websocket` mode:

```yaml
traffic_shaping:
  all:
    websocket:
      reuse_connections: true
      execute_mode: websocket
```

The first operation initializes the connection, concurrent operations join that initialization, and later matching operations reuse the initialized connection.

Once an operation selects WebSocket, transport failures and timeouts are returned to the client without retrying over HTTP. This prevents a mutation that may have reached the subgraph from being executed twice.

Idle pooled connections close after the effective `pool_idle_timeout`. Active operations keep the connection open, and dropping one operation cancels only that operation without closing the shared connection.

The router also exposes WebSocket pool telemetry for active connections and operations, initialization success and failure, initialization waiters, reuse lookup hits and misses, and connection closure reasons. These metrics help measure reuse hit rate, multiplexing, connection churn, handshake failures, and per-subgraph pool usage.

### Fixes

#### Add WebSocket connection reuse and execution mode configuration

WebSocket-enabled subgraphs can now configure connection reuse and choose how queries and mutations are transported.

Configure defaults for all subgraphs under `traffic_shaping.all.websocket`:

```yaml
subscriptions:
  enabled: true
  websocket:
    subgraphs:
      reviews:
        path: /reviews/ws

traffic_shaping:
  all:
    pool_idle_timeout: 50s # default
    websocket:
      reuse_connections: true
      execute_mode: reuse_existing
```

`reuse_connections` defaults to `true`:

- `true` multiplexes matching operations over initialized pooled WebSocket connections
- `false` opens a dedicated connection for each WebSocket operation

`execute_mode` defaults to `http` and supports:

- `http`: queries and mutations always use HTTP
- `reuse_existing`: queries and mutations use an initialized matching WebSocket when available, otherwise they immediately use HTTP
- `websocket`: queries and mutations use WebSocket, creating or joining a pooled connection when reuse is enabled

Settings can be overridden per subgraph. Omitted WebSocket fields inherit the global value:

```yaml
traffic_shaping:
  all:
    pool_idle_timeout: 50s # default
    websocket:
      reuse_connections: true
      execute_mode: reuse_existing

  subgraphs:
    payments:
      pool_idle_timeout: 5s
      websocket:
        reuse_connections: false
        execute_mode: websocket
```

In this example, other WebSocket-enabled subgraphs opportunistically reuse initialized connections. `payments` sends each operation over a dedicated WebSocket.

Pooled WebSockets use the effective `pool_idle_timeout`. A per-subgraph value overrides `traffic_shaping.all.pool_idle_timeout` for both HTTP and WebSocket pools. Active WebSocket operations do not expire.

Connection matching uses the inbound headers selected by `traffic_shaping.router.dedupe.headers`, even when router request deduplication is disabled. Include every header that can affect connection-scoped authentication, authorization, cookies, or tenant identity:

```yaml
traffic_shaping:
  router:
    dedupe:
      headers:
        include: [authorization, cookie, x-tenant]
```

#### Improve variable coercion error messages

Variable coercion errors (invalid scalar/enum/object values, missing required fields, non-null violations) reports clear and informative error messages.

This only changes error text - error codes and HTTP status codes are unchanged.

#### Fix doubled `_total` suffix on Prometheus counters

The built-in Prometheus metrics exporter (`/metrics`) generated counter names with a
doubled suffix, e.g. `hive_router_graphql_errors_total_total` instead of
`hive_router_graphql_errors_total`.

Counter names on `/metrics` now end in a single `_total`, matching standard
Prometheus conventions.

OTLP metrics exporter is not affected.

#### Mask internal error details from client responses

Improve router's error handling by masking internal error details from client responses.

Client-caused errors still return their real message, since it only ever reflects the client's own request. Internal errors now always return a generic `"Internal server error"` message and never the underlying error message, which previously leaked details such as subgraph URLs, storage/network errors, and other backend internals. The real error is still logged for debugging purposes.

Error codes are unchanged. HTTP status codes are unchanged, except for GraphQL operation normalization and minification failures, which are now correctly treated as router-side bugs and always return `500` (previously `400`, or `200` based on `Accept` header) instead of being treated as a client mistake.

#### Propagate all multi-instance headers from a single subgraph response

When a subgraph responded with multiple instances of a never-join header (`Set-Cookie` or `WWW-Authenticate`), the router only forwarded one of them to the client and silently dropped the rest.

The fix is to propagate all values of a never-join header as separate header fields end-to-end, rather than just the first value.

Fixes https://github.com/graphql-hive/router/issues/1388

#### Upgrade Laboratory to latest (`v0.2.4`)

Upgrade Laboratory to latest version (`@graphql-hive/laboratory@0.2.4`). This release includes the following changes:

- Schema documentation: browse root types, types and fields, search across the whole type map (including input objects and enum values), and read descriptions, deprecations and argument defaults.
- Builder rows gain an "Open in Docs" context menu entry, and the GraphQL editor hover gains an "Open in Docs" link.

## 0.0.88 (2026-08-10)

### Features

#### Add `apollo_graphos` supergraph source

Adds a new `apollo_graphos` supergraph source that fetches the supergraph schema from Apollo GraphOS's managed federation Uplink, for routers migrating from Apollo Router/Gateway without needing a separate schema-delivery pipeline.

Configure it with `graph_ref` and `key` (or the `APOLLO_GRAPH_REF`/`APOLLO_KEY` environment variables), and optionally `endpoint` (defaults to Apollo's GCP and AWS Uplink endpoints, tried in order), `timeout` and `accept_invalid_certs`.

Closes https://github.com/graphql-hive/router/issues/505

#### Expose log correlation to the plugin system

Plugins can now attach a custom correlation (e.g. a tenant or project ID) to every log line of the current request via `hive_router::set_log_correlation(key, value)`, callable from any hook, alongside the built-in `request_id` and `trace_id`.

Fixes https://github.com/graphql-hive/router/issues/1350

#### Expose the request summary to the plugin system

Plugins can now enrich the request summary log line with custom attributes via `hive_router::set_summary_attribute(key, value)`, callable from any hook (e.g. `on_http_request`, `on_graphql_analysis`).

Fixes https://github.com/graphql-hive/router/issues/1368

#### Expose the summary message to the plugin system

Plugins can now override the request summary log line's message via `hive_router::set_summary_message(message)`, callable from any hook.

Fixes https://github.com/graphql-hive/router/issues/1378

### Fixes

#### Report `persistedDocumentHash` in usage reports

Usage reports now include the resolved persisted document id, so Hive Console can match
requests to app deployments and populate their "Last used" data. Previously the router
resolved the document id but always omitted it from the usage report.

Closes https://github.com/graphql-hive/router/issues/1343

## 0.0.87 (2026-08-05)

### Features

#### Attach the correlation request-id to the root HTTP server span

The root `http.server` OpenTelemetry span now carries a `router.request_id` attribute, set to the same request-id used for log correlation (either the incoming correlation header, e.g. `x-request-id`, or an auto-generated one). This makes it possible to join a trace directly to its logs without cross-referencing trace IDs.

Fixes https://github.com/graphql-hive/router/pull/1353

#### Add `jwt.scopes_claim`

Adds a new `jwt.scopes_claim` configuration option that lets you specify which JWT claim the `@requiresScopes` directive should read authorization data from, instead of the hardcoded `scope`/`scopes` claim.

This is useful for identity providers that grant authorization data under a different claim name — for example, Microsoft Entra ID, which issues app roles under a `roles` claim rather than `scope`. Setting `jwt.scopes_claim: roles` allows `@requiresScopes` to authorize requests using Entra app roles without requiring any changes to how the claim is issued.

#### Add `limits.max_request_header_size`

Adds a new `limits.max_request_header_size` configuration option (default: `64KiB`) that rejects requests whose HTTP headers exceed the configured size with `431 Request Header Fields Too Large`, before the request is processed.

Since the router propagates client headers (cookies, JWTs) to subgraphs, requests with oversized headers would previously be forwarded and rejected by the subgraph server's own header limit (e.g. Tomcat's 8KB default), surfacing as a confusing subgraph error. With this limit, such requests are rejected at the router with a clear error.

### Fixes

#### Expose request correlation IDs to plugins and middlewares

Request/trace correlation IDs are now extracted and scoped by a dedicated middleware that wraps the entire request pipeline, instead of only inside the GraphQL handler. 

This means plugins, the coprocessor runtime, and any other middleware can now log with the same `request_id`/`trace_id` as the rest of the request.

Fixes https://github.com/graphql-hive/router/issues/1351

#### Register the state the subscription callback handler extracts

The subscription callback handler could not serve a single request: every call failed the `ntex` `State` extractor with `App state is not configured, to configure use App::state()`, returning a 500 to the subgraph. Because callbacks are how the subgraph delivers events back to the router, any subscription using the callback transport silently stopped producing messages.

`handle_callback` extracts two pieces of state:

```rust
callback_subscriptions: web::types::State<CallbackSubscriptionsMap>,
telemetry_context:      web::types::State<std::sync::Arc<TelemetryContext>>,
```

Neither listener registered a matching pair:

- the **dedicated** callback server (`subscriptions.callback.listen` set) registered the map, but passed `telemetry.context` — a bare `TelemetryContext`, since `Telemetry::context` is not an `Arc` — where the handler asks for `State<Arc<TelemetryContext>>`;
- the **main** server (no `listen`, callback mounted on the main app) registered `Arc<TelemetryContext>` via `shared_state.telemetry_context`, but never registered `CallbackSubscriptionsMap` at all.

`State<T>` is generic, so both mismatches compile; they only fail when the extractor runs. That makes the callback protocol broken in **both** configurations, with no config-level workaround.

The dedicated server now takes its telemetry context from `shared_state.telemetry_context`, the same `Arc` the main server already registers, and the main server gains the missing map.

The e2e suite does not catch this: `TestRouter` builds its own `ntex` `App` rather than reusing the one `run_router` assembles, and its copy happens to register both states correctly — it reads the telemetry context from `shared_state` (already an `Arc`) and registers `callback_subscriptions` on the main app. `listen_on_different_port` therefore passes against a build whose callback endpoint 500s on every request.

#### Accept multipart streaming types with boundary parameters

Hive Router now accepts `boundary` parameters on `multipart/mixed` values in the `Accept` header. This prevents Apollo Client's default Accept header from returning `415 Unsupported Media Type` while leaving response boundary selection to the router.

#### Seed the embedded Hive Laboratory from the router config

Adds optional keys under `laboratory`: `operations`, named operations that each open in a pre-filled tab, and `collections`, named groups of operations shown in the Laboratory's sidebar. Each operation may carry `variables`, `headers` and `extensions` as native YAML maps.

Seeded values are embedded in the served page and visible via "view source", so they must not contain secrets. Seeded operations and collections are refreshed from config on every reload; work a user creates themselves is preserved.

#### Upgrade to latest laboratory

Upgrades the embedded [@graphql-hive/laboratory](https://github.com/graphql-hive/console/releases/tag/%40graphql-hive%2Flaboratory%400.2.3) from 0.2.0 to 0.2.3.

**Added**

-   Copy as cURL in the operation toolbar.
-   A reload-schema button in the builder, which introspects over the network even when a schema was
    supplied by the host, and spins while the request is in flight. It replaces the previous
    "restore default endpoint" button; `restoreDefaultEndpoint` remains available on the API.
-   `introspection.pollSchema` setting to turn off the 5 second introspection poll and refresh the
    schema only on demand.
-   `enableFullScreen` prop (default `true`) so hosts that already fill the viewport can hide the
    full screen control.
-   The Query Plan tab is now always shown, with an empty state explaining that plans appear when
    the gateway returns `extensions.queryPlan`.

**Fixed**

-   The builder no longer collapses expanded fields while introspection is polling. An unchanged
    schema previously produced a new `GraphQLSchema` on every poll, resetting expansion to the depth
    of the current document.
-   Editor hovers now appear on mouse over, so validation messages and schema documentation are
    readable.
-   Monaco's folding chevrons render as icons instead of empty squares. Font faces are now
    registered on the document, where browsers resolve them, rather than inside the shadow root
    where they are ignored.
-   Response size is shown in real units instead of always reading `0KB`, and is measured in UTF-8
    bytes.
-   Tooltips attached with `asChild` now appear. `Button`, `TooltipTrigger` and `AlertDialogTrigger`
    did not forward refs, leaving the tooltip without an element to anchor to.
-   The builder's tree/list toggle is controlled, cannot be deselected into an empty state, and is
    disabled with an explanation until a search is active.
-   The Query Plan panel no longer throws while rendering when a response body is not JSON.
-   monaco-graphql is initialized once and updated in place, so variables validation registers
    regardless of which editor mounts first and survives an endpoint change.
-   Removed invalid nested buttons in builder and collection rows, which also makes the collection
    edit and delete actions keyboard reachable.
-   The query plan visualization no longer updates state during render.
-   The builder no longer resets its view when toggling settings, by hardening the merge code.

## 0.0.86 (2026-07-28)

### Fixes

#### Regular queries no longer count toward `max_long_lived_clients`

The long-lived client limit (`traffic_shaping.router.max_long_lived_clients`) classified requests from the `Accept` header alone, so clients that advertise streaming support on every operation (e.g. urql sends `..., text/event-stream, multipart/mixed`) had all of their queries and mutations counted against — and, past the limit, rejected by — the limit.

Long-lived clients are now counted where they actually become known:

- **WebSocket connections** are still reserved at upgrade time.
- **HTTP subscriptions** reserve a slot once the parsed operation is known to be a subscription — still before any planning/execution work — and release it when the client stream ends.

Regular queries and mutations never count toward the limit, regardless of their `Accept` header, matching the documented behavior. Over-limit rejections keep the same response (`503`, `Retry-After: 5`, `Too many long-lived clients`) and now happen inside the request span, so they are visible to tracing.

#### Replaced logging request-id generator

Version `0.0.85` introduced new logging runtime that uses `Sonyflake` crate to generate request-id in requests that doesn't have it passed via HTTP headers. 

The `Sonyflake` runtime can fail on some OS configurations. 

This change replaces the `Sonyflake` runtime with `uuid` generator, that's more fail-safe.

## 0.0.85 (2026-07-26)

### Features

#### Health and readiness now pass through the plugin `on_http_request` chain and its `on_end` callbacks

This is required because readiness in plugin-only mode must allow the plugin to select a supergraph for that specific readiness request.

Coprocessors still do not run for health or readiness.

### Fixes

#### Drop `with_schema` from the `on_graphql_validation` plugin hook

Remove `OnGraphQLValidationStartHookPayload::with_schema`. Replacing only the validation schema was unsafe because parsing, introspection, normalization, planning, demand control, execution, coprocessors, and schema-aware caches continued using the request's original supergraph.

Plugins that need a request-specific schema should construct and retain an `Arc<Supergraph>`, then select it in `on_http_request`:

```rust
fn on_http_request<'req>(
    &'req self,
    payload: OnHttpRequestHookPayload<'req>,
) -> OnHttpRequestHookResult<'req> {
    payload.set_supergraph(self.supergraph_for_request(&payload));
    payload.proceed()
}
```

Build each variant with `Supergraph::from_sdl` or `Supergraph::from_document` outside the request hot path and reuse the same `Arc<Supergraph>`. The router snapshots the selected supergraph and applies it to the complete request pipeline.

See `plugin_examples/replace_schema` for overriding a configured default and `plugin_examples/feature_flags` for plugin-only supergraph selection.

#### Logger improvements and access logs

Reworked the router's logging for lower overhead and clearer output.

- **Access logs:** at the default `info` level the router now emits a single per-request summary (`router::request` target) with operation, subgraph, error, status, payload size, and duration fields.
- **Correlation:** every log line carries `request_id` (from the `log.correlation.id_header`, default `x-request-id`, or generated when absent) and `trace_id` (from the W3C `traceparent` context when `log.correlation.trace_propagation` is enabled).
- **Explicit targets:** all logs use `router::*` targets, so `log.filter` (or `LOG_FILTER`) can raise or mute individual subsystems. To disable access logs entirely, set `LOG_FILTER=router::request=off`.
- **Internal crates:** logs from dependencies like `ntex` and `hyper` are now suppressed unless `log.log_internals` (or `LOG_INTERNALS`) is enabled.
- **Structured output:** flat JSON/text with no nested fields, formatted directly into buffers.

**Breaking changes:**

- The `trace` log level is no longer available in release builds.
- The `pretty-tree` and `pretty-compact` log formats were removed; only `text` and `json` remain.

#### Rename `on_supergraph_load` end hook payload `new_supergraph_data` field to `new_supergraph`

Bringing consistency across the new supergraph snapshotting practice.

```diff
fn on_supergraph_reload<'a>(
    &'a self,
    payload: OnSupergraphLoadStartHookPayload,
) -> OnSupergraphLoadStartHookResult<'a> {
    payload.on_end(|payload| {
-       let supergraph = payload.new_supergraph_data;
+       let supergraph = payload.new_supergraph;
        println!("{}", supergraph.public_schema.sdl);
        payload.proceed()
    })
}
```

#### Select a supergraph in the `on_http_request` plugin hook

Add `OnHttpRequestHookPayload::set_supergraph`, allowing a plugin to select a stable `Arc<Supergraph>` for an HTTP request or WebSocket upgrade. The selected supergraph is used consistently for validation, introspection, normalization, planning, demand control, execution, coprocessors, usage reporting, and request deduplication.

`Supergraph` contains schema-derived state only and can be built with `Supergraph::from_sdl` or `Supergraph::from_document`. Router-specific state, including subgraph executors and schema-aware caches, remains owned by the router. The router builds configured runtimes eagerly and plugin-selected runtimes lazily, reusing them through a bounded FIFO cache.

Plugins own the lifetime of their supergraphs. Dropping the last `Arc<Supergraph>` retires that supergraph: ordinary in-flight requests finish from their snapshots, active subscriptions close with the schema-reload error, and the router removes any cached plugin runtime in the background. Runtime eviction (when the internal bounded FIFO cache of supergraph runtimes evicts) does not retire a supergraph - if reused later, the router will rebuild the internal supergraph runtime.

See `plugin_examples/replace_schema` for overriding a configured default and `plugin_examples/feature_flags` for plugin-only supergraph selection.

#### Support custom GraphQL root type names

Hive Router now reads `query`, `mutation`, and `subscription` root type names from the schema instead of assuming they are named `Query`, `Mutation`, and `Subscription`.

#### Subgraph Error Masking

Mask subgraph errors before they reach clients, preventing internal details from leaking.

Masking is **enabled by default**: subgraph error messages are replaced with `"Unexpected error"`. It runs last in the pipeline, so metrics, tracing, and logging still see the original error.

Configure it under `error_masking`:

```yaml
error_masking:
  enabled: true # enabled by default 
  redacted_error_message: "Unexpected error"
  all: # default config, unless you override it with subgraph-specific 
    enabled: true
    extensions:
      mode: allow # allow | deny
      keys:
        - code
  subgraphs:
    products:
      enabled: false
```

- `error_message` toggles message redaction; `extensions` redacts extension keys via an `allow`/`deny` list.
- `subgraphs.<name>` overrides `all` per subgraph, inheriting any field it doesn't set.
- Set `DISABLE_SUBGRAPH_ERROR_MASKING=true` to disable message masking without editing the config.

[Documentation](http://the-guild.dev/graphql/hive/docs/router/security/error-masking)

Fixes https://github.com/graphql-hive/router/issues/1194

#### Add `supergraph.source: plugin` for deployments where plugins are the only source of supergraphs

This source creates no loader and has no configured fallback. Readiness, GraphQL requests, and WebSocket upgrades return service unavailable until the request's plugin selects a usable supergraph.

HTTP readiness checks invoke plugin's `on_http_request`, in order for the readiness check to pass - a supergraph must be selected even during that readiness request.

See `plugin_examples/feature_flags` for `supergraph.source: plugin` with all variants selected by the plugin.

#### Upgrade to latest laboratory

[@graphql-hive/laboratory@0.2.0](https://github.com/graphql-hive/console/releases/tag/%40graphql-hive%2Flaboratory%400.2.0)

Remove the request retry setting from the laboratory.

Retries are the wrong primitive for an interactive GraphQL IDE (the
user re-runs operations, and schema introspection already polls), and the underlying HTTP executor
retried on any GraphQL errors response while dropping request headers on the retry, so retries
went out unauthenticated. Existing persisted retry values are ignored automatically.

## 0.0.84 (2026-07-20)

### Fixes

#### Add an `on_graphql_analysis` plugin hook with safe operation filtering

Plugin authors can now inspect and filter operation fields after normalization and immediately before query planning. Fields can be kept or nulled with a GraphQL error while the router consistently updates the operation and response projection plan, making the hook suitable for authorization, rate limiting, progressive overrides, and similar policies.

#### Improve GraphQL operation validation

- **Faster validation (2-3x):** rules now share a single `OperationVisitor` pass over the operation document instead of each rule visiting it independently.
- **New `UniqueInputFieldNames` rule:** input object fields are now kept as a list rather than a map, so duplicate fields are no longer silently deduplicated before validation. A query like `{ field(input: { value: 1, value: 2 }) }` is now correctly rejected.
- **Fixed `VariablesInAllowedPosition`:** now accounts for default values on variables, field arguments, and input object fields. Nullable variables used in a non-null argument that defines a default are no longer incorrectly rejected.

## 0.0.83 (2026-07-13)

### Fixes

- Bump version - no changes

## 0.0.82 (2026-07-13)

### Features

#### Add OpenTelemetry metrics for GraphQL subscriptions

Add end-to-end observability into subscription activity between clients, the router, and subgraphs.

### Live state

| Metric                                            | Labels                                    | Unit             | Description                                                 |
| ------------------------------------------------- | ----------------------------------------- | ---------------- | ----------------------------------------------------------- |
| `hive.router.subscriptions.clients.active`        | `subscription.transport`                  | `{subscription}` | Active subscription operations from clients to the router   |
| `hive.router.subscriptions.clients.connections`   | `subscription.transport`                  | `{connection}`   | Active client transport connections carrying subscriptions  |
| `hive.router.subscriptions.subgraphs.active`      | `subgraph.name`                           | `{subscription}` | Active subscription operations from the router to subgraphs |
| `hive.router.subscriptions.subgraphs.connections` | `subgraph.name`, `subscription.transport` | `{connection}`   | Active transport connections from the router to subgraphs   |

Operations and connections are measured separately because one connection can carry multiple operations, while subscription deduplication can fan one subgraph operation out to multiple clients.

### Lifecycle

| Metric                                              | Labels                                              | Unit             | Description                    |
| --------------------------------------------------- | --------------------------------------------------- | ---------------- | ------------------------------ |
| `hive.router.subscriptions.clients.started_total`   | `subscription.transport`                            | `{subscription}` | Client subscriptions started   |
| `hive.router.subscriptions.clients.ended_total`     | `subscription.transport`, `subscription.end_reason` | `{subscription}` | Client subscriptions ended     |
| `hive.router.subscriptions.subgraphs.started_total` | `subgraph.name`                                     | `{subscription}` | Subgraph subscriptions started |
| `hive.router.subscriptions.subgraphs.ended_total`   | `subgraph.name`                                     | `{subscription}` | Subgraph subscriptions ended   |

Every recorded start has exactly one matching end. Client end reasons are `completed` when the source finishes normally, `error` when an error is delivered to the client, and `client_disconnected` when the client disconnects, unsubscribes, or the router otherwise drops the stream.

The counters expose subscription churn and remain meaningful across router restarts. Comparing start and end rates can reveal mass disconnects or reconnect loops even when the active subscription count appears stable.

### Message delivery

| Metric                                                       | Labels                   | Unit        | Description                                                                |
| ------------------------------------------------------------ | ------------------------ | ----------- | -------------------------------------------------------------------------- |
| `hive.router.subscriptions.clients.sent_messages_total`      | `subscription.transport` | `{message}` | Messages successfully sent to client subscribers                           |
| `hive.router.subscriptions.clients.lagged_messages_total`    | `subscription.transport` | `{message}` | Messages skipped for lagging clients on broadcast fan-out                  |
| `hive.router.subscriptions.subgraphs.dropped_messages_total` | `subscription.transport` | `{message}` | Subgraph messages dropped because an internal subscription buffer was full |

Lagged and dropped counters increase by the number of messages skipped without terminating the subscription. `sent_messages_total / (sent_messages_total + lagged_messages_total)` provides the client delivery ratio for each transport.

`subscription.transport` can be `websocket`, `http_multipart`, `http_sse`, or `http_callback`. Units such as `{subscription}`, `{connection}`, and `{message}` are UCUM annotations that identify what each instrument counts.

### Fixes

#### Drop messages instead of completing subscriptions in the HTTP callback transport

When an HTTP callback subscription's internal buffer is full, acknowledge the callback and drop only that message instead of returning a 503 response and terminating the subscription. This aligns HTTP callback behavior with the other streaming transports and lets slow consumers recover without reconnecting.

#### Log lagged and dropped subscription messages at `debug` level

Reduce expected slow-consumer noise by changing logs for lagged client messages and messages dropped from full subscription buffers from `warn` to `debug`. These events no longer imply subscription termination and can be monitored through the subscription metrics.

#### Subgraph network/HTTP errors propagation

Improves how the router reacts to failed or malformed subgraph HTTP responses. Instead of silently ignoring the HTTP status and content-type, the router now emits a GraphQL error for the failing fetch. The affected field is set to `null` and partial results from other subgraphs are preserved.

| Subgraph response | Router behavior |
| --- | --- |
| `2xx`, valid content-type, valid GraphQL body | passed through unchanged |
| `2xx`, valid content-type, valid JSON but no `data`/`errors` | `SUBREQUEST_MALFORMED_RESPONSE` |
| `2xx`, valid content-type, body is not valid JSON | `SUBREQUEST_MALFORMED_RESPONSE` |
| `2xx`, missing or non-JSON content-type (e.g. `text/html`) | `SUBREQUEST_MALFORMED_RESPONSE` |
| Non-2xx status | `SUBREQUEST_HTTP_ERROR` (with `extensions.http.status`) |
| Transport/connection failure (no HTTP response) | `SUBREQUEST_HTTP_ERROR` |

Fixes [#1229](https://github.com/graphql-hive/router/issues/1229)

## 0.0.81 (2026-07-07)

### Fixes

- Bump version - no changes

## 0.0.80 (2026-07-07)

### Features

#### Allow to bypass persisted document ID requirement

Add `hive::persisted_documents::skip_enforcement` request context flag. When set to `true`, the router skips the persisted document ID requirement. This allows requests with a full operation string to pass through even when `persisted_documents.require_id` is enabled.

The flag is writable from `OnHttpRequest` and `OnGraphqlParams` plugin hooks, and from the `router.request` coprocessor stage.

`persisted_documents.require_id` now accepts an expression in addition to a static boolean. The expression is evaluated per-request and supports request context (`.request.headers`, `.request.method`, `.request.url`) and the `env()` function for environment variables. When the expression returns `true`, the document ID requirement is enforced, when `false`, it is skipped for that request.

Example:

```yaml
persisted_documents:
  require_id:
    expression: |
      is_null(env("BYPASS_SECRET")) || .request.headers."x-bypass-require-id" != env("BYPASS_SECRET")
```

### Fixes

#### Query Planning performance improvements

Removed unused per-path edge tracking and switched to references instead of owned values - no cloning of selection items.

## 0.0.79 (2026-07-06)

### Fixes

#### Debug log message when subscription buffer consumer drops before producer stops

"Consumer for subgraph {} at {} dropped the receiver" was logged at `error` level, but it fires on the normal teardown path: once all clients unsubscribe/disconnect from a subscription, the broadcast channel closes, the pump task stops draining, and the mpsc receiver drops. This is expected cleanup, not a failure, so users were seeing noisy error logs for routine subscribe/unsubscribe churn.

Changed to `debug` level with a clearer message explaining it's expected shutdown of the upstream drain, not an actual error.

#### Fix stack overflow on cyclic fragment spreads with sibling fields or directives

A self-referential fragment that also selects a sibling field (`fragment A on Query { x ...A }`) or puts a directive on the cycling spread (`...A @include(if: $c)`) caused unbounded recursion during fragment inlining in normalization, overflowing the stack and crashing the process.

#### Fixed false circular dependency detection in case of `@requires`

We fixed a query planner bug that could make some valid federated queries fail.

The issue happened when planning fields with nested `@requires` data. The planner compared required selection sets using only the top-level field, ignoring the rest of the selection set. For example, `foo { bar }` and `foo { baz { qux } }` could both be treated as overlapping `foo`.

This could make the planner drop a valid way to fetch the required data too early.

## 0.0.78 (2026-07-02)

### Fixes

#### Restrict indirect path finding to valid subgraphs

Fix an issue where query planning could appear stuck on some complex federated schemas due to excessive indirect path exploration.

Indirect path exploration happens when the planner cannot resolve a field directly in the current subgraph and starts searching for a route through other subgraphs that could satisfy the field and its requirements.

Indirect field lookup is now limited to subgraphs that can actually resolve the requested field, reducing unnecessary work and preventing planning stalls.

## 0.0.77 (2026-07-01)

### Fixes

#### Better detection of mutations in query-planner

When a mutation is encountered in an operation (e.g. `mutation { ... }`), the query planner needs to use `Sequence` instead of `Parallel` to ensure the mutation is executed in the correct order.

Previuosly, Hive Router was checking if `type Mutation` was used in the root step to determine if a mutation was present.

This change uses the actual incoming operation type (`mutation { ... }`) to determine if a mutation is present in a specific plan.

#### Fix root type re-entry

When a field re-exposes a root type from a nested position (e.g. a mutation field
returning a type with a `query: Query` field), the query planner could not resolve
selections that live in a different subgraph, and the executor merged whatever it
did fetch at the response root instead of the nested path — so those fields
resolved to `null`, or failed to resolve fully. 

Fixes [#1164](https://github.com/graphql-hive/router/issues/1164)

## 0.0.76 (2026-06-30)

### Fixes

- Upgrade `ntex` to latest and pin versions

## 0.0.75 (2026-06-30)

### Features

#### Propagate subgraph `extensions` to the client response

Subgraph GraphQL responses can carry an `extensions` object that can now be forwarded to the final client response, controlled by config.

Extension keys set by the router or plugins take precedence over subgraph-propagated values at all times.

`first`/`last` ordering matches processing order, which is deterministic for sequential plan nodes and non-deterministic for parallel fetches (same behaviour as response header propagation).

### Configuration

```yaml
response_extensions:
  propagate:
    algorithm: last # first | last | append. default: last
    allow: # optional key whitelist. omit to allow all keys
      - foo
      - bar
```

`algorithm` controls how the same key is merged when multiple subgraphs return it:

- `first` - keep the first subgraph's value, ignore later ones.
- `last` - overwrite with the last subgraph's value (default).
- `append` - collect every value into an array, always an array even for a single value.

`allow` is an optional whitelist of top-level extension keys. When omitted, all keys propagate.

The key `queryPlan` is always blocked regardless of config.

### Examples

Two subgraphs both return `extensions.foo`:

```
subgraph a: { "extensions": { "foo": { "some": ["array"] } } }
subgraph b: { "extensions": { "foo": { "some": "object" } } }
```

With `algorithm: first`:

```json
{ "extensions": { "foo": { "some": ["array"] } } }
```

With `algorithm: last`:

```json
{ "extensions": { "foo": { "some": "object" } } }
```

With `algorithm: append`:

```json
{ "extensions": { "foo": [{ "some": ["array"] }, { "some": "object" }] } }
```

### Fixes

#### Prevent @requires creating a circular dependency across subgraphs

The Query Planner could hit a timeout when a field with `@requires` needed to move to another subgraph, and the move required the same fields.

#### Fix: Traverse fragments linearly during cycle validation and inlining

GraphQL fragments can spread other fragments, e.g. `fragment A on T { ...B }`. When fragments form a long acyclic chain (A spreads B, B spreads C, and so on for thousands of links), we walked that chain with plain recursion. 

This change prevents the stack from being filled in such cases.

## 0.0.74 (2026-06-25)

### Fixes

- Fix env vars passed to persisted_documents

## 0.0.73 (2026-06-24)

### Fixes

#### Correctly process variables in introspection execution

Introspection resolution only handled inline literal arguments, so arguments
passed as variables (e.g. `__type(name: $name)` or `includeDeprecated: $flag`)
were ignored and resolved to their defaults.

The introspection context now carries the request variables.

Fixes [#1185](https://github.com/graphql-hive/router/issues/1185)

#### Fix shared response keys leaking across disjoint fragments

When several fragments on different types selected the same response key with different sub-selections (e.g. `... on Article { meta { title } }` vs `... on Video { meta { wordCount } }`), the response projection merged their child selections together instead of keeping them per type.

As a result, a sub-field selected for one type could leak into the projection of another. 

When that leaked field was Non-Null and absent from the actual type's data, null propagation bubbled up and collapsed the whole response to `data: null`.

Fixes [#1166](https://github.com/graphql-hive/router/pull/1166)

#### Fix missing `__typename` with `@requires` re-entry

Resolving a field with `@requires` makes the planner re-enter the entity's subgraph through `_entities`, using a representation built from the entity's data. That representation must carry the entity's `__typename`, since `_entities` routes on it.

The fetch that produces the entity now always selects its `__typename`, so the re-entry representation is complete.

Fixes [#1070](https://github.com/graphql-hive/router/issues/1070)

#### Improve error handling when body limit reached

When rejecting a request whose `Content-Length` exceeds `max_request_body_size`, the router now drains a small bounded part of the request body before responding.

This lets the connection close cleanly so the client reliably receives the `413 Payload Too Large` response instead of a connection-reset/transport error.

#### Restrictive `Cache-Control` header merging

`Cache-Control` headers from all subgraph responses are now merged using the most conservative directive before being forwarded to the client. No configuration required.

### Merge algorithm

Given N subgraph responses:

1. Any `no-store`, `no-cache`, or `private` directive short-circuits the result to `no-store, no-cache`.
2. Otherwise `max-age` is the minimum of all present values (missing values are ignored).
3. `public` only when every subgraph is `public`.
4. `must-revalidate` if any subgraph sets it.

`no-store, no-cache, must-revalidate` is forced regardless of subgraph headers when:

- Any subgraph executor error (network failure, bad status, etc.)
- Any GraphQL-level error in a subgraph response (`errors` array non-empty)
- The operation is a mutation

The `Cache-Control` header is removed entirely when no subgraph sends a valid one.

### Configuration

Enable merging by propagating `Cache-Control` through header rules:

```yaml
headers:
  all:
    response:
      - propagate:
          named: cache-control
          algorithm: append
          # default emitted unless a subgraph provides one
          default: "public, max-age=180"
```

Subgraph-level `insert` or `remove` rules let you pin or drop a specific subgraph's contribution before the merge runs:

```yaml
headers:
  subgraphs:
    pricing:
      response:
        - insert:
            name: cache-control
            value: "no-cache"
```

Configuring `propagate: named: cache-control` without the merge enabled is rejected at compile time. If no `Cache-Control` propagation is configured, merging is inactive.

## 0.0.72 (2026-06-19)

### Fixes

#### Make the subscription subgraph executor buffer capacity configurable

When a subscription is established, the router reads events from the subgraph (over HTTP streaming or WebSocket) and runs each one through entity resolution before fanning it out to listeners. A per-subscription buffer sits between the subgraph and that processing pipeline so the subgraph is never throttled when the router falls behind. When the buffer is full, the newest incoming event is dropped (and logged) instead of slowing down or tearing down the connection to the subgraph.

The size of this buffer is now configurable via `subscriptions.subgraph_buffer_capacity`. A larger capacity gives the router more headroom to absorb bursts at the cost of memory and potentially staler events under sustained backpressure; a smaller capacity keeps memory minimal and drops eagerly. It defaults to `1024`, favoring high throughput.

```yaml
subscriptions:
  enabled: true
  subgraph_buffer_capacity: 1024 # default
```

#### Decouple HTTP streaming subscriptions from downstream backpressure

When a subscription's events flow through the router, each event is run through entity resolution (fetching the related data from other subgraphs) before being delivered to the client. If that resolution is slow, or the client is slow to consume, the router would previously stop reading from the subscribing subgraph until it caught up. That stall propagates back over the connection and effectively throttles the subgraph's emitter.

HTTP streaming subscriptions (multipart and SSE) now buffer incoming events and drain them from the subgraph at full speed, independent of how fast the router can process them. If the router cannot keep up, the newest incoming event is dropped (and logged) instead of slowing the subgraph.

The subscription stays alive and the subgraph keeps emitting unaffected.

#### Keep WebSocket subgraph subscriptions alive under backpressure

Each subscription event the router receives is run through entity resolution (fetching related data from other subgraphs) before reaching the client. When that resolution has higher latency than the rate at which the subgraph emits events, the router falls behind and backpressure builds up.

The WebSocket subgraph executor now drops individual messages it cannot keep up with instead of tearing down the subscription, keeping the underlying connection to the subgraph open. The dropped messages are logged, and the subgraph continues emitting without being throttled by the router's processing speed.

## 0.0.71 (2026-06-18)

### Fixes

#### Fix null propagation in non-null fields

This change fixes the null propagation logic in non-null fields to match the spec.

From the GraphQL spec:

> Since Non-Null response positions cannot be null, execution errors are propagated to be handled by the parent response position. If the parent response position may be null then it resolves to null, otherwise if it is a Non-Null type, the execution error is further propagated to its parent response position.
> If a List type wraps a Non-Null type, and one of the response position elements of that list resolves to null, then the entire list response position must resolve to null. If the List type is also wrapped in a Non-Null, the execution error continues to propagate upwards.
> If every response position from the root of the request to the source of the execution error has a Non-Null type, then the "data" entry in the execution result should be null.

See [Handling Execution Errors](https://spec.graphql.org/September2025/#sec-Handling-Execution-Errors).

Fixes https://github.com/graphql-hive/router/issues/1154

Fixes https://github.com/graphql-hive/router/issues/1110

#### Log subgraph subscription failures at error level

Subgraph subscription failures (WebSocket handshake, HTTP-callback connect, SSE stream, etc.) are now logged at `error` level via the central `plan.rs` handler, matching how non-subscription subgraph errors are already logged. Previously these failures only reached the client; the router itself logged nothing above `debug`.

#### Improve handling of unions

The query planner improves handling of union types whose members vary between subgraphs. Previously, the planner always computed an intersection of union members, ignoring subgraph-specific members.

Fixes [#1098](https://github.com/graphql-hive/router/issues/1098)

#### Mark failed subgraph HTTP requests as errors on their trace span

When an outgoing subgraph HTTP request failed at the transport level (connection error, timeout, body read failure, etc.), the `http.client` span was left with an unset `otel.status_code`, so the failure was not surfaced as an error in traces (e.g. Datadog). The error was only recorded in metrics. The span is now marked with `otel.status_code = "Error"` and the corresponding `error.type` on the failure path, matching the existing metrics behaviour.

## 0.0.70 (2026-06-17)

### Features

#### Add an experimental query planner option, `experimental_abstract_type_folding`

```yaml
query_planner:
    experimental_abstract_type_folding: true # false by default
```

Folds matching concrete object-type fragments in subgraph calls, into a shared interface fragment even when that interface is not the field's declared return type.

It's an opt-in addition to [`011be5b`](https://github.com/graphql-hive/router/commit/011be5bdbfb00bf1e415eb7a50e6be91f565ef05).

```diff
## queries `product-service` subgraph
query {
  products {
-    ... on Book  { id title }
-    ... on Movie { id title }
+    ... on Media { id title }
  }
}
```

The `products` field returns `Product` interface, but one object-type member of this interface called `Album` is not present in the query, therefore `... on Product {...}` is not possible to use (default behavior). With the feature flag enabled, both fragments are folded into `... on Media { ... }`, because `Book` and `Movie` are the only members of the `Media` interface in the `product-service` subgraph.

### Fixes

#### Fix Router's HTTP layer timeout

Hive Router has it's own timeout that's being enforced, but `ntex`'s one was still effective and uses the default settings.  

Instead of fully disabling the low-level timeout, this PR changes the Router implementation to configure `ntex` timeout to `router_timeout+1` so the safe guard is still in place.

#### Fix response header propagation on error paths

Response header rules now run consistently for successful responses, partial GraphQL error responses, deduped requests, and execution failures.

#### Avoid indirect lookup for directly resolved leaf fields

The planner now skips indirect path lookup when a leaf field already has a valid direct path.

## 0.0.69 (2026-06-16)

### Fixes

#### Fix union list FieldMove creation

In some cases union list was treated as single union field in graph.

## 0.0.68 (2026-06-15)

### Features

#### Add at-least-once sampling for Usage Reporting

Hive Router now supports at-least-once sampling for Usage Reporting.

This feature is useful when you want to keep a low sampling rate, but still make sure all operations are visible in Hive at least once.

The first request for each unique key is always reported. Later requests for the same key follow the configured sampling `rate`.

Example configuration:

```yaml
telemetry:
  hive:
    usage_reporting:
      enabled: true
      sampling:
        rate: "10%" # 10% of operations will be reported
        at_least_once:
          key: # the combination of operation's name and body makes the request unique
            - operation_name
            - operation_body
          max_distinct_keys: 12000 # how many keys to track and hold in memory
```

Keys are tracked in memory, up to `max_distinct_keys` (default: `100_000`). Every key takes approximately 16 bytes of memory.

#### Apply usage-reporting excludes before sampling

Exclusion of Usage Reports is now evaluated before sampling. Excluded operations are dropped immediately and sampling is not affected.

#### Demand Control with `@cost` and `@listSize` directives

Add support for the [Demand Control specification](https://ibm.github.io/graphql-specs/cost-spec.html), allowing operators to limit the cost of incoming GraphQL operations using the `@cost` and `@listSize` directives.

The router now calculates the cost of incoming operations based on directive-driven type, field, and argument costs (with list-size estimation) and can reject operations that exceed a configured maximum. Both static (request) and actual (response) cost can be measured, and the behavior is configurable via the new `demand_control` section in the router configuration.

Telemetry is included: new metrics under `demand_control_metrics` and additional span attributes expose estimated/actual cost and rejection reasons for observability.

[Documentation for the feature is available here](https://the-guild.dev/graphql/hive/docs/router/security/demand-control)

### Fixes

- Fixes batched entity fetching when the entity list contains null items

#### Fix: process initial GraphiQL variables

The Yoga GraphiQL wrapper reads query from the current URL, but it was not reading the variables URL parameter. 

This change now allows GraphiQL to process the `variables` from query parameters.

#### Move `sample_rate` into `sampling.rate`

**Breaking change** The sampling configuration of Usage Reporting has been reorganized.

```diff
telemetry:
  hive:
    usage_reporting:
-      sample_rate: "10%"
+      sampling:
+        rate: "10%"
```


The old top-level `sample_rate` field has been replaced by `sampling.rate`.

## 0.0.67 (2026-06-13)

### Fixes

- Update pinned `ntex` to latest
- Version bump and update `vrl` to latest

#### Fold repeated object-type selections into a single interface selection

When a `Fetch` node asks for the same fields on different object types, and all
of those types implement the same interface that matches the field's return type,
the query planner now merges them into a single inline fragment on the interface
instead of keeping separate branches.

For example: `query { media { ... on Book { id title } ... on Movie { id title } } }` becomes
`query { media { id title } }` when the field's return type is `Media` and both
`Book` and `Movie` implement it in the subgraph.

## 0.0.66 (2026-06-09)

### Fixes

#### Fix projection when only `__typename` is used as key

As described in [issue #1099](https://github.com/graphql-hive/router/issues/1099), when an entity's `@key` is only `__typename` (e.g. `@key(fields: "__typename")`), the executor built a correct query plan but never issued the `_entities` request to the other subgraph, leaving the cross-subgraph field resolved as `null`.

The representation projection skipped the `__typename` field and only emitted it alongside other fields, so a key using only `__typename` field produced an empty representation and the entity fetch was silently dropped.

The projection now emits a `{ "__typename": ... }` representation in this case, so the entity fetch runs and the field resolves as expected.

## 0.0.65 (2026-06-03)

### Features

#### Path parameters from `http.graphql_endpoint`

Any path parameters captured from the configured pattern are now exposed:

- in expressions as `.request.path_params`
- in plugins through the existing `RouterHttpRequest.match_info`

```yaml
http:
  graphql_endpoint: /{tenant}/graphql
override_subgraph_urls:
  all:
    url:
      expression: |
        tenant = string!(.request.path_params.tenant)
        replace(string!(.default), "/api/", "/api/" + tenant + "/")
```

A request to `/acme/graphql` resolves `tenant` to `"acme"` before the expression runs.

#### BREAKING: `override_subgraph_urls.subgraphs` and global `all`

In `override_subgraph_urls` the per-subgraph overrides now live under a `subgraphs` field, alongside a new optional `all` override.

```yaml
## Before
override_subgraph_urls:
  accounts:
    url: "https://accounts.example.com/graphql"
  products:
    url:
      expression: |
        if .request.headers."x-region" == "us-east" {
          "https://products-us-east.example.com/graphql"
        } else {
          .default
        }

## After
override_subgraph_urls:
  subgraphs:
    accounts:
      url: "https://accounts.example.com/graphql"
    products:
      url:
        expression: |
          if .request.headers."x-region" == "us-east" {
            "https://products-us-east.example.com/graphql"
          } else {
            .default
          }
  all:
    url:
      expression: |
        if .subgraph.name == "reviews" {
          "https://reviews.example.com/graphql"
        } else {
          .default
        }
```

A single override under `override_subgraph_urls.all.url` is now applied to every subgraph that does not have its own per-subgraph override. This is useful when the override logic is the same for all subgraphs or depends on the current subgraph name.

The expression has access to:

- `.request`: the incoming HTTP request
- `.default`: the original subgraph URL from the supergraph SDL
- `.subgraph.name`: the name of the subgraph the URL is being resolved for

Per-subgraph entries under `subgraphs.<name>` always take precedence over `all`.

### Fixes

#### Fix GET request detection when Laboratory disabled

Hitting the router with a `GET` request from a browser was returning 404 when Laboratory is disabled. 

This change adds a check to only negotiate for Laboratory when Laboratory is enabled, and fallbacks to GET request handling when Laboratory is disabled.

#### Forward operation name to subgraphs

Added the `traffic_shaping.all.forward_operation_name` and `traffic_shaping.subgraphs.<name>.forward_operation_name` options. The option defaults to `false`.

The operation name is injected (opt-in) into the query document and the `operationName` JSON field, formatted as `<client_operation_name>__<fetch_step_id>`, when sending requests to subgraphs.

Global opt-in:

```yaml
traffic_shaping:
  all:
    forward_operation_name: true
```

Per-subgraph opt-in:

```yaml
traffic_shaping:
  subgraphs:
    products:
      # Overrides global setting for this subgraph
      forward_operation_name: true
```

#### Graceful handling of invalid Supergraph while polling

As described in [issue #1089](https://github.com/graphql-hive/router/issues/1089), when the Supergraph fails to parse, the internal mpsc channel should not panic or collapse. 

This fix prevents the Router from crashing when the Supergraph fails to parse, and keeps the channel alive for future updates. 

In case of an invalid Supergraph, the channel is not closed, allowing the Router to continue receiving updates, and the error is being logged. Also, a telemetry (metrics) event is being emitted to track the error.

#### Improve parsing of Router configuration

Improve error messages when parsing Router configuration, in cases where `SingleOrMultiple<T>` is used and parsing of `T` fails. 

The error is now visible to the user, instead of being swallowed and reported as a generic error.

## 0.0.64 (2026-06-01)

### Features

#### Expose `context` and `request_context` on `on_graphql_error`

The `on_graphql_error` plugin hook now holds the `PluginContext` and a
`RequestContextPluginApi<OnGraphqlError>` as `context` and `request_context`, matching other request-scoped hooks (`on_http_request`, `on_execute`, etc.).

#### Migration

`on_graphql_error` now has a generic over the request lifetime; signatures must be
updated from:

```rust
fn on_graphql_error(&self, mut payload: OnGraphQLErrorHookPayload) -> OnGraphQLErrorHookResult {
    // ...
}
```

to:

```rust
fn on_graphql_error<'req>(
    &'req self,
    mut payload: OnGraphQLErrorHookPayload<'req>,
) -> OnGraphQLErrorHookResult<'req> {
    // ...
}
```

### Fixes

#### Add `end_with_graphql_errors(...)` to the plugin hook API.

Plugin authors can now terminate execution with multiple GraphQL errors in a single response. This avoids forcing plugins to either return only one error or manually build a raw GraphQL error response when several errors should be reported together.

## 0.0.63 (2026-05-27)

### Fixes

#### Add tracing sampling rate environment override

The tracing sampling rate can now be overridden without editing the router config file:

```shell
TELEMETRY_TRACING_SAMPLING_RATE=0.1
```

This sets the same value as the following YAML configuration:

```yaml
telemetry:
  tracing:
    collect:
      sampling: 0.1
```

## 0.0.62 (2026-05-27)

### Fixes

#### Fix `VariablesInAllowedPosition` rejecting list-typed variables with a non-null default value

The router used to reject valid client queries that declared a list-typed variable with a non-null default value, for example:

```graphql
query Q($arg: [SomeEnum!] = SOME_VALUE) {
  field(arg: $arg)
}
```

with a `VariablesInAllowedPosition` validation error containing a malformed type:

```
Variable "$arg" of type "SomeEnum!!" used in position expecting type "[SomeEnum!]".
```

The rule used to compute the variable's effective type incorrectly when the variable was list-typed and had a non-null default value: it dropped the list wrapper and re-wrapped the inner element type in `NonNull`, producing the invalid `T!!` shape. Per [the spec](https://spec.graphql.org/draft/#sec-All-Variable-Usages-are-Allowed), a non-null default value makes the variable usable in a non-null position; the variable's effective type should be `NonNull(var_type)`, not `NonNull(element_type)`. So for `[SomeEnum!]` with a non-null default, the effective type is now correctly `[SomeEnum!]!` (and the query is accepted).

## 0.0.61 (2026-05-26)

### Features

#### External storage support (e.g S3)

[documentation](http://the-guild.dev/graphql/hive/docs/router/configuration/storages)

This release introduces a new top-level `storages` configuration and the first storage backend, s3, so the router can load external artifacts from object storage.

With this change, both the `supergraph` source and `persisted_documents` manifest can be resolved from a configured storage by reference. It also adds optional polling support so the router can reload updated content from storage without restarting.

Start by configuring the storage in your router config:

```yaml
storages: 
  my-s3: # this is the storage id 
    type: s3
    bucket: my-bucket
    region: eu-west-1
    # .. additional S3 configurations 
```

Then, you can use the storage id in your `supergraph` source:

```yaml
supergraph:
  source: storage
  storage_id: my-s3
  location: supergraphs/current.graphql
  poll_interval: 30s
```

Or, you can use the storage id in your `persisted_documents` manifest:

```yaml
persisted_documents:
  enabled: true
  require_id: true
  storage:
    type: storage
    storage_id: my-s3
    location: persisted/manifest.json
    poll_interval: 30s
```

### Fixes

#### Remove dependency ntex from console-sdk

Other pkgs are released due to minor refactor and code relocation.

#### Warn about debug binary in production use 

Added a warning message to the router binary to warn users about using a debug binary in production use.

This is intended to prevent cases where users accidentally use a debug binary in production, which can lead to performance issues.

## 0.0.60 (2026-05-21)

### Fixes

#### Upgrade Laboratory to latest

##1044 by @mskorokhodov

Hive laboratory now supports introspection headers configuration using settings

https://the-guild.dev/graphql/hive/docs/new-laboratory/schema-support#introspection-headers

## 0.0.59 (2026-05-19)

### Fixes

#### Fix: pin `ntex` version to `3.7.2` to avoid regressions

This release pins `ntex` to `3.7.2` to avoid regressions, like the one reported in [#997](https://github.com/graphql-hive/router/issues/997). 

Users who builds their own router are impacted by this regression, due to the way Cargo handles unpinned dependencies.

## 0.0.58 (2026-05-17)

### Fixes

#### Implement Circuit Breaker for Subgraph Requests

This change introduces a circuit breaker mechanism for subgraph requests in the Hive Router. The circuit breaker will monitor the success and failure rates of requests to each subgraph and will prevent future requests if the failure rate exceeds a certain threshold. When the circuit breaker is opened, subsequent requests to that subgraph will fail immediately without attempting to send the request.

This implementation helps improve the resilience and stability of the Hive Router when dealing with unreliable subgraphs.

#### Record subgraph execution errors on the `graphql.subgraph.operation` span

Errors raised while preparing or executing a subgraph fetch
(`PlanExecutionError`) are now attached to the corresponding
`graphql.subgraph.operation` span instead of only surfacing on the
top-level `graphql.operation` span via the response-error pipeline.

For each failing fetch the span now carries:
- `hive.graphql.error.count = 1`,
- `hive.graphql.error.codes` set to the error code (e.g.
  `SUBGRAPH_REQUEST_TIMEOUT`, `HEADER_PROPAGATION_FAILURE`,
  `SUBGRAPH_CIRCUIT_BREAKER_REJECTED`, …), and
- a `graphql.error` event with `error.type`, `error.message`, and
  `hive.error.subgraph_name`.

Previously these subgraph-level spans looked "ok" even when the fetch
never produced a response, which was misleading in tracing UIs that
highlight failing spans. The error is now visible at the subgraph hop
where it actually originated.

## 0.0.57 (2026-05-13)

### Features

#### Allow overriding number of HTTP server workers

Adds a new `http.workers` configuration option (and `ROUTER_HTTP_WORKERS` environment variable) to control the number of HTTP server worker threads.

By default, the router spawns one worker per physical CPU core. In containerized environments such as Kubernetes the number of physical cores reported by the OS is often higher than the CPU limit assigned to the container, which leads to oversubscribed worker threads. Set `http.workers` (or `ROUTER_HTTP_WORKERS`) to match the container's CPU limit to avoid this.

```yaml
http:
  workers: 4
```

#### Add `cors.preflight_response_headers` to attach headers to CORS preflight (OPTIONS) responses

Adds a new optional `preflight_response_headers` map to the `cors` configuration block, and to each entry under `cors.policies`. The map allows attaching arbitrary headers (e.g. `Cache-Control`, `Server-Timing`, custom `X-*` headers) to CORS preflight (OPTIONS) responses.

This is useful because the `headers` configuration block does not affect preflight responses (they are returned early by the CORS layer), so there was previously no way to control headers like `Cache-Control` for `OPTIONS` requests.

Example:

```yaml
cors:
  enabled: true
  allow_any_origin: true
  max_age: 86400
  preflight_response_headers:
    Cache-Control: "public, max-age=86400"
```

## 0.0.55 (2026-05-11)

### Fixes

#### Escape inline string arguments when emitting subgraph operations

Fixes a bug where string values inlined as arguments in subgraph operations were not re-escaped per the GraphQL spec. When an incoming operation contained a string literal whose decoded value carried a quote or backslash (for example `payload: "\"quoted\""`), the router forwarded the argument to the subgraph as `payload: ""quoted""`, producing invalid GraphQL. The same went for newlines, tabs, and other control characters.

Now the characters are escaped properly per the [GraphQL spec](https://spec.graphql.org/draft/#StringCharacter).

## 0.0.54 (2026-05-11)

### Fixes

#### Fix subgraph response deserialization for custom scalar object

Values whose JSON keys contain escaped characters such as `\t` are now deserialized correctly.

#### Preserve custom scalars as raw JSON

Custom scalar fields marked by the query planner are now preserved as raw JSON instead of being parsed and rebuilt as structured response values. This improves correctness for JSON passthrough custom scalars while avoiding performance regressions for normal response handling.

## 0.0.53 (2026-05-08)

### Fixes

#### Fix conditional directive handling in response projection.

This fixes several edge cases where `@skip` and `@include` could produce an incorrect final response after query planning and projection planning.

## 0.0.52 (2026-05-05)

### Features

#### Improve HTTP server request OTel tracing with client and peer network attributes.

The `http.server` span now includes:
- `client.address` and `client.port` from a configurable request header
- `network.peer.address` and `network.peer.port` from the address of the incoming connection

```yaml
telemetry:
  client_identification:
    # Default - use socket peer only
    ip_header: null
    
    # Header name - use the left-most valid IP from the header
    ip_header: x-forwarded-for
    
    # Trusted proxies - only trust the header when the socket peer is trusted
    ip_header:
      name: x-forwarded-for
      trusted_proxies:
        - 10.0.0.0/8
        - 192.168.0.0/16
```

In trusted proxies scenario, the Router scans the configured header from right to left, skips trusted proxy IP ranges, and records the first non-trusted IP as `client.address`.
If no valid client IP can be resolved, the Router falls back to the socket peer address.

#### Coprocessors

Introduces Coprocessors as language agnostic way to extend Hive Router.

**Supports coprocessor stages:**
- `router.request`
- `router.response`
- `graphql.request`
- `graphql.analysis`
- `graphql.response`

**Stage capabilities:**
- include selected request/response fields in stage payloads (headers, body, context, and optional SDL depending on stage config)
- mutate request body/headers/context for downstream pipeline execution
- short-circuit and return an immediate HTTP response from a stage

**Transport and endpoint support:**
- `http://` and `unix://` (unix socket domain) endpoints
- http/1, http/2 and h2c protocols

**Error handling:**
- coprocessor failures map to server-side failures (500)
- client-facing GraphQL errors are masked as Internal server error
- structured error codes are preserved in GraphQL extensions.code
- detailed coprocessor failure reasons remain in server logs/telemetry only

**Adds coprocessor metrics:**
- hive.router.coprocessor.requests_total
- hive.router.coprocessor.duration
- hive.router.coprocessor.errors_total

#### Dynamic Exclusions

### Dynamic Exclusions in Hive Router

Hive Router now supports dynamic exclusions, allowing you to exclude specific requests from usage reporting based on custom logic. This feature is useful for scenarios where you want to skip telemetry for certain requests, such as health checks or specific endpoints.

The previous operation-name list format is still supported for backward compatibility.

#### Usage
```diff
- exclude: ['ExcludedOp']
+ exclude:
+   expression: '.request.operation.name == "ExcludedOp"'
```

Both of the following are valid and supported:

```yaml
## legacy format
exclude:
  - ExcludedOp

## dynamic expression format
exclude:
  expression: '.request.operation.name == "ExcludedOp"'
```

The details about expression context is documented in the [Hive Router documentation](https://the-guild.dev/graphql/hive/docs/router/configuration/expressions).

### Dynamic Exclusions in Apollo Router

As in Hive Router, Apollo Router used to support only operation name based exclusions. With the new dynamic exclusions feature, you can now specify custom logic to exclude requests from usage reporting.


## New `add_report_with_request` method in Hive Console SDK

In order to support exclusions based on request properties, a new method `add_report_with_request` has been added to the Hive Console SDK. This method allows you to include the request information in the report, which can then be used in the dynamic exclusion logic.

### Fixes

- Upgrade Laboratory to v0.1.7
- Adjustments in operation's kind being Enum and not &'static str

#### Added missing `isRepeatable` on `type __Directive`

The router's introspection schema was resolving `isRepeatable`, but it did not appear in the public (consumer) schema, leading to validation errors when introspection schema was executed through Laboratory. 

This change adds the missing `isRepeatable: Boolean!` to `type __Directive`, according to the [GraphQL introspection spec](https://github.com/graphql/graphql-spec/blob/main/spec/Section%204%20--%20Introspection.md).

#### Avoid propagating `@include`/`@skip` conditions to unconditional fetches

Fixed query planner condition propagation logic to avoid wrapping unconditional fetches
in conditional blocks when merging steps. This ensures that fields without directives are
not incorrectly gated by conditions from other steps, allowing for correct execution of
queries with mixed conditional and unconditional selections.

#### enhancement: update lab to 0.1.6

##934 by @mskorokhodov

Update hive lab to 0.1.6 to support new query plan visualization + fetch settings

#### Fix fragments being dropped when multiple inline fragments target the same concrete type within an abstract type fragment.

Previously, when a query contained two or more inline fragments on the same concrete type nested inside an interface or union fragment, only the first fragment's fields were included in the query plan — all subsequent ones were silently dropped.

**Example query that previously returned only `title`:**

```graphql
query {
  films {
    ... on Node {
      ... on Film { title }
      ... on Film { director }
    }
  }
}
```

Both fields are now correctly returned.

#### Fix fragment handling

Fix fragment handling for some queries that use reusable fragments with conditional directives

## 0.0.51 (2026-04-27)

### Fixes

#### HTTP/2 Cleartext (h2c) Support for Subgraph Connections

Adds support for HTTP/2 cleartext (h2c) connections between the router and subgraphs via the new `allow_only_http2` configuration flag. When enabled, the router uses HTTP/2 prior knowledge to communicate with subgraphs over plain HTTP without TLS.

This is useful in environments where subgraphs support HTTP/2 but TLS is not required, such as service meshes, internal networks, or sidecar proxies.

### Configuration

The flag can be set globally for all subgraphs or per-subgraph. Per-subgraph settings override the global default.

#### Global (all subgraphs)

```yaml
traffic_shaping:
  all:
    allow_only_http2: true
```

#### Per-subgraph

```yaml
traffic_shaping:
  subgraphs:
    accounts:
      allow_only_http2: true
```

The default value is `false`, preserving the existing behavior of using HTTP/1.1 for plain HTTP connections and negotiating HTTP/2 via ALPN for TLS connections.

## 0.0.50 (2026-04-20)

### Features

#### Persisted Documents

Introduces persisted documents support in Hive Router with configurable extraction and storage backends.

Supports extracting persisted document IDs from:
- `documentId` in request body (default)
- `documentId` in URL query params (default)
- Apollo-style `extensions.persistedQuery.sha256Hash` (default)
- custom `json_path` (for example `doc_id` or `extensions.anything.id`)
- custom `url_query_param` (for example `?doc_id=123`)
- custom `url_path_param` (for example `/graphql/:id`)

Order is configurable and evaluated top-to-bottom.

Supports persisted document resolution from:
- file manifests (Apollo and Relay KV styles)
- Hive CDN (via `hive-console-sdk`)

File storage includes watch mode by default (with 150ms debounce) to reload manifests after file changes.
Hive storage validates document ID syntax before generating CDN paths to avoid silent invalid-path behavior.

Adds persisted-documents metrics:

- `hive.router.persisted_documents.extract.missing_id_total`
- `hive.router.persisted_documents.storage.failures_total`

These help track migration progress and resolution failures in production

#### TLS Support

Adds TLS support to Hive Router for both client and subgraph connections, including mutual TLS (mTLS) authentication. This allows secure communication between clients, the router, and subgraphs by encrypting data in transit and optionally verifying identities.

#### TLS Directions

TLS Support has implementations for the following 4 directions:

##### Router -> Client - Regular TLS
Router has an `identity` (`cert`, `key`), and client has `cert`, then Client validates the router's `identity`

##### Client -> Router - mTLS
Router has the `cert`, client has the `identity`, mTLS/Client Auth then the router validates the client's `identity`

##### Subgraph -> Router - Regular TLS
Subgraph has the `identity` (`cert`, `key`), and router has `cert`, then Router validates the subgraph's `identity`.

##### Router -> Subgraph - mTLS
Subgraph has the `cert`, router(which is the client this time) has the `identity`, then subgraph validates the router's `identity`.

#### TLS Directions Diagram

```mermaid
flowchart LR
    Client["Client"]
    Router["Router"]
    Subgraph["Subgraph"]

    %% Router -> Client: Regular TLS
    Router -- "TLS\n(cert_file + key_file)" --> Client
    Client -. "validates router identity\n(cert_file)" .-> Router

    %% Client -> Router: mTLS / Client Auth
    Client -- "mTLS\n(client identity)" --> Router
    Router -. "validates client identity\n(client_auth.cert_file)" .-> Client

    %% Subgraph -> Router: Regular TLS
    Subgraph -- "TLS\n(cert_file)" --> Router
    Router -. "validates subgraph identity\n(all/subgraphs.cert_file)" .-> Subgraph

    %% Router -> Subgraph: mTLS
    Router -- "mTLS\n(client_auth.cert_file + key_file)" --> Subgraph
    Subgraph -. "validates router identity\n(cert_file)" .-> Router
```

#### Configuration Structure
```yaml
traffic_shaping:
  router:
    key_file:          # Router server private key
    cert_file:         # Router server certificate(s)
    client_auth:       # mTLS: Client -> Router
       cert_file:      # Trusted client CA certificate(s)
  all:                 # Default TLS for all subgraph connections
    cert_file:         # Trusted subgraph CA certificate(s)
    client_auth:       # mTLS: Router -> Subgraph
       cert_file:      # Router client certificate(s)
       key_file:       # Router client private key
  subgraphs:
    SUBGRAPH_NAME:     # Per-subgraph TLS override
      cert_file:       # Trusted subgraph CA certificate(s)
      client_auth:     # mTLS: Router -> Subgraph
         cert_file:    # Router client certificate(s)
         key_file:     # Router client private key
```

### Fixes

#### Plugin System API improvements

Expose `EarlyHTTPResponse` instead of `PlanExecutionOutput` in the hooks that do not have internal fields like `response_headers_aggregator` etc, and it is easier to construct an HTTP response with a body, header map and status code.

```rust
payload.end_with_response(
    EarlyHTTPResponse {
        body,
        headers,
        status_code,
    }
);
```

#### Adds an optional `graphiql` Cargo feature for `hive-router`.

When enabled, the Router serves GraphiQL HTML and skips Laboratory asset generation so `npm` and `node` dependencies are not needed.
By default, this feature is disabled and existing Laboratory behavior is unchanged.

```bash
cargo run -p hive-router --features graphiql
cargo build -p hive-router --features graphiql
```

#### Negative Cache and Single-Flight

Introduced single-flight resolution of documents in the SDK.

Added a negative cache to store non 2XX requests for 5s (configurable, but in SDK it's disabled by default). It's meant to not keep repeating the same requests that eventually give errors or 404s.

#### Fix query planner handling for combined `@skip` and `@include` conditions.

- Preserve both directives when converting inline fragment conditions into fetch step selections
- Build the expected nested condition nodes for combined skip/include execution paths
- Handle `SkipAndInclude` in selection matching, fetch-step rendering, and multi-type batch path hashing
- Add regression snapshot tests for field-level and fragment-level combined conditions

For example a query like this:

```graphql
query($skip: Boolean!, $include: Boolean!) {
  user {
    name @skip(if: $skip) @include(if: $include)
  }
}
```

Will now correctly generate a fetch step with an inline fragment that has both `@skip` and `@include` conditions, and the planner will properly evaluate the combined conditions when determining which selections to include in the execution plan.

- `@skip(if: $skip)` is true, the selection will be skipped regardless of the `@include` condition.
- `@include(if: $include)` is false, the selection will be skipped regardless of the `@skip` condition.
- Only if `@skip(if: $skip)` is false and `@include(if: $include)` is true, the selection will be included in the execution plan.

## 0.0.49 (2026-04-15)

### Features

#### Federated GraphQL Subscriptions

Hive Router now supports federated GraphQL subscriptions with full protocol coverage across [SSE](https://the-guild.dev/graphql/hive/docs/router/subscriptions/sse), [WebSockets](https://the-guild.dev/graphql/hive/docs/router/subscriptions/websockets), [Multipart HTTP](https://the-guild.dev/graphql/hive/docs/router/subscriptions/multipart-http), [Incremental Delivery](https://the-guild.dev/graphql/hive/docs/router/subscriptions/incremental-delivery), and [HTTP Callback](https://the-guild.dev/graphql/hive/docs/router/subscriptions/http-callback) - for both client-to-router and router-to-subgraph communication. Subscription events spanning multiple subgraphs are resolved automatically: when a subscription field lives in one subgraph but the response includes entity fields owned by others, the router fetches those on every event with no extra configuration.

- [Read the product update](https://the-guild.dev/graphql/hive/product-updates/2026-04-14-hive-router-subscriptions)
- [Subscriptions overview](https://the-guild.dev/graphql/hive/docs/router/subscriptions)
- [Server-Sent Events](https://the-guild.dev/graphql/hive/docs/router/subscriptions/sse)
- [Incremental Delivery over HTTP](https://the-guild.dev/graphql/hive/docs/router/subscriptions/incremental-delivery)
- [Multipart HTTP](https://the-guild.dev/graphql/hive/docs/router/subscriptions/multipart-http)
- [WebSockets](https://the-guild.dev/graphql/hive/docs/router/subscriptions/websockets)
- [HTTP Callback](https://the-guild.dev/graphql/hive/docs/router/subscriptions/http-callback)

### Fixes

#### Query Plan Subscriptions Node

The query planner now emits a `Subscription` node when planning a subscription operation. The `Subscription` node contains a `primary` fetch that is sent to the subgraph owning the subscription field.

## 0.0.48 (2026-04-15)

### Features

#### Federated GraphQL Subscriptions

Hive Router now supports federated GraphQL subscriptions with full protocol coverage across [SSE](https://the-guild.dev/graphql/hive/docs/router/subscriptions/sse), [WebSockets](https://the-guild.dev/graphql/hive/docs/router/subscriptions/websockets), [Multipart HTTP](https://the-guild.dev/graphql/hive/docs/router/subscriptions/multipart-http), [Incremental Delivery](https://the-guild.dev/graphql/hive/docs/router/subscriptions/incremental-delivery), and [HTTP Callback](https://the-guild.dev/graphql/hive/docs/router/subscriptions/http-callback) - for both client-to-router and router-to-subgraph communication. Subscription events spanning multiple subgraphs are resolved automatically: when a subscription field lives in one subgraph but the response includes entity fields owned by others, the router fetches those on every event with no extra configuration.

- [Read the product update](https://the-guild.dev/graphql/hive/product-updates/2026-04-14-hive-router-subscriptions)
- [Subscriptions overview](https://the-guild.dev/graphql/hive/docs/router/subscriptions)
- [Server-Sent Events](https://the-guild.dev/graphql/hive/docs/router/subscriptions/sse)
- [Incremental Delivery over HTTP](https://the-guild.dev/graphql/hive/docs/router/subscriptions/incremental-delivery)
- [Multipart HTTP](https://the-guild.dev/graphql/hive/docs/router/subscriptions/multipart-http)
- [WebSockets](https://the-guild.dev/graphql/hive/docs/router/subscriptions/websockets)
- [HTTP Callback](https://the-guild.dev/graphql/hive/docs/router/subscriptions/http-callback)

## 0.0.47 (2026-04-13)

### Fixes

- correct timeout error message (#901)
- Version bump to fix release issues

#### Fix timeout error message to include the timeout duration instead of the endpoint URL

Previously by mistake, the error message for subgraph request timeouts included the endpoint URL instead of the timeout duration like `Request to subgraph timed out after http://ACCOUNT_ENDPOINT:PORT/accounts milliseconds`. This change simplifies the error message like `Request to subgraph timed out`.

#### Fix planning for conditional inline fragments and field conditions

Fixed a query-planner bug where directive-only inline fragments (using `@include`/`@skip` without an explicit type condition) could fail during normalization/planning for deeply nested operations.

This update improves planner handling for conditional selections and adds regression tests to prevent these failures in the future.

#### Replace GraphiQL with Hive Laboratory

The Laboratory is Hive's powerful GraphQL playground that provides a comprehensive environment for exploring, testing, and experimenting with your GraphQL APIs. Whether you're developing new queries, debugging issues, or sharing operations with your team, the Laboratory offers all the tools you need.

Read more about Hive Laboratory in [the introduction blog post](https://the-guild.dev/graphql/hive/product-updates/2026-01-28-new-laboratory) or [the documentation](https://the-guild.dev/graphql/hive/docs/new-laboratory).

#### Breaking Changes:

The top-level config option has been renamed.

```diff
- graphiql:
+ laboratory:
    enabled: true
```

So was the environment variable override.

```diff
- GRAPHIQL_ENABLED=true
+ LABORATORY_ENABLED=true
```

## 0.0.46 (2026-04-12)

### Fixes

#### Replace GraphiQL with Hive Laboratory

The Laboratory is Hive's powerful GraphQL playground that provides a comprehensive environment for exploring, testing, and experimenting with your GraphQL APIs. Whether you're developing new queries, debugging issues, or sharing operations with your team, the Laboratory offers all the tools you need.

Read more about Hive Laboratory in [the introduction blog post](https://the-guild.dev/graphql/hive/product-updates/2026-01-28-new-laboratory) or [the documentation](https://the-guild.dev/graphql/hive/docs/new-laboratory).

#### Breaking Changes:

The top-level config option has been renamed.

```diff
- graphiql:
+ laboratory:
    enabled: true
```

So was the environment variable override.

```diff
- GRAPHIQL_ENABLED=true
+ LABORATORY_ENABLED=true
```

## 0.0.45 (2026-03-31)

### Fixes

- preserve client aliases in mismatch output rewrites (#870)

#### Preserve client aliases in mismatch rewrites

Fixed query planner mismatch handling so conflicting fields are tracked by response key (alias-aware), and internal alias rewrites restore the original client-facing key (alias-or-name) instead of always the schema field name.

## 0.0.44 (2026-03-29)

### Fixes

- fix null field handling in entity request projection and prevent malformed JSON (#881)

#### Fix null field handling in entity request projection

Fixed a bug in entity request projection where present `null` fields could be mishandled, which in some nested projection paths could also lead to malformed JSON output. [#880](https://github.com/graphql-hive/router/issues/880).

## 0.0.43 (2026-03-26)

### Features

#### Add router-level in-flight request deduplication for GraphQL queries

The router now supports deduplicating identical incoming GraphQL query requests while they are in flight, so concurrent duplicates can share one execution result.

### Configuration

A new router traffic-shaping section is available:

- `traffic_shaping.router.dedupe.enabled` (default: `false`)
- `traffic_shaping.router.dedupe.headers` as `all`, `none`, or `{ include: [...] }` (default: `all`)

Supported header config shapes:

```yaml
headers: all
```

```yaml
headers: none
```

```yaml
headers:
  include:
    - authorization
    - cookie
```

Header names are validated and normalized as standard HTTP header names.

### Deduplication key behavior

The router dedupe fingerprint includes:

- request method and path
- selected request headers (based on dedupe header policy)
- normalized operation hash
- GraphQL variables hash
- schema checksum
- GraphQL extensions

### Fixes

#### Introspection Bug Fix

Fixed an issue where, when introspection is disabled, querying root `__typename` was incorrectly rejected (https://github.com/graphql-hive/router/issues/871).

## 0.0.42 (2026-03-16)

### Features

#### Introduce BatchFetch for compatible entity fetches to improve query performance

When multiple `Flatten(Fetch)` steps target the same subgraph and have compatible shape, the planner can group them into one batched fetch operation with aliases.

Batching keeps execution depth the same, but **reduces request fanout**.
In our benchmark query, **downstream requests drop from `13` to `7`** while the number of execution waves stays unchanged.
This should also reduce pressure on subgraphs, because entities are resolved in one batched subgraph call instead of being resolved across multiple incoming GraphQL requests, where the lack of DataLoader or another caching layer could otherwise cause duplicate resolution work.

Before: 

```graphql
Parallel {
  Flatten(path: "products.@") {
    Fetch(service: "inventory") {
      {
        ... on Product {
          upc
        }
      } =>
      {
        ... on Product {
          shippingEstimate
        }
      }
    }
  }
  Flatten(path: "topProducts.@") {
    Fetch(service: "inventory") {
      {
        ... on Product {
          upc
        }
      } =>
      {
        ... on Product {
          shippingEstimate
        }
      }
    }
  }
}
```

After:

```graphql
BatchFetch(service: "inventory") {
  {
    _e0 {
      paths: [
        "products.@"
        "topProducts.@"
      ]
      {
        ... on Product {
          upc
        }
      }
    }
  }
  {
    _e0: _entities(representations: $__batch_reps_0) {
      ... on Product {
        shippingEstimate
      }
    }
  }
}
```

When two entity fetches go to the same subgraph but request different output fields, they are batched into one `BatchFetch` node with two aliases, but share the same variables, to reduce the payload size.

```
BatchFetch(service: "inventory") {
  {
    _e0 {
      paths: [
        "products.@"
      ]
      {
        ... on Product {
          upc
        }
      }
    }
    _e1 {
      paths: [
        "products.@"
      ]
      {
        ... on Product {
          upc
        }
      }
    }
  }
  {
    _e0: _entities(representations: $__batch_reps_0) {
      ... on Product {
        shippingEstimate
      }
    }
    _e1: _entities(representations: $__batch_reps_0) {
      ... on Product {
        inStock
      }
    }
  }
}
```

### Fixes

- Update `regress` to `0.11.0`
- Implements `AsRef` trait for `graphql_tools::parser::query::ast::TypeCondition`

## 0.0.41 (2026-03-12)

### Features

- metrics  (#770)
- support multiple endpoints in `HIVE_CDN_ENDPOINT` environment variable (#834)

#### Metrics with OpenTelemetry and Prometheus

This release adds support for OpenTelemetry metrics. In addition to existing tracing support, the router can now collect detailed metrics about HTTP and GraphQL activity and export them to a Prometheus endpoint or to an OTLP collector.

- Telemetry configuration now has a `metrics` section. Users can enable metrics exporters and tune histogram buckets under `telemetry.metrics` in `router.config.yaml`. By default metrics are disabled, so existing configurations continue to work unchanged.
- **Prometheus exporter** exposes a `/metrics` endpoint that follows the standard Prometheus text format. It can be attached to Router's http server or run on its own port. 
- **OTLP exporter** is available for sending metrics to an OpenTelemetry collector via gRPC or HTTP.
- **Instrumentation for every stage of the pipeline** - parsing, normalization, validation, planning and execution.
- **HTTP client/server metrics** - Router records metrics for incoming HTTP requests (latencies, sizes and status codes) and for outbound subgraph requests. These instruments follow the OpenTelemetry HTTP semantic conventions, making them usable out‑of‑the‑box with observability backends.
- **Supergraph reload metrics** - polling and reloading the supergraph is measured with poll counts, durations and errors, giving visibility into slow or failed schema reloads.

**Example configuration**

```yaml
telemetry:
  metrics:
    exporters:
      - prometheus:
          enabled: true
          # optional custom path (default `/metrics`)
          path: /metrics
          # serve on this port
          port: 9090
      - otlp:
          enabled: true
          # An absolute path to the OpenTelemetry collector
          endpoint: "http://otel-collector:4317"
          # protocol can be `grpc` or `http`
          protocol: http
    instrumentation:
      instruments:
        # Disable HTTP server request duration metric
        http.server.request.duration: false
        http.client.request.duration:
          attributes:
            # Disable the label
            graphql.operation.name: false
```

Visit ["OpenTelemetry Metrics" documentation](https://the-guild.dev/graphql/hive/docs/router/observability/metrics) for more details on configuring metrics and exporters.

### Fixes

#### Support multiple endpoints for Hive Console CDN source for Supergraph.

So you can pass endpoints separated by comma in the env var `HIVE_CDN_ENDPOINT`, so that if one CDN endpoint is not available, the router can fallback to the next one in the list.

```
HIVE_CDN_ENDPOINT=https://cdn.graphql-hive.com/***,https://cdn-mirror.graphql-hive.com/***
```

[Learn more about CDN mirrors](https://the-guild.dev/graphql/hive/docs/schema-registry/high-availability-cdn#cdn-mirrors)

## 0.0.40 (2026-03-05)

### Features

- plugin system (#628)

#### Plugin System

This release introduces a Plugin System that allows users to extend the functionality of Hive Router by creating custom plugins.

```rust
use hive_router::plugins::plugin_trait::RouterPlugin;
use hive_router::async_trait;
 
struct MyPlugin;
 
##[async_trait]
impl RouterPlugin for MyPlugin {
    type Config = ();
 
    fn plugin_name() -> &'static str {
        "my_plugin"
    }
}
```

You can learn more about the plugin system in the [technical documentation](https://the-guild.dev/graphql/hive/docs/router/plugin-system) and in [Extending the Router guide](https://the-guild.dev/graphql/hive/docs/router/guides/extending-the-router).

This new feature also exposes many of the Router's internals through the [`hive-router` crate](https://crates.io/crates/hive-router).

### Fixes

- export `BackgroundTask` from `hive-router` crate (#797)
- resolve missing fields in introspection (#802)

#### Improve Query Plans for abstract types

The query planner now combines fetches for multiple matching types into a single fetch step.
Before, the planner could create one fetch per type.
Now, it can fetch many types together when possible, which reduces duplicate fetches and makes query plans more efficient.

#### Adds `noop_otlp_exporter` feature for internal usage

Hive Router uses `noop_otlp_exporter` internally for testing purposes. This change adds the `noop_otlp_exporter` feature to the `hive-router` crate so that it can be used internally while testing the router.

#### Rename internal query-plan path segment from `Cast(String)` to `TypeCondition(Vec<String>)`

Query Plan shape changed from `Cast(String)` to `TypeCondition(Vec<String>)`.
The `TypeCondition` name better reflects GraphQL semantics (`... on Type`) and avoids string encoding/decoding like `"A|B"` in planner/executor code.

**What changed**
- Query planner path model now uses `TypeCondition` terminology instead of `Cast`.
- Type conditions are represented as a list of type names, not a pipe-delimited string.
- Node addon query-plan typings were updated accordingly:
  - `FetchNodePathSegment.TypenameEquals` now uses `string[]`
  - `FlattenNodePathSegment` now uses `TypeCondition: string[]` (instead of `Cast: string`)

#### Dependencies Updates

- Update `rustls`, `aws-lc-rs` and `aws-lc-sys` dependencies to address `PKCS7` CVE in `aws-lc` crates.
- Update `rand` to latest version.

#### Fix missing elements in the introspection;

- `isDeprecated` and `deprecationReason` fields in introspection results for input values. This caused deprecated input values to be treated as non-deprecated, which could lead to clients not being aware of deprecations and potentially using deprecated fields or arguments.

```graphql
{
  __type(name: "SomeInputType") {
    inputFields {
      name
      isDeprecated # This field was missing, causing deprecated input values to be treated as non-deprecated
    }
  }
}
```

- `isOneOf` field in introspection results for input object types. This field indicates whether an input object type is a "oneOf" type, which is a special kind of input object that allows only one of its fields to be provided. The absence of this field could lead to clients not being able to correctly identify and handle "oneOf" input object types.

```graphql
{
  __type(name: "SomeInputObjectType") {
    name
    kind
    isOneOf # This field was missing, causing clients to not be able to identify "oneOf" input object types
  }
}
```

- `defaultValue` field in introspection results for input values and arguments. This field provides the default value for an argument if it is not provided in a query. The absence of this field could lead to clients not being aware of default values for arguments, which could result in unexpected behavior when executing queries that rely on default argument values.

```graphql
{
  __type(name: "SomeType") {
    fields {
      name
      args {
        name
        defaultValue # This field was missing, causing clients to not be aware of default argument values
      }
    }
  }
}
```

- Add missing `specifiedByURL` field in introspection results for custom scalar types. This field provides a URL that specifies the behavior of a custom scalar type. The absence of this field could lead to clients not being able to understand the semantics of custom scalar types, which could result in incorrect handling of values of those types.

```graphql
{
  __type(name: "SomeCustomScalar") {
    name
    kind
    specifiedByURL # This field was missing, causing clients to not be able to understand the semantics of custom scalar types
  }
}
```

#### Internal GraphQL Validation Cache Key

- `ConsumerSchema` and `ValidationPlan` now implement `hash` property, which is calculated based on the SDL string of the consumer schema and the validation rules when the struct is created or when a new rule is added to the validation plan.
- Validation cache key is generated by hashing the SDL string of the consumer schema, and the validation rules together with the operation itself.
- All schema AST nodes now implement `Hash` trait, which allows us to hash the entire schema AST when generating the validation cache key.

## 0.0.39 (2026-02-12)

### Fixes

- Make `hive.inflight.key` span attribute unique per inflight group, for better identification of the leader and joiners in a distributed system.

## 0.0.38 (2026-02-11)

### Features

#### Move `telemetry.hive.endpoint` to `telemetry.hive.tracing.endpoint`.

The endpoint is tracing-specific, but its current placement at `telemetry.hive.endpoint` suggests it applies globally to all Hive telemetry features. This becomes misleading now that usage reporting also defines its own endpoint configuration (`telemetry.hive.usage_reporting.endpoint`).

```diff
telemetry:
  hive:
-   endpoint: "<value>"
+   tracing:
+     endpoint: "<value>"
```

## 0.0.37 (2026-02-10)

### Features

- request timeout (#753)

#### New configuration option to set a timeout for the router

This update introduces a new configuration option that allows users to set a timeout for the router. This timeout will help prevent long-running requests from consuming resources indefinitely, improving the overall performance and reliability of the router. Users can now specify a timeout duration in their configuration files, and the router will automatically terminate any requests that exceed this duration.

By default, the timeout is set to 60 seconds;

```yaml
traffic_shaping:
    router:
        request_timeout: 60s # Human readable duration format (e.g., "30s", "1m", "2h")
```

### Fixes

#### Hive telemetry (tracing and usage reporting) is now explicitly opt-in.

Two new environment variables are available to control telemetry:
  - `HIVE_TRACING_ENABLED` controls `telemetry.hive.tracing.enabled` config value
  - `HIVE_USAGE_REPORTING_ENABLED` controls `telemetry.hive.usage_reporting.enabled` config value
  
The accepted values are `true` or `false`.

If you only set `HIVE_ACCESS_TOKEN` and `HIVE_TARGET`, usage reporting stays disabled until explicitly enabled with environment variables or configuration file.

#### Tracing with OpenTelemetry

Introducing comprehensive OpenTelemetry-based tracing to the Hive Router, providing deep visibility into the GraphQL request lifecycle and subgraph communications.

- **OpenTelemetry Integration**: Support for OTLP exporters (gRPC and HTTP) and standard propagation formats (Trace Context, Baggage, Jaeger, B3/Zipkin).
- **GraphQL-Specific Spans**: Detailed spans for every phase of the GraphQL lifecycle
- **Hive Console Tracing**: Native integration with Hive Console for trace visualization and analysis.
- **Semantic Conventions**: Support for both stable and deprecated OpenTelemetry HTTP semantic conventions to ensure compatibility with a wide range of observability tools.
- **Optimized Performance**: Tracing is designed with a "pay only for what you use" approach. Overhead is near-zero when disabled, and allocations/computations are minimized when enabled.
- **Rich Configuration**: New configuration options for telemetry exporters, batching, and resource attributes.

#### Unified Hive Telemetry Configuration

Refactored the configuration structure to unify Hive-specific telemetry (tracing and usage reporting) and centralize client identification.

- **Unified Hive Config**: Moved `usage_reporting` under `telemetry.hive.usage_reporting`. Usage reporting now shares the `token` and `target` configuration with Hive tracing, eliminating redundant settings.
- **Centralized Client Identification**: Introduced `telemetry.client_identification` to define client name and version headers once. These are now propagated to both OpenTelemetry spans and Hive usage reports.
- **Enhanced Expression Support**: Both Hive token and target ID now support VRL expressions for usage reporting, matching the existing behavior of tracing.

#### Breaking Changes:

The top-level `usage_reporting` block has been moved. 

**Before:**
```yaml
usage_reporting:
  enabled: true
  access_token: "..."
  target_id: "..."
  client_name_header: "..."
  client_version_header: "..."
```

**After:**
```yaml
telemetry:
  client_identification:
    name_header: "..."
    version_header: "..."
  hive:
    token: "..."
    target: "..."
    usage_reporting:
      enabled: true
```

## 0.0.36 (2026-02-06)

### Features

- Operation Complexity - Limit Aliases (#746)
- Operation Complexity - Limit Aliases (#749)
- configuration to limit the HTTP request body (#729)

### Fixes

#### New Operation Complexity Option: Max Aliases

We've introduced a new configuration option, `max_aliases` that allows you to limit the number of aliases in the incoming GraphQL operations. This helps to prevent overly complex queries that could impact performance, or any potential DOS attack or heap overflow via excessive aliases.

```yaml
limits:
  max_aliases:
    n: 3  # Set the maximum number of aliases allowed in a query
```

#### New configuration flag to limit the incoming HTTP request body size in the router before parsing the request(JSON etc).

```yaml
limits:
  max_request_body_size: 2MB # Human readable size format
```

By default, this limit is set to 2MB.

## 0.0.35 (2026-01-27)

### Features

- support multiple Hive CDN endpoints (#718)

### Fixes

- Bump version to fix release and dependencies issues

#### Support multiple endpoints in Hive CDN Supergraph config

In order to support a Secondary CDN endpoint for better reliability, the Hive CDN Supergraph configuration has been updated to allow specifying either a single endpoint or multiple endpoints.
This change enables users to provide a list of CDN endpoints, enhancing the robustness of their supergraph setup.

[Learn more about it in the relevant Hive Console documentation here](https://the-guild.dev/graphql/hive/docs/schema-registry/high-availability-resilence).

```diff
supergraph:
    source: hive
-    endpoint: https://cdn-primary.example.com/supergraph
+    endpoint:
+       - https://cdn-primary.example.com/supergraph
+       - https://cdn-secondary.example.com/supergraph
```

#### Fix release issues and conflicts

- Re-export `graphql-tools` from `hive-console-sdk` to make it easier to depend directly on the SDK instead of an external package.

#### Fixed: 4xx client errors are now properly treated as errors and trigger endpoint failover, instead of being returned as successful responses.

This ensures the CDN fallback mechanism works correctly when endpoints return client errors like 403 Forbidden or 404 Not Found.

## 0.0.34 (2026-01-26)

### Fixes

- Render GraphiQL when accepting text/html with highest q-weight (#705)
- avoid `expect` and handle configuration errors better (#715)
- Render GraphiQL when accepting text/html with highest q-weight

#### Better pipeline error handling

- Now there is only one place that logs the pipeline errors instead of many
- Pipeline errors are now mapped automatically from the internal error types using `#[from]` from `thiserror` crate instead of `map_err` everywhere

#### Better error handling for configuration loading

- In case of an invalid environment variables, do not crash with `panic` but provide a clear error message with a proper error type.
- In case of failing to get the current working directory, provide a clear error message instead of crashing with `panic`.
- In case of failing to parse the configuration file path, provide a clear error message instead of crashing with `panic`.

## 0.0.33 (2026-01-22)

### Features

- Query Complexity: Max Depth, Max Directives, Max Tokens (#623)
- Enable/Disable Introspection with `introspection` (#655)

#### New Query Complexity Configuration in `hive-router` and `hive-router-config`

We have introduced a new configuration module for query complexity in the Hive Router. 

This includes new validation rules to enforce maximum query depth, maximum number of directives in the incoming GraphQL operation, helping to prevent overly complex queries that could impact performance.

### Max Depth

By default, it is disabled, but you can enable and configure it in your router configuration as follows:

```yaml
limits:
  max_depth:
    n: 10  # Set the maximum allowed depth for queries
```

This configuration allows you to set a maximum depth for incoming GraphQL queries, enhancing the robustness of your API by mitigating the risk of deep-nested queries.

### Max Directives

You can also limit the number of directives in incoming GraphQL operations. This is also disabled by default. You can enable and configure it as follows:

```yaml
limits:
  max_directives:
    n: 5  # Set the maximum allowed number of directives
```

This configuration helps to prevent excessive use of directives in queries, which can lead to performance issues.

### Max Tokens

Additionally, we have introduced a new configuration option to limit the maximum number of tokens in incoming GraphQL operations. This feature is designed to prevent excessively large queries that could impact server performance.

By default, this limit is disabled. You can enable and configure it in your router configuration as follows:

```yaml
limits:
  max_tokens:
    n: 1000  # Set the maximum allowed number of tokens
```

This configuration allows you to set a maximum token count for incoming GraphQL queries, helping to ensure that queries remain manageable and do not overwhelm the server.

With these new configurations, you can better manage the complexity of incoming GraphQL queries and ensure the stability and performance of your API.

#### Refactor Router Initialization Error Handling in `hive-router`

- New `RouterInitError` enum to represent initialization errors in the Hive Router.
- `router_entrypoint` now returns `Result<(), RouterInitError>` instead of a boxed dynamic error(`Box<dyn std::error::Error>`), providing more specific error handling during router initialization.

### Fixes

- Expose query plan with option "dry-run" wont execute the query plan

#### Refactor Parse Error Handling in `graphql-tools`

Breaking;
- `ParseError(String)` is now `ParseError(InternalError<'static>)`.
- - So that the internals of the error can be better structured and more informative, such as including line and column information.
- `ParseError`s are no longer prefixed with "query parse error: " in their Display implementation.

## 0.0.32 (2026-01-16)

### Fixes

#### Add `minify_query_document` for optimized query minification

Implements `minify_query_document` to minify parsed GraphQL operations directly, avoiding the need for an intermediate `Display` step. This new approach uses `itoa` and `ryu` for efficient integer and float formatting.

By minifying the query document representation instead of the query string, we achieve performance improvements: query minification time is reduced from 4μs to 500ns, and unnecessary allocations are eliminated.

Includes benchmarks and tests to validate the performance gains and correctness of the new implementation.

#### Use native TLS instead of vendored

In this release, we've changed the TLS settings to use `native` TLS certificates provided by the OS, instead of using certificates that are bundled (`vendored`) into the router binary. 

This change provides more flexibiliy to `router` users, as you can extend and have full control over the certificates used to make subgraph requests, by extending or changing the certificates installed on your machine, or Docker container.

The `router` is using [AWS-LC](https://aws.amazon.com/security/opensource/cryptography/) as the certificate library.

### If you are using `hive-router` Crate

If you're using the `hive-router` crate as a library, the router provides the `init_rustls_crypto_provider()` function that automatically configures AWS-LC as the default cryptographic provider. You can call this function early in your application startup before initializing the router. Alternatively, you can configure your own `rustls` provider before calling router initialization. See the [`rustls` documentation](https://github.com/rustls/rustls#cryptography-providers) for instructions on setting up a custom provider.

## 0.0.31 (2026-01-15)

### Fixes

- Downgrade `reqwest` to `v0.12` to avoid runtime crash from `rustls` `CryptoProvider` introduced in reqwest `v0.13`.

## 0.0.30 (2026-01-14)

### Fixes

#### Update `reqwest`, `reqwest-retry`, and `reqwest-middleware` dependencies

This change updates the `reqwest` dependency to version `0.13.0`, `reqwest-retry` to version `0.9.0`, and `reqwest-middleware` to version `0.5.0` in the Hive Console SDK and Router packages.

#### Improved Performance for Expressions

This change introduces "lazy evaluation" for contextual information used in expressions (like dynamic timeouts).

Previously, the Router would prepare and clone data (such as request details or subgraph names) every time it performed an operation, even if that data wasn't actually needed.
Now, this work is only performed "on-demand" - for example, only if an expression is actually being executed.
This reduces unnecessary CPU usage and memory allocations during the hot path of request execution.

#### Moves `graphql-tools` to router repository

This change moves the `graphql-tools` package to the Hive Router repository.

## Own GraphQL Parser

This change also introduces our own GraphQL parser (copy of `graphql_parser`), which is now used across all packages in the Hive Router monorepo. This allows us to have better control over parsing and potentially optimize it for our specific use cases.

#### Moves hive-console-sdk to router repository

This change moves the `hive-console-sdk` package to the Hive Router repository.

#### Remove extra `target_id` validation in Router config

This change removes the extra deserialization validation for the `target_id` field in the Router configuration, because it is already done by the Hive Console SDK.

## 0.0.29 (2026-01-12)

### Fixes

#### Bump hive-router-config version

Somehow the `hive-router-internal` crate was published with an older version of the `hive-router-config` dependency.

## 0.0.28 (2026-01-12)

### Features

- allow to customize gql endpoint (#649)

### Fixes

#### Added an option to customize the GraphQL endpoint path

You can now customize the GraphQL endpoint path by adding the following configuration to your router configuration file:

```yaml
http:
  graphql_endpoint: /my-graphql-endpoint
```

#### Improve JSON response serialization

This PR significantly improves JSON response serialization (response projection) performance (50% faster) by replacing the existing character-by-character string escaping logic with a SIMD-accelerated implementation adapted from [sonic-rs](https://github.com/cloudwego/sonic-rs).

#### Fixed response projection for fields on different concrete types of interfaces and unions.

When a query included fragments on an abstract type (interface or union) that selected fields with the same name but different return types, the projection would incorrectly use a single, merged plan for all types. This caused projection to fail when processing responses where different concrete types had different field implementations.

For example, with `... on A { children { id } }` and `... on B { children { id } }` where `A.children` returns `[AChild]` and `B.children` returns `[BChild]`, the projection would fail to correctly distinguish between the types and return incomplete or incorrect data.

The fix introduces type-aware plan merging, which preserves the context of which concrete types a field came from. During response projection, the type is now determined dynamically for each object, ensuring the correct field type is used.

In addition, a refactor of the response projection logic was performed to improve performance.

## 0.0.27 (2026-01-07)

### Features

#### Make JWK algorithm optional

Make the JWK algorithm optional as it is defined as such in the RFC. To handle a missing algorithm, we fall back to reading the algorithm from the user JWT. To protect against forged tokens, we add a validation that the algorithm in the token is part of the `allowed_algorithms`. Since `JwkMissingAlgorithm` is not longer an error, the field is removed.

### Fixes

#### Internal refactoring of JWT handling

Passing mutable request reference around was the unnecessary use of `req.extensions` to pass `JwtContext`. 

Instead, we can directly pass `JwtContext` as-is instead of using `req.extensions`.

## 0.0.26 (2025-12-12)

### Features

#### Support environment variables in expressions

We have added support for using environment variables in expressions within the Hive Router configuration.

Example usage:
```
headers:
  all:
    response:
      - insert:
          name: "x-powered-by"
          expression: env("SERVICE_NAME", "default-value")
```

### Fixes

- bump hive-console-sdk (#617)
- Bump Hive Console SDK to fix the bug where reports are not being sent when client name is provided without a version
- Bump `vrl` dependency to `0.29.0`

## 0.0.25 (2025-12-11)

### Fixes

- chore: Enable publishing of internal crate

## 0.0.24 (2025-12-11)

### Fixes

- strip `@join__directive` and `join__DirectiveArguments` for the public consumer schema (#606)
- Strip `@join__directive` and `join__DirectiveArguments` internal types while creating the consumer/public schema

#### Extract expressions to hive-router-internal crate

The `expressions` module has been extracted from `hive-router-executor` into the `hive-router-internal` crate. This refactoring centralizes expressions handling, making it available to other parts of the project without depending on the executor.

It re-exports the `vrl` crate, ensuring that all consumer crates use the same version and types of VRL.

#### Prevent planner failure when combining conditional directives and interfaces

Fixed a bug where the query planner failed to handle the combination of conditional directives (`@include`/`@skip`) and the automatic `__typename` injection required for abstract types.

## 0.0.23 (2025-12-08)

### Fixes

- Bump dependencies

## 0.0.22 (2025-11-28)

### Features

- Hive Console Usage Reporting (#499)

### Fixes

- make supergraph.{path,key,endpoint} optional (#593)

#### Improve error messages and fix environment variable support for supergraph configuration

- **Fix:** Previously, `supergraph.path` (for file source), and `supergraph.endpoint`/`supergraph.key` (for Hive CDN source) were mandatory in the configuration file. This prevented users from relying solely on environment variables (`SUPERGRAPH_FILE_PATH`, `HIVE_CDN_ENDPOINT`, `HIVE_CDN_KEY`). This has been fixed, and these fields are now optional in the configuration file if the corresponding environment variables are provided.
- **Improved Error Reporting:** If the supergraph file path or Hive CDN endpoint/key are missing from both configuration and environment variables, the error message now explicitly guides you to set the required environment variable or the corresponding configuration option.

This change ensures that misconfigurations are easier to diagnose and fix during startup.

#### Usage Reporting to Hive Console

Hive Router now supports sending usage reports to the Hive Console. This feature allows you to monitor and analyze the performance and usage of your GraphQL services directly from the Hive Console.
To enable usage reporting, you need to configure the `usage_reporting` section in your Hive Router configuration file.

[Learn more about usage reporting in the documentation.](https://the-guild.dev/graphql/hive/docs/router/configuration/usage_reporting)
```yaml
usage_reporting:
  enabled: true
  access_token: your-hive-console-access-token
```

## 0.0.21 (2025-11-28)

### Features

- Subgraph Timeout Configuration (#541)

#### Subgraph Request Timeout Feature

Adds support for configurable subgraph request timeouts via the `traffic_shaping` configuration. The `request_timeout` option allows you to specify the maximum time the router will wait for a response from a subgraph before timing out the request. You can set a static timeout (e.g., `30s`) globally or per-subgraph, or use dynamic timeouts with VRL expressions to vary timeout values based on request characteristics. This helps protect your router from hanging requests and enables fine-grained control over how long requests to different subgraphs should be allowed to run.

#### Rename `original_url` variable to `default` in subgraph URL override expressions.

This change aligns the variable naming with other configuration expressions, such as timeout configuration.

When using expressions to override subgraph URLs, use `.default` to refer to the original URL defined in the subgraph definition.

Example:

```yaml
url:
  expression: |
    if .request.headers."x-region" == "us-east" {
      "https://products-us-east.example.com/graphql"
    } else {
      .default
    }
```

### Fixes

- support `@include` and `@skip` in initial fetch node (#591)
- Fixed an issue where `@skip` and `@include` directives were incorrectly removed from the initial Fetch of the Query Plan.

## 0.0.20 (2025-11-24)

### Features

- support authenticated and requiresScopes directives (#538)

#### Directive-Based Authorization

Introducing directive-based authorization. This allows you to enforce fine-grained access control directly from your subgraph schemas using the `@authenticated` and `@requiresScopes` directives.

This new authorization layer runs before the query planner, ensuring that unauthorized requests are handled efficiently without reaching your subgraphs.

#### Configuration

You can configure how the router handles unauthorized requests with two modes:

- **`filter`** (default): Silently removes any fields the user is not authorized to see from the query. The response will contain `null` for the removed fields and an error in the `errors` array.
- **`reject`**: Rejects the entire GraphQL operation if it requests any field the user is not authorized to access.

To configure this, add the following to your `router.yaml` configuration file:

```yaml
authentication:
  directives:
    unauthorized:
      # "filter" (default): Removes unauthorized fields from the query and returns errors.
      # "reject": Rejects the entire request if any unauthorized field is requested.
      mode: reject
```

If this section is omitted, the router will use `filter` mode by default.

#### JWT Scope Requirements

When using the `@requiresScopes` directive, the router expects the user's granted scopes to be present in the JWT payload. The scopes should be in an array of strings or a string (scopes separated by space), within a claim named `scope`.

Here is an example of a JWT payload with the correct format:

```json
{
  "sub": "user-123",
  "scope": [
    "read:products",
    "write:reviews"
  ],
  "iat": 1516239022
}
```

#### Breaking

Removed `pool_idle_timeout_seconds` from `traffic_shaping`, instead use `pool_idle_timeout` with duration format.

```diff
traffic_shaping:
-  pool_idle_timeout_seconds: 30
+  pool_idle_timeout: 30s
```

##540 by @ardatan

### Fixes

#### Avoid extra `query` prefix for anonymous queries

When there is no variable definitions and no operation name, GraphQL queries can be sent without the `query` prefix. For example, instead of sending:

```diff
- query {
+ {
  user(id: "1") {
    name
  }
}
```

## 0.0.19 (2025-11-19)

### Features

#### Use `hive-console-sdk` to load supergraph from Hive CDN

**Breaking Changes**

The configuration for the `hive` source has been updated to offer more specific timeout controls and support for self-signed certificates. The `timeout` field has been renamed.

```diff
supergraph:
  source: hive
  endpoint: "https://cdn.graphql-hive.com/supergraph"
  key: "YOUR_CDN_KEY"
- timeout: 30s
+ request_timeout: 30s          # `request_timeout` replaces `timeout`
+ connect_timeout: 10s          # new option to control `connect` phase
+ accept_invalid_certs: false   # new option to allow accepting invalid TLS certificates
```

## 0.0.18 (2025-11-18)

### Features

#### JWT claims caching for improved performance

**Performance improvement:** JWT token claims are now cached for up to 5 seconds, reducing the overhead of repeated decoding and verification operations. This optimization increases throughput by approximately 75% in typical workloads.

**What's changed:**
- Decoded JWT payloads are cached with a 5-second time-to-live (TTL), which respects token expiration times
- The cache automatically invalidates based on the token's `exp` claim, ensuring security is maintained

**How it affects you:**
If you're running Hive Router, you'll see significant performance improvements out of the box with no configuration needed. The 5-second cache provides an optimal balance between performance gains and cache freshness without requiring manual tuning.

## 0.0.17 (2025-11-04)

### Fixes

- Trigger release pipeline to fix issues with 0.0.16 release

## 0.0.16 (2025-11-04)

### Fixes

- Internal refactor that prevents the need to create some structs (`ClientRequestDetails`) twice. This change also eliminates the need to have clones

#### Improve the implementation of jwt plugin and expose it to expressions.

The following properties are available in the request object exposed to VRL expressions:
- `request.jwt` will always be an object
- `request.jwt.authenticated` with value of true or false
- `request.jwt.prefix` can either be a string or null (if prefix is not used)
- `request.jwt.token` can be string (when authenticated=true) or null (when authenticated=false)
- `request.jwt.claims` will always be an array (either empty or with values), containing the full JWT token claims payload.
- `request.jwt.scopes` will always be an array (either empty or with values), containing the scopes extracted from the claims

Here are examples on how to use the JWT properties in a VRL expression:

```yaml
## Passes the user-id held in `.sub` claims of the token to the subgraph, or EMPTY
headers:
  all:
    request:
      - insert:
          name: X-User-ID
          expression: |
            if .request.jwt.authenticated == true {
              .request.jwt.claims.sub
            } else {
              "EMPTY"
            }
```

```yaml
## Passes a custom header based on the status of the authentication and the status of the JWT scopes
headers:
 subgraphs:
    accounts:
      request:
        - insert:
            name: X-Can-Read
            expression: |
              if .request.jwt.authenticated == true && includes!(.request.jwt.scopes, "read:accounts") {
                "Yes"
              } else {
                "No"
              }
```
