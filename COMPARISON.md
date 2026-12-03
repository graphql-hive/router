# Apollo Connectors: Hive Router `apollo-connectors` branch vs Apollo Router

This compares Hive Router with Apollo Router's Apollo Connectors implementation, its tests, and the official docs.

**P7 status:** Router load expands Rover-composed connectors into one planning subgraph per application without changing the API schema. Root and entity fetches, including `$batch`, share the same request and response pipeline. The [end-to-end matrix](e2e/CONNECTORS_APOLLO_DOCS_COVERAGE.md) records tested integrations and their limits. Section 6 assesses the historical groundwork.

## 0. Scope, sources and method

- Hive Router: branch `apollo-connectors`, original groundwork baseline `25c0d3e7` ("fix clippy lints"). Current status reflects P1 through P7.
- Apollo Router: local checkout `/Users/enisdenjo/Develop/src/github.com/apollographql/router`, branch `dev-v3.x`, commit `5c5276e3`. Paths below without a prefix like `bin/` or `e2e/` refer to that repo (for example `apollo-federation/src/connectors/...`). The Apollo code is Elastic License 2.0 (`LICENSE`, `apollo-federation/Cargo.toml:9`), so any Hive implementation has to stay clean-room. This document describes behavior and copies no code.
- Docs: `https://www.apollographql.com/docs/graphos/connectors/...` (markdown index at `https://www.apollographql.com/docs/graphos/connectors/llms.txt`). Fetched during this analysis.
- Method: The original comparison was by inspection. Hive statuses marked tested refer to the checked-in fixtures and tests added in the implementation phases.

Status legend for the Hive column:

- **parsed at load** / **compiled at load**: declarations decode or expressions compile at supergraph load, independent of HTTP execution.
- **implemented in mapping engine** / **mapping tested**: standalone evaluation, rendering, or analysis exists without HTTP integration.
- **partial**: only part of the named capability is implemented.
- **missing** / **pending**: not implemented.

## 1. Summary of current status

- **Connector declarations load from Rover output.** The fixtures, including `catalog`, `library`, `nodes`, and `batch`, include source SDL, pinned Rover configs, and generated supergraphs under `bin/router/src/query_planner/tests/fixtures/connectors/`. Loader tests cover typed arguments, compiled mappings, and diagnostics for invalid expressions.
- **Root connectors use a separate client built with the router's HTTP stack.** Queries fan out by alias; mutation aliases execute serially. Connector traffic ignores GraphQL subgraph TLS settings, HTTP/2-only policy, URL overrides and request header rules. A Rover-composed runtime fixture tests isolation and alias scheduling.
- **The mapping engine is unit-tested.** It exposes evaluation, diagnostics, template rendering, output shapes, and variable paths. It does not read HTTP or environment data itself.
- **Entity connectors execute through normal federation fetches.** The connector executor deduplicates representations, issues per-item or batched REST requests, and returns alias-keyed entity arrays and item errors for the existing router merge.
- **Cross-feature coverage:** Incremental delivery, progressive override toggling, serial mutations, operation cost enforcement, persisted documents, and queries over WebSocket are tested. Per-original-name connector demand control remains a design gap.

## 2. Architecture comparison

| Aspect | Apollo Router | Hive branch |
|---|---|---|
| Supergraph input | Apollo-composed supergraph with per-graph links and connector applications in `@join__directive` | Typed declarations parsed at load from per-graph links and GraphQL literal args (`query_planner/connectors.rs`). |
| Planning model | **Expansion**: each `@connect` becomes a synthetic subgraph (for example `connectors_Query_users_0`) with derived `@key`s (from `$this`, `$batch`, `entity: true`) and requirements, so the normal planner produces one fetch per connector, entity fetches and dependency ordering (`apollo-federation/src/connectors/expand/mod.rs:105-117`). A newer non-expanding path exists for the incremental planner (`build_connectors_without_expansion`, `expand/mod.rs:49-99`). | Synthetic subgraph expansion is implemented at load (`query_planner/connectors/expand.rs`). The planner builds ordinary fetches keyed by synthetic subgraph name, without the old fetch-attached transport. The dev CLI's planner diagnostics also use expanded state. |
| Request kinds | `RootField` (one per root field and alias), `Entity` (one per representation), `EntityField` (field connector on a type, one per representation and alias), `BatchEntity` (`apollo-federation/src/connectors/runtime/key.rs`, `apollo-router/src/plugins/connectors/make_requests.rs:122-300`) | Root fields, entities, entity fields and batches execute. Both root aliases and aliased `_entities` fetches are supported. |
| Mapping language | `JSONSelection`, version-aware parser and `apply_to` evaluator (`apollo-federation/src/connectors/json_selection/`, grammar in its `README.md`) | Compiled JSONSelection, evaluation, diagnostics, and static analysis in `query_planner/connectors/mapping/`. |
| URL and header templates | `StringTemplate` with JSONSelection expressions in `{}`, encoded URI rendering (`apollo-federation/src/connectors/string_template.rs`) | Compiled `StringTemplate` with separate URI and header render modes for root HTTP requests. |
| Execution hook | Dedicated connector service pipeline (`apollo-router/src/services/connector_service.rs`, `services/connector/request_service.rs`) with telemetry, limits, coprocessor stage and debug | `executor/executors/connector.rs` handles synthetic fetches on the REST dispatch path without invoking GraphQL subgraph hooks. The existing operation hooks and custom request context are available. |

## 3. Feature matrix

### 3.1 Directives, schema and spec parsing

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Read `@join__directive` args on schema, object, interface, field | `apollo-federation/src/connectors/expand/mod.rs`, `models.rs` | parsed at load | `query_planner/connectors.rs` | Reads every graph listed on an application. |
| Per-subgraph connect version via `@join__directive(name:"link")` | `spec/mod.rs` (`ConnectLink`) | parsed at load | `query_planner/connectors.rs` | v0.1 through v0.4. Rover normalizes the v0.1 fixture input to v0.2. |
| Renamed imports and namespaces | `ConnectLink` resolves local directive names | parsed at load | `query_planner/connectors.rs` | Loader tests cover explicit renames, object imports without `as`, and unimported `@connect` under its default and aliased namespaces. |
| `@source(name, http{baseURL, headers, path, queryParams}, errors, isSuccess)` | `spec/source.rs`, `spec/type_and_directive_specifications.rs` | parsed at load | `query_planner/connectors.rs` | Source expressions and templates compile for their graph's Connect version. |
| `@connect(source, id, http, batch, errors, selection, entity, isSuccess)` | `spec/connect.rs` | parsed at load | `query_planner/connectors.rs` | Typed HTTP method and headers; all mappings compile for the declared Connect version. |
| `@connect` on `Query`/`Mutation` fields | yes | tested | `e2e/src/connectors.rs` | Queries and serial mutations. |
| `@connect` on object types (v0.2+) | yes (`Entity` key) | tested | `e2e/src/connectors.rs` | Type-level connectors use `$this` or `$batch`. |
| `@connect` on fields of object types (`$this`) | yes (`EntityField`, implicit requirements) | tested | `e2e/src/connectors.rs` | `$this` paths in the selection and HTTP request mappings contribute to derived keys. Response error and success mappings do not. |
| `@connect` on `@interfaceObject` | `tests/connect_on_type.rs:339` (`connect_on_interface_object`) | tested | `e2e/src/connectors.rs` | The composed `library` fixture covers type and field resolvers and a root connector output that retains both declared keys as non-resolvable. |
| Multiple `@connect` on one type or field (repeatable, multiple keys) | yes | parsed at load | `connectors_supergraph.rs` | Repeatable type connectors are preserved rather than overwritten. |
| Virtual connectors (`http` omitted, v0.4) | mapping-only execution | tested | `e2e/src/connectors.rs` | Applies the selection to an empty object without HTTP. |
| Fail fast at load on invalid or unsupported connectors | composition validation plus router-side parse | partial | `query_planner/connectors.rs`, `query_planner/connectors/expand.rs` | Load and expansion errors report the coordinate, local directive name, and subgraph. Full semantic validation against the schema and request/response context is not implemented. |
| Connector subgraph URL `none` | supported | tested at load | `e2e/src/connectors.rs` | Router starts with a composed supergraph using `none`; it does not register the connector graphs as GraphQL endpoints. |

