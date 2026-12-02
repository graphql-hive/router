# Apollo Connectors: Hive Router `apollo-connectors` branch vs Apollo Router

This is an analysis document only. It compares what the `apollo-connectors` branch of Hive Router implements against Apollo Router's Apollo Connectors implementation, its tests, and the official docs.

## 0. Scope, sources and method

- Hive Router: branch `apollo-connectors`, HEAD `25c0d3e7` ("fix clippy lints"), 11 commits on top of `49f3cd92`. Everything in `git diff 49f3cd92..HEAD` (64 files, +8511/-16) plus the full files it touches.
- Apollo Router: local checkout `/Users/enisdenjo/Develop/src/github.com/apollographql/router`, branch `dev-v3.x`, commit `5c5276e3`. Paths below without a prefix like `bin/` or `e2e/` refer to that repo (for example `apollo-federation/src/connectors/...`). The Apollo code is Elastic License 2.0 (`LICENSE`, `apollo-federation/Cargo.toml:9`), so any Hive implementation has to stay clean-room. This document describes behavior and copies no code.
- Docs: `https://www.apollographql.com/docs/graphos/connectors/...` (markdown index at `https://www.apollographql.com/docs/graphos/connectors/llms.txt`). Fetched during this analysis.
- Method: I read the code. I did not compile, run or test anything. Anything marked "by inspection" comes from reading the code, not from running it. Where I could not tell, I say so.

Status legend for the Hive column:

- **covered**: implemented in a way that is compatible with Apollo-composed supergraphs, and has a runtime test.
- **partial**: works for a subset of cases or has no runtime test.
- **divergent**: works only with a non-Apollo syntax or semantics (hand-written fixture dialect). An Apollo-composed supergraph would not hit this path, or would get different results.
- **broken**: the code exists, but by inspection the runtime result is wrong.
- **stubbed**: data is parsed or stored, but nothing uses it.
- **missing**: not implemented.

## 1. Summary of current status

- **The fixtures are not Apollo composition output.** Most e2e and planner fixtures use a hand-written dialect that real Apollo composition never produces:
  - `http.body` is a JSON string template (`"{\"title\":\"{$args.title}\"}"`).
  - `http.path` is a GraphQL list (`["v1","widgets"]`).
  - `http.queryParams` is a GraphQL object (`{tenant: "acme"}`).
  - Headers use a `{ name }` shorthand.

  In Apollo all four of `body`, `path`, `queryParams` and header values are JSONSelection strings or templates. Compare `apollo-router/src/plugins/connectors/testdata/mutation.graphql:69` (`body: "username: $args.name"`), `url-properties.graphql:6` (`path: "$(['api', 'v1'])", queryParams: "q: $(1)"`) and `batch-query.graphql:66` (`{$batch.id->joinNotNull(',')}`). Against real Apollo supergraphs, the branch silently sends wrong bodies, drops path segments and query params, and leaves `{$config...}` style template holes in place as literal text.
