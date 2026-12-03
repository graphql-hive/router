# P6: Connector router integration

Approved design, based on Hive Router `2df4d2ce`. No planner changes and no opt-in flag. Existing connector schemas run without new YAML. Keep configuration and telemetry keyed by the original subgraph and named `@source`, not by the synthetic fetch service.

## Configuration

`catalog.rest` below is **one map key**, not nested YAML. Apollo uses this flat composite key too. Use it consistently in the source maps; do not accept a second spelling. The names are case-sensitive and come from the schema. A source can have any subset of these settings. All new sections and entries are optional.

```yaml
connectors:
  max_requests_per_operation_per_source: 100
  sources:
    catalog.rest:
      override_url: https://catalog.internal/api
      "$config":
        token: { from_env: CATALOG_API_TOKEN }
        page_size: 50
        use_preview: false

limits:
  connector:
    all:
      http_max_response_size: 4MiB
    sources:
      catalog.rest:
        http_max_response_size: 1MiB

traffic_shaping:
  connector:
    sources:
      catalog.rest:
        request_timeout: 2s
        tls:
          cert_file: certs/catalog-ca.pem
          client_auth:
            cert_file: [certs/catalog-client.pem, certs/catalog-chain.pem]
            key_file: certs/catalog-client.key
        # alternatively, request_timeout: { expression: 'if .request.operation.type == "mutation" { "5s" } else { .default }' }

headers:
  connector:
    all:
      request:
        - propagate: { named: x-request-id }
    sources:
      catalog.rest:
        request:
          - remove: { named: x-legacy-token }
          - insert: { name: x-router, value: hive }
```

To override the example's request budget for that source, add `max_requests_per_operation: 20` inside `connectors.sources.catalog.rest`. No new YAML for plugins, `$context`, `$request`, tracing or mapping logs.

### Source URL and mapping config

- `connectors.sources`: map to source objects, default empty. `override_url`: optional literal absolute HTTP(S) URL string, default absent. Validate scheme, host and port/URI syntax; reject fragments, userinfo, templates and dot path segments for this new setting. It replaces only `@source.http.baseURL`, including its path/query, before normal path and query assembly. It does not replace `@source` headers, path/query expressions or `@connect` settings. Do not evaluate the overridden base template. No fallback to `override_subgraph_urls`, whose `subgraphs.<name>.url` is a GraphQL endpoint and can be a VRL expression. Mirror Apollo's `override_url`, not Hive's GraphQL endpoint object.
- `"$config"`: object with string keys and recursively JSON-compatible values (including arrays, booleans, numbers and null); default `{}`. No merge with other sources, no router config tree exposed. An unused or sourceless connector has `{}`. Use runtime resolution rather than embedding secrets in the expanded schema or query plan. Mirror Apollo's `$config` spelling and types. Use Hive's recursive `{ from_env: NAME, default: value }` marker, not Apollo's `${env.NAME}` interpolation. Missing env without a default warns and removes that property under existing Hive rules. A resolved env value within `$config` stays a string (or a string list when the placeholder default is a list); it is not parsed as JSON. An object consisting solely of `from_env` and optional `default` is reserved for that existing marker shape.
- Named-source overrides do not apply to sourceless HTTP or virtual connectors. Global request and response limits and global connector request headers apply to sourceless HTTP, but not virtual connectors. There is no pseudo-source name for operators to configure.

### Request count and response size