### 3.2 Requests: URL

Docs: https://www.apollographql.com/docs/graphos/connectors/requests/url

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Methods GET/POST/PUT/PATCH/DELETE | `models/http_json_transport.rs:53-66` | tested | `connector/request.rs`, `e2e/src/connectors.rs` | GET and POST are covered end to end; PUT, PATCH and DELETE have unit coverage. |
| Absolute URL without `@source` | yes; `tests/mod.rs:1562` `test_no_source` | tested | `e2e/src/connectors.rs` | The fixture has a sourceless GET. |
| Absolute `@connect` URL together with `source` | rejected by validation (`validation/test_data/uri_templates/absolute_connect_url_with_source.graphql`) | load rejection tested | `connectors_supergraph.rs` | Without a source, the connect URL requires a static HTTP(S) origin. |
| Template expressions `{...}` with JSONSelection | `string_template.rs`; `testdata/variables.graphql:71` | implemented in mapping engine | `mapping/template.rs` | Templates compile at load and render during request construction. |
| Percent-encoding of expression output | `string_template.rs` (`USER_INPUT`) | tested | `mapping/template.rs`, `e2e/src/connectors.rs` | Both URL interpolation and `http.path` treat delimiters, a literal percent escape and UTF-8 characters as path data. |
| Null or missing values render as empty string | yes (changelog 2024-12-09) | implemented in mapping engine | `mapping/template.rs` | Missing-path problems are retained. |
| Arrays or objects in templates are errors | `string_template.rs` | implemented in mapping engine | `mapping/template.rs` | Use explicit `joinNotNull` for a list of scalars. |
| baseURL with path and query, `/`, `?`, `&` dedup | `models/http_json_transport.rs:127-228` | tested | `connector/request.rs`, `e2e/src/connectors.rs` | Strips URL fragments and rejects `.` and `..` path segments. |
| Userinfo in URL authority | URL validation does not reject userinfo | load acceptance tested | `mapping/template.rs`, `connectors_supergraph.rs` | Accepts userinfo in source base URLs and absolute connect URLs. Rendered source origins still require an HTTP(S) scheme and host. |
| baseURL templating (`{$config...}`, `{$env...}`) | `source_template.interpolate_uri` (`models/http_json_transport.rs`) | tested with unset variables | `connectors_supergraph.rs`, `connector/request.rs` | Dynamic origins are validated after rendering; runtime tests cover referenced environment and source config values. |
| `http.path` (JSONSelection to array of scalars) on `@source` and `@connect` | `extend_path_from_expression` (`models/http_json_transport.rs:231-254`); `tests/url_properties.rs` | tested | `connector/request.rs` | Evaluates both path selections in URL assembly order. |
| `http.queryParams` (JSONSelection to object; arrays repeat; top-level nulls omitted) on `@source` and `@connect` | `extend_query_from_expression` (`models/http_json_transport.rs:256-289`) | tested | `connector/request.rs` | Repeats array parameters in order; a null element produces `key=`. |
| Query param ordering: baseURL, source queryParams, connect URL query, connect queryParams; never deduped or sorted | `models/http_json_transport.rs:190-219`; docs "Query parameters in @source" | tested | `e2e/src/connectors.rs` | The fixture uses the same key in multiple URL components. |
| Pagination via args | generic | implemented | `connector/request.rs` | Request mappings can use root arguments. |

### 3.3 Requests: headers

Docs: https://www.apollographql.com/docs/graphos/connectors/requests/headers and https://www.apollographql.com/docs/graphos/connectors/deployment/overriding-headers

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| `{name, value}` static value | `runtime/http_json_transport.rs:185-245` | tested | `e2e/src/connectors.rs` | Both source and connector headers. |
| `value` with expressions (`Bearer {$config.token}`, `{$args.x->...}`, `{$this.x}`, `{$context.x}`) | `StringTemplate::interpolate`; `tests/mod.rs` | tested | `connector/request.rs` | Hive fails the field on a template or header value error (including CRLF); Apollo logs it and omits the header. |
| `{name, from}` propagation, multi-value | `get_all(from)` (`runtime/http_json_transport.rs:205-214`) | tested | `connector/request.rs`, `e2e/src/connectors.rs` | Copies original request header values. |
| `{name}` shorthand (no `from`/`value`) | rejected (`models/headers.rs` requires exactly one of from/value) | rejected at load | `connectors.rs` | Hive also requires exactly one of `from` or `value`. |
| `@source` headers merged, `@connect` wins by name, even when the connect header is `from` and the client header is missing | `HttpJsonTransport::from_directive` (`models/http_json_transport.rs:68-76`); docs "Overriding headers" | tested | `query_planner/connectors.rs`, `connector/request.rs` | Expansion and executor setup use the same precedence rule. Requests reuse the resulting headers. |
| Reserved headers rejected (Connection, TE, Content-Length, ...) and `from` not allowed for Content-Type/Accept/Host | `models/headers.rs:114-119, 249-263` | load rejection tested | `connectors_supergraph.rs` | |
| Router YAML header rules for connectors (`headers.connector.all/sources.<subgraph>.<source>`), router config wins over SDL | docs overriding-headers; `tests/mod.rs:674, 768, 850, 937` | tested | `e2e/src/connectors/headers.rs` | Connector-only header rules replace earlier values and do not inherit GraphQL rules. |
| Default headers | Content-Type `application/json` when a body mapping is configured (`runtime/http_json_transport.rs:231-243`) | tested | `connector/request.rs`, `e2e/src/connectors.rs` | Content-Type defaults even when the mapping yields no value. Connectors also advertise the same default Accept-Encoding as GraphQL subgraphs. |

### 3.4 Requests: body

Docs: https://www.apollographql.com/docs/graphos/connectors/requests/body

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| `http.body` is a JSONSelection evaluated with the request variables, serialized as JSON | `runtime/http_json_transport.rs:101-125`; `tests/mod.rs:1162` `test_mutation` | tested | `e2e/src/connectors.rs` | JSON and form mutations. |
| Form URL encoding with Content-Type `application/x-www-form-urlencoded` | `runtime/form_encoding.rs` (brackets percent-encoded, null becomes `key=`) | tested | `connector/request.rs`, `e2e/src/connectors.rs` | Form POST plus nested form and null unit coverage. |
| Content-Length on POST/PUT/PATCH | yes | implemented | `connector/request.rs` | Uses the encoded byte length. |
| Missing body mapping output | `runtime/http_json_transport.rs:101-125` | tested | `connector/request.rs` | Missing mapping output sends no body. |

### 3.5 Responses, `isSuccess` and errors

