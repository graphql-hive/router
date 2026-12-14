---
hive-router: minor
---

# Apollo Connectors

The router resolves fields straight from REST APIs declared with `@source` and `@connect` in a subgraph's schema. No GraphQL server is needed behind such a subgraph.

```graphql
extend schema
  @link(
    url: "https://specs.apollo.dev/connect/v0.3"
    import: ["@source", "@connect"]
  )
  @source(name: "rest", http: { baseURL: "https://catalog.example.com" })

type Query {
  plants(limit: Int = 10): [Plant]
    @connect(
      source: "rest"
      http: { GET: "/plants", queryParams: "limit: $args.limit" }
      selection: "$.items { id: sku name: label }"
    )
}
```

## Requirements

- A supergraph composed with Hive composition with Apollo Connectors support or Apollo composition (Rover or GraphOS).
- Connect spec `v0.1` to `v0.4`. A supergraph that links a newer version fails to load.
- No router configuration is needed. Connectors are on as soon as the supergraph declares them.

## Configuration

All settings are optional and keyed by `"<subgraph>.<source>"`.

```yaml
connectors:
  max_requests_per_operation_per_source: 100
  sources:
    catalog.rest:
      override_url: https://catalog.internal/v1
      $config:
        token: { from_env: CATALOG_API_TOKEN }
      max_requests_per_operation: 20
traffic_shaping:
  connector:
    sources:
      catalog.rest:
        request_timeout: 2s
        tls: { cert_file: ./catalog-ca.pem }
limits:
  connector:
    all: { http_max_response_size: 4MiB }
    sources:
      catalog.rest: { http_max_response_size: 1MiB }
headers:
  connector:
    all:
      request:
        - propagate: { named: x-request-id }
    sources:
      catalog.rest:
        request:
          - insert: { name: x-client, value: hive-router }
```

- `connectors.sources.*.override_url`: replaces the source's `baseURL`.
- `connectors.sources.*.$config`: values available as `$config` in mappings. `from_env` is supported.
- `connectors.max_requests_per_operation_per_source` and `connectors.sources.*.max_requests_per_operation`: cap on HTTP requests one operation may make to a source. Not capped by default. Requests over the cap fail with `REQUEST_LIMIT_EXCEEDED`.
- `traffic_shaping.connector.sources.*.request_timeout`: a duration or a VRL expression. Defaults to `traffic_shaping.all.request_timeout`.
- `traffic_shaping.connector.sources.*.tls`: TLS settings for the source, including client certificates.
- `limits.connector.{all,sources.*}.http_max_response_size`: largest response body accepted. It applies to the body as received and again after decompression. Not capped by default, so set it for APIs you do not control.
- `headers.connector.{all,sources.*}.request`: `propagate`, `insert` and `remove` rules for requests to the REST API. They run after the headers declared in the schema and take precedence over them.

Settings for GraphQL subgraphs never apply to connectors: header rules, JWT forwarding, subgraph TLS and URL overrides are not inherited. A GraphQL-only setting that names a connector subgraph logs a warning and is ignored. Only `traffic_shaping.all` (timeout, circuit breaker, connection pool, request deduplication) and `traffic_shaping.max_connections_per_host` are shared. There is no connector-wide `traffic_shaping.connector.all` or TLS setting, so configure the timeout and TLS of each source that needs them.

Coming from Apollo Router: its `router.yaml` does not load as is. Write `{ from_env: NAME }` instead of `${env.NAME}`, and move header rules for REST APIs from `headers.all` to `headers.connector`. Apollo Router v2 applies `headers.all` to connector sources; Hive Router never does. The Apollo keys `debug_extensions`, `expose_sources_in_context`, `preview_connect_v0_*` and `connectors.subgraphs` are rejected.

## Behavior

