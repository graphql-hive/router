# Embed Hive Router in an Axum Server

This example runs GraphQL operations on Hive Router from inside an [Axum](https://github.com/tokio-rs/axum) server, without the router's own HTTP server.

```rust
let router = Router::builder(config)
    .plugins(PluginRegistry::new())
    .build()
    .await?;

let response = router
    .execute(
        ExecutionRequest::new("query User($id: ID!) { user(id: $id) { name } }")
            .variable("id", "1")
            .headers(headers),
    )
    .await?;

// on shutdown
router.shutdown().await;
```

`Router` is `Clone + Send + Sync` and `execute` returns a `Send` future, so it runs in any Axum handler.

## How it runs

`build` starts the router on the application's Tokio runtime. Its startup and background work (supergraph polling, JWKS refresh, usage reporting, and plugin background tasks) run on one thread the router owns, `hive-router`. Operations run on the caller's runtime, with no hop to another thread.

The supergraph loads in the background after `build` returns. `Router::is_ready` reports whether it has. Until then, `execute` responds with `503 Service Unavailable`, as the router's HTTP server does. This example serves it at `GET /ready`.

To run an operation against a different supergraph than the configured one, pass it with `ExecutionRequest::supergraph`. Over HTTP a plugin would pick it in `on_http_request`, which doesn't run in-process. With `supergraph.source: plugin`, every operation has to bring one.

## What `execute` runs

`execute` runs the operation through the router's pipeline: client identification, JWT authentication from the passed headers, plugin hooks from `on_graphql_params` on, the coprocessor `graphql.*` stages, authorization, header propagation, planning, execution, the request timeout and usage reporting.

It responds the way the router's HTTP server would, in the GraphQL over HTTP format (`application/graphql-response+json`): validation errors, failed authorization and timeouts are part of the response, with their HTTP status. `execute` returns an error only after `shutdown`, or when a plugin ends the operation with a streamed body.

The HTTP server's own work doesn't run: CORS, CSRF prevention, content negotiation and body limits are the application's job. Neither do `on_http_request` and the coprocessor `router.*` stages.

Not supported yet: subscriptions, queries and mutations to a subgraph over WebSocket (a supergraph whose subgraph resolves to `traffic_shaping` `websocket.execute_mode: websocket` isn't loaded, and the router stays not ready), trace exporters and the Prometheus endpoint. Plugin hooks run on the application's runtime, so a hook that calls `ntex::rt::spawn` panics; background tasks plugins register run on the router's thread and aren't affected. The router doesn't install a rustls crypto provider, so the application does, before it builds the router: the example calls `hive_router::init_rustls_crypto_provider()`. The router doesn't install a tracing subscriber, so its logs go to the application's. Its spans do too, once `RouterBuilder::spans(true)` turns them on. The example passes the request's headers on, so subgraph requests continue the trace an incoming `traceparent` names.

## Run it

```bash
cargo run -p embedded-axum-example
```

```bash
curl -X POST localhost:4000/graphql -d '{"query":"{ __typename }"}'
```