Docs: https://www.apollographql.com/docs/graphos/connectors/responses and https://www.apollographql.com/docs/graphos/connectors/responses/error-handling

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Content types: empty response body is `null`; JSON / `+json` / missing content type is JSON; `text/plain` is a string (charset-decoded); anything else is `null` | `runtime/responses.rs:44-99`; `tests/content_type.rs`; `tests/mod.rs:1213` (empty mutation response) | tested | `connector/response.rs`, `e2e/src/connectors.rs` | Invalid JSON and invalid text encoding produce `CONNECTOR_RESPONSE_INVALID`. |
| Compressed responses | Connector HTTP client negotiates and decompresses responses | tested | `executors/http.rs`, `e2e/src/connectors.rs` | Shares Content-Encoding handling with GraphQL subgraphs. Invalid gzip returns `CONNECTOR_RESPONSE_INVALID`. |
| Selection applied with `$args`, `$this`, `$config`, `$context`, `$status`, `$request`, `$response`, `$env` | `runtime/responses.rs:103-131`, `runtime/inputs.rs` | root runtime tested | `e2e/src/connectors.rs` | HTTP execution supplies `$status`, `$request.headers` and `$response.headers`. The invocation supplies `$args`, `$this`, or `$batch` as appropriate. Virtual connectors have no `$status` or `$response`. See section 3.7 for unset variables. |
| Operation-aware output: aliases, fragments, `@skip`/`@include`, `__typename` injection | `GraphQLDataMapper` (`runtime/responses.rs:254-361`); `tests/mod.rs:1260` `test_selection_set`; changelog 2.15 alias fix | tested | `connector/operation.rs`, `e2e/src/connectors.rs` | The router's existing client projection handles nullability. |
| `isSuccess` (JSONSelection on `@source` and `@connect`, connect wins) | `runtime/responses.rs:363-397`, `validation/test_data/is_success/*` | tested | `e2e/src/connectors.rs` | The connector selection overrides its source; non-booleans count as failure. |
| `errors.message` / `errors.extensions` (connect message wins; extensions source then connect, deep-merged; `code` override) | `map_error` (`runtime/responses.rs:584-676`); `tests/error_handling.rs` (9 tests) | tested | `e2e/src/connectors.rs` | Root errors use connector message precedence and deep-merge source then connector extensions. |
| Default error: message `Request failed`, `code: CONNECTOR_FETCH`, `http.status`, `service`, `connector.coordinate`, `path` | `runtime/responses.rs:595-613`, `runtime/errors.rs:37-58` | tested | `e2e/src/connectors.rs` | Root alias paths, original subgraph service, and a subgraph-prefixed coordinate. |
| Per-item errors (entity index paths, other items succeed) | `MappedResponse::add_to_data` (`runtime/responses.rs:749-776`) | tested | `e2e/src/connectors.rs` | Errors on entity field connectors include the field alias. The router remaps all entity errors to client paths. |
| Transport failures (connection refused, timeout) as GraphQL errors with codes `HTTP_CLIENT_ERROR`, `GATEWAY_TIMEOUT`, `REQUEST_LIMIT_EXCEEDED`, ... | `runtime/errors.rs:146-199`; `tests/mod.rs:548` `basic_connection_errors` | partial | `e2e/src/connectors.rs` | Connection failures, per-call deadlines and open circuits are tested. Request, response, transport, timeout and open-circuit failures log at error level with the original subgraph and connector coordinate. Mapped HTTP status failures are not logged at error level. Source budgets are shared across an operation, including deferred batch chunks. |
| Declared errors `->withError` / `->withWarning`, surfaced under `extensions.connectorErrors` | `runtime/responses.rs`, `apollo-router/src/plugins/connectors/declared_errors.rs` | implemented in mapping engine | `mapping/methods.rs` | Evaluation collects diagnostics separately; response exposure is pending. |
| v0.5 response shape check (`CONNECTORS_RESPONSE_SHAPE`) | `runtime/responses.rs:133-226` | missing | | Preview. |
| Error redaction | `tests/error_handling.rs:493,551`, `tests/mod.rs:1595,1648` | tested with Hive policy | `e2e/src/connectors/integration.rs` | Transport errors omit the upstream URL. Hive error masking selects its policy by original subgraph name; Apollo's connector-specific visibility configuration is not supported. |
| Response size limit (`CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED`) | `apollo-router/src/plugins/connectors/handle_responses.rs:139-160`; `tests/integration/response_size_limits.rs:154,225` | tested | `e2e/src/connectors/transport.rs` | Opt-in cap applies to both encoded and decoded bytes, including chunked responses. |

### 3.6 Mapping language grammar (JSONSelection)

Grammar reference: `apollo-federation/src/connectors/json_selection/README.md` (EBNF at lines 91-121). Docs: https://www.apollographql.com/docs/graphos/connectors/mapping

| Feature | Hive P2 status |
|---|---|
| Named fields, aliases, nested subselections, and unaliased path merges | Parsed and evaluated. An aliased subselection rebinds `$` to `@` and maps arrays per element, including when nested inside a literal. Named fields insert directly; overlapping output keys still merge recursively. |
| Key, variable, `@`, `$`, and `$(...)` paths | Parsed and evaluated; `$` binds at a subselection and `@` tracks the current method input. |
| Optional `?`, `??`, and `?!` | Available from v0.3. Mixed coalescing operators require separate expression groups. |
| Literal paths, quoted keys, comments, and literals by version | Parsed and covered by versioned tests. Earlier alias contexts read quoted names as keys; v0.4 allows bare literals. |
| v0.4 object shorthand, spreads, and separators | Object selections accept all commas or no commas. Arrays still require commas in Apollo's runtime parser. Spreads take paths, including expression paths such as `...$({ id: 1 })`, as in Apollo's runtime parser. |
| Old Hive-only operators and methods | Removed. |
| Load-time compilation | `connectors.rs` stores ASTs, and syntax errors include an argument name and byte offset. |

### 3.7 Mapping variables

Docs: https://www.apollographql.com/docs/graphos/connectors/mapping/variables. Apollo: `apollo-federation/src/connectors/variable.rs:88-130`, `runtime/inputs.rs`.

The evaluator accepts caller-supplied `$args`, `$this`, `$batch`, `$status`, `$response`, `$request`, `$config`, `$context`, and `$env`. It implements `$` / `@` scoping and local `->as` bindings, which can shadow an external name for the rest of the path without modifying the caller's variables. The AST exposes external variable paths, including nested key dependencies and named environment keys. Root execution supplies `$args`, `$request.headers`, and, after an HTTP response, `$status` and `$response.headers`. `$config` is scoped to a named source, `$env` is resolved from statically referenced environment keys at runtime construction, and `$context` exposes only statically referenced custom JSON keys. Native plugins and the existing coprocessor stages can populate that custom domain. `$this` and `$batch` have no root inputs (empty object and array, respectively).

### 3.8 Mapping methods

Public Apollo methods: `apollo-federation/src/connectors/json_selection/methods.rs:229-326` (`lookup`, `is_public`). Non-public "future" methods: `typeof`, `matchIf`, `has`, `keys`, `values`. Docs: https://www.apollographql.com/docs/graphos/connectors/mapping/methods

All public methods in the inspected Apollo Router are implemented in `mapping/methods.rs` and have table-driven coverage for method names, returned values, and failure counts. As in Apollo's runtime, `match` uses `[pattern, value]` pairs, ignores singleton arms, and records an unmatched input as a problem. `[ @, value ]` is the catch-all.

`mapping/shape.rs` describes known output fields, list elements, scalar types, and concrete `__typename` values on separate branches. An opaque spread cannot erase known sibling fields or establish additional fields. The shape analyzer caps combinations of independent alternatives at 64. This is not a full schema-aware type checker.

### 3.9 Entities and planning