- An `ID` field always returns a string, as the GraphQL spec requires: `1` from the REST API becomes `"1"`, and so does `1.0`. Integer `ID` values reach mappings as strings too: in `$args`, and in `$this` and `$batch` for entity connectors. A request body built from them sends `"1"`, not `1`. Apollo Router passes the numbers to the REST API unchanged.
- Fields from `@requires` on a connector field are fetched before the connector runs, even when its mappings do not read them.
- A value that does not fit its declared type (`String`, `Int`, `Float`, `Boolean`, an unknown enum value, a non-list where a list is declared) becomes `null`. Custom scalars pass through unchanged.
- An empty response body maps to `null`. So does a body whose content type is neither JSON nor text.
- A connector that returns an interface or union must map `__typename` in its `selection` when the operation needs the concrete type. Otherwise the object is `null` and the error names the connector and the possible types.
- Hive Router and Hive composition with Apollo Connectors support reject URLs that are not valid absolute HTTP(S) URLs after resolution or contain dot segments, reserved headers such as `accept-encoding`, `proxy-connection` and other hop-by-hop headers, literal header values with characters other than visible ASCII, spaces or tabs, a `batch.maxSize` that is not positive, a connector `id` that is not a valid GraphQL name, a connector returning an interface or union before Connect `v0.4`, and unknown sources even on requestless connectors. The router checks dynamic origins after rendering.
- A source `baseURL` may come entirely from configuration, for example `baseURL: "{$env.CATALOG_URL}"`. The value must be an absolute `http` or `https` URL.
- `$this` fields read only by `isSuccess` or `errors` mappings are not fetched for the connector. Select them in the operation or read them in `selection`.
- Circuit breakers are configured by `traffic_shaping.all.circuit_breaker`. Each `@source` has one circuit breaker shared by all its connectors, and a connector without a source has its own. It counts network failures, upstream timeouts, configured status codes and undecodable response bodies. A timeout waiting for a local connection slot does not count.
- `on_subgraph_execute` runs for GraphQL subscription setup, not for connector fetches. A connector can resolve fields on each event or on a plugin's answer, but it cannot start a subscription. Connector errors are operation errors, not a reason to close the client WebSocket.
- Request budgets count every HTTP request of one operation, including all `@defer` parts. For subscriptions the budget starts over on each event.
- By default, concurrent queries share identical in-flight connector requests. The router compares the HTTP method, full URL, all outgoing headers and body before injecting tracing headers. Set `traffic_shaping.all.dedupe_enabled: false` to disable sharing. Mutations never share requests. Each request keeps its own timeout and circuit breaker: when the shared request times out or its source's breaker is open, a waiting request sends its own with the time it has left.
- A response mapping only evaluates the fields the operation requests, plus batch keys and `__typename`. Parts it can't safely skip still run.
- Each evaluation of a mapping has a budget of 64 MiB. It covers the values the mapping builds or returns, and the work it does on the way, such as comparing every pair of two long lists. Values can be nested up to 128 levels deep. Going over fails the field instead of returning `null`: a request mapping fails with `CONNECTOR_FETCH` before anything is sent, a response mapping with `CONNECTOR_RESPONSE_INVALID`.
- A connector that sends one request for many entities (`$batch`) reports a failed request as one error per affected entity. Entities the REST API leaves out of a successful response are `null` without an error.
- A mapping that reads `$request.headers` or `$response.headers` with a computed key (not a string literal) gets nothing. The router warns about it when the supergraph loads.

## Anonymization

`hive_router anonymize supergraph` turns connectors into the GraphQL subgraphs the query planner sees. You can use the result to reproduce query plans, but it no longer contains the REST endpoints or mappings needed to run the connectors.

## Errors

Errors carry the name of the connector subgraph in `extensions.service`, so `error_masking.subgraphs` applies to connectors.

| `extensions.code`                        | When                                                                                                |
| ---------------------------------------- | --------------------------------------------------------------------------------------------------- |
| `CONNECTOR_FETCH`                        | The request could not be built, also when a request mapping goes over its budget, or the response was not successful (by status code or `isSuccess`). |
| `HTTP_CLIENT_ERROR`                      | The request could not be sent or the connection failed.                                             |
| `CONNECTOR_RESPONSE_INVALID`             | The response body could not be decoded, a response mapping went over its budget, or an abstract result has no usable `__typename`.           |
| `CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED` | The body is larger than `http_max_response_size`.                                                   |
| `REQUEST_LIMIT_EXCEEDED`                 | The operation used up its request budget for the source.                                            |
| `REQUEST_CIRCUIT_BREAKER_OPEN`           | The circuit breaker of the connector's source (or of the connector, when it has no source) is open. |
| `GATEWAY_TIMEOUT`                        | The request timed out.                                                                              |
| `CONNECTOR_SUBSCRIPTION_UNSUPPORTED`     | A subscription field is backed by a connector.                                                      |
| `CONNECTOR_INVALID_OPERATION` | The connector fetch or its execution state is invalid. |
| `CONNECTOR_REQUEST_CONTEXT_UNAVAILABLE` | The router could not read the request context. |
| `SUBGRAPH_TIMEOUT_EXPRESSION_RESOLUTION_FAILURE` | The `request_timeout` expression failed. |
| `SUBGRAPH_COST_ESTIMATED_TOO_EXPENSIVE` | Demand control rejected the request. |

## Telemetry

- Traces: each connector fetch is a `graphql.connector.operation` span with `connector.source.name` and `connector.coordinate`. Its HTTP requests are `http.client` spans with `connector.url.template`. Full URLs and header values are never recorded. Error messages an `errors` mapping builds from the response are recorded on spans before error masking, like errors from GraphQL subgraphs.
- Metrics: the `http.client.*` metrics of connector requests carry the `connector.source.name` label. Drop it with `attributes: { connector.source.name: false }` on the instrument.
- Metrics, logs and Hive Console traces use the name of the subgraph that declares the connector.
- Logs carry `subgraph`, `connector_source` and `coordinate`:
  - `error` "connector fetch failed": once per fetch that had failed requests, with the first failure, its HTTP status and the number of failed requests. A response the connector rejects with a status below 500 is not counted.
  - `warn` "connector request budget exhausted": once per operation and source, with the limit.
  - `info` "new supergraph activated": on every load, with the number of connectors and sources.
  - `debug`, target `router::http_client`: every HTTP request and why it failed (`reason`, `http_status`). Target `router::executor`: rejected responses, mapping problems, missing batch items.
  - Header values, URLs and bodies are never logged.
