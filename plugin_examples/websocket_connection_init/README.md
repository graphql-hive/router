# WebSocket Connection Init

This example plugin authenticates WebSocket connections from a token in their `connection_init` payload, using the `on_websocket_connection_init` hook. The hook runs once per connection, before the router acknowledges it with `connection_ack`, so a refused client never gets the acknowledgement.

## How to run?

From `plugin_examples/websocket_connection_init`:

```bash
cargo run --package websocket-connection-init-plugin-example
```

Then connect with a `graphql-transport-ws` client and send `{"type":"connection_init","payload":{"token":"reader-token"}}`.

## Authenticating the connection

The hook reads the token from the client's `connection_init` payload. Its fields become operation headers according to `websocket.headers`. A connection without a token is closed with `4401`, which `graphql-ws` clients don't retry, and one with an unknown token with `4403`, which they retry with a growing delay:

```rust
let Some(scopes) = self.tokens.get(token) else {
    return payload.end_with_graphql_error(
        GraphQLError::from_message_and_code("Unknown token", "FORBIDDEN"),
        StatusCode::FORBIDDEN, // closes with 4403 "Unknown token"
    );
};
```

A known token marks the connection as authenticated with the token's scopes. `@authenticated` and `@requiresScopes` are then checked against them for every operation of this connection:

```rust
let written = payload.request_context.write().map(|mut write| {
    write
        .authentication()
        .set_authenticated(scopes.iter().cloned());
});
if let Err(err) = written {
    tracing::error!(error = ?err, "failed to write the request context");
    return payload.end_with_graphql_error(
        GraphQLError::from_message_and_code("Internal error", "INTERNAL_ERROR"),
        StatusCode::INTERNAL_SERVER_ERROR,
    );
}
```

The plugin also registers an `on_end` callback, which runs once the connection is closed and logs how it ended.