Docs: https://www.apollographql.com/docs/graphos/connectors/entities, `.../entities/patterns`, `.../entities/across-subgraphs`

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| One request per root field and per alias, including several connector root fields in one operation | `make_requests.rs:122-200` | tested | `e2e/src/connectors.rs` | Query aliases fan out; mutation aliases run in operation order. |
| Type-level `@connect` with `$this` used for `_entities` | `make_requests.rs:201-285`; `tests/connect_on_type.rs:252` | tested | `e2e/src/connectors.rs` | The library interface-object resolver is a type-level connector. |
| `_entities` requests in parallel, null for failed items | Apollo `tests/mod.rs:261` asserts parallel `/users/1` and `/users/2` | implemented | `connector/entity.rs` | Requests run concurrently. Successful siblings and paths for failed items are covered end to end. |
| `entity: true` root connectors as entity resolvers (`$args` filled from representations) | `make_requests.rs:203-285`; `tests/mod.rs:261`, quickstart tests | tested | `e2e/src/connectors.rs` | Covers concrete and abstract entity return types. |
| Field-level connector on a type (`Product.reviews @connect(GET /products/{$this.id}/reviews)`) | `EntityField` (`make_requests.rs:286-300`); docs variables `$this` | tested | `e2e/src/connectors.rs` | Covers list output and per-alias arguments, defaults and errors. |
| Implicit keys from `$this` / `$batch` / `entity: true` (no `@key` needed) | `validation/test_data/keys_and_entities/valid/basic_implicit_key*.graphql`; docs troubleshooting "valid @key directives" | planner tested | `connectors_supergraph.rs` | Keys use static variable paths, or `__typename` for v0.4 implicit entity connectors without key inputs. |
| Composite and multiple keys | `tests/connect_on_type.rs:899`, `validation/.../composite_key_*` | tested | `connectors_supergraph.rs`, `e2e/src/connectors.rs` | Nested composite keys are matched end to end. Repeatable connector applications are covered by planner tests. |
| `$this` requirements on non-key fields (like `@requires`), `@requires` combined with connectors | `testdata/steelthread.graphql:89`; `tests/mod.rs:298-341` | `$this` tested; GraphQL `@requires` planner tested | `connectors_supergraph.rs`, `e2e/src/connectors.rs` | Connector-only requirements are folded into the synthetic key. See the keyless-root case in section 7. |
| Nested connector fields in the same subgraph | handled by expansion | tested | `e2e/src/connectors.rs` | The catalog list root and nested observation fields chain through ordinary entity hops. |
| Planner-level fetch labels `subgraph.source http: GET /path`, `[BATCH]` prefix | `apollo-router/src/plugins/connectors/tests/query_plan.rs:88,116` | not exposed | | Plans show synthetic service names, not transport labels. |
| Entity fetches to the same subgraph merged into `BatchFetch` | n/a (one synthetic subgraph per connector) | tested | `connectors_supergraph.rs`, `e2e/src/connectors.rs` | A single synthetic service can receive multiple `_entities` aliases. |
| `@defer` with connectors | `tests/samples/enterprise/connectors-defer` | tested | `connectors_supergraph.rs`, `e2e/src/connectors.rs` | A deferred fragment uses a field connector and a batch entity hop without repeating the root list request. The `_entities` response supplies an alternate key alongside another requested field. |
| Progressive `@override` to connectors | `tests/progressive_override.rs` | tested | `connectors_supergraph.rs`, `e2e/src/connectors/integration.rs` | Percentage thresholds are tested in planning. A request label switches between GraphQL and REST at runtime. Rover 2.14.1 rejects overrides from a connector-enabled subgraph. |
| Demand control | `tests/samples/enterprise/connectors-demand-control` | partially tested | `e2e/src/connectors/integration.rs`, `schema_state.rs` | Global list defaults and operation cost limits apply. The current code checks `subgraphs_budget.all` per synthetic service. This is not covered by an e2e test and may change once demand-control naming is decided. Original connector-only overrides warn and do not apply; for mixed names they still apply to GraphQL fetches. |
| Persisted documents | `tests/samples/enterprise/connectors-pqs` | tested | `e2e/src/connectors/integration.rs` | A configured Hive document ID resolves to an operation that calls REST, using Apollo's `extensions.persistedQuery.sha256Hash` shape as the selector. This does not test APQ registration. |
| WebSocket queries and subscriptions | `validation/test_data/subscriptions_with_connectors.graphql` | WebSocket query tested | `e2e/src/connectors/integration.rs` | A query over `graphql-transport-ws` returns connector data and completes. Connectors are not supported as subscription sources. Hive does not separately validate connector subscription declarations at load. |

### 3.10 Batching

Docs: https://www.apollographql.com/docs/graphos/connectors/requests/batching

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Batching is enabled by using `$batch` (no config needed) | `testdata/batch.graphql:66` | tested | `e2e/src/connectors.rs` | Follows the `$batch` paths collected during expansion. |
| `$batch` in `queryParams`, a JSON body, or a URL with `->joinNotNull` | `tests/connect_on_type.rs:15,93` | tested for query params and body | `e2e/src/connectors.rs` | URL templates use the same batch variable. |
| `maxSize` chunking | `tests/connect_on_type.rs:439,517` | tested | `e2e/src/connectors.rs` | Chunks run concurrently. |
| Dedupe repeated representations | `tests/connect_on_type.rs:670,754,1061` | tested | `connectors_supergraph.rs`, `e2e/src/connectors.rs` | Deduplication precedes chunking and also covers representations shared by distinct `_entities` aliases. |
| Match results by key, not position | `runtime/responses.rs:778-830`; `tests/connect_on_type.rs:171,974` | tested | `e2e/src/connectors.rs` | Extra items are ignored. Omitted items return null without an error. |
| Composite-key batches | `tests/connect_on_type.rs:899` | tested | `e2e/src/connectors.rs` | The parcel fixture batches on a scalar and a nested key field. |
| Failed batch requests | One error per request | tested | `e2e/src/connectors.rs` | HTTP failures and non-array mappings null out the chunk and return one error without a GraphQL path. |

### 3.11 v0.4 features: abstract types and virtual connectors

Docs: https://www.apollographql.com/docs/graphos/connectors/mapping/abstract-types and `.../mapping/virtual-connectors`

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Interface or union return with `... disc->match([v, {__typename:"T", ...}])` | v0.4 GA | planner and projection tested | `connectors_supergraph.rs`, `connector/operation.rs` | Projection uses mapped `__typename` to select concrete fragments. Composed fixtures cover abstract planning and interface objects. |
| `__typename` from upstream JSON for abstract types on v0.2/v0.3 | rejected by validation (`validation/test_data/disallowed_abstract_types.graphql`; `validation/schema.rs:71-81`) | missing | | The loader does not validate selection output against the schema. |
| Virtual connectors | v0.4 | tested | see 3.1 | Mapping-only execution. |
| Top-level literal expressions | v0.4 | mapping tested | `mapping/parser.rs` | Object literals, arrays, primitives, and literal paths. |

### 3.12 Router configuration and integrations

Docs: https://www.apollographql.com/docs/graphos/connectors/deployment/configuration, `.../security/*`, `.../performance/traffic-shaping`. Apollo: `apollo-router/src/plugins/connectors/configuration.rs`, `incompatible/*`.