- **Simple root-field GET connectors work**, as long as they have a single non-aliased root field, a JSON object response and a path or alias selection. So do some error-mapping and v0.4 abstract-type examples. 18 e2e tests cover these.
- **The common list case is broken by inspection.** A root list field over a JSON array with a plain selection (`users: [User] @connect(GET /users, selection: "id name")`, Apollo's most common example) maps to `{id:[...], name:[...]}` instead of a list. Apollo applies the selection to each element of a top-level array.
- **Entities and batching are broken at runtime by inspection, and no e2e test covers them:**
  - A type-level `@connect` without `batch.maxSize` returns `_entities` as an object, not an array, and fetches only the first representation.
  - `entity: true` is ignored.
  - Field-level `$this` connectors overwrite the type's entity connector.
  - Batch results are matched by position, not by key.
  - Parallel entity fetches to the same subgraph get merged into `BatchFetch` nodes, which drop the connector transport. The router then sends a GraphQL request to the placeholder subgraph URL.
- **The planner approach is structurally limited.** The branch keeps the original subgraph and attaches one transport to a fetch node:
  - When a fetch selects several root fields, only the first one runs.
  - Aliases are not respected.
  - Nested connectors on fields of types in the same subgraph never run, except through one narrow "list split" heuristic that needs an explicit `@key`.
  - Apollo instead expands every connector into its own synthetic subgraph with derived keys and requirements (`apollo-federation/src/connectors/expand/mod.rs:105-117`).
- **The mapping language is a custom dialect.**
  - It overlaps a lot with Apollo, but adds non-Apollo operators (`|`, `---`, `>`, `[n]`, `_` match arm, colon match form) and extra methods.
  - It lacks Apollo features: `??`/`?!`, `$config`, `$context`, `$env`, `$request`, `->as`, `->jsonParse`, `->keysToCamelCase(Deep)`, `->trimStart`/`->trimEnd`, `->withError`/`->withWarning`, comma-separated selections, and version-dependent grammar.
  - It gets some core semantics wrong: top-level arrays, `$` inside `->map`, unaliased multi-step path merging.
  - It ignores the declared connect spec version entirely.
- **Router integration is minimal:**
  - Missing: `connectors.sources.*` config (`override_url`, `$config`, request limits), connector-specific header, traffic-shaping and TLS config, telemetry, debug extensions, coprocessor stages, and response size limits.
  - Plugin `on_subgraph_execute` end callbacks are skipped for connector fetches.
  - The router's GraphQL-subgraph header rules leak into calls to third-party REST APIs.
- **Security issues:**
  - Path template values are not percent-encoded, which allows path and query injection.
  - The JSON-string body dialect allows JSON injection.
  - The default error message contains the full upstream URL, including query parameters.
- `e2e/CONNECTORS_APOLLO_DOCS_COVERAGE.md` overclaims a lot. It marks nearly everything "Full", including features that are broken or divergent (section 6).

Overall: a useful proof of concept for single-field REST GETs, but far from parity. Getting to parity needs:

1. A decision on the planning model (expansion versus the current transport-on-fetch-node).
2. A spec-faithful, version-aware JSONSelection implementation.
3. Request building that is compatible with Apollo-composed supergraphs.
4. An entity and batching runtime.

## 2. Architecture comparison

| Aspect | Apollo Router | Hive branch |
|---|---|---|
| Supergraph input | Apollo-composed supergraph with `@join__directive(graphs:[X], name:"connect"/"source"/"link", args:{...})` | Same input. Parsed into `JoinDirectiveDirective.args` as JSON (`bin/router/src/query_planner/federation_spec/join_directive.rs`). |
| Planning model | **Expansion**: each `@connect` becomes a synthetic subgraph (for example `connectors_Query_users_0`) with derived `@key`s (from `$this`, `$batch`, `entity: true`) and requirements, so the normal planner produces one fetch per connector, entity fetches and dependency ordering (`apollo-federation/src/connectors/expand/mod.rs:105-117`). A newer non-expanding path exists for the incremental planner (`build_connectors_without_expansion`, `expand/mod.rs:49-99`). | **Transport on fetch node**: plans against the original subgraph. A `ConnectorPlanBook` keyed by `(subgraph, parent_type, field or "__entity")` (`bin/router/src/query_planner/connector_plan.rs:472-588`) attaches one `ConnectorTransportPlan` to a `FetchNode` (`bin/router/src/query_planner/planner/plan_nodes/mod.rs`), picked from the *first* root field or the single entity type. One heuristic split turns list sub-fields into entity fetches (`planner/fetch/fetch_graph.rs:1713-1843`). |
| Request kinds | `RootField` (one per root field and alias), `Entity` (one per representation), `EntityField` (field connector on a type, one per representation and alias), `BatchEntity` (`apollo-federation/src/connectors/runtime/key.rs`, `apollo-router/src/plugins/connectors/make_requests.rs:122-300`) | Root field (first field only) and `_entities` (first representation, or sequential per representation, or chunks with `$batch`) (`bin/router/src/executor/connectors/runtime.rs:30-178`) |
| Mapping language | `JSONSelection`, parser plus `ApplyTo`, version-aware (`apollo-federation/src/connectors/json_selection/*`, grammar in `README.md`) | Hand-written subset dialect (`bin/router/src/executor/connectors/json_selection.rs`), not version-aware |
| URL and header templates | `StringTemplate` with full JSONSelection expressions in `{}`, percent-encoded output (`apollo-federation/src/connectors/string_template.rs`) | `ArgTemplate` that only recognizes `{$args.`, `{$this.`, `{$batch.`, `{$batch}` prefixes, with no encoding (`connector_plan.rs:111-243`) |
| Execution hook | Dedicated connector service pipeline (`apollo-router/src/services/connector_service.rs`, `services/connector/request_service.rs`) with telemetry, limits, coprocessor stage and debug | Early branch inside `SubgraphExecutorMap::execute` that returns right away (`bin/router/src/executor/executors/map.rs:488-513`) |

## 3. Feature matrix

### 3.1 Directives, schema and spec parsing

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Read `@join__directive` args on schema, object, interface, field | `apollo-federation/src/connectors/expand/mod.rs`, `models.rs` | covered | `federation_spec/join_directive.rs`, `state/supergraph_state.rs` (`schema_join_directives`, `type_join_directives`, `join_directives`) | Int overflow or variables in args only log a warning and drop the args, so the connector silently disappears (`join_directive.rs`). |
| Per-subgraph connect version via `@join__directive(name:"link")` | `spec/mod.rs:56-89` (`ConnectLink`), `connect_spec_from_schema` | missing | none | Hive ignores the `link` join directive and the `@link(url: connect/vX.Y)`. Different subgraphs can use different versions. |
| Renamed imports (`@link(import:[{name:"@connect", as:...}])`) | `ConnectLink` resolves directive names (`spec/mod.rs:79-80`); validation fixture `validation/test_data/renamed_connect_directive.graphql` | missing (unverified) | `connector_plan.rs:480,741` matches the literal names `"source"`/`"connect"` | I did not check how Apollo composition names renamed directives in the supergraph `join__directive`. |
| `@source(name, http{baseURL, headers, path, queryParams}, errors, isSuccess)` | `spec/source.rs`, `spec/type_and_directive_specifications.rs:156-210, 472-530` | partial / divergent | `connector_plan.rs:477-527` | `path`/`queryParams` are parsed as a GraphQL list or object, not as JSONSelection strings. `errors` and `isSuccess` are parsed. |
| `@connect(source, id, http, batch, errors, selection, entity, isSuccess)` | `spec/connect.rs`; spec comment at `type_and_directive_specifications.rs:328-360` | partial | `connector_plan.rs:733-881` | `id` is ignored. `entity` is ignored. `http` is required (returns at `:753`). |
| `@connect` on `Query`/`Mutation` fields | yes | partial | `root_connector_field_hint` (`connector_plan.rs:1181-1193`) | Only the first field of a fetch is executed. |
| `@connect` on object types (v0.2+) | yes (`Entity` key) | broken | registered as `__entity` (`connector_plan.rs:527-548`), runtime `runtime.rs:63-178` | See 3.9. |
| `@connect` on fields of object types (`$this`) | yes (`EntityField`, implicit requirements) | broken | registered both as the field key and as `__entity` (`connector_plan.rs:836-880`) | It overwrites the type-level entity connector. |
| `@connect` on interfaces / `@interfaceObject` | `tests/connect_on_type.rs:339` (`connect_on_interface_object`), `mod.rs:1691` (`test_interface_object`) | partial (registration only) | `connector_plan.rs:550-575` | No runtime test. |
| Multiple `@connect` on one type or field (repeatable, multiple keys) | yes (`validation/test_data/keys_and_entities/valid/multiple_entity_connectors_for_multiple_keys.graphql`) | missing | `by_key.insert` overwrites (`connector_plan.rs:863-880`) | Last one wins. |
| Virtual connectors (`http` omitted, v0.4) | `runtime/http_json_transport.rs:50-58` (`MappingOnly`), `runtime/responses.rs` `handle_mapping_only_response` | missing | `connector_plan.rs:753` returns early | The field falls back to a GraphQL request to the placeholder URL. |
| Fail fast at load on invalid or unsupported connectors | composition validation (`apollo-federation/src/connectors/validation/*`, 67 test schemas, 152 snapshots) plus router-side parse | missing | selections are parsed per request (`runtime.rs:1110`), unknown constructs silently ignored | |
| Connector subgraph URL `none` | Apollo composition emits `@join__graph(url: "none")` (`apollo-router/src/plugins/connectors/testdata/mutation.graphql:49`) | unverified | `map.rs:883` parses the endpoint as `Uri` | All Hive fixtures use `http://127.0.0.1:9/graphql`. Not tested with a real Apollo supergraph. |

### 3.2 Requests: URL

Docs: https://www.apollographql.com/docs/graphos/connectors/requests/url

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Methods GET/POST/PUT/PATCH/DELETE | `models/http_json_transport.rs:53-66` | covered | `connector_plan.rs:883-909`; e2e GET/POST/PUT/PATCH/DELETE tests | |
| Absolute URL without `@source` | yes; `tests/mod.rs:1562` `test_no_source` | partial | `runtime.rs:1055-1066` | No e2e test. |
| Absolute `@connect` URL together with `source` | rejected by validation (`validation/test_data/uri_templates/absolute_connect_url_with_source.graphql`) | divergent | `runtime.rs:1062,1069`, `append_url_path_segment` | Hive lets the absolute URL replace the base URL. |
| Template expressions `{...}` with any mapping expression (`{$args.ids->joinNotNull(",")}`, `{$config.x}`, `{$context.x}`, `{$request.headers.x->first}`, `{$env.X}`) | `string_template.rs:63-130, 189-224`; `testdata/variables.graphql:71` | partial | `ArgTemplate::compile` (`connector_plan.rs:111-184`) | Only `{$args.path}`, `{$this.path}`, `{$batch.path}` and `{$batch}` are recognized. Anything else, including methods after a path, stays as literal text or is looked up as a key. |
| Percent-encoding of expression output | `string_template.rs:344-460` (`USER_INPUT` set encodes everything but `-._~`) | missing (security) | `runtime.rs:1055-1075` | Path values like `a/b`, `../x` or `1?admin=true` go into the URL unencoded. |
| Null or missing values render as empty string | yes (changelog 2024-12-09) | covered | `ArgTemplate::render_with_batch` (`connector_plan.rs:203-243`) | |
| Arrays or objects in templates are errors | `string_template.rs:300-312` | divergent | `connector_json_scalar_as_string` (`connector_plan.rs:263-271`) | Hive stringifies to JSON. `{$batch.id}` comma-joins implicitly (`:246-259`). |
| baseURL with path and query, `/`, `?`, `&` dedup | `models/http_json_transport.rs:127-228` | partial | `join_base_url_path` (`runtime.rs:1068-1075`) | A baseURL query (`https://x/v1?client=router`) is not merged. The path is appended after the query string. |
| baseURL templating (`{$config...}`) | `source_template.interpolate_uri` (`models/http_json_transport.rs:141-151`); docs config page example | missing | `base_url: String` (`connector_plan.rs:299`) | The docs are inconsistent: the URL page says no expressions in baseURL, the configuration page shows `{$config.base_path}`. |
| `http.path` (JSONSelection to array of scalars) on `@source` and `@connect` | `extend_path_from_expression` (`models/http_json_transport.rs:231-254`); `tests/url_properties.rs` | divergent | `path_templates_from_json_array` (`connector_plan.rs:610-623`), `build_connector_request_url` (`runtime.rs:930-970`) | Hive expects a GraphQL list of template strings. An Apollo string like `"$args.path"` is ignored. |
| `http.queryParams` (JSONSelection to object; arrays repeat; nulls omitted) on `@source` and `@connect` | `extend_query_from_expression` (`models/http_json_transport.rs:256-289`) | divergent | `query_param_templates_from_json_value` (`:590-608`), `parse_connect_query_params_from_http` (`:711-730`) | Only the literal string `"$args"` or a GraphQL object literal works. `"id: $args.ids"` is dropped. |
| Query param ordering: baseURL, source queryParams, connect URL query, connect queryParams; never deduped or sorted | `models/http_json_transport.rs:190-219`; docs "Query parameters in @source" | partial | `append_connector_query_params` (`runtime.rs:893-917`) | Hive sorts each group (`runtime.rs:844, 889`) and ignores the baseURL query. |
| Pagination via args | generic | partial | generic | Works only via `$args` templates. |

### 3.3 Requests: headers

Docs: https://www.apollographql.com/docs/graphos/connectors/requests/headers and https://www.apollographql.com/docs/graphos/connectors/deployment/overriding-headers

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| `{name, value}` static value | `runtime/http_json_transport.rs:185-245` | covered | `apply_header_templates` (`runtime.rs:515-536`); e2e `connector_get_sends_static_and_dynamic_headers` | |
| `value` with expressions (`Bearer {$config.token}`, `{$args.x->...}`, `{$this.x}`, `{$context.x}`) | `StringTemplate::interpolate`; `tests/mod.rs:588` `test_headers`, `:1001` `test_args_and_this_in_header` | partial | `ArgTemplate` | Only `$args`, `$this` and `$batch` paths work. |
| `{name, from}` propagation, multi-value | `get_all(from)` (`runtime/http_json_transport.rs:205-214`) | partial | `apply_header_propagation` (`runtime.rs:554-590`) | Hive copies the first value only. It falls back to already-built subgraph headers. |
| `{name}` shorthand (no `from`/`value`) | rejected (`models/headers.rs` requires exactly one of from/value) | divergent | `compile_header_templates` (`connector_plan.rs:946`) | |
| `@source` headers merged, `@connect` wins by name, even when the connect header is `from` and the client header is missing | `HttpJsonTransport::from_directive` (`models/http_json_transport.rs:68-76`); docs "Overriding headers" | partial | `runtime.rs:206-219` | Hive applies source first, then connect. If the connect `from` header is absent, the source value stays (Apollo drops it). |
| Reserved headers rejected (Connection, TE, Content-Length, ...) and `from` not allowed for Content-Type/Accept/Host | `models/headers.rs:114-119, 249-263` | missing | none | |
| Router YAML header rules for connectors (`headers.connector.all/sources.<subgraph>.<source>`), router config wins over SDL | docs overriding-headers; `tests/mod.rs:674, 768, 850, 937` | missing / divergent | `runtime.rs:30-38` uses `execution_request.headers` (`map.rs:506`) | Hive sends the headers built by the *GraphQL subgraph* header rules (`headers.all` / `headers.subgraphs.<name>`) to the REST API, then lets SDL headers override them. Precedence is the reverse of Apollo's, and subgraph-only headers can leak to third-party APIs. |
| Default headers | Content-Type `application/json` only when there is a body (`runtime/http_json_transport.rs:231-243`) | partial | `runtime.rs:202-227` | Hive always overwrites `Accept: application/json`. |

### 3.4 Requests: body

Docs: https://www.apollographql.com/docs/graphos/connectors/requests/body

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| `http.body` is a JSONSelection evaluated with the request variables, serialized as JSON | `runtime/http_json_transport.rs:101-125`; `tests/mod.rs:1162` `test_mutation` | divergent | `body_template_from_json_value` (`connector_plan.rs:911-919`), `build_request_body` (`runtime.rs:594-621`) | Hive treats the body as a string template, so `body: "username: $args.name"` is sent as the literal bytes `username: $args.name`. In the Hive dialect, string values with quotes break or inject JSON. |
| Form URL encoding with Content-Type `application/x-www-form-urlencoded` | `runtime/form_encoding.rs` (brackets percent-encoded, null becomes `key=`) | divergent | `encode_form_urlencoded_body` (`runtime.rs:623-711`) | The JSON object is built through the dialect. Brackets are left unencoded and nulls are skipped. |
| Content-Length on POST/PUT/PATCH | yes | covered (hyper sets it) | | |
| Empty body handling | `tests/mod.rs:1213` `test_mutation_empty_body` | partial | e2e DELETE test | |

### 3.5 Responses, `isSuccess` and errors

Docs: https://www.apollographql.com/docs/graphos/connectors/responses and https://www.apollographql.com/docs/graphos/connectors/responses/error-handling

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Content types: empty body is `null`; JSON / `+json` / missing content type is JSON; `text/plain` is a string (charset-decoded); anything else is `null` | `runtime/responses.rs:44-99`; `tests/content_type.rs` (13 tests) | partial | `parse_upstream_body` (`runtime.rs:1180-1199`) | Hive: an empty body is `{}`, every non-JSON type is a string, non-UTF-8 is an error, there is no charset handling. |
| Selection applied with `$args`, `$this`, `$config`, `$context`, `$status`, `$request`, `$response`, `$env` | `runtime/responses.rs:103-131`, `runtime/inputs.rs` | partial | `apply_selection` (`runtime.rs:1077-1155`) | `$response` is `None` in the selection context (`runtime.rs:1098`), so it only works in `errors`. |
| Operation-aware output: aliases, fragments, `@skip`/`@include`, `__typename` injection | `GraphQLDataMapper` (`runtime/responses.rs:254-361`); `tests/mod.rs:1260` `test_selection_set`; changelog 2.15 alias fix | missing | envelope keyed by `field.name` (`runtime.rs:169`) | Subgraph operations keep client aliases (`ast/selection_item.rs:166`), so aliased connector fields come back null (by inspection). |
| `isSuccess` (JSONSelection on `@source` and `@connect`, connect wins) | `runtime/responses.rs:363-397`, `validation/test_data/is_success/*` | partial | `parse_connector_is_success` (`connector_plan.rs:625-678, 807-812`), `connector_http_considered_success` (`runtime.rs:972-998`) | Hive falls back to 2xx when the expression fails, where Apollo returns false plus a problem. Hive adds a non-Apollo boolean and status-array form. |
| `errors.message` / `errors.extensions` (connect message wins; extensions source then connect, deep-merged; `code` override) | `map_error` (`runtime/responses.rs:584-676`); `tests/error_handling.rs` (9 tests) | partial | `render_connector_error_message` / `render_connector_error_extensions` (`runtime.rs:330-410`), merge (`connector_plan.rs:818-827`, `runtime.rs:1013-1053`) | Hive's merge is shallow (it overwrites `http`). A single-path extensions expression like `$.error` gets wrapped as `{error: ...}` (`runtime.rs:389-396`). A non-string message is JSON-stringified. |
| Default error: message `Request failed`, `code: CONNECTOR_FETCH`, `http.status`, `service`, `connector.coordinate`, `path` | `runtime/responses.rs:595-613`, `runtime/errors.rs:37-58` | partial | `subgraph_response_upstream_connector_error` (`runtime.rs:1013-1053`) | Hive gets the code and `http.status` right. Hive's message is `connector HTTP {url} returned {status}` (`runtime.rs:253`), which leaks the full URL. There is no `service`, `coordinate` or `path`. |
| Per-item errors (entity index paths, other items succeed) | `MappedResponse::add_to_data` (`runtime/responses.rs:749-776`) | missing | `runtime.rs:92, 139` return the first error response for the whole fetch | |
| Transport failures (connection refused, timeout) as GraphQL errors with codes `HTTP_CLIENT_ERROR`, `GATEWAY_TIMEOUT`, `REQUEST_LIMIT_EXCEEDED`, ... | `runtime/errors.rs:146-199`; `tests/mod.rs:548` `basic_connection_errors` | partial | `SubgraphExecutorError::ConnectorExecutionError` (`executors/error.rs`) | The whole fetch fails with `CONNECTOR_EXECUTION_ERROR`. |
| Declared errors `->withError` / `->withWarning`, surfaced under `extensions.connectorErrors` | `runtime/responses.rs:424-523`, `apollo-router/src/plugins/connectors/declared_errors.rs` | missing | | |
| v0.5 response shape check (`CONNECTORS_RESPONSE_SHAPE`) | `runtime/responses.rs:133-226` | missing | | Preview. |
| `include_subgraph_errors` style redaction | `tests/error_handling.rs:493,551`, `tests/mod.rs:1595,1648` | unverified | | Not checked whether Hive's subgraph error masking applies to connector errors. |
| Response size limit (`CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED`) | `apollo-router/src/plugins/connectors/handle_responses.rs:139-160`; `tests/integration/response_size_limits.rs:154,225` | missing | `read_body` (`runtime.rs:1247-1254`) reads without a bound | |

### 3.6 Mapping language grammar (JSONSelection)

Grammar reference: `apollo-federation/src/connectors/json_selection/README.md` (EBNF at lines 91-121). Docs: https://www.apollographql.com/docs/graphos/connectors/mapping

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| NamedSelection: `field`, `alias: path`, `alias: { ... }`, nested sub-selections | parser.rs, apply_to.rs | partial | `parse_named_field` (`json_selection.rs:708-778`) | |
| Top-level JSON array input: the selection is applied to each element | README FAQ "What about arrays?" | broken | `apply_selection_to` (`json_selection.rs:1518-1560`) | `id name` against `[{...},{...}]` gives `{id:[..],name:[..]}`. |
| Unaliased multi-step path plus sub-selection merges fields into the parent (`choices->first.message { role content }`) | README lines 380-410; changelog 2024-10-01 | divergent | `json_selection.rs:740` | Hive aliases it to the last key (`message`). |
| PathSelection root (`$.results { ... }`), VarPath, KeyPath, AtPath, ExprPath `$(...)` | yes | partial | `runtime.rs:1124-1146`, `parse_head` (`json_selection.rs:512-563`) | |
| `$` = value of the closest enclosing SubSelection; `@` = method input (each element in `->map`/`->filter`/`->find`) | README lines 640-720; docs variables page | divergent | `scoped_ctx` (`json_selection.rs:1357-1363`) | Hive rebinds `$` to the element inside `->map`/`->filter`/`->find`. |
| Optional `?` (null becomes None, errors silenced) | README PathTail | partial | `Step::Optional` | Approximate. |
| Null-coalescing `??` and none-coalescing `?!` (v0.3+) | README LitOpChain; changelog 0.3 | missing | | |
| LitPath (`"abc"->first`, `[1,2]->last`, `{a:1}.a`) | README LitPath | partial | `maybe_chain_steps_on_lit` (`json_selection.rs:364-430`) | |
| Object literal shorthand `{ a }`, spread `...expr` (any LitExpr in v0.4) | v0.4 grammar | partial | `parse_object_inner` (`json_selection.rs:310-362`), spread (`:715-724`) | Spread only takes a path. `...{ a: 1 }` and `...$args` style LitExpr spreads are not parsed. |
| v0.4 unified grammar: LitObject equals SubSelection, commas all-or-nothing, whitespace-separated object literals | README lines 123-170 | partial | | Hive SubSelections do not accept commas. Hive object literals *require* commas. |
| Version-dependent literals (`currencyCode: "USD"` is a property access in v0.3 and a literal in v0.4; `true`/`null` likewise) | changelog "Migrating from v0.3"; `parser.rs:394-396, 773-775` | divergent | `parse_head` | Hive reads strings as v0.4 literals and keywords as v0.3 keys, whatever the declared version. |
| Quoted keys `$."x-y"`, `.'x-y'` | yes | covered | `json_selection.rs:589-596` | |
| `#` comments | yes | covered | `strip_hash_comments` | |
| `->as($var)` local variable binding | `methods/public/as.rs`, `known_var.rs` `Local` | missing | | |
| Hive-only: `|` coalesce, `---` default, ` > ` path step, `[n]` index, `_` match default arm, `match(200: 'a')` colon form | not Apollo grammar | divergent | `json_selection.rs:603-660, 480-485, 1470` | Composition would reject these. They only work with hand-written supergraphs. |
| Selections precompiled at load | yes (parsed at schema load) | missing | parsed per request (`runtime.rs:1110`, `:307-330`), `Regex::new` per `->matches` call (`json_selection.rs:1102`) | |

### 3.7 Mapping variables

Docs: https://www.apollographql.com/docs/graphos/connectors/mapping/variables. Apollo: `apollo-federation/src/connectors/variable.rs:88-130`, `runtime/inputs.rs`.

| Variable | Apollo availability | Hive status | Notes |
|---|---|---|---|
| `$args` | everywhere in `@connect` | partial | Works in templates and selection. Schema default argument values are not applied (Apollo `tests/mod.rs:1383,1427`). |
| `$this` | non-root connectors | broken | Only in templates and selection for `_entities`, and only from the representation (key fields). Field-level connector requirements are not planned. |
| `$batch` | type-level `@connect` | partial / divergent | Needs `batch.maxSize`. Projection is comma-joined. |
| `$status` | selection and errors | covered | |
| `$response.headers` | selection and errors | partial | Errors only (`runtime.rs:1098`). |
| `$request.headers` | everywhere | missing | |
| `$config` | everywhere (per-source YAML `$config`) | missing | |
| `$context` | everywhere (coprocessor or plugin context) | missing | |
| `$env` (v0.3+) | everywhere | missing | |
| `$` / `@` | see 3.6 | partial / divergent | |

### 3.8 Mapping methods

Public Apollo methods: `apollo-federation/src/connectors/json_selection/methods.rs:229-326` (`lookup`, `is_public`). Non-public "future" methods: `typeof`, `matchIf`, `has`, `keys`, `values`. Docs: https://www.apollographql.com/docs/graphos/connectors/mapping/methods

| Methods | Hive status | Notes |
|---|---|---|
| `echo`, `map`, `match`, `first`, `last`, `slice`, `size`, `entries`, `jsonStringify`, `joinNotNull`, `filter`, `find`, `eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `not`, `in`, `contains`, `get`, `toString`, `parseInt`, `add`, `sub`, `mul`, `div`, `mod`, `split`, `trim`, `and`, `or` | partial | Present in `apply_method` (`json_selection.rs:930-1123`), with these differences: `and`/`or`/`mul` take only the first argument (Apollo is variadic); `->map` on a non-array returns None (Apollo wraps it in a list, changelog 2025-01-31); `->first`/`->last` do not work on strings; `split` has no limit argument; `joinNotNull` defaults to `,`; `->match` with no match returns None and has no `[default]` single-element arm (Apollo README lines 900-916); `eq` compares objects by JSON string. |
| `as`, `jsonParse`, `keysToCamelCase`, `keysToCamelCaseDeep`, `trimStart`, `trimEnd`, `withError`, `withWarning` | missing | jsonParse and keysToCamelCase* were added in Router 2.14, trimStart/trimEnd in 2.15. Methods are not version-gated. |
| Hive-only: `default`, `concat`, `keys`, `values`, `hasKey`, `count`, `sum`, `avg`, `min`, `max`, `length`, `parseFloat`, `parseBool`, `toLowerCase`, `toUpperCase`, `replace`, `matches` | divergent | Apollo composition rejects unknown methods. `keys`/`values` exist in Apollo only as non-public methods. |
| Method type-checking and shape analysis | missing | Apollo `ArrowMethodImpl::shape` (`methods.rs:121-145`). Only matters for load-time validation. |

### 3.9 Entities and planning

Docs: https://www.apollographql.com/docs/graphos/connectors/entities, `.../entities/patterns`, `.../entities/across-subgraphs`

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| One request per root field and per alias, including several connector root fields in one operation | `make_requests.rs:122-200` | broken | `root_connector_field_hint` (`connector_plan.rs:1181-1193`), `runtime.rs:52-58` | Only the first field of a merged root fetch is executed. The others come back null. Aliases are ignored. |
| Type-level `@connect` with `$this` used for `_entities` | `make_requests.rs:201-285`; `tests/connect_on_type.rs:252` | broken | `runtime.rs:63-178`, `entity_connector_field_hint` (`connector_plan.rs:965-980`) | Without `batch.maxSize`, or with a single representation, the response is `{"_entities": <object>}` and only the first representation is fetched (`runtime.rs:154-170`). `Value::take_entities` needs an array (`executor/response/value.rs:139-151`), so the data is dropped. |
| `_entities` requests in parallel, null for failed items | Apollo `tests/mod.rs:261` asserts parallel `/users/1` and `/users/2` | missing | sequential loop (`runtime.rs:112-145`), the first error aborts everything | |
| `entity: true` root connectors as entity resolvers (`$args` filled from representations) | `make_requests.rs:203-285`; `tests/mod.rs:261`, quickstart tests | stubbed / missing | the `entity` arg is never read | |
| Field-level connector on a type (`Product.reviews @connect(GET /products/{$this.id}/reviews)`) | `EntityField` (`make_requests.rs:286-300`); docs variables `$this` | broken | registered as the type's `__entity` (`connector_plan.rs:836-880`); no planner support | A field connector can overwrite the type-level connector. HashMap insert order: type directives first, then fields. |
| Implicit keys from `$this` / `$batch` / `entity: true` (no `@key` needed) | `validation/test_data/keys_and_entities/valid/basic_implicit_key*.graphql`; docs troubleshooting "valid @key directives" | missing | `join_type_entity_key_selection` needs `join__type(key:)` (`connector_plan.rs:1135-1179`) | |
| Composite and multiple keys | `tests/connect_on_type.rs:899`, `validation/.../composite_key_*` | missing | `connector_plan.rs:1157-1163` takes the first token of the key | |
| `$this` requirements on non-key fields (like `@requires`), `@requires` combined with connectors | `testdata/steelthread.graphql:89`; `tests/mod.rs:298-341` | missing | | |
| Nested connector fields in the same subgraph (non-list parent) | handled by expansion | missing | only `should_split_field_to_connector_entity_fetch` for list parents (`connector_plan.rs:1100-1136`) | The coverage heuristic reads the *first* `{...}` block of the root selection (`:1072-1095`). With nested sub-selections it uses the wrong level, and it counts alias targets as covered. |
| Planner-level fetch labels `subgraph.source http: GET /path`, `[BATCH]` prefix | `apollo-router/src/plugins/connectors/tests/query_plan.rs:88,116` | partial | `apollo_plan_label` (`connector_plan.rs:401-444`), Display (`plan_nodes/mod.rs`) | No `[BATCH]` prefix. Bracket paths display as dotted. |
| Entity fetches to the same subgraph merged into `BatchFetch` | n/a (one synthetic subgraph per connector) | broken | `optimize_parallel_node` (`planner/query_plan/optimize.rs:629`), `plan.rs:1276` passes `connector_transport: None` | Parallel entity fetches (for example Product and Price in the ecommerce fixture) become a GraphQL request to the placeholder URL. |
| Plan cache rehydration via `connector_lookup_key` | n/a | covered | `map.rs:488-496` | |
| `@defer` with connectors | `tests/samples/enterprise/connectors-defer` | unverified | | |
| Progressive `@override` to connectors | `tests/progressive_override.rs` | unverified | | |
| Demand control (`@cost`, `@listSize`) | `tests/samples/enterprise/connectors-demand-control` | unverified | | |
| Persisted queries | `tests/samples/enterprise/connectors-pqs` | unverified | | |
| Subscriptions are rejected | `validation/test_data/subscriptions_with_connectors.graphql` | missing (no check) | | Composition should already block this. |

### 3.10 Batching

Docs: https://www.apollographql.com/docs/graphos/connectors/requests/batching

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Batching is enabled by using `$batch` (no config needed) | `testdata/batch.graphql:66` | broken | needs `batch.maxSize` (`connector_plan.rs:694-709`, `runtime.rs:64`) | Without `maxSize`, `{$batch...}` fails with "used without batch context". |
| `$batch.id` in `queryParams` (repeated), in body (`ids: $batch.id`), in URL with `->joinNotNull` | `tests/connect_on_type.rs:15,93` | divergent | | Only the Hive dialect `{$batch}` / `{$batch.id}` (implicit comma-join) works. |
| `maxSize` chunking | `tests/connect_on_type.rs:439,517` | partial | `runtime.rs:68` | Chunks run sequentially. |
| Dedupe repeated representations | `tests/connect_on_type.rs:670,754,1061` | missing | | |
| Match results by key value, not position; unmatched become null; extra items ignored | `runtime/responses.rs:778-830`; `tests/connect_on_type.rs:171,974` | broken | `map_upstream_json_to_connector_output` (`runtime.rs:418-470`) | Hive matches by position and errors when the lengths differ. |
| Composite-key batches | `tests/connect_on_type.rs:899` | missing | | |

### 3.11 v0.4 features: abstract types and virtual connectors

Docs: https://www.apollographql.com/docs/graphos/connectors/mapping/abstract-types and `.../mapping/virtual-connectors`

| Feature | Apollo Router | Hive status | Hive refs | Notes |
|---|---|---|---|---|
| Interface or union return with `... disc->match([v, {__typename:"T", ...}])` | v0.4 GA | partial | e2e `connector_resolves_interface_list_with_match_and_spread`, `connector_resolves_union_with_match_at_catchall_error` | The doc examples work. Not supported: the `$ { __typename: $("Book") author }` branch form, `[@, null]` drop semantics (Hive keeps the element and skips the merge), and the `$(name ?? null)->match` discriminator (no `??`). |
| `__typename` from upstream JSON for abstract types on v0.2/v0.3 | rejected by validation (`validation/test_data/disallowed_abstract_types.graphql`; `validation/schema.rs:71-81`) | divergent | e2e `connector_returns_interface_type_with_typename_dispatch` (fixture uses `connect/v0.2`) | |
| Virtual connectors | v0.4 | missing | see 3.1 | |
| Paste JSON as selection (top-level any LitExpr) | v0.4 | partial | | Top-level object literals work through `Head::Lit`. Arrays and primitives are not checked. |

### 3.12 Router configuration and integrations

Docs: https://www.apollographql.com/docs/graphos/connectors/deployment/configuration, `.../security/*`, `.../performance/traffic-shaping`. Apollo: `apollo-router/src/plugins/connectors/configuration.rs`, `incompatible/*`.

| Feature | Apollo Router | Hive status | Notes |
|---|---|---|---|
| `connectors.sources.<subgraph>.<source>.override_url` | `configuration.rs:66-111` | missing | Hive's subgraph URL override does not affect `@source` base URLs. |
| `connectors.sources.*.$config` | `configuration.rs:75-79` | missing | |
| `max_requests_per_operation_per_source`, per-source `max_requests_per_operation`, env `APOLLO_CONNECTORS_MAX_REQUESTS_PER_OPERATION` | `request_limit.rs`; `tests/mod.rs:106,171` | missing | |
| `expose_sources_in_context` (`apollo_connectors::sources_in_query_plan`) | `plugin.rs:31, 180-205`; `tests/mod.rs:1807` | missing | |
| `debug_extensions` and `Apollo-Connectors-Debugging` header (`extensions.apolloConnectorsDebugging`) | `plugin.rs:27-29, 83-160`, `runtime/debug.rs`; sample `connectors-debugging` | missing | |
| Traffic shaping per source (timeout, rate limit, HTTP/2) under `traffic_shaping.connector.*` | `tests/integration/traffic_shaping.rs:88,315` | partial | Hive uses the connector *subgraph's* timeout (`map.rs:377`). No rate limit, no per-source config. Circuit breaker, semaphore and `summary::record` are skipped (`map.rs:488-513`). |
| TLS per source (`tls.connector.sources.*`) | `incompatible/tls.rs` | partial | Uses the shared hyper client (`map.rs:508`). |
| Auth: AWS SigV4 per source, coprocessor-provided tokens via `$context` | docs security/auth; `tests/integration/connectors.rs:322` | missing | |
| Coprocessor connector request/response stages | `apollo-router/src/plugins/coprocessor/connector.rs`; `tests/integration/coprocessor.rs:1712,1828` | missing | |
| Plugin hooks around connector requests | `tests/public_plugin.rs` | partial / broken | Hive runs `on_subgraph_execute` *start* hooks with a GraphQL request, then returns early without running *end* callbacks (`map.rs:512`). |
| Warn about incompatible features (APQ, batching, subgraph headers/tls/traffic shaping, url override) | `incompatible/*.rs`; `tests/integration/connectors.rs` | missing | |

### 3.13 Observability and debugging

Docs: https://www.apollographql.com/docs/graphos/connectors/observability/telemetry

| Feature | Apollo Router | Hive status | Notes |
|---|---|---|---|
| Spans and attributes (`subgraph.name`, `connector.source.name`, `connector.http.method`, `connector.url.template`) | `apollo-router/src/plugins/connectors/tracing.rs`, `services/connector_service.rs:40-55`; `tests/mod.rs:1055` | missing | |
| Instruments and selectors (mapping problems, status, headers) | docs telemetry; `tests/integration/telemetry/*` | missing | |
| Mapping problems and warnings collection | `runtime/mapping.rs` | missing | Hive returns `None` silently. |
| Query plan labels | yes | partial | See 3.9. |

## 4. Spec version coverage

Apollo compatibility matrix (https://www.apollographql.com/docs/graphos/connectors/getting-started/version-requirements):

| Version | Min Router / build pipeline / federation | Main additions (changelog https://www.apollographql.com/docs/graphos/connectors/reference/changelog) | Hive status |
|---|---|---|---|
| v0.1 | 2.0 / 2.10 / 2.10 | `@connect` on fields, `@source`, `http` with methods, `body`, `headers`, `selection`, `entity: true`, `$args`/`$this`/`$config`/`$context`/`$status`, `->echo`/`->map`/`->match`/`->first`/... Upgraded to v0.2 during composition (`spec/mod.rs:91-139`). | partial: field GETs work. `body` is divergent. `entity`, `$config` and `$context` are missing. Field `$this` connectors are broken. |
| v0.2 | 2.3 / 2.11 / 2.11 | `@connect` on types, `$batch` plus `batch.maxSize`, `@connect(id)`, `errors{message,extensions}`, `http.path`/`http.queryParams`, `$request.headers`/`$response.headers`, non-JSON responses, `->joinNotNull` | partial / broken: type connectors and batching are broken at runtime. `path`/`queryParams` are divergent. `$request` is missing. `$response` only works in errors. `errors` is partial. |
| v0.3 | 2.8 / 2.12 / 2.12 | `$env`, array/logic/math/coercion methods, `??`/`?!`, `isSuccess` | partial: methods are mostly there. `$env`, `??` and `?!` are missing. `isSuccess` is partial. |
| v0.4 (GA since Router 2.15 / composition 2.14.1) | 2.15.0 / 2.14.1 / 2.14.1 | abstract types, virtual connectors, unified JSON-superset grammar (version-dependent literal semantics), method type-checking, `@interfaceObject` | partial: the abstract-type doc examples work. Virtual connectors are missing. The unified grammar is partial (commas, LitExpr spreads). Literal semantics are mixed v0.3/v0.4. |
| v0.5 (preview, `preview_connect_v0_5`, Router 3.0 / fed 3.0) | | Response shape check (`runtime/responses.rs:133-226`). The docs list no other published features. | missing |

Method availability is not version-gated in Apollo (changelog 2.14/2.15; `responses.rs:545-551`). Hive does not read the connect version at all, so it cannot apply version-specific parse rules (`parser.rs:394-396, 773-775, 876-1022`), the spread-only-in-v0.4 rule, or v0.5 behavior.

## 5. Test coverage comparison

### 5.1 Size

| Area | Apollo | Hive branch |
|---|---|---|
| JSONSelection parser | `json_selection/parser.rs` (69 tests, many rstest cases per version), `lit_expr.rs` (15) | `json_selection.rs` tests (22 total, parser and evaluator mixed) |
| JSONSelection apply | `apply_to.rs` (154), methods `methods/public/*.rs` (about 579), `selection_set.rs` (6), 66 json_selection snapshots | see above |
| Templates / URL / headers | `string_template.rs` (23), `models/http_json_transport.rs` (21), `runtime/http_json_transport.rs` (7), `header.rs` (15), `runtime/form_encoding.rs` (1) | `connector_template_tests` (5) in `connector_plan.rs` |
| Response handling | `runtime/responses.rs` (18), `handle_responses.rs` (big snapshot) | none in isolation |
| Composition validation | 67 test schemas, 152 snapshots (`validation/test_data`, `validation/snapshots`) | n/a (Hive does not compose); no load-time validation |
| Expansion | 66 expansion snapshots (`expand/tests`) | n/a |
| Router runtime | `apollo-router/src/plugins/connectors/tests/*` (141 test attributes), integration tests (traffic shaping, size limits, coprocessor, telemetry, connectors), 5 enterprise samples | `e2e/src/connectors.rs` (18 e2e tests), `query_planner/tests/connectors_supergraph.rs` (10 planner tests) |

### 5.2 Scenario mapping (Apollo runtime tests to Hive)

| Apollo test (file:line) | Behavior | Hive equivalent |
|---|---|---|
| `tests/mod.rs:63` `value_from_config` | `$config` in URL and headers | none |
| `tests/mod.rs:106,171` `max_requests`, `source_max_requests` | request limits | none |
| `tests/mod.rs:261` `test_root_field_plus_entity` | root list plus parallel entity requests | none (planner label test `ecommerce_products_query_plan_attaches_apollo_style_connector_labels` only) |
| `tests/mod.rs:341` `test_root_field_plus_entity_plus_requires` | `$this` requirements, `@requires` | none |
| `tests/mod.rs:385` `test_entity_references` | entity references from other connectors | none |
| `tests/mod.rs:436` `basic_errors` | non-2xx errors with paths and codes | partial: `connector_upstream_failure_returns_graphql_error_with_template_message`, `connector_error_mapping_uses_response_headers_and_body` |
| `tests/mod.rs:548` `basic_connection_errors` | transport errors | none |
| `tests/mod.rs:588` `test_headers` | from/value/config/context headers, multi-value | partial: `connector_get_sends_static_and_dynamic_headers`, `connector_propagates_client_header_to_upstream` |
| `tests/mod.rs:674,768,850,937` | YAML header rules versus SDL headers | none |
| `tests/mod.rs:1001` `test_args_and_this_in_header` | `$args`/`$this` in headers | partial (`$args` only) |
| `tests/mod.rs:1055,1126` | tracing span, operation counter | none |
| `tests/mod.rs:1162,1213` `test_mutation`, `test_mutation_empty_body` | JSONSelection body, empty body | divergent: `connector_post_sends_json_body_and_maps_response` (string-template body), `connector_delete_calls_upstream_without_body` |
| `tests/mod.rs:1260` `test_selection_set` | aliases, fragments, `@skip`, `__typename` | none |
| `tests/mod.rs:1346` `test_nullability` | null handling, missing fields | none |
| `tests/mod.rs:1383,1427` | default argument values and overrides | none |
| `tests/mod.rs:1471` `test_form_encoding` | form body | divergent: `connector_post_form_url_encodes_body_when_configured` |
| `tests/mod.rs:1562` `test_no_source` | absolute URL | none |
| `tests/mod.rs:1595,1648` | error redaction | none |
| `tests/mod.rs:1691` `test_interface_object` | `@interfaceObject` | none |
| `tests/mod.rs:1807` `test_sources_in_context` | context entry | none |
| `tests/mod.rs:1882,2001,2045` | variables, nested input args, undefined args | partial: `connector_get_resolves_variables_for_url_args` |
| `tests/quickstart.rs` (4 queries) | list root with `author: { id: userId }`, entity, `$this` list | partial: single `post(id)` only |
| `tests/connect_on_type.rs` (12 tests) | batch, maxSize, dedupe, key matching, compound keys, interface object | none at runtime (unit `arg_template_batch_*`, planner `connector_plan_book_entity_batch_max_size`) |
| `tests/content_type.rs` (13 tests) | blank, text, charset, other, JSON-like | partial: `connector_decodes_text_plain_response_via_selection_methods`, DELETE empty body |
| `tests/error_handling.rs` (9 tests) | source-only, connect-only, both, partial, redaction | partial: connect-only |
| `tests/url_properties.rs` | `path`/`queryParams` JSONSelection | divergent: `connector_http_path_segments_join_url`, `connector_get_merges_source_and_connect_query_params` |
| `tests/variables.rs` | `$env`, `$config` YAML types | none |
| `tests/progressive_override.rs` | override to connectors | none |
| `tests/public_plugin.rs` | plugin wraps connector request service | none |
| `tests/query_plan.rs` | plan snapshots, `[BATCH]` label | partial: label assertion |
| `apollo-router/tests/integration/traffic_shaping.rs:88,315` | connector timeout and rate limit | none |
| `apollo-router/tests/integration/response_size_limits.rs:154,225` | size limits | none |
| `apollo-router/tests/integration/coprocessor.rs:1712,1828` | connector coprocessor stage | none |
| `apollo-router/tests/integration/telemetry/metrics.rs:989-1104`, `apollo_otel_metrics.rs:793,881` | declared errors, histograms | none |
| `apollo-router/tests/samples/enterprise/connectors*` (5) | defer, debugging, demand control, PQs | none |
| (no Apollo equivalent) | v0.4 interface and union doc examples | covered: `connector_resolves_interface_list_with_match_and_spread`, `connector_resolves_union_with_match_at_catchall_error` |
| (no Apollo equivalent) | `isSuccess` with a 404 literal | covered: `connector_is_success_maps_404_with_selection_literal` |

Planner test problem: `connector_plan_book_is_success_status_list` (`bin/router/src/query_planner/tests/connectors_supergraph.rs:229-247`) asserts `ConnectorIsSuccess::StatusCodes(vec![200, 404])`. The fixture `bin/router/fixture/tests/connectors-is-success-404.supergraph.graphql:54` now holds the string `"$status->match([200, true], [404, true], [@, false])"`, which `parse_is_success_value` (`connector_plan.rs:648-662`) turns into `Expression(...)`. By inspection this test fails. Not executed.

## 6. Assessment of `e2e/CONNECTORS_APOLLO_DOCS_COVERAGE.md`

What it gets right:

- No Apollo crate is used or vendored. The grammar is hand-written (true, and needed given ELv2).
- The e2e inventory lists the 18 tests that exist in `e2e/src/connectors.rs`. The "22 unit tests" count for `json_selection.rs` is correct.
- The default error `code: CONNECTOR_FETCH` plus `extensions.http.status` matches Apollo's `map_error` (`runtime/responses.rs:612`).
- `@connect` headers override `@source` headers by name.
- Null values in URL templates render as empty strings.
- The v0.4 interface and union doc examples, and `$status->match`-based `isSuccess`, are tested end to end.

What is wrong, overclaimed or outdated:

1. **"Full" is used for nearly everything.** By inspection, entities, batching, `$this`, list roots over arrays, aliases and multi-field fetches are broken (sections 3.9 and 3.10). There is no e2e test for entities or batching at all, yet both rows say "Full".
2. **"POST + body: Full", "JSON http.body: Full (String template to JSON bytes)".** Apollo's body is a JSONSelection (`body: "username: $args.name"`). The tested format is a non-Apollo dialect and is open to JSON injection.
3. **"Dynamic path segments: Full (`http.path` arrays)", "Advanced / optional / repeated query params: Full (object + ArgTemplate values)".** In Apollo both are JSONSelection strings (`path: "$args.path"`, `queryParams: "id: $args.ids"`). Only the literal `"$args"` matches Apollo.
4. **"Allowed expressions: Full".** Apollo allows any mapping expression inside `{}`. Hive allows only `$args`/`$this`/`$batch` dot paths, and adds non-Apollo bracket indices. There is no percent-encoding, while Apollo encodes every expression result.
5. **"Reusing URL pieces: an absolute `@connect` URL replaces the joined URL".** Apollo rejects absolute connect URLs when `source` is set.
6. **"Header propagation: `{ name }` shorthand".** Not Apollo. Composition requires exactly one of `from`/`value`. The doc also says the connector "does not depend on the router's YAML header rules", but the runtime starts from the router-built subgraph headers (`runtime.rs:30-38`, `map.rs:506`). Apollo additionally supports `headers.connector.*` YAML rules that take precedence over SDL headers.
7. **"Batch connectors: Full ... one HTTP request when representations <= maxSize".** Apollo needs no `maxSize`, matches results by key, dedupes, and uses `->joinNotNull` or `queryParams`/`body` mappings. Hive needs `maxSize`, matches by position, and its `{$batch.id}` comma-join is implicit and non-Apollo.
8. **"Methods: Full ... Every Apollo-documented method is implemented".** `jsonParse`, `keysToCamelCase`, `keysToCamelCaseDeep`, `trimStart`, `trimEnd`, `as`, `withError` and `withWarning` are missing. `split` and `trim` are listed as "Hive-only extras" although they are public Apollo methods. Variadic `and`/`or`/`mul` and `->map` on non-arrays differ.
9. **"`$response.headers`: available in both `selection` and `errors`".** False for `selection` (`runtime.rs:1098` passes `response: None`). The cited test `response_headers_variable_resolves` is a json_selection unit test that injects the variable by hand.
10. **"Empty body to `{}`".** Apollo maps an empty body to `null`. Other non-JSON content types become `null` in Apollo, not strings.
11. **"Error handling: default error envelope follows Apollo's contract".** Partial: Apollo's default message is `Request failed` and adds `service`, `connector.coordinate` and a `path`. Hive's message leaks the upstream URL. Errors are not per item.
12. **"Entities: Type-level @connect + list root split + `_entities`: Full", "Connect on Query / on entity types: Full (Field + `entity: true` E2E)".** `entity: true` is never read, and the e2e tests never exercise entity resolution.
13. **Grammar block.** Presents `|`, `---`, `>`, `[n]`, the colon `match` form and `default` as part of "the Apollo grammar". They are Hive inventions that Apollo composition would reject. Missing: `??`/`?!`, `$config`/`$context`/`$env`/`$request`, `->as`, version-dependent semantics, top-level array semantics, `$` versus `@` scoping.
14. **"Preview features (abstract types) - connect/v0.4".** Outdated. v0.4 is GA (Router 2.15, composition 2.14.1). The `preview-features#abstract-type-support` anchors no longer exist; the content moved to `/connectors/mapping/abstract-types`. v0.5 is the current preview.
15. **"Interface return type + `__typename` dispatch (single concrete): Full".** The fixture uses `connect/v0.2` with an interface return, which Apollo composition rejects for versions before v0.4.
16. **Planner tests list `isSuccess` status-list support.** That test (`connector_plan_book_is_success_status_list`) appears to fail (section 5.2).
17. **No mention of** the connect spec version being ignored, runtime selection parsing, BatchFetch merging, multi-root-field fetches, aliases, request limits, `$config`, `override_url`, telemetry or debug extensions.

Recommendation: replace the document with a short pointer to this file (or a trimmed matrix derived from it), and keep it honest by tying every "covered" entry to an e2e test that uses an Apollo-composed supergraph.

## 7. Known bugs, risks and design issues (by severity, by inspection unless noted)

Critical (wrong data or security):

1. **Top-level array responses are mapped wrong** for any selection that is not a path selection. `bin/router/src/executor/connectors/json_selection.rs:1518-1560` builds a single object, so `step_field` maps each key over the array (`:848-858`).
2. **`_entities` shape and coverage.** `bin/router/src/executor/connectors/runtime.rs:63-178`: without `batch.maxSize`, or with exactly one representation, the response is `{"_entities": <object>}` built from the first representation only (`:154-170`). `bin/router/src/executor/response/value.rs:139-151` needs an array, so the entities are dropped.
3. **Field-level `$this` connectors register as the type's entity connector** and can overwrite a real type-level one (`bin/router/src/query_planner/connector_plan.rs:836-880`).
4. **`BatchFetch` drops connector transports.** `bin/router/src/query_planner/planner/query_plan/optimize.rs:629` merges parallel entity fetches per subgraph without looking at connectors, and `bin/router/src/executor/execution/plan.rs:1276` passes `connector_transport: None`, so the request goes to the connector subgraph's placeholder URL as GraphQL.
5. **Only the first root field of a fetch is executed**, and aliases are ignored (`connector_plan.rs:1181-1193`, `runtime.rs:52-58, 169`). Aliased connector fields and every root field after the first come back null.
6. **No percent-encoding of template values in URL paths** (`runtime.rs:1055-1075`, `connector_plan.rs:203-243`). User-controlled arguments can inject path segments (`../`) or query parameters (`?x=`). Apollo encodes every expression result (`apollo-federation/src/connectors/string_template.rs:344-460`).
7. **JSON injection in the string-template body dialect** (`connector_plan.rs:911-919`, `runtime.rs:594-621`): `{$args.title}` inside `"..."` is not escaped.
8. **Router subgraph header rules are forwarded to third-party REST APIs** (`runtime.rs:30-38`, `map.rs:506`). For example, an `Authorization` header that `headers.all` propagates for internal subgraphs would go to the external API. Apollo uses separate `headers.connector.*` rules.
9. **The default error message contains the full upstream URL**, including query strings that may hold secrets (`runtime.rs:253`). Apollo uses `Request failed`.
10. **Real Apollo supergraphs are silently mishandled**: JSONSelection `body` is sent as literal text, `path`/`queryParams` strings are ignored (`connector_plan.rs:590-623, 711-730`), and template holes other than `$args`/`$this`/`$batch` stay as literal text. Nothing errors at load time.

High (missing core behavior, robustness):

11. `entity: true` is never read. Implicit keys are unsupported. `join_type_entity_key_selection` takes the first token of the first key (`connector_plan.rs:1135-1179`).
12. Batch results are matched by position, and a length mismatch fails the whole fetch (`runtime.rs:418-470`). No dedupe. `$batch` without `maxSize` errors.
13. One failing entity request fails all of them (`runtime.rs:92, 139`). Requests run sequentially (`:68, :112`), with no concurrency.
14. Nested connectors on non-list parents are never executed. The list split heuristic parses the selection with string tokenizing (`connector_plan.rs:1072-1095`): it reads the first `{` block, which may be a nested one, and counts alias targets as covered fields.
15. `$response` is not available in `selection` (`runtime.rs:1098`). `$request`, `$config`, `$context` and `$env` are missing entirely.
16. `$` is rebound to the element inside `->map`/`->filter`/`->find` (`json_selection.rs:1357-1363`), and unaliased multi-step paths get an alias (`:740`). Both diverge from Apollo.
17. The connect spec version is ignored. v0.3 and v0.4 literal semantics are mixed in `parse_head` (`json_selection.rs:512-563`).
18. The connector branch returns before plugin `on_subgraph_execute` end callbacks, telemetry `summary::record`, circuit breaker and per-origin semaphore (`map.rs:488-513`).

Medium:

19. `ConnectorPlanBook::from_supergraph` is rebuilt for every plan (`bin/router/src/query_planner/planner/fetch/fetch_graph.rs:2916`), even though `Planner` already holds one (`planner/mod.rs`).
20. The subgraph operation (`runtime.rs:42`) and the selections (`runtime.rs:1110`, `:307-330`) are parsed per request, and a `Regex` is compiled per `->matches` call (`json_selection.rs:1102`).
21. The upstream body is read without a size limit (`runtime.rs:1247-1254`).
22. `@source` names that do not match are skipped silently (`connector_plan.rs:779-781`), and so are connectors without `http` (`:753`). The field then falls back to GraphQL against the placeholder URL.
23. `jd.graphs.first()` only (`connector_plan.rs:747`). Repeatable `@connect` on the same coordinate overwrites the previous one (`:863`).
24. `uses_batch_variable` matches the substring `"$batch"` in error expressions (`connector_plan.rs:458-467`).
25. Query parameters are sorted (`runtime.rs:844, 889`). The baseURL query is not merged. `isSuccess` falls back to 2xx when evaluation fails (`runtime.rs:994`). The `errors.extensions` merge is shallow, and single-path expressions get wrapped (`runtime.rs:389-396`).
26. `Accept: application/json` is always overwritten (`runtime.rs:202-205`). There is no reserved-header check.
27. Header `from` propagation copies the first value only (`runtime.rs:554-590`).

Low / housekeeping:

28. The planner test `connector_plan_book_is_success_status_list` appears to fail (section 5.2).
29. `tmp-connector-test/` is a scratch folder committed on the branch.
30. `lib/node-addon` adds public fields (`connectorLabel`, `connectorLookupKey`) to the plan JSON. The plan JSON keeps `serviceName` as the subgraph name, where Apollo uses the label, so plan output differs for tooling that compares plans.
31. Fixtures mix versions (supergraph-level `connect/v0.3` alongside per-subgraph `v0.2` `link` directives, `e2e/src/connectors.rs:21-24`) and use hand-made SDL instead of `rover supergraph compose` output.

## 8. What is left to do

Milestones are ordered. Inside each milestone, items are roughly in priority order. "Depends on" lists hard prerequisites.

### M0. Decisions and groundwork (blocks everything)

1. **Pick the compatibility target**: Apollo-composed supergraphs for connect v0.1 to v0.4 (v0.5 later). Decide to drop the Hive-only dialect (string-template body, list `path`, object `queryParams`, `{name}` headers, `|`/`---`/`>`/`[n]`/`_`/colon match, extra methods), or gate it behind an explicit opt-in. Recommendation: drop it, since nothing composes to it.
2. **Pick the planning model.** Option A (recommended): a clean-room *expansion* step at supergraph load. Every connector becomes a synthetic subgraph with derived keys (`$this`, `$batch`, `entity: true`), requirements for `$this` non-key fields, and a field set limited to what its selection produces. Hive's existing planner then produces correct fetches, entity hops and ordering, and `BatchFetch` stays safe because every synthetic subgraph is distinct. Option B: keep transport-on-fetch-node and teach the planner about connector boundaries (one fetch per connector or alias, entity hops, requirements). Option B touches many planner paths and keeps the heuristics.
3. **Regenerate all fixtures** with `rover supergraph compose` from subgraph SDL (`tmp-connector-test/supergraph.yaml` already sketches this) and check the source SDL into the repo. Add real-world fixtures that mirror Apollo's runtime testdata scenarios (quickstart, steelthread, batch, url-properties, errors, nullability, selection, mutation, content-type, interface-object, variables). Write them from the public docs, not by copying the ELv2 files.
4. Fix or remove the failing planner test, and remove `tmp-connector-test/`.

### M1. Mapping language core (depends on M0.1)

1. Re-implement the JSONSelection parser from the published grammar (README EBNF and docs), version-aware (v0.2 and lower, v0.3, v0.4/v0.5). Parse once at supergraph load and fail fast on errors. Cover:
   - LitExpr everywhere, ExprPath, LitPath, `??`/`?!`.
   - Comma rules, LitObject equal to SubSelection.
   - Spreads of any LitExpr.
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
2. URL assembly in Apollo order: baseURL (with optional `$config` templating and `override_url`), `@source` `http.path`, the connect path, `@connect` `http.path`, then the queries (baseURL, `@source` queryParams, connect query, `@connect` queryParams), unsorted and unduplicated, with arrays repeated and nulls omitted.
3. `http.body` as JSONSelection producing JSON. Form encoding per Apollo rules when Content-Type is exactly `application/x-www-form-urlencoded`. Content-Type defaults only when there is a body.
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
7. Make sure no optimization (BatchFetch merge, leaf merge, passthrough merge) can merge a connector fetch with another fetch, or teach `BatchFetch` to carry connector transports. Remove the per-plan `ConnectorPlanBook` rebuild.
8. Virtual connectors (`http` omitted): mapping-only execution against `{}`.
9. Check and add tests for `@defer`, progressive `@override`, demand control and persisted queries together with connectors.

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
3. Rewrite `e2e/CONNECTORS_APOLLO_DOCS_COVERAGE.md` from section 3 of this document, with test references only for scenarios backed by composed fixtures.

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
- Security fixes 6, 7, 8 and 9 from section 7

## 9. Open questions and unclear items

- Composition source: today only Apollo composition emits connector `@join__directive` metadata. Whether Hive's own composition will support `@connect`/`@source` (and validate them) decides how much load-time validation the router has to do itself. Not investigated.
- How Apollo composition represents renamed `@connect`/`@source` imports in `join__directive(name: ...)`: not checked.
- Whether Hive's projection fills in `__typename` for concrete types when the subgraph data lacks it (relevant to M3.5): not checked.
- Whether a connector-only subgraph with `@join__graph(url: "none")` loads in Hive (`map.rs:883` parses it as a `Uri`): not tested.
- Apollo's `->match` single-element default arm (`["Exotic"]`) is described in the README (`json_selection/README.md:905-912`), but the public docs only show `[@, ...]`. Check before implementing.
- Apollo's docs disagree on whether `baseURL` may contain expressions (URL page says no, configuration page shows `{$config.base_path}`, and the code supports templates). Treat as supported.
- Whether the BULB / incremental-planner non-expanding path in Apollo (`expand/mod.rs:49-99`) is a better model for Hive than full expansion is worth a closer look in M0.2.