- `connectors.max_requests_per_operation_per_source` and source `max_requests_per_operation`: optional non-negative integers (within the target's `usize` range); absent or null means inherit, and absent at both levels means unlimited. `0` denies all requests in that bucket. Mirror Apollo; its `APOLLO_CONNECTORS_MAX_REQUESTS_PER_OPERATION` is a global fallback, not proposed for Hive. Use the standard `from_env` marker on the YAML key if an env-based fallback is needed.
- Keep one concurrency-safe budget per GraphQL execution, keyed by `(original subgraph, source)` or by individual connector application for sourceless HTTP, like Apollo's separate sourceless buckets. Share it across root aliases, fetch nodes, waves, entities and deferred work. A transport admission costs one, after successful request construction and before the connection slot and breaker. A batch chunk costs one, not one per representation. An open circuit or timeout after admission still consumes the slot; no refund. Virtual mappings and construction failures never reserve. Parallel contenders are admitted in reservation order, not guaranteed GraphQL document order. Other sources and permitted siblings continue. Rejection sends no HTTP, with `REQUEST_LIMIT_EXCEEDED` through the existing root/entity/chunk error path. No shared counters between client operations. Use the operation execution state even with no plugins or coprocessor; explicitly carry it through defer, and use a fresh budget for each execution of subscription event follow-up work if it contains connectors.
- `limits.connector.{all,sources.<key>}.http_max_response_size`: optional Hive `human_size::Size` string, e.g. `512B`, `1MiB`; absence/null inherits `all`; absent at both levels means no cap, as today and in Apollo. Zero permits only an empty response body. Mirror Apollo's section/field names; reuse the size convention of Hive `limits.max_request_body_size`, which limits *inbound* traffic and never supplies this default.
- Bound both HTTP body bytes read (before decompression, excluding framing) and output bytes produced by decompression; do not trust `Content-Length`, buffer an oversized body, or decode it with an unbounded `read_to_end`. Use bounded reading even for chunked/unknown-length responses and bounded output for the existing supported decoders. Same per-call deadline applies to reading and decoding; do not turn a bounded decode into an unbounded blocking task. One byte over gives `CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED`, no mapping of partial data, same null/error placement as other connector failures. Do not count this local policy rejection as an upstream circuit failure. Apollo also limits response body collection at its connector response stage; Hive explicitly defines the cap for both encoded and decoded bytes.

### Timeout, TLS and compression

- `traffic_shaping.connector.sources.<key>.request_timeout`: optional Hive `DurationOrExpression`: a duration string (`2s`, `100ms`) or `{ expression: <VRL string> }`; the latter returns a duration string or integer milliseconds. `.request` is the same client request view as for GraphQL subgraphs; `.default` is the resolved `traffic_shaping.all.request_timeout` in milliseconds. No new connector-global timeout block: absent/null uses `traffic_shaping.all.request_timeout` (default `30s`), preserving P5 behavior. A fresh transport deadline starts when the connector transport is admitted and covers slot wait, connect, response headers and body processing, not plugin callbacks or an entire operation. Hive's outer router/request deadline still applies. Expression compile errors fail runtime construction, resolution errors fail the affected fetch. Apollo uses `traffic_shaping.connector.{all,sources.<key>}.timeout` with duration strings; match its namespace but prefer Hive's existing field name and actual parser shape (a literal string, not `{duration: ...}`).
- `traffic_shaping.connector.sources.<key>.tls`: optional Hive `ClientTLSConfig`, whole source-specific settings; absent/null uses verified native roots and no client cert. `cert_file` is one PEM path or a list, default absent; custom roots replace native roots, not append. `client_auth` is optional; if present both `cert_file` (path or list) and `key_file` (path) are required. Paths resolve relative to the router config file through `FilePath`. `insecure_skip_ca_verification` is a boolean, default `false`; explicit `true` is development-only and warrants a startup warning. Reuse the same rustls builder/errors, without ever inheriting GraphQL TLS settings. Do not share authenticated clients/pools across sources with different credentials. For client auth, require a static HTTPS source origin or a static HTTPS `override_url`: do not offer client identity to an origin selected by a request-time mapping. Keep HTTP/1 behavior unchanged. Apollo places TLS under `tls.connector.{all,sources.<key>}` with `certificate_authorities` and `client_authentication.{certificate_chain,key}` (PEM content/file expansion). Prefer Hive's traffic-shaping placement and file-based fields; no all-source client identity and no second top-level TLS convention.
- **Compression: share defaults and decoder, not subgraph config.** Keep the existing `Accept-Encoding: gzip, deflate, br, zstd` advertisement and transparent response decompression. Do not inherit either `traffic_shaping.all.compression` or per-subgraph compression; no connector request compression or negotiate-policy knobs in P6. The GraphQL POST compression contract is not an upstream REST API contract. The connector owns `Accept-Encoding`, `Content-Encoding` and framing; YAML header rules cannot set them. Unlike Apollo's broader connector traffic shaping (including rate limiting and HTTP/2), do not expose more connector transport knobs now. Keep P5's global connection policy/origin slots and circuit-breaker defaults; do not reinterpret per-subgraph rules or move circuit state to the shared source budget.

### Headers

Mirror Apollo's `headers.connector.{all,sources.<key>}.request` shape and use Hive's `RequestHeaderRule` types. Default is an empty list per scope. Each item is exactly one of:

- `propagate`: `named` and/or `matching` are a string or list of strings (literal header names or regexes respectively); `exclude` is an optional list of regexes; optional `rename` and `default` are strings and follow the existing Hive validation and fallback semantics.
- `remove`: same match spec (`named`, `matching`, `exclude`).
- `insert`: `name` plus exactly one string `value` or VRL `expression`; insertion uses the existing client request expression view and `.subgraph.name` is the original name. No connector-specific VRL extension.

Apply defaults/effective SDL (`@source` then `@connect`), connector `all` request rules in order, then source rules in order. YAML insertion or a successful propagation replaces earlier values for the affected destination (copy all inbound lines on propagation; if a rule matches several names and renames them, retain all its matching values). An unmatched propagation without a usable fallback changes nothing. Use the settled `Content-Type` for body encoding, then compute transport-managed fields. This replacement rule for propagation is connector-only: do not silently change Hive's existing GraphQL header engine behavior. Apply the existing header validation plus connector reserved-field protections to both input and output (including rename and regex rules); never propagate `Host`, `Content-Type` or `Accept` from the client, but allow an explicit `Content-Type`/`Accept` insertion. No `headers.all` or `headers.subgraphs` inheritance, and no `response` stanza. REST response headers may be used in mapping but must not automatically reach GraphQL clients or the subgraph response-header aggregator. This avoids accidental credential and cookie forwarding in shared deployments; document that even connector-wide request rules reach every connector origin.

## Mapping inputs and plugin boundaries

- `$request.headers`: same as Apollo, statically referenced incoming client headers as seen by `ClientRequestDetails`, not the built REST request or its configured/plugin-inserted headers. Keys use lowercase HTTP names; values are arrays of UTF-8 strings in order, no comma joining; skip non-UTF-8 values, omit missing names. Use lowercase in mapping paths (e.g. `$request.headers.'x-request-id'->first`). Dynamic lookup must not expand the accessible header set. Keep the same representation in `$response.headers`, based on the effective connector response; `$status` is its numeric HTTP status. `$request` is available in request and response mappings; no new method, raw body, full URL or JWT fields in that namespace. Virtual mappings have no `$response` or `$status`.
- `$context`: read `SharedRequestContext` even with no native plugins. Its `custom` domain is a flat string-to-JSON map, populated by earlier plugins or coprocessor context patches. Expose only statically referenced top-level custom keys and retain their typed JSON values and nested structures; a missing key is absent, the empty namespace is `{}`. Quote keys that contain punctuation. Do not serialize the type-erased `PluginContext` (`TypeId` to `Any`) or expose Hive's reserved domains (operation, authn, authz, override, telemetry, persisted documents). Add scoped custom-key access to the existing Rust plugin request-context read and write guards, reusing the custom domain and its patch semantics (top-level null deletes, `hive::` keys reserved). The coprocessor already accepts flat JSON context patches: e.g. a `coprocessor.stages.graphql.request` response can set `context: { tenant: { id: "eu" } }`, read as `$context.tenant.id`. Snapshot the referenced keys once before a connector fetch expands aliases/entities and use the same JSON in its request and response mappings; never hold the lock across I/O. Apollo similarly reads named keys from the router customization context, but Hive deliberately exposes only custom JSON keys by default.
- `$env`: As in Apollo, expose statically referenced top-level process environment keys as UTF-8 strings. Unset and non-UTF-8 values are absent. No enumeration, wildcard, dynamic key lookup outside that set, or shell expansion. Resolve these values once per runtime generation; prefer `$config` + `from_env` for credentials scoped to one source. Treat the supergraph as trusted code: it can send visible context, config or env values upstream or return them to clients. Treat those namespaces as sensitive in logs and spans.
- The existing ingress, GraphQL and `on_execute` hooks still run once at their existing boundaries. Do **not** route synthetic fetches through `on_subgraph_execute` or `on_subgraph_http_request` in P6: the former exposes a synthetic GraphQL query and replacement executor, and the latter assumes GraphQL request/error bodies and dedupe. Neither is the connector's REST contract. Apollo has a separate `connector_request_service` plugin boundary and separate connector coprocessor request/response stages.
- No new native plugin hook or connector coprocessor stage. Plugins and the coprocessor can supply values through the existing request context before connector execution.
- **Inbound dedupe:** Connectors follow the same policy as GraphQL subgraphs. Configure the dedupe key to include any incoming headers consumed by connector mappings (`$request.headers`), SDL forwarding, or connector header rules. Per-request `$context` values are not fingerprinted automatically; partition dedupe on the inputs that determine them, or disable dedupe if equivalent context cannot be guaranteed. Outbound GraphQL dedupe and representation dedupe are unchanged.

## Observability

Use Hive's existing `telemetry.tracing` (same exporters/sampling) and `telemetry.metrics` (same exporters/instrument settings). No `telemetry.instrumentation.*.connector` tree. For example, enable the existing `/metrics` exporter and the duration instrument, or use the existing log filter to see mapping-problem counts:

```yaml
telemetry:
  metrics:
    exporters: [{ kind: prometheus, path: /metrics }]
    instrumentation:
      instruments:
        http.client.request.duration:
          attributes: { connector.source.name: true }
log:
  filter: info,router::graphql_execution=debug
```

- Replace the synthetic `graphql.subgraph.operation` span in the connector branch with an internal `graphql.connector.operation` span (`hive.kind` of the same name) per planned fetch; parent of its connector work, including virtual maps. Attach `hive.graphql.subgraph.name` (original), `connector.source.name` when applicable, `connector.coordinate`, and mapped error count `hive.graphql.error.count`. Do not emit generated GraphQL documents or raw mapped errors on this span.
- For each dispatched transport use the existing `http.client` client span and configured trace propagation. Keep stable HTTP attributes such as method, status, protocol, scheme and sizes; add original subgraph and optional source. Use `connector.url.template` only for the static schema path template with authority, query and fragment removed; never include the configured base URL, rendered path/URL or user-agent/header values. Do not use `HttpClientRequestSpan::from_request` unchanged: it currently includes `url.full` and `url.path`. If scheme/host is derived from a secret-bearing template, omit the host and port from span and metric attributes instead of exporting them as arbitrary strings. Report transport failures with stable `error.type`; keep HTTP status separate from mapped connector success (a 404 can be successful under `isSuccess`).
- Reuse `http.client.request.duration` (seconds), `http.client.request.body.size` and `http.client.response.body.size` (bytes) and `http.client.active_requests`. Use existing HTTP dimensions and `subgraph.name` with the original name; allow `connector.source.name` as an optional boolean instrument attribute, off by default to limit cardinality. No coordinate or URL/template as a metric label. Instrument real sends only; slot waits remain in existing connection-limit instruments with original identity and the same safe host rule. Record status on receipt and use existing finish/error accounting so active requests balance and a mixed graph does not count the same call twice. No new custom counter: the histogram count covers HTTP attempts.
- Log one `debug` event per invocation with mapping problems, grouped by `request`, `response` or `virtual`, carrying original subgraph, optional source, coordinate and integer count. Count URL/header templates, path/query/body, `isSuccess`, selection and error mapping consistently, including failures when diagnostics are available. Keep current error-level logs for actual request/transport/invalid-response failures, but replace raw errors/reasons with safe categorical details where interpolation or upstream input can leak values. Rate-limit repeated budget notices by logging at most once per operation/source. Never log raw problem text/paths, values, headers, bodies, context or env; no declared-diagnostics client extension in P6.
- Apollo's logical span is `connect`; its public connector telemetry keys include `subgraph.name`, `connector.source.name`, `connector.http.method` and `connector.url.template`. Apollo exposes `http.client.request.duration` through `telemetry.instrumentation.instruments.connector`, `apollo.router.operations.connectors`, the `apollo.router.schema.connectors` gauge and custom mapping-problem selectors. Mirror portable source/template keys where useful; keep Hive span naming, standard `http.request.method` and shared HTTP instruments. Skip Apollo metrics aliases and programmable telemetry selectors/events.

## Validation, warnings and reload

Extend `HiveRouterConfig` and the existing limits/headers/traffic-shaping config types. Graph-bound connector settings should follow `SupergraphOptions` (including plugin-owned variants) into `RouterSupergraphRuntime::build`. Use strict typed option objects and the same serde/schemars machinery; reject invalid keys/shapes, malformed URL, regex/VRL and invalid TLS files for active sources without echoing secrets. Free-form JSON contents of `$config` are the exception to strict field names. Dormant well-formed source keys warn, not fail, consistent with `schema_state.rs`: schema and config can be rolled out in either order. The generator `bin/router/src/config/config_schema_generator.rs` emits draft 2020-12 and augments the schema for `from_env`; the current augmenter descends into named properties and array items, not `additionalProperties` map values, so extend coverage for typed source entries. Keep the free-form `$config` value schema permissive enough for nested markers without generating overlapping `oneOf` branches. Verify quoted and unquoted dotted YAML keys remain single keys through the actual config loader. Document YAML and migration deltas in Hive Router's configuration reference and runtime semantics in its connector/extensibility docs (the public docs are linked from `README.md`; the reference source is not in this checkout).

During runtime build, classify declared sources and original/synthetic names from connector metadata, not name prefixes. An explicit subgraph-only entry for a connector-only original subgraph or a synthetic service gets one warning per section/name with its connector counterpart where available, not a second generic unknown-subgraph warning. Include `override_subgraph_urls.subgraphs`, `headers.subgraphs`, `traffic_shaping.subgraphs` (including TLS, APQ, dedupe, compression, timeouts, aliases, operation-name forwarding, WebSocket) and `subscriptions.{callback,websocket}.subgraphs`. If an original name also has a real GraphQL executor, keep the entry active for that transport and say it does not cover connectors. Don't warn for shared defaults on mixed graphs or imply those defaults affect REST unless explicitly inherited. Don't classify general router policies like error masking as unsupported transport settings; the connector GraphQL errors keep their original service identity. Warn separately for `demand_control.default_list_size.subgraphs` and `demand_control.subgraphs_budget.subgraphs` entries targeting connector-only original names. Mixed names retain their existing GraphQL behavior. Connector demand-control semantics are deferred to P7. Unknown source keys in each new `sources` map warn once per actual build, not per request; no config values in warnings. Apollo similarly warns when GraphQL-only config explicitly targets connector subgraphs.

Hive loads YAML once at process startup (`lib.rs`); P6 does not add config-file hot reload or independent env/cert watchers. Editing YAML or a referenced environment variable/file requires restarting to guarantee its application. On the existing **supergraph** reload path, resolve settings against the new schema and build clients, headers, env lookups and warnings before publication. A failed build keeps the previous runtime; in-flight and deferred work retain their selected snapshot and budget, and new operations use the new one. Load referenced TLS files while constructing an active runtime, so a subsequent successful schema rebuild can also reread those files. No global mutable connector registry shared between schema generations.

## Acceptance coverage and exclusions

Extend `e2e/src/connectors.rs` with mixed GraphQL/REST fixtures and use existing E2E coprocessor, plugin, TLS and telemetry harnesses. Cover:

1. Same source name in two subgraphs, URL path/query override, typed/secret `$config`, set and unset statically referenced `$env`, multi-value inbound `$request` and JSON `$context` from both Rust and coprocessor. Verify virtual/sourceless behavior and that correctly partitioned concurrent requests with different context do not share data.
2. Shared per-source request limit across two distinct connector applications, parallel aliases and entity batch chunks, including deferred work; zero/inheritance, second-source isolation and a fresh budget on another operation. Check actual mock request counts and partial/null paths rather than which parallel contender wins.
3. Under/exact/over response cap on chunked and compressed bodies, including a small compressed body with oversized decoded output. Per-source fixed/VRL timeouts, body stalls, trusted custom CA and mTLS with a graph/source that cannot reuse the credentials. Confirm default decompression, no default cap and no GraphQL TLS/compression/header inheritance.
4. Connector header ordering, reserved headers, multi-values and no response propagation. Confirm that GraphQL subgraph hooks skip connector fetches and normal operation hooks remain unchanged.
5. Warning on ignored and dormant keys, valid/invalid config schema fixtures, schema swap with a renamed source and in-flight snapshot isolation. Assert exported span hierarchy, accepted HTTP metric counts and redaction of a known secret in paths, headers and mapping problems.

Leave out arbitrary source-default transport config, connector-global TLS or traffic shaping, VRL URL overrides, response-header propagation, retries, rate limiting, HTTP/2 knobs, new connector caching/dedupe, auth signing, schema debug extensions, source-plan exposure, connector-specific coprocessor stages and Apollo-style telemetry customization. None is necessary for this rollout; some would change trust boundaries or need a separate contract. No planner dependency on YAML or transport metadata.

## References

Hive: `bin/router/src/config/{mod,traffic_shaping,headers,limits,override_subgraph_urls,from_env,config_schema_generator}.rs`, `bin/router/src/schema_state.rs`, `bin/router/src/executor/{executors,plugins,request_context}/`, `bin/router/src/telemetry/{metrics,traces}/`, `COMPARISON.md` sections 3.7 and 3.12-3.13. Apollo comparison is behavioral, using the checkout cited in `COMPARISON.md` and the public [runtime config](https://www.apollographql.com/docs/graphos/connectors/deployment/configuration), [headers](https://www.apollographql.com/docs/graphos/connectors/deployment/overriding-headers), [traffic shaping](https://www.apollographql.com/docs/graphos/connectors/performance/traffic-shaping), [TLS](https://www.apollographql.com/docs/graphos/connectors/security/tls), [limits](https://www.apollographql.com/docs/graphos/routing/security/request-limits), [variables](https://www.apollographql.com/docs/graphos/connectors/mapping/variables) and [telemetry](https://www.apollographql.com/docs/graphos/connectors/observability/telemetry) docs.

## Decisions

- Use Apollo's flat `subgraph.source` keys and Hive's `request_timeout` and inline `tls` under `traffic_shaping.connector.sources`.
- Inherit the global request timeout, but not GraphQL TLS, compression or header rules.
- Response caps are opt-in and bound both encoded and decoded bytes.
- No `$env` allowlist; expose only statically referenced environment keys.
- Keep inbound dedupe and document how operators must partition it when mappings use request-specific inputs.
- No new plugin hooks; use the existing custom JSON request context.
- Connector header propagation replaces destination values without changing GraphQL header propagation.