| Feature | Apollo Router | Hive status | Notes |
|---|---|---|---|
| `connectors.sources["subgraph.source"].override_url` | `configuration.rs:66-111` | tested | Replaces the named source base URL. |
| `connectors.sources.*.$config` | `configuration.rs:75-79` | tested | Typed JSON with Hive `from_env` expansion. |
| `max_requests_per_operation_per_source`, per-source `max_requests_per_operation`, env `APOLLO_CONNECTORS_MAX_REQUESTS_PER_OPERATION` | `request_limit.rs`; `tests/mod.rs:106,171` | tested | Both YAML limits are supported, without a separate Apollo environment variable. Sourceless HTTP uses the global connector budget, response cap, and request header rules; virtual connectors do not. |
| `expose_sources_in_context` (`apollo_connectors::sources_in_query_plan`) | `plugin.rs:31, 180-205`; `tests/mod.rs:1807` | missing | |
| `debug_extensions` and `Apollo-Connectors-Debugging` header (`extensions.apolloConnectorsDebugging`) | `plugin.rs:27-29, 83-160`, `runtime/debug.rs`; sample `connectors-debugging` | missing | |
| Traffic shaping per source (timeout, rate limit, HTTP/2) under `traffic_shaping.connector.*` | `tests/integration/traffic_shaping.rs:88,315` | timeout tested | Hive uses `request_timeout` with optional VRL. Rate limiting and HTTP/2 policy knobs are not in scope. |
| TLS per source (`tls.connector.sources.*`) | `incompatible/tls.rs` | tested | Hive uses `traffic_shaping.connector.sources.*.tls` and does not inherit GraphQL certificates or insecure verification settings. |
| Auth: AWS SigV4 per source, coprocessor-provided tokens via `$context` | docs security/auth; `tests/integration/connectors.rs:322` | custom context tested | No AWS SigV4. |
| Coprocessor connector request/response stages | `apollo-router/src/plugins/coprocessor/connector.rs`; `tests/integration/coprocessor.rs:1712,1828` | missing | |
| Plugin hooks around connector requests | `tests/public_plugin.rs` | intentionally excluded | Use existing operation hooks and custom JSON context. |
| Warn about incompatible features (APQ, batching, subgraph headers/tls/traffic shaping, url override) | `incompatible/*.rs`; `tests/integration/connectors.rs` | tested | GraphQL-only overrides and dormant connector source keys warn for the selected runtime. |

### 3.13 Observability and debugging

Docs: https://www.apollographql.com/docs/graphos/connectors/observability/telemetry

| Feature | Apollo Router | Hive status | Notes |
|---|---|---|---|
| Spans and attributes (`subgraph.name`, `connector.source.name`, `connector.http.method`, `connector.url.template`) | `apollo-router/src/plugins/connectors/tracing.rs`, `services/connector_service.rs:40-55`; `tests/mod.rs:1055` | tested | Hive uses `graphql.connector.operation`, redacted `http.client` spans and standard `http.request.method`. |
| Instruments and selectors (mapping problems, status, headers) | docs telemetry; `tests/integration/telemetry/*` | HTTP instruments tested | Existing Hive HTTP instruments, with opt-in source labels. No programmable selectors. |
| Mapping problems and warnings collection | `runtime/mapping.rs` | tested | The executor logs counts by mapping phase, not problem text or paths that may contain upstream data. |
| Query plan labels | yes | missing | See 3.9. |

## 4. Spec version coverage

