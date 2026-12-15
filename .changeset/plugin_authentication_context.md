---
hive-router: major
---

# Plugins can authenticate requests for `@authenticated` and `@requiresScopes`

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

## Breaking: `@authenticated` and `@requiresScopes` are enforced without the `jwt` module

They used to be skipped when the `jwt` module was off. Now a request that nothing authenticated is anonymous: fields with `@authenticated` or `@requiresScopes` are denied for it. To keep skipping them when the `jwt` module is off:

```yaml
authorization:
  directives:
    skip_authentication_rules_without_jwt: true
```

`@policy` is enforced either way, as before.
