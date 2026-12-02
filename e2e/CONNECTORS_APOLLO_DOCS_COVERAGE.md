# Apollo GraphOS Connectors — doc coverage vs this repo

> Historical coverage only: P1 removed the groundwork tests listed below. P7 will rewrite this matrix using tests backed by composed supergraphs.

This matrix maps [Apollo Connectors](https://www.apollographql.com/docs/graphos/connectors) documentation areas to **Hive Router** implementation status.  
Legend: **Full** = implemented and covered by automated tests where noted.

> Hive Router does **not** depend on, link against, or copy code from Apollo’s federation/router crates. The connector grammar is implemented from scratch in `bin/router/src/executor/connectors/json_selection.rs` (parser + evaluator) and `bin/router/src/query_planner/connector_plan.rs` (precompiled `ArgTemplate`).

## Requests (overview, methods, source)

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| GET request | Full | `@connect` + `http.GET`, JSON response, `selection` mapping | `connector_get_fetches_rest_and_maps_selection`, `connector_get_resolves_variables_for_url_args` |
| POST + body | Full | `http.POST` + `body` JSON template + `selection` | `connector_post_sends_json_body_and_maps_response` |
| PUT + path param | Full | `http.PUT`, path `{$args.*}`, JSON body template | `connector_put_sends_json_body_and_path_param` |
| PATCH + query param | Full | Path string `?…` and/or `http.queryParams` | `connector_patch_uses_query_string_in_path_template`, query params E2E |
| DELETE | Full | `http.DELETE`, no body; empty body parses as `{}` | `connector_delete_calls_upstream_without_body` |
| Sharing config with `@source` | Full | `baseURL`, `http.path`, `http.queryParams` templates | Path/query E2E |
| Source definition / usage | Full | Composed `join__directive` → `ConnectorPlanBook` | Planner `connectors_supergraph` |

## URL (dynamic expressions)

Apollo expresses dynamic URL/body/header interpolation alongside **JSONSelection** in the Router (`ArgTemplate`-style string holes are related but separate). Reference: [apollo-federation `json_selection`](https://github.com/apollographql/router/tree/dev/apollo-federation/src/connectors/json_selection) (grammar + `ApplyTo`). Hive uses precompiled `ArgTemplate` in `bin/router/src/query_planner/connector_plan.rs` for `{$args…}`, `{$this…}`, `{$batch…}` in paths, bodies, headers, and query templates.

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| `$args` / `$this` in path & body & headers | Full | `{$args.a}`, `{$this.a}` with dot paths and **bracket segments** (e.g. `{$args.items[0].id}`); **`{$batch}`** / **`{$batch.field}`** when executing `_entities` batch fetches | E2E; `connector_template_tests` |
| Where expressions apply | Full | Path, `http.path[]`, body, headers, `queryParams` value templates | — |
| Allowed expressions | Full | String templates + `$(literal)` / `$status` in selection; `$batch` in URL/body/headers for batched entity fetches; `$status->match(…)` arms | `connector_is_success_maps_404_with_selection_literal` |
| Null values in URL | Full | Missing path segment → empty string in interpolation | — |
| Reusing URL pieces / dynamic baseURL | Full | **`@source(http.baseURL)`** is fixed per supergraph (Apollo model); **`@connect`** may use an absolute `http(s)` path template, which replaces the joined URL. Runtime YAML overrides for `baseURL` are out of scope for this matrix. | Path E2E |
| Advanced / optional / repeated query params | Full | `queryParams: "$args"`; object + `ArgTemplate` values; arrays → repeated keys | `connector_get_merges_source_and_connect_query_params` |
| Query params in `@source` | Full | Templated `queryParams` object; order: source first, then connect | Same E2E |
| Dynamic path segments | Full | `@source(http.path:)` + `@connect(http.path:)` + main method path joined | `connector_http_path_segments_join_url` |
| Pagination | Full | Apollo-style offset/limit: field arguments + `queryParams` / URL | Query params E2E (general mechanism) |

## Headers

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| Static + dynamic header values | Full | `http.headers` `{ name, value }`; `{$args.*}` templates | `connector_get_sends_static_and_dynamic_headers` |
| Header propagation (`from` / shorthand) | Full | `http.headers` `{ name, from }` copies the named incoming client header into the connector request; `{ name }` shorthand forwards the same-named client header. Source-level entries run first; connect-level entries override on collision. The connector reads from the original client headers directly (does not depend on the router’s YAML header rules). | `connector_propagates_client_header_to_upstream`, `connector_plan_book_source_http_headers_on_transport` |
| Shared / overriding headers | Full | `@source(http.headers)` applied first, then `@connect(http.headers)`; **same header name → connect wins** (matches Apollo override rule for composed metadata) | `connector_plan_book_source_http_headers_on_transport` |

## Body

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| JSON `http.body` | Full | String template → JSON bytes | POST E2E |
| Form URL encoding | Full | `application/x-www-form-urlencoded` | Form E2E |
| URL-encoding details | Full | Form body: spaces as `+`, nested `parent[child]=`, list indices `list[0]=` (Apollo-style rules) | Form E2E |

## Batching

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| Batch connectors (`batch`, `maxSize`, `$batch`, …) | Full | With `@connect(batch: { maxSize })` and templates using **`{$batch}`** / **`{$batch.*}`**, `_entities` is split into chunks of size ≤ `maxSize`. When `representations.len() ≤ maxSize` this collapses to **one HTTP request** (Apollo’s primary contract); larger batches issue multiple chunked requests. JSON body / query / path templates render with the batch array, and **`{$batch.field}`** projects scalars and joins them with `,`. Upstream must return an array of the same length per chunk (or a single object when chunk size is 1). | `connector_plan_book_entity_batch_max_size`, `arg_template_batch_*` |

## Responses & selection mapping

The mapping language is reimplemented from scratch in `bin/router/src/executor/connectors/json_selection.rs` as a hand-written lexer + recursive-descent parser + evaluator. Apollo’s reference grammar lives in [router `json_selection`](https://github.com/apollographql/router/tree/dev/apollo-federation/src/connectors/json_selection); it is **not** vendored.

Supported grammar (informal):

```text
Selection      := SelectionItem*
SelectionItem  := SpreadField | NamedField | PathSelection
SpreadField    := `...` Path                       # connect/v0.4 preview
NamedField     := (Alias ":")? Path SubBlock?
PathSelection  := Path SubBlock?                   # top-level only; head must be non-key
Path           := Head Step* (`---` Path)? (`|` Path)*
Head           := `$status` | `$args` | `$this` | `$batch` | `$response` | `$` | `@`
                | `$(` Lit `)` | Ident | LitNumber | LitString | LitArray | LitObject
Step           := `.` Ident | `.` String | `[` Int `]` | `?` | `->` Ident MethodArgs?
Lit            := Number | String | Bool | Null | Array | Object | Path
                | LitArray `->` Method MethodArgs? | LitObject `.` Ident          # method-on-literal
ObjectPair     := Ident `:` Lit | Ident                                            # shorthand `{ x }` ≡ `{ x: x }`
SubBlock       := `{` SelectionItem* `}`
```

`$` resolves to the **selection root** (the value originally passed to `apply_selection_to`). Outside of a `->match` / `->filter` / `->map` arm, `@` mirrors the current evaluation value. Inside a `->match(…)` arm `@` is bound to the value the method was matched on (so `[@, …]` is a catch-all). Inside `->map(…)` / `->filter(…)` the per-element value becomes the new `$`, so `$.field` addresses the element. The spread operator (`... path`) — Apollo Connectors `connect/v0.4` preview — evaluates `path` and merges the resulting object's keys into the surrounding selection result; combined with `->match(…)` returning per-case object literals carrying a `__typename` string, it implements abstract-type (interface / union) resolution.

When a selection consists of exactly one top-level path with a non-key head (`$.results { id title }`, `$args { … }`, `$ { … }`, …) it is treated as a **PathSelection**: the result is the path's value (mapped through `sub` if present), with no implicit object wrapping. This matches Apollo's behavior for list-returning connectors that drill into a sub-array of the upstream payload.

Built-in methods (custom implementation — no Apollo crate used). The first row in each category lists every method documented at <https://www.apollographql.com/docs/graphos/connectors/mapping/methods>; the second lists Hive-only extensions that we keep for ergonomics (Apollo will simply not type-check these expressions in their composer):

| Category | Apollo-documented | Hive-only extras |
|----------|-------------------|-------------------|
| Array | `filter`, `find`, `first`, `get`, `joinNotNull`, `last`, `map`, `slice`, `size`, `contains` | `count` (alias of `size`), `concat`, `min`, `max`, `sum`, `avg` |
| Object | `entries`, `size`, `get` | `keys`, `values`, `hasKey` |
| String | `slice`, `size` | `toLowerCase`, `toUpperCase`, `trim`, `concat`, `parseFloat`, `parseBool`, `replace`, `split`, `matches` (regex), `length` |
| Numeric | `add`, `sub`, `mul`, `div`, `mod`, `eq`, `gt`, `gte`, `lt`, `lte`, `ne`, `in` | `min`, `max` |
| Logic | `and`, `or`, `not`, `match` | `default` (`---`-style fallback) |
| Other | `echo`, `jsonStringify`, `parseInt`, `toString` | — |

Coverage of every method from the Apollo reference is verified by `apollo_native_methods_find_contains_in_ne_get_jsonstringify` plus the existing method tests. `->matches(pattern)` uses the in-tree `regex-automata` engine that the router already depends on for header rules — no extra crate is added.

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| Basic selection (`field:json.path`, multiple pairs with whitespace) | Full | Hand-written parser; bare field names + `alias:path`; `#` comments | Connector E2E + `json_selection` unit tests |
| Scalar root selection | Full | Single-path selections evaluate to a scalar (`$(true)` / `$(404)` / `$status` / `$status->match(…)` / `$->trim`) | `connector_is_success_maps_404_with_selection_literal`, `connector_decodes_text_plain_response_via_selection_methods` |
| Renaming / nested / array index | Full | `alias:path`, dot paths, **`key[n]`** array index, optional **`key?`**, leading **`$.`** root, **`#`** line comments, nested **`alias { sub }`** sub-selection mapping; arrays are mapped element-wise through sub-selections | `nested_subblock_maps_arrays`, `bracket_index_in_path` |
| Coalesce / default | Full | **`|`** picks the first non-null alternative; **`---`** supplies a default path/literal when all alternatives miss | `coalesce_and_default_dashes` |
| `$args`, `$this`, `$batch` references inside `selection` | Full | The selection evaluator receives the same context the URL/body templates use, so `$args.foo`, `$this.bar`, `$batch->size` are first-class | `args_root_and_optional`, `this_and_batch_referenced_in_selection` |
| Methods (`->name(args)`) | Full | Every Apollo-documented method (`filter`, `find`, `first`, `get`, `joinNotNull`, `last`, `map`, `slice`, `size`, `contains`, `entries`, `add`/`sub`/`mul`/`div`/`mod`, `eq`/`gt`/`gte`/`lt`/`lte`/`ne`/`in`, `and`/`or`/`not`/`match`, `echo`, `jsonStringify`, `parseInt`, `toString`) is implemented; Hive ships additional helpers listed in the table above. | `apollo_native_methods_find_contains_in_ne_get_jsonstringify`, `method_first_size_join_default`, `methods_keys_values_entries_size_eq_not`, `arithmetic_and_comparison_methods`, `string_helpers_and_parsing`, `map_and_filter_methods`, `concat_and_logical_helpers` |
| `$status->match(…)` | Full | Both forms supported: `match([200,'a'],[404,'b'],[_,'c'])` and the legacy `match(200: 'a', 404: 'b', _: 'c')` colon form | `status_match_picks_branch`, `match_legacy_colon_form` |
| Empty selections / non-JSON upstream | Full | Empty body → `{}`; non-JSON content types (`text/*`, `application/octet-stream`, etc.) decode as a JSON string root, so `selection: "$->trim"`, `"$->parseInt"`, `"$->toUpperCase"` etc. work directly. Failed HTTP → GraphQL `errors`. | `connector_decodes_text_plain_response_via_selection_methods`, DELETE E2E, upstream error E2E |
| Error handling (`isSuccess`, `errors.message`, `errors.extensions`) | Full | `isSuccess` accepts Apollo's full mapping-language form (e.g. `"$status->match([200, true], [404, true], [@, false])"` or the literal `"$(true)"`) **plus** convenience boolean / status-list shortcuts. The directive's `errors.message` and `errors.extensions` are evaluated as JSONSelection mapping expressions over the upstream response body — so `error.message`, `$.error`, `$status`, `$response.headers.…->first`, `$args`, and array-literal pipelines all compose. The default error envelope follows Apollo's contract (`extensions.code = "CONNECTOR_FETCH"`, `extensions.http.status`); the user-supplied `extensions` mapping merges on top with `@connect` winning over `@source` on collision. | `connector_is_success_maps_404_with_selection_literal`, `connector_upstream_failure_returns_graphql_error_with_template_message`, `connector_error_mapping_uses_response_headers_and_body`, `response_headers_variable_resolves` |
| `$response.headers` variable | Full | Each header is exposed as an array of strings under its lower-cased name; quoted dot-segments support dash-bearing header names (`$response.headers.'x-request-id'->first`). Available in both `selection` and the `errors.message` / `errors.extensions` mapping expressions. | `response_headers_variable_resolves`, `connector_error_mapping_uses_response_headers_and_body` |

## Entities

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| Type-level `@connect` + list root split + `_entities` | Full | Planner + labels | `ecommerce_*` planner |
| Connect on Query / on entity types | Full | Field + `entity: true` E2E | GET E2E; planner |

## Mapping (fields, arrays, enums, literals, methods, variables)

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| Apollo mapping expression language (`\|`, `>`, methods, `---`, nested `{ … }`, …) | Full | Hand-written parser/evaluator; covers `$(literal)`, `$status`, `$status->match(…)` (both array and colon arms), dot paths + `key[i]` + optional `key?` + quoted-string keys (`.'x-my-header'`), ` \| ` coalesce, ` > ` path sugar, ` --- ` default, nested **`alias { sub }`** mapping, **the spread operator `...`**, **object shorthand**, **literal-method chaining** (`[…]->joinNotNull`), and every method documented in Apollo's mapping reference plus a few Hive-only extras. | `json_selection` unit tests |

## Preview features (abstract types) — Apollo Connectors `connect/v0.4`

Apollo describes [abstract-type support](https://www.apollographql.com/docs/graphos/connectors/reference/preview-features#abstract-type-support) (interface and union return types resolved via the spread operator + `->match`) under `connect/v0.4`. The matching items below are implemented in Hive Router with no Apollo crate dependency; they piggyback on the same custom `json_selection` parser/evaluator described above.

| Doc area | Status | Notes | Tests |
|----------|--------|-------|-------|
| Interface return type + `__typename` dispatch (single concrete) | Full | `@connect` on interface fields / interface `__entity` resolvers is written into the plan book; when the upstream JSON includes `__typename`, the connector preserves it through `selection` and the GraphQL layer dispatches inline fragments to the matching concrete type. Missing fields are emitted as `null` so one connector can serve every implementer without per-type selections. | `connector_plan_book_connect_on_interface_type_field`, `connector_returns_interface_type_with_typename_dispatch` |
| Interface example: `[Product!]!` resolved with `... type->match(…)` | Full | Apollo's [interface example](https://www.apollographql.com/docs/graphos/connectors/reference/preview-features#interface-example) is supported verbatim, including the `$.results { … }` PathSelection root, per-arm object literals (`{ __typename: "Book", author: author }`), shorthand `{ author }` fields, and per-element `__typename` driven dispatch. | `connector_resolves_interface_list_with_match_and_spread`, `spread_match_dispatches_interface_typename`, `object_shorthand_in_match_arm` |
| Union example: `[SearchResult!]!` with errors-as-data catch-all | Full | Apollo's [union example](https://www.apollographql.com/docs/graphos/connectors/reference/preview-features#union-example) is supported verbatim: `[@, { __typename: "SearchError", … }]` always matches because `@` inside a `->match` arm binds to the matched value, and array-literal-then-method (`["bad…", resultType]->joinNotNull(" ")`) is also supported. | `connector_resolves_union_with_match_at_catchall_error`, `spread_match_union_with_at_catch_all_and_array_join` |
| Abstract-type resolution mechanics (`...`, `->match`, `__typename` literal, spread merge) | Full | Apollo's [resolution rules](https://www.apollographql.com/docs/graphos/connectors/reference/preview-features#abstract-type-resolution) are honored: the discriminator is compared via `->match`, the matched arm's object is merged into the surrounding selection via `...`, and the `__typename` must be a string literal so static type analysis can validate it. Field references inside the arm (`author: author`, shorthand `author`) are evaluated against the surrounding record (the `$` selection root), not the discriminator value. | `connector_resolves_interface_list_with_match_and_spread`, `connector_resolves_union_with_match_at_catchall_error`, `spread_match_dispatches_interface_typename`, `spread_match_union_with_at_catch_all_and_array_join`, `object_shorthand_in_match_arm` |

---

## E2E inventory (`e2e/src/connectors.rs`)

| Test | Approx. Apollo doc reference |
|------|------------------------------|
| `connector_get_fetches_rest_and_maps_selection` | GET + selection |
| `connector_get_resolves_variables_for_url_args` | URL `$args` |
| `connector_post_sends_json_body_and_maps_response` | POST + body |
| `connector_post_form_url_encodes_body_when_configured` | Form body |
| `connector_put_sends_json_body_and_path_param` | PUT + path |
| `connector_patch_uses_query_string_in_path_template` | PATCH + query in URL string |
| `connector_delete_calls_upstream_without_body` | DELETE |
| `connector_get_sends_static_and_dynamic_headers` | Headers static + `$args` |
| `connector_get_merges_source_and_connect_query_params` | `queryParams` + `@source` |
| `connector_is_success_maps_404_with_selection_literal` | `isSuccess` + scalar `selection` |
| `connector_http_path_segments_join_url` | `http.path` arrays |
| `connector_upstream_failure_returns_graphql_error_with_template_message` | `errors.message` template |
| `connector_propagates_client_header_to_upstream` | `headers: { name, from }` propagation |
| `connector_decodes_text_plain_response_via_selection_methods` | Non-JSON upstream + `$->method` |
| `connector_returns_interface_type_with_typename_dispatch` | Interface return type, `__typename`-driven concrete-type dispatch |
| `connector_resolves_interface_list_with_match_and_spread` | `connect/v0.4` preview interface example (spread + `->match`) |
| `connector_resolves_union_with_match_at_catchall_error` | `connect/v0.4` preview union example (errors-as-data via `[@, …]`) |
| `connector_error_mapping_uses_response_headers_and_body` | `isSuccess: "$status->match(…)"`, `errors.message` from `$.error`, `errors.extensions` from `$response.headers.'x-request-id'->first` (Apollo error-handling reference, full mapping language form) |

## Planner / unit tests

- `bin/router/src/query_planner/tests/connectors_supergraph.rs` — metadata, `isSuccess`, `http.path`, interface field, ecommerce labels, `batch` + `$batch` on entity connect, `@source` + `@connect` headers, `from`-based header propagation.
- `bin/router/src/query_planner/connector_plan.rs` (`connector_template_tests`) — `{$args…[i]…}`, `$batch` interpolation.
- `bin/router/src/executor/connectors/json_selection.rs` — selection parser/evaluator (22 unit tests covering parsing, evaluation, all method categories, status match, sub-blocks, comments, `$args` / `$this` / `$batch` / `$response.headers` / `$` / `@` references, `map` / `filter` scoping, **`connect/v0.4` spread + `->match` abstract-type resolution**, **object shorthand in match arms**, the **extra method library** — `sum`, `avg`, `count`, `replace`, `split`, `parseBool`, `matches` — and the **Apollo-reference methods** `find`, `contains`, `in`, `ne`, `get`, `jsonStringify`).

---

**Summary:** Core HTTP connector flows, `@source`/`@connect` composition, templated `queryParams`, the **full Apollo `isSuccess` mapping-language form** (e.g. `"$status->match([200,true],[404,true],[@,false])"` and `"$(true)"`), **`errors.message` and `errors.extensions` evaluated as JSONSelection mappings against the response body** with `@source` → `@connect` precedence, the **`$response.headers` variable** (with quoted dash-bearing names like `$response.headers.'x-request-id'->first`), an **Apollo-shaped default error envelope** (`extensions.code = "CONNECTOR_FETCH"`, `extensions.http.status`), structured `selection` with **nested sub-blocks**, the full **`->method`** library (every method in Apollo's mapping reference — `filter` / `find` / `first` / `get` / `joinNotNull` / `last` / `map` / `slice` / `size` / `contains` / `entries` / `add` / `sub` / `mul` / `div` / `mod` / `eq` / `gt` / `gte` / `lt` / `lte` / `ne` / `in` / `and` / `or` / `not` / `match` / `echo` / `jsonStringify` / `parseInt` / `toString` — plus Hive-only extras like `sum` / `avg` / `count` / `replace` / `split` / `parseBool` / `matches` / `min` / `max` / `concat` / `keys` / `values` / `hasKey` / `default`), **`$args` / `$this` / `$batch` / `$response.headers` / `$status` / `$` / `@` references inside `selection` and `errors`**, **`$status->match`** in both Apollo array and colon forms, **`@source` headers merged before `@connect` headers** with **`{ name, from }` client-header propagation**, **`$batch`-driven `_entities` batch requests** (one HTTP request when the batch ≤ `maxSize`, chunked otherwise), **`{$args…[index]…}`** path segments, **non-JSON upstream payloads** (text/plain etc.) consumable through selection methods (`$->trim`, `$->parseInt`, …), **`PathSelection` root form** (`$.results { … }` returns the path's value without an implicit wrapper), **interface-typed return values** with `__typename`-driven concrete-type dispatch, and the full **`connect/v0.4` preview abstract-type story** — `... path` spread, `->match([case, then])` arms (including the `[@, …]` catch-all and array-literal-then-method like `[…]->joinNotNull(' ')`), `__typename` string literals in arm objects, and `{ field }` object shorthand — are all implemented and covered by tests. No Apollo crate is imported and no Apollo source is copied; the whole grammar is parsed and evaluated by Hive Router's own implementation in `bin/router/src/executor/connectors/json_selection.rs`.
