# WebSocket Connection Init

This plugin authenticates a WebSocket connection once, before the router sends `connection_ack`. It uses the authenticated user's ID for subgraph requests and the user's ID and scopes for inbound deduplication.

## Run the Example

From `plugin_examples/websocket_connection_init`:

```bash
cargo run --package websocket-connection-init-plugin-example
```

Connect with a `graphql-transport-ws` client and send:

```json
{"type":"connection_init","payload":{"token":"reader-token"}}
```

The token in `router.config.yaml` identifies user `1` with the `read:price` scope. Try a query and a subscription on the same connection:

```graphql
query Prices { me { id } topProducts(first: 1) { price } }
subscription Reviews { reviewAdded { id body } }
```

## Authenticate the Connection

`on_websocket_connection_init` reads the token from the client's read-only payload. The example sets `websocket.headers.source: none` so the token stays out of operation headers. The hook can still read it.

A missing token closes the connection with `4401`, which `graphql-ws` treats as fatal. An unknown token closes it with `4403`, which `graphql-ws` retries with a growing delay. Neither receives an acknowledgement.

For a known token, the hook calls `set_authenticated` with the user's scopes for `@authenticated` and `@requiresScopes`. It stores the user in the connection's plugin context and registers an `on_end` callback to log how the connection ends.

## Partition Requests and Set Subgraph Headers

Inbound deduplication compares operations and selected headers, not the authentication a plugin sets. In `on_graphql_params`, the plugin calls `add_inbound_dedupe_partition` with a hash of the user's ID and scopes so users with different access cannot share a response.

Each operation inherits the connection's authentication and gets its own plugin context. `on_subgraph_execute` reads the connection's user with `payload.context.get_ref::<User>()` and sets `x-user-id` on the subgraph request. `get_mut` only sees entries set by the operation. The hook runs for query fetches and once at subscription setup, not on each event.

The router reuses WebSocket connections to subgraphs, and only the operation that opens one sends its headers. The plugin adds the user to `execution_request.connection_fingerprint`, so users never share a connection opened with another user's `x-user-id`.
