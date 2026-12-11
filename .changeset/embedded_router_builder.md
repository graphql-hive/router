---
hive-router: major
---

# Run the router inside another application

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

## What runs for an operation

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

## What doesn't run

These belong to the router's HTTP server, so the application handles them:

- CORS
- CSRF prevention
- Content negotiation (the response is always `application/graphql-response+json`)
- Request body reading, decompression and size limits
- HTTP server metrics, the health and readiness endpoints, and the landing page
- The `on_http_request` plugin hook, so a plugin's `set_supergraph` doesn't apply (see [Choosing the supergraph](#choosing-the-supergraph))
- Coprocessor stages `router.request` and `router.response`

## Persisted documents

`persisted_documents` applies as it does over HTTP. With `require_id`, an operation sent as text gets the `PERSISTED_DOCUMENT_ID_REQUIRED` error response, so an application that passes its clients' operations on keeps its safelist.

`ExecutionRequest::document_id` runs a persisted document:

```rust
let response = router
    .execute(ExecutionRequest::document_id("sha256:abc123").variable("id", "1"))
    .await?;
```

The router looks the id up in the configured storage. The configured `selectors` don't apply to it: they say where an HTTP request carries the id, and here the application names it. An id in `extensions`, such as `persistedQuery.sha256Hash`, is found through the selectors, as over HTTP.

## Choosing the supergraph

An operation runs against the router's configured supergraph. `ExecutionRequest::supergraph` runs it against another one, a `Supergraph` or a snapshot of it:

```rust
let supergraph = Supergraph::from_sdl("variant-a", &sdl, SupergraphOptions::default())?;

let response = router
    .execute(ExecutionRequest::new(query).supergraph(&supergraph))
    .await?;
```

Over HTTP, a plugin picks a supergraph per request with `set_supergraph` in `on_http_request`. That hook doesn't run in-process, so the application picks it instead. Keep the `Supergraph` alive for as long as operations should use it, as a plugin does.

With `supergraph.source: plugin`, the router has no supergraph of its own: every operation needs one, and one without it gets `503 Service Unavailable`.

## Tracing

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

## Not supported yet

- Subscriptions. They get an error response.
- `@defer`. An in-process response is a single one, so an operation that defers something gets a `406` error response (`DEFER_TRANSPORT_NOT_SUPPORTED`) before anything runs.
- Queries and mutations to a subgraph over WebSocket. A supergraph is refused when one of its subgraphs takes subscriptions over WebSocket (`subscriptions.websocket`) and resolves to `traffic_shaping` `websocket.execute_mode: websocket`. The setting alone is fine when no subgraph ends up with it, or when a subgraph overrides it with `http`. A configured supergraph that's refused isn't loaded: the error is logged, the one before it keeps serving, and when there's none the router stays not ready. One passed with the operation gets a `500` response (`SUPERGRAPH_RUNTIME_ERROR`), with the reason in the logs.
- Plugin hooks that call `ntex::rt::spawn`. Hooks run on the application's runtime, so this panics. Background tasks plugins register aren't affected.
- Trace exporters and the Prometheus endpoint. They're skipped with a warning.

## Startup, readiness and shutdown

- The application installs the process's rustls crypto provider before `build`, which returns an error when there's none. `hive_router::init_rustls_crypto_provider()` installs the one the crate is built with, which is AWS-LC by default and the one the router's binary uses, and an application can install another instead. The router doesn't pick one, because there's one per process.
- `build` returns once plugins are initialized and background tasks are running. The router's startup and background work (supergraph polling, JWKS refresh, usage reporting, and plugin background tasks) run on one thread the router owns, which runs an ntex runtime on the application's Tokio runtime. No second Tokio runtime is created.
- The configured supergraph loads in the background after `build` returns. `Router::is_ready` reports when it has. Until then, `execute` responds with `503 Service Unavailable` and a `Retry-After` header, as the HTTP server does, unless the operation brings its own supergraph. With `supergraph.source: plugin` there's nothing to load, so the router is ready once `build` returns.
- `shutdown` refuses new operations, waits for the running ones to finish, then stops the background tasks, flushes telemetry and runs the plugins' `on_shutdown`. Running operations get `http.shutdown_timeout` to finish, as requests to the HTTP server do. Dropping the last `Router` clone stops the router without waiting for it.
- The router doesn't install a tracing subscriber or global OpenTelemetry providers. Its logs go to the application's subscriber, and its metrics are still exported. For spans, see [Tracing](#tracing).

The HTTP server now starts and stops through the same code as an embedded router, so its behavior doesn't change.

Closes https://github.com/graphql-hive/router/issues/1964
