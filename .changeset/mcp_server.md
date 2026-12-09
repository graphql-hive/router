---
hive-router: minor
---

# MCP server for AI agents

The router can serve the Model Context Protocol, so AI agents (Claude, ChatGPT, IDEs) can call the graph. Every named query and mutation from the configured operations becomes a tool, and a tool call runs through the regular GraphQL pipeline: JWT, authorization, demand control, plugins, coprocessor and usage reporting apply as usual. Usage reports show MCP traffic as client `mcp`, with the tool name as the client version.

```yaml
mcp:
  enabled: true
  operations:
    - directory: ./mcp-operations
```

Tool data lives in GraphQL descriptions, no custom directives. The operation's description is the tool's description and a variable's description describes that input. Either can start with a YAML front matter block for metadata:

```graphql
"""
---
annotations: { openWorldHint: false }
---
Look up one user by id.
"""
query GetUser(
  "The user's id." $id: ID!
  """
  ---
  inject: .request.jwt.claims.tenant_id
  ---
  """
  $tenant: ID!
) {
  user(id: $id, tenant: $tenant) { id name }
}
```

- Operation keys: `name`, `title`, `annotations`, `output_path`, `output_schema`, `meta`. Queries are marked read-only, mutations keep the MCP defaults unless `annotations` says otherwise.
- Variable keys: `examples`, and `inject`, a VRL expression over `.request` (headers, `jwt`) that fills the variable in. The agent never sees or sets it.
- Tools come from a directory of `.graphql` files (a broken operation is skipped), a persisted documents manifest, or a Hive Console app deployment (`hive: { app, version }`, CDN `endpoint` and `key` on the source or from `HIVE_CDN_ENDPOINT` / `HIVE_CDN_KEY`). A manifest and an app deployment are all or nothing, the last good version keeps serving, and a retired app version serves no tools. Sources are re-read every `poll_interval` and checked against the supergraph whenever it changes.
- `mcp.explore` adds opt-in `search`, `introspect`, `validate` and `execute` tools (`execute: queries | all`). They follow the introspection policy.
- `mcp.auth` serves the OAuth protected resource metadata (RFC 9728) and a `WWW-Authenticate` challenge on 401, so MCP clients can find where to log in. Tokens are validated by the `jwt` config, which `mcp.auth` requires (the router won't start without it). With `mcp.auth` set, MCP requests need a valid token issued for `mcp.auth.resource` (its `aud`) even when `jwt.require_authentication` is off, and a tool that hits fields the token's scopes don't cover gets a 403 `insufficient_scope` challenge listing the scopes to ask for. The metadata is served at the path of `mcp.auth.resource` too, for when a proxy puts the endpoint under another path.
- Streamable HTTP, stateless, JSON responses. Protocol versions `2025-03-26` to `2026-07-28`.