Apollo compatibility matrix (https://www.apollographql.com/docs/graphos/connectors/getting-started/version-requirements):

| Version | Min Router / build pipeline / federation | Main additions (changelog https://www.apollographql.com/docs/graphos/connectors/reference/changelog) | Hive status |
|---|---|---|---|
| v0.1 | 2.0 / 2.10 / 2.10 | `@connect` on fields, `@source`, `http` with methods, `body`, `headers`, `selection`, `entity: true`, `$args`/`$this`/`$config`/`$context`/`$status`, `->echo`/`->map`/`->match`/`->first`/... Upgraded to v0.2 during composition (`spec/mod.rs:91-139`). | Declarations and legacy grammar compile; root execution uses the common connector executor. |
| v0.2 | 2.3 / 2.11 / 2.11 | `@connect` on types, `$batch` plus `batch.maxSize`, `@connect(id)`, `errors{message,extensions}`, `http.path`/`http.queryParams`, `$request.headers`/`$response.headers`, non-JSON responses, `->joinNotNull` | Type directives, entity and batch requests, and errors execute. |
| v0.3 | 2.8 / 2.12 / 2.12 | `$env`, array/logic/math/coercion methods, `??`/`?!`, `isSuccess` | Root execution evaluates `isSuccess`. `$env` exposes statically referenced UTF-8 values per runtime generation. |
| v0.4 (GA since Router 2.15 / composition 2.14.1) | 2.15.0 / 2.14.1 / 2.14.1 | abstract types, virtual connectors, unified JSON-superset grammar (version-dependent literal semantics), method type-checking, `@interfaceObject` | Virtual root execution, abstract `entity: true` fetches, and interface-object entity resolution are tested end to end. Versioned literal semantics are tested in isolation. |
| v0.5 ([preview](https://www.apollographql.com/docs/graphos/connectors/reference/preview-features)) | Not in the GA matrix | The official changelog stops at v0.4 and the preview page lists no published v0.5 features. | Not supported. |

Method availability is not version-gated in Apollo (changelog 2.14/2.15; `responses.rs:545-551`). Hive selects the mapping grammar per graph for v0.1 through v0.4.

## 5. Test coverage comparison

### 5.1 Size

| Area | Apollo | Hive branch |
|---|---|---|
| JSONSelection parser | `json_selection/parser.rs` (69 tests, many rstest cases per version), `lit_expr.rs` (15) | Versioned grammar and load errors in `mapping/tests.rs` and `connectors_supergraph.rs` |
| JSONSelection apply | `apply_to.rs` (154), methods `methods/public/*.rs` (about 579), `selection_set.rs` (6), 66 json_selection snapshots | Mapping tests for values, all public methods, caller variables, and diagnostics |
| Templates / URL / headers | `string_template.rs` (23), `models/http_json_transport.rs` (21), `runtime/http_json_transport.rs` (7), `header.rs` (15), `runtime/form_encoding.rs` (1) | Template compile and render tests, including encoded URL values and scalar-only interpolation |
| Response handling | `runtime/responses.rs` (18), `handle_responses.rs` (big snapshot) | Content type and decoded values tested in `connector/response.rs`. |
| Composition validation | 67 test schemas, 152 snapshots (`validation/test_data`, `validation/snapshots`) | Hive does not compose; load validates declaration and mapping syntax. |
| Expansion | 66 expansion snapshots (`expand/tests`) | Expanded SDL and query plan snapshots in `query_planner/tests/connectors_supergraph.rs`. |
| Router runtime | `apollo-router/src/plugins/connectors/tests/*` (141 test attributes), integration tests (traffic shaping, size limits, coprocessor, telemetry, connectors), 5 enterprise samples | `e2e/src/connectors.rs` covers root calls, aliases, request and response formats, header isolation, entity hops, batch correlation, partial failures, and defer. |

### 5.2 Scenario mapping (Apollo runtime tests to Hive)

| Apollo test (file:line) | Behavior | Hive equivalent |
|---|---|---|
| `tests/mod.rs:63` `value_from_config` | `$config` in URL and headers | `connectors_emit_redacted_http_spans_and_metrics` |
| `tests/mod.rs:106,171` `max_requests`, `source_max_requests` | request limits | `connectors_share_source_budget_across_fetches_but_not_operations`, `connectors_deferred_batch_chunks_share_the_primary_source_budget` |
| `tests/mod.rs:261` `test_root_field_plus_entity` | root list plus parallel entity requests | `connectors_entity_keys_and_field_calls_by_list_item` covers root and entity requests, dedupe, and partial failures |
| `tests/mod.rs:341` `test_root_field_plus_entity_plus_requires` | `$this` requirements, `@requires` | `connectors_never_send_graphql_to_the_routing_url` covers a non-key `$this` requirement and per-alias arguments and errors |
| `tests/mod.rs:385` `test_entity_references` | entity references from other connectors | none |
| `tests/mod.rs:436` `basic_errors` | non-2xx errors with paths and codes | `connectors_response_formats_and_per_alias_errors` |
| `tests/mod.rs:548` `basic_connection_errors` | transport errors | `connectors_redact_transport_failures`, `connectors_map_timeouts_to_the_root_alias` |
| `tests/mod.rs:588` `test_headers` | from/value/config/context headers, multi-value | Static, config and forwarded values are covered in `connectors_root_aliases_projection_and_header_isolation`, `connectors_layer_header_rules_before_encoding_the_body` and `connectors_emit_redacted_http_spans_and_metrics` |
| `tests/mod.rs:674,768,850,937` | YAML header rules versus SDL headers | `connectors_layer_header_rules_before_encoding_the_body` |
| `tests/mod.rs:1001` `test_args_and_this_in_header` | `$args`/`$this` in headers | none at runtime |
| `tests/mod.rs:1055,1126` | tracing span, operation counter | `connectors_emit_redacted_http_spans_and_metrics` covers Hive spans and HTTP instruments, not an Apollo-specific counter |
| `tests/mod.rs:1162,1213` `test_mutation`, `test_mutation_empty_body` | JSONSelection request body, empty response body | `connectors_mutations_execute_in_document_order` covers JSON and form bodies; `connectors_response_formats_and_per_alias_errors` covers an empty response |
| `tests/mod.rs:1260` `test_selection_set` | aliases, fragments, `@skip`, `__typename` | `connectors_root_aliases_projection_and_header_isolation` and `connector/operation.rs` unit tests |
| `tests/mod.rs:1346` `test_nullability` | null handling, missing fields | none |
| `tests/mod.rs:1383,1427` | default argument values and overrides | `connectors_root_aliases_projection_and_header_isolation` |
| `tests/mod.rs:1471` `test_form_encoding` | form body | `connectors_mutations_execute_in_document_order` |
| `tests/mod.rs:1562` `test_no_source` | absolute URL | `connectors_response_formats_and_per_alias_errors` |
| `tests/mod.rs:1595,1648` | error redaction | `connectors_redact_transport_failures`, `connectors_use_original_subgraph_policy_for_mapped_errors` |
| `tests/mod.rs:1691` `test_interface_object` | `@interfaceObject` | `connectors_resolve_interface_objects_without_losing_concrete_types` |
| `tests/mod.rs:1807` `test_sources_in_context` | context entry | none |
| `tests/mod.rs:1882,2001,2045` | variables, nested input args, undefined args | `connector/operation.rs` tests nested input defaults and explicit nulls |
| `tests/quickstart.rs` (4 queries) | list root, entity, `$this` list | `connectors_entity_keys_and_field_calls_by_list_item` |
| `tests/connect_on_type.rs` (12 tests) | batch, maxSize, dedupe, key matching, compound keys, interface object | `connectors_batch_chunks_unique_keys_and_nulls_omissions`, `connectors_batch_dedupes_nested_composite_keys_across_entity_aliases`, and interface-object coverage |
| `tests/content_type.rs` (13 tests) | blank, text, charset, other, JSON-like | `connectors_response_formats_and_per_alias_errors` |
| `tests/error_handling.rs` (9 tests) | source-only, connect-only, both, partial, redaction | `connectors_response_formats_and_per_alias_errors` tests default, source and combined errors; `connectors_map_sourceless_errors_and_non_boolean_success` tests connect-only errors |
| `tests/url_properties.rs` | `path`/`queryParams` JSONSelection | `connectors_root_aliases_projection_and_header_isolation` |
| `tests/variables.rs` | `$env`, `$config` YAML types | Runtime connector tests cover unset values, typed `$config`, referenced process env keys and custom request context. |
| `tests/progressive_override.rs` | override to connectors | `connectors_route_progressive_overrides_by_request` |
| `tests/public_plugin.rs` | plugin wraps connector request service | none |
| `tests/query_plan.rs` | plan snapshots, `[BATCH]` label | none |
| `apollo-router/tests/integration/traffic_shaping.rs:88,315` | connector timeout and rate limit | `connectors_apply_source_timeout_to_the_body`; no rate limit |
| `apollo-router/tests/integration/response_size_limits.rs:154,225` | size limits | Connector transport tests cover configured caps, including gzip and chunked bodies; `connectors_read_large_bodies_without_a_default_cap` tests the default. |
| `apollo-router/tests/integration/coprocessor.rs:1712,1828` | connector coprocessor stage | none |
| `apollo-router/tests/integration/telemetry/metrics.rs:989-1104`, `apollo_otel_metrics.rs:793,881` | declared errors, histograms | none |
| `apollo-router/tests/samples/enterprise/connectors*` (5) | defer, debugging, demand control, PQs | `connectors_defer_entity_hops_on_the_same_root_list`, `connectors_apply_global_demand_control_before_http_dispatch`, `connectors_run_persisted_documents_by_id_without_a_query`; no debug extension |
| (no Apollo equivalent) | v0.4 interface and union projection with mapped `__typename` | `connector/operation.rs` |
| (no Apollo equivalent) | `isSuccess` accepting HTTP 404 | `connectors_response_formats_and_per_alias_errors` |

P1 replaced the groundwork tests with composed declaration-decoding tests and a router startup test. P4 added root execution coverage. P5 tests connector entity hops against composed fixtures and snapshots a plan with aliased `_entities`.

### 5.3 Planner benchmark

`cargo bench -p hive-router --bench qp_benches -- many_connectors` measures planning after supergraph load and normalization. On an Apple M2 Ultra, 48 scalar root fields took 191.17 microseconds across 48 synthetic services and 63.96 microseconds in one GraphQL service. The entity-heavy case took 273.19 microseconds (Criterion interval: 269.79 to 279.78): one list root, 40 field connectors keyed by `$this.id`, and one `$batch` type connector on the same entity. The plan contains 42 fetches. Fixtures are under `bin/router/fixture/many-connectors/`.

## 6. Assessment of `e2e/CONNECTORS_APOLLO_DOCS_COVERAGE.md`

Historical assessment of the groundwork. It is not current coverage.

What it gets right:

- No Apollo crate is used or vendored. The grammar is hand-written (true, and needed given ELv2).
- The e2e inventory described the 18 groundwork tests in `e2e/src/connectors.rs` before they were removed in P1. The old mapping test count predates P2.
- The default error `code: CONNECTOR_FETCH` plus `extensions.http.status` matches Apollo's `map_error` (`runtime/responses.rs:612`).
- `@connect` headers override `@source` headers by name.
- Null values in URL templates render as empty strings.
- The old tests exercised the v0.4 interface and union doc examples and `$status->match`-based `isSuccess` end to end.

What is wrong, overclaimed or outdated:

1. **"Full" is used for nearly everything.** The old implementation mishandled entities, batching, `$this`, list roots over arrays, aliases and multi-field fetches. There is no e2e test for entities or batching at all, yet both rows say "Full".
2. **"POST + body: Full", "JSON http.body: Full (String template to JSON bytes)".** Apollo's body is a JSONSelection (`body: "username: $args.name"`). The tested format is a non-Apollo dialect and is open to JSON injection.
3. **"Dynamic path segments: Full (`http.path` arrays)", "Advanced / optional / repeated query params: Full (object + ArgTemplate values)".** In Apollo both are JSONSelection strings (`path: "$args.path"`, `queryParams: "id: $args.ids"`). Only the literal `"$args"` matches Apollo.
4. **"Allowed expressions: Full".** Apollo allows any mapping expression inside `{}`. Hive allows only `$args`/`$this`/`$batch` dot paths, and adds non-Apollo bracket indices. There is no percent-encoding, while Apollo encodes every expression result.
5. **"Reusing URL pieces: an absolute `@connect` URL replaces the joined URL".** Apollo rejects absolute connect URLs when `source` is set.
6. **"Header propagation: `{ name }` shorthand".** Not Apollo. Composition requires exactly one of `from`/`value`. The doc also says the connector "does not depend on the router's YAML header rules", but the old executor started from the router-built subgraph headers. Apollo additionally supports `headers.connector.*` YAML rules that take precedence over SDL headers.
7. **"Batch connectors: Full ... one HTTP request when representations <= maxSize".** Apollo needs no `maxSize`, matches results by key, dedupes, and uses `->joinNotNull` or `queryParams`/`body` mappings. Hive needs `maxSize`, matches by position, and its `{$batch.id}` comma-join is implicit and non-Apollo.
8. **"Methods: Full ... Every Apollo-documented method is implemented".** `jsonParse`, `keysToCamelCase`, `keysToCamelCaseDeep`, `trimStart`, `trimEnd`, `as`, `withError` and `withWarning` are missing. `split` and `trim` are listed as "Hive-only extras" although they are public Apollo methods. Variadic `and`/`or`/`mul` and `->map` on non-arrays differ.
9. **"`$response.headers`: available in both `selection` and `errors`".** The old executor did not supply `$response` to `selection`; the old unit test injected it by hand.
10. **"Empty body to `{}`".** Apollo maps an empty body to `null`. Other non-JSON content types become `null` in Apollo, not strings.
11. **"Error handling: default error envelope follows Apollo's contract".** Partial: Apollo's default message is `Request failed` and adds `service`, `connector.coordinate` and a `path`. Hive's message leaks the upstream URL. Errors are not per item.
12. **"Entities: Type-level @connect + list root split + `_entities`: Full", "Connect on Query / on entity types: Full (Field + `entity: true` E2E)".** `entity: true` is never read, and the e2e tests never exercise entity resolution.
13. **Grammar block.** Presents `|`, `---`, `>`, `[n]`, the colon `match` form and `default` as part of "the Apollo grammar". They are Hive inventions that Apollo composition would reject. Missing: `??`/`?!`, `$config`/`$context`/`$env`/`$request`, `->as`, version-dependent semantics, top-level array semantics, `$` versus `@` scoping.
14. **"Preview features (abstract types) - connect/v0.4".** Outdated. v0.4 is GA (Router 2.15, composition 2.14.1). The `preview-features#abstract-type-support` anchors no longer exist; the content moved to `/connectors/mapping/abstract-types`. v0.5 is the current preview.
15. **"Interface return type + `__typename` dispatch (single concrete): Full".** The fixture uses `connect/v0.2` with an interface return, which Apollo composition rejects for versions before v0.4.
16. **Planner tests list `isSuccess` status-list support.** P1 removed that groundwork test.
17. **No mention of** the connect spec version being ignored, runtime selection parsing, BatchFetch merging, multi-root-field fetches, aliases, request limits, `$config`, `override_url`, telemetry or debug extensions.

P7 replaced the historical report with a [trimmed matrix](e2e/CONNECTORS_APOLLO_DOCS_COVERAGE.md) tied to tests against Apollo-composed supergraphs.

## 7. Remaining risks and design issues

- **Planning:** Unknown outputs do not own child fields; an opaque spread cannot establish additional fields. Interface mappings without `__typename` claim only interface fields and add implementer stubs. Union items without `__typename` claim no members. Different coverage for the same type within one mapping uses path-local `@provides` when anchored to a field. P3 removes the legacy planner transport and the node addon's `connectorLabel` and `connectorLookupKey` fields.
- **`@requires` from a keyless connector root (out of scope):** Composition 2.14.1 accepts the connector `inventory` fixture but rejects its plain GraphQL equivalent with `SATISFIABILITY_ERROR` (cannot satisfy `@require` conditions on `Stock.visible`). Neither Hive nor Apollo Router 2.15.0 can plan `{ stock { visible } }` on Hive's expanded supergraph. Apollo 2.15.0 could plan it with its own expansion only because it copied declared keys onto keyless outputs as resolvable, advertising an entity entry the root connector cannot execute. Apollo removed that behavior in 2.19.0 (#9853); the v0.1-v0.3 expander now copies only interface-object keys as non-resolvable. Hive matches current Apollo expansion and tests that planning this query fails.
- **Request building:** Use encoded URL interpolation and serialize mapped JSON values instead of inserting text into JSON. Keep query ordering, multi-value header propagation, and reserved header checks covered as the HTTP path is wired up.
- **Response handling:** Avoid leaking full URLs in default errors. Populate mapping variables from the HTTP exchange, and test alias projection, `isSuccess` and error merging. Optional per-source limits cap both encoded and decoded responses.
- **Entity execution:** Aliased `_entities` fetches are tested with abstract entities. Connector plan and telemetry labels, including Apollo's `[BATCH]` plan prefix, are not exposed.
- **Integration:** GraphQL subgraph header rules stay separate from REST rules. Per-original-name connector demand control needs an explicit attribution contract: aggregating synthetic services by original name changes `subgraphs_budget.all` enforcement, and mixed GraphQL/REST names also need a decision about whether to share a cost bucket. The existing REST call-count budget is independent.

## 8. What is left to do

Milestones are ordered. Inside each milestone, items are roughly in priority order. "Depends on" lists hard prerequisites.

### M0. Decisions and groundwork (done in P1)

1. **Pick the compatibility target**: Apollo-composed supergraphs for connect v0.1 to v0.4 (v0.5 later). Decide to drop the Hive-only dialect (string-template body, list `path`, object `queryParams`, `{name}` headers, `|`/`---`/`>`/`[n]`/`_`/colon match, extra methods), or gate it behind an explicit opt-in. Recommendation: drop it, since nothing composes to it.
2. **Pick the planning model.** Option A (recommended): a clean-room *expansion* step at supergraph load. Every connector becomes a synthetic subgraph with derived keys (`$this`, `$batch`, `entity: true`), requirements for `$this` non-key fields, and a field set limited to what its selection produces. Hive's existing planner then produces correct fetches, entity hops and ordering, and `BatchFetch` stays safe because every synthetic subgraph is distinct. Option B: keep transport-on-fetch-node and teach the planner about connector boundaries (one fetch per connector or alias, entity hops, requirements). Option B touches many planner paths and keeps the heuristics.
3. **Compose fixtures with Rover.** The source SDL, pinned Rover configs, and generated supergraphs for the P1 scenarios are checked in under `bin/router/src/query_planner/tests/fixtures/connectors/`. The scenarios were written from the public docs.
4. Removed the old fixture format, its planner test, and the scratch composition folder.

### M1. Mapping language core (done in P2)

The mapping engine compiles expressions and templates at load, and provides standalone evaluation and shape analysis. Phase 3 consumes the shape and paths; phase 4 consumes evaluation and rendering.

1. Re-implement the JSONSelection parser from the published grammar (README EBNF and docs), version-aware (v0.2 and lower, v0.3, v0.4/v0.5). Parse once at supergraph load and fail fast on errors. Cover:
   - LitExpr everywhere, ExprPath, LitPath, `??`/`?!`.
   - Comma rules, object literals, and aliased subselections.
   - Path spreads, including grouped expressions via `$(...)`.
   - Quoted keys, `?`, comments.
2. Fix the evaluation semantics:
   - Top-level arrays are mapped per element.
   - `$` is the closest enclosing SubSelection, `@` the method input.
   - Unaliased multi-step path plus sub-selection merges into the parent.
   - Single-key rules.
   - Missing keys are None (omitted), not null.
   - Error and warning collection (`problems`) for debugging and telemetry.
3. Variables: `$args`, `$this`, `$batch`, `$status`, `$config`, `$context`, `$env` (only referenced keys), `$request.headers`, `$response.headers` (in selection too), and `->as` locals.
4. Method parity: add `as`, `jsonParse`, `keysToCamelCase`, `keysToCamelCaseDeep`, `trimStart`, `trimEnd`, `withError`, `withWarning`, and the `split` limit. Make `and`/`or`/`mul` variadic. Make `->map` on non-arrays return a list. Support `->first`/`->last` on strings. Match `->match` no-match and default semantics. Remove the non-Apollo methods.
5. Build a table-driven conformance suite from documented examples (docs mapping pages, README examples). Do not copy Apollo's ELv2 test files verbatim.

### M2. Request building (depends on M1)

1. A `StringTemplate` equivalent for URLs and header values: any expression inside `{}`, scalar-only results, null becomes `""`, percent-encoding of expression output, constants trusted, newlines stripped.
2. URL assembly in Apollo order: baseURL (with optional `$config` templating and `override_url`), `@source` `http.path`, the connect path, `@connect` `http.path`, then the queries (baseURL, `@source` queryParams, connect query, `@connect` queryParams), unsorted and unduplicated, with arrays repeated, top-level nulls omitted and null elements encoded as empty values.
3. `http.body` as JSONSelection producing JSON. Form encoding per Apollo rules when Content-Type is exactly `application/x-www-form-urlencoded`. Content-Type defaults when a body mapping is configured.
4. Headers: `value` templates, multi-value `from`, the `@source`/`@connect` merge rule (connect replaces by name even when the client header is missing), reserved and static header restrictions.
5. Stop forwarding router subgraph header rules by default. Add `headers.connector.all` / `headers.connector.sources.<subgraph>.<source>` configuration, with router config taking precedence over SDL (this needs a Hive config design).

### M3. Response handling and errors (depends on M1)

1. Content-type handling per Apollo: empty is null, JSON-ish is JSON, `text/plain` is a string with charset decoding, anything else is null.
2. `isSuccess` semantics (a non-boolean result counts as failure and records a problem).
3. Error shape: message from `errors.message` or `Request failed`, `code` (default `CONNECTOR_FETCH`, overridable), `http.status`, `service`, `connector.coordinate`, deep-merged source then connect extensions, and a GraphQL `path` per item (root field or `_entities/<i>`).
4. Transport failures and timeouts mapped per item (`HTTP_CLIENT_ERROR`, `GATEWAY_TIMEOUT`) instead of failing the whole fetch.
5. Operation-aware output: apply aliases, inline and named fragments, `@skip`/`@include`, and `__typename` injection for concrete types. Alternatively, have the expansion and planner produce subgraph operations the connector output can satisfy, and project aliases in the executor.
6. Response size limits for connector bodies.
7. Declared errors (`->withError`, `->withWarning`) reported out of band (lower priority).

### M4. Planning and execution model (depends on M0.2; uses M2 and M3)

1. One request per root connector field and per alias. Support several connector root fields in one operation.
2. Type-level `@connect` entity resolution: one request per representation, run concurrently, results aligned to the representations, null plus an error for failed items.
3. `entity: true` root connectors as entity resolvers, with `$args` built from the representation keys.
4. Field-level connectors on types (`EntityField`): requirements from `$this` paths, `__typename` set, per-representation and per-alias requests.
5. Implicit keys, multiple keys and connectors per type, composite keys, interfaces and `@interfaceObject`, abstract entities (v0.4).
6. Batching: `$batch` enables batching without config; `maxSize` chunking (concurrent); representation dedupe; key-based result alignment; composite keys; `[BATCH]` label.
7. Keep distinct connector fetches separate through optimization using their synthetic subgraph identities. Remove the legacy fetch transport scaffolding.
8. Virtual connectors (`http` omitted): mapping-only execution against `{}`.
9. Check and add tests for `@defer`, progressive `@override`, demand control and persisted queries together with connectors. (Done in P7.)

### M5. Router integration and configuration (mostly independent; M5.1 depends on M2)

1. `connectors.sources.<subgraph>.<source>`: `override_url`, `$config` (nested YAML, env expansion), `max_requests_per_operation`. Global `max_requests_per_operation_per_source`, and the env var override if wanted.
2. Per-source traffic shaping (timeout, rate limit, HTTP/2) and TLS (CA, client certificates). Keep circuit breaker and connection-limit behavior consistent with subgraphs.
3. Plugin and coprocessor hooks: run end callbacks; define a connector request/response hook (HTTP-level) in the Hive plugin system and, optionally, a coprocessor stage; `$context` population from plugins or coprocessors; optionally expose the list of sources in context.
4. Auth helpers (AWS SigV4) as an optional later item.
5. Warnings for subgraph-level features that do not apply to connector subgraphs (APQ, subgraph URL overrides, subgraph-scoped header, TLS and traffic-shaping config).

### M6. Observability and debugging (depends on M3)

1. Spans and metrics per connector request with `subgraph.name`, `connector.source.name`, `connector.http.method`, `connector.url.template`. Record in `summary`.
2. Mapping problems logged and exposed to telemetry.
3. Optional dev-mode debug extension, equivalent to `Apollo-Connectors-Debugging` / `extensions.apolloConnectorsDebugging`.

### M7. Test parity and docs (runs alongside M1 to M6)

1. E2E suites from composed supergraphs for every row in section 5.2, starting with:
   - quickstart (list root plus entity plus `$this` list)
   - selection set (aliases and fragments)
   - batching (all four styles, maxSize, dedupe, key matching)
   - errors (source, connect, both, transport)
   - content types
   - URL properties
   - headers (SDL plus YAML)
   - variables (`$config`, `$env`, `$context`, `$request`)
   - request limits
   - nullability
   - default arguments
2. Security regression tests: path encoding, header leakage, error message redaction.
3. Rewrite `e2e/CONNECTORS_APOLLO_DOCS_COVERAGE.md` from section 3 of this document, with test references only for scenarios backed by composed fixtures. (Done in P7.)

### Dependency overview

- M0.1 blocks M1.
- M0.2 blocks M4.
- M1 blocks M2 and M3.
- M2 and M3 block most of M7.
- M4 blocks the entity and batching tests.
- M5 and M6 can start after M2 and M3.

P0 for "usable with real Apollo supergraphs" covers:

- M0
- M1.1 to M1.3
- M2.1 to M2.3
- M3.1, M3.3 and M3.5
- M4.1, M4.2 and M4.7
- URL and body encoding, header isolation, and error redaction from section 7

## 9. Open questions and unclear items

- Composition source: today only Apollo composition emits connector `@join__directive` metadata. Whether Hive's own composition will support `@connect`/`@source` (and validate them) decides how much load-time validation the router has to do itself. Not investigated.
- Whether Hive's projection fills in `__typename` for concrete types when the subgraph data lacks it (relevant to M3.5): not checked.
- Resolved in P2: Apollo's runtime ignores singleton `->match` arms despite the README. Use `[@, ...]`.
- Apollo's docs disagree on whether `baseURL` may contain expressions (URL page says no, configuration page shows `{$config.base_path}`, and the code supports templates). Treat as supported.
- Whether the BULB / incremental-planner non-expanding path in Apollo (`expand/mod.rs:49-99`) is a better model for Hive than full expansion is worth a closer look in M0.2.
