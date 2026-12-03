# Apollo Connectors in Hive Router

Use a supergraph composed with Apollo composition (for example, Rover) with Connect spec v0.1 through v0.4. The router reads the `@source` and `@connect` applications from that supergraph. You do not need to enable connectors in the router configuration.

## Configure a source

Use the original subgraph name and the `@source` name as a single, case-sensitive key. `catalog.rest` below is a single YAML key, not a nested map. Entries under `sources` apply only to named sources. Sourceless HTTP connectors still use the global connector request budget, response size limit, and request header rules. Virtual connectors do not use any of those global HTTP settings.

```yaml
connectors:
  max_requests_per_operation_per_source: 100
  sources:
    catalog.rest:
      override_url: https://catalog.internal/v1
      "$config":
        token: { from_env: CATALOG_API_TOKEN }
        preview: false
      max_requests_per_operation: 20

traffic_shaping:
  connector:
    sources:
      catalog.rest:
        request_timeout: 2s
        tls:
          cert_file: certs/catalog-ca.pem

limits:
  connector:
    all:
      http_max_response_size: 4MiB
    sources:
      catalog.rest:
        http_max_response_size: 1MiB

headers:
  connector:
    sources:
      catalog.rest:
        request:
          - propagate: { named: x-request-id }
```

- `override_url` replaces the scheme, authority, path, and query from `@source.http.baseURL`. The other source and connector URL components still apply. Use a literal HTTP(S) URL without userinfo, a fragment, or `.` and `..` path segments.
- `"$config"` is a JSON object. It supports Hive's `{ from_env: NAME, default: value }` placeholders. An unset variable with no default removes the field; a resolved environment value stays a string, or a list of strings when the default is a list. The mapping receives only its own source's config.
- A request budget counts one transport admission, including one per batch chunk. Aliases, entity hops and deferred fetches share the budget. An open circuit or timeout after admission still counts. Zero denies all HTTP calls in that bucket. Unset inherits the global source budget; if neither is set, there is no cap. A sourceless HTTP connector has its own bucket. Mapping-only connectors do not spend a budget.
- `http_max_response_size` is opt-in and caps both the encoded HTTP body and decoded bytes. Zero permits only an empty body. A source inherits the connector-wide limit when it has no override. This limit is separate from the router's inbound request size limit. Rejection by this cap does not itself count as an upstream failure for the circuit breaker. If the upstream HTTP status matches `error_status_codes`, it still counts as a failure even when the body exceeds the cap.
- `request_timeout` accepts a duration or `{ expression: '<VRL>' }`. `.default` is the evaluated `traffic_shaping.all.request_timeout` in milliseconds. The deadline covers slot wait, connection, and reading and decoding the response. The router's outer request timeout still applies.
- `tls` uses Hive's client certificate configuration. Custom roots replace the default native roots. To add mTLS, set `tls.client_auth.cert_file` and `tls.client_auth.key_file`. Client authentication requires a static HTTPS source origin or HTTPS `override_url`. Certificate paths are relative to the router's config file. `insecure_skip_ca_verification` is for development only.

When migrating from Apollo Router, use Hive `request_timeout` (not `timeout`) and put TLS in `traffic_shaping.connector.sources` rather than a top-level `tls.connector` section. The GraphQL subgraph URL, TLS, compression, and header configuration do not apply to REST requests. Connectors negotiate response compression automatically. The router warns about source keys not declared in the selected supergraph and explicit GraphQL-only settings targeting connectors. It does not add config file, environment, or certificate watchers. A supergraph reload builds and validates new settings before publishing the replacement; work in flight keeps the configuration it started with.

Demand control's operation cost limit and `default_list_size.all` apply to connector fetches. In the current implementation, `subgraphs_budget.all` is checked against each synthetic planning service separately, not against the original subgraph or `@source` total. This behavior is inferred from the code, not covered by an end-to-end test, and may change once demand-control naming is decided. Entries in `default_list_size.subgraphs` and `subgraphs_budget.subgraphs` keyed by a connector-only original name warn and do not target REST fetches. If the same name has a GraphQL executor, those entries still apply to its GraphQL fetches. For a ceiling on REST calls, use the connector request budget above. Error masking uses the original subgraph name.

## GraphQL integration

- Enable `defer` in Hive Router to stream deferred connector fields. Primary and deferred parts can share the same connector list without issuing a second root request. Mutations run serially in document order.
- Progressive `@override` can route a field from a GraphQL subgraph to a connector. Hive supports percentage thresholds and configured labels; Apollo composition 2.14.1 rejects overrides from a connector-enabled subgraph.
- Stored operations resolved by Hive's `persisted_documents` configuration can execute connectors just like inline operations. Queries over `graphql-transport-ws` can also execute connectors. A REST connector is not a subscription event source.
- Connect v0.4 supports type and field connectors on federation `@interfaceObject` types. The planner gets representation inputs from their owners, and a connector returns the fields its mapping supplies.
- Connect v0.5 is [still in preview](https://www.apollographql.com/docs/graphos/connectors/reference/preview-features) and is not supported. See the [end-to-end coverage matrix](../e2e/CONNECTORS_APOLLO_DOCS_COVERAGE.md) for tested scenarios and limits.

## Headers and request context

Connector headers are applied in this order: `@source`, `@connect`, `headers.connector.all.request`, then `headers.connector.sources.<subgraph.source>.request`. A successful propagation or insertion replaces earlier values for its destination. A propagation copies all matching values; an unmatched propagation without a default leaves earlier values in place. Do not put credentials or tenant headers in `headers.connector.all` unless every connector origin should receive them. The router owns framing and compression headers, does not forward client `Host`, `Accept` or `Content-Type`, and does not forward REST response headers to the GraphQL client. You can explicitly insert `Accept` or `Content-Type` for a REST API.

- `$request.headers` exposes only statically referenced incoming header names, in lowercase. Values are ordered arrays of UTF-8 strings. Use `$request.headers.'x-request-id'->first` to select one value.
- `$context` reads statically referenced entries from the request's custom JSON context. For example, a `graphql.request` coprocessor reply can include `context: { tenant: { id: "eu" } }`, read as `$context.tenant.id`. A Rust plugin can call `payload.request_context.write()?.set_custom("tenant", value)` in a pre-execution hook, using the hook's usual error handling. A top-level JSON null deletes the key, and `hive::` keys are reserved. REST fetches do not invoke `on_subgraph_execute` or `on_subgraph_http_request`; ingress, GraphQL, and operation execution hooks still run normally.
- `$env` exposes only statically referenced process environment keys, as UTF-8 strings. Unset keys are absent. The router resolves these values when building each supergraph runtime. Prefer `$config` and `from_env` for source-specific secrets and load only trusted supergraphs: mappings can transmit values from `$config`, `$context` or `$env` to upstream APIs or clients.

If in-flight request deduplication is enabled, include every incoming header used by REST header rules or mappings in `traffic_shaping.router.dedupe.headers.include`, or leave it set to `all`, just as for GraphQL subgraph header propagation. Custom context is not automatically part of the key. Include the request inputs that determine that context in the dedupe key, use an appropriate plugin partition, or disable deduplication if you cannot guarantee that two matching requests have equivalent context.

## Observability

Normal tracing exporters report `graphql.connector.operation` and its `http.client` transport spans. Enable `router::graphql_execution=debug` to see counts of mapping problems, without the values that caused them. HTTP client instruments use `subgraph.name` for the original subgraph. To group an HTTP client instrument by connector source, opt in to its `connector.source.name` attribute under `telemetry.metrics.instrumentation.instruments`.
