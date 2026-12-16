# Fast pipeline vs main: behavior differences

Audit of 2026-12-09: request front half, execution half and every config option, read
against `main` (code reading, plus the fixes' own tests). Each entry says what main does,
what the branch does, and what it should do. Tick an entry when the branch does the expected
thing, or when we decide to keep the difference (say so in its line).

Legend: **Bug** = a client or operator gets something wrong or loses something. **Gap** = main
had it, the branch doesn't, nothing breaks. **Keep?** = a difference that may be fine, needs a
decision.

## Bugs

- [x] **1. Request dedupe takes @defer operations.** (fixed 7b0ca3904)
  - main: no inbound dedupe when the operation has `@defer` (`defer_plans.is_none()`).
  - branch: d911f157c dropped the check; only mutations were left out
    (`pipeline/operation.rs`). A joiner got the first part and no deferred parts, since the
    rest of the stream is handed out once.
  - expected: @defer operations never dedupe. Test: `defer::transport::dedupe_leaves_defer_requests_alone`.

- [x] **2. Forwarded operation names break subscriptions and body readers.** (fixed 36fcffa66)
  - main: `OperationNameFactory` names each subgraph operation correctly, any kind.
  - branch (`query_planner/fast.rs` `name_requests`):
    - only knows `query`/`mutation`: a subscription went out as `query Op__Nsubscription{…}`
      and was answered once like a query instead of streaming;
    - an anonymous root query inside a mutation went out as `mutation Op__N {…}`;
    - the body started with `{"operationName":…`, so everything that reads `{"query":"…`
      missed it: subgraph APQ skipped, a plugin's `query` in `on_subgraph_execute` ignored,
      `SubgraphExecutionRequest::query()` empty, the subgraph span's document empty.
  - expected: right keyword per kind, `{…}` is a query, the body keeps starting with
    `{"query":"` (`operationName` goes after the query). Test:
    `subscriptions::subscription_with_forwarded_operation_name`.

- [x] **3. `query_planner.timeout` isn't enforced.** (fixed 5ee5a8436: checked once the plan is done, the planner isn't stopped midway)
  - main: planning past the timeout fails with a plan-build error (500).
  - branch: the token is built (`pipeline/mod.rs`) but only handed to `on_query_plan`; the
    planner never checks it, so planning runs as long as it takes.
  - expected: planning past the timeout fails like main (the planner checks the deadline at
    its loop points).

- [x] **4. Subgraph failures aren't logged.** (fixed 063134c4c)
  - main: every failed fetch logs at ERROR, target `GRAPHQL_EXECUTION`, "Error executing step"
    (network errors, timeouts, bad bodies, header propagation errors).
  - branch: they only go into the response (`executor/execution/plan.rs`).
  - expected: the same ERROR log line per failed subgraph request.

- [x] **5. @defer and subscription errors miss the span and error metrics.** (fixed 396e80efe)
  - main: `record_errors` per deferred part (running count on `graphql.operation`, GraphQL
    error counter by code), subscription event errors on the span.
  - branch: only the single-response path records them (`pipeline/execution.rs`).
  - expected: every part and event records its errors.

- [x] **6. Entity errors: one per entity, some without a path.** (fixed 326d2fa6b)
  - main: one error per response path a deduplicated entity was merged into; an error it
    can't map keeps its original path (`_entities.i…`).
  - branch: `entity_target_path` takes the first target only; an unmapped error gets no path.
  - expected: main's behavior.

- [x] **7. A null-data subscription event leaves out the rejected-field errors.** (fixed 396e80efe)
  - main: the authorization and plugin-filter errors go on every event.
  - branch: an event with `data: null` is written directly, without them.
  - expected: every event carries them.

## Gaps

- [x] **8. Locally answered operations skip stages.** (fixed c68b556f6) (introspection only, root `__typename`,
  or every subgraph field turned off by a literal `@skip`/`@include`)
  - main: ran them through the regular pipeline on an empty plan.
  - branch: `answer_locally` returns right after the coprocessor, so these don't run:
    plugins' `on_graphql_analysis` and `on_query_plan`, `filter_operation`, plan exposure
    (`hive-expose-query-plan` adds no `extensions.queryPlan`, `dry-run` returns data), demand
    control, the `graphql.execute` span, cache-control no-store when end hooks add errors.
    `plugin-api.md` says introspection "falls back to the regular pipeline".
  - expected: the same stages as main, on an empty plan.
  - tried 2026-12-09: dropping the `local_only` early return already works, the planner and
    executor take an operation with no subgraph fields (104 of 105 local/introspection e2e
    tests pass). The one that fails is #9: end hooks then see only `__typename`, not the
    introspection, a step back from today's local path. So #8 waits on #9.

- [x] **9. Plugins don't see or change introspection data.** (fixed c68b556f6)
  - main: the end hook's `data` had the introspection fields, editable.
  - branch: local answers give plugins JSON only (`ResponseData::local`, `root()` is `None`);
    next to subgraph fields the introspection is spliced in after the hooks, so they don't
    see it at all; the splice also rewrites a body a plugin's `on_execute` answered with.
  - expected: end hooks see and edit introspection fields like other data; a plugin's own
    response is left alone.
  - done as root leaves filled before the first request (`Run::answer_root`); plugins read
    `__schema`/`__type` as one value and replace it whole, not field by field like main.
    Introspection inside a `@defer` fragment now goes out in that fragment's part (as main).
  - was: needs a design call: the introspection result has to be part of the run (say, a request
    the program has but never sends, answered up front like a subscription's event), so the
    views, the writer and the filters see it, and `with_introspection` goes away. Once it is,
    #8 is just removing the `local_only` early return and `answer_locally`.

- [x] **10. @defer transport refusal comes late.** (fixed 0369c008a for a @defer that's always on; one with `if:` from a variable is still refused after planning)
  - main: 406 `DEFER_TRANSPORT_NOT_SUPPORTED` before policies, coprocessor, plugins,
    authorization and planning.
  - branch: refused after all of those (`pipeline/execution.rs`). Reject-mode authorization
    answers 403 where main gave 406; a local-only `@defer` operation gets a 200.
  - expected: refuse up front like main.

- [x] **11. Subscription events run without demand control.** (fixed f112981b9; the actual cost still counts fields the filters took out)
  - main: per-subgraph budgets applied to the entity fetches of each event, actual cost per event.
  - branch: `None` for demand control per event.
  - expected: main's behavior.

- [x] **12. `on_execute` start payload starts without the pre-execution errors.** (fixed 4322cee86)
  - main: `payload.errors` starts with the authorization and filter errors, plugins can read
    or drop them.
  - branch: starts empty, they're added after, plugins can't drop them.
  - expected: main's behavior.

- [x] **13. `on_subgraph_execute` writes are dropped.** (fixed be4f25b05)
  - main: a plugin's `operation_name`, `variables`, `extensions` (and
    `add_request_extensions_field`) go out.
  - branch: the prebuilt body is sent as is; only `query` is written back.
  - expected: those writes go into the body (only when a plugin changed them, so the fast
    path keeps its prebuilt body).

- [x] **14. Subgraph span `name` is always empty.** (fixed 8fba2fd3f)
  - main: the forwarded operation name.
  - expected: the name when one is forwarded.

- [x] **15. Mutation entity requests count as non-query for APQ.** (fixed 8fba2fd3f)
  - main: `is_query` per fetch, so an entity query in a mutation retries with the full query
    after a hash-only failure.
  - branch: every request of a mutation operation is `is_query = false`.
  - expected: per request.

## Keep? (decide)

- [x] **16. Cache-control counts plugin-answered subgraph responses.** `with_bytes` gives them (fixed c2b0b56a0: only responses with headers count)
  bytes, so `public`/`immutable` can be stripped from the merged header; main didn't count them.
- [x] **17. Dedupe key is the raw text plus operation name.** main hashed the normalized (kept: user OK 2026-12-10)
  operation, so requests differing only in whitespace or field order joined. More misses,
  nothing wrong.
- [x] **18. More than 64 progressive override labels refuse the supergraph.** main had no cap. (kept: hive-corpus max is 3 distinct labels across 1421 supergraphs)
- [x] **19. `ExpectedTransformedOperationNotFound` is a 400.** Should be unreachable; an internal (fixed 0e5fb5ecc: logged, the client's text is planned)
  error fits better.
- [x] **20. `query_planner.experimental_abstract_type_folding`** is parsed, does nothing (fixed 5b75a4974 + b933cc597: print-time fold behind the flag, fragments with the same directives fold too; the default fold with the flag off left out, user asked for opt-in only)
  (journal 00:22). Warn when it's set?
- [x] **21. `arguments_to_variables` skipped for documents with several operations** (fixed 0e5fb5ecc: the rewrite keeps only the picked operation; no operationName with several ops is already rejected, as graphql-js)
  (f2ba320c1, shared fragments). Fine as is?
- [x] **22. Telemetry names:** the normalize span and cache metrics now mean "operation summary". (c8074f76f: graphql.normalize span dropped; metric names kept)
  Rename (public metric names)?

## Already intentional (for reference)

Documented in commits, `plugin-api.md` or the checklist: new parse error messages and token
counting (91a799eb0), fast validation (1b572886d), normalization errors replaced by
validation/plan-build errors (d7f17d0e0), authorization over the parse (7055b0bc0), plugin
filters as planner masks (f09ec7242), labels read after `on_query_plan` start hooks, plan
cache key from the planned text, plugin API removals (4893df09e, d693ae625, 6c227e6bb),
exposed plans from the planner (b8e66876a, 45d861e3e, 07e72cb17, a1d22b9d1), anonymous
subgraph texts without empty variables (acc696156), dedupe rule for queries (93842e95e),
error paths cut back to the selection (d83a8e43b), entity reuse off after a failure
(53ffbf5aa), mutation key order (e685f87cd), demand control by response shape (878229a68),
introspection out of the plan cache (701f9c17e), skipped subscription root answered once
(dbadf47e0), no plugin hooks per subscription event (main had none either).

Checked with no difference: header propagation, JWT claims in extensions, response
extensions, cache-control for @defer, masking order, subgraph HTTP status errors, bad and
empty subgraph bodies, enum errors, the @defer part formats, every `traffic_shaping`,
`headers`, `cors`, `csrf`, `jwt`, `limits`, `validation`, `persisted_documents`,
`subscriptions`, `websocket`, `telemetry`, `cache`, `storages` and `plugins` option (same
consumers as main).

Not verified: validation messages word for word, the introspection resolver rewrite in
detail, @defer error routing and timeout payloads beyond the format, usage reporting fields,
WebSocket and callback subscription transports beyond body handling, coprocessor stages
other than analysis.

## Second audit (2026-12-11)

Two review agents read front and back half against `origin/main` again. Numbers go on from 22.
"verified" = I checked the code myself; "agent" = the agent's read only.

### Bugs

- [x] **23. Entity dedupe trusts a 64-bit FNV hash** (fixed 410432200: keyed per-process ahash, no byte compare needed) (verified, collision computed). `projection/request.rs` `collect`: a hash hit is never compared to the bytes; same in `entity_reuse.rs` and @fromContext `part_rep`. FNV over 8-byte words inverts in ~1M tries: `"user-000000001"` and `"ku2637y0~J;[0)"` share `0x3c8f2c82bfb1b0ff`, so one entity gets the other's data. main: ahash (fixed keys, hard to invert). Fix: compare written bytes on a hit, or key by bytes.
- [x] **24. An unreadable subgraph `errors` is dropped silently** (fixed 0f6f36793) (verified). `parse_body` skips `errors`; `subgraph_errors` returns on a failed `Vec<GraphQLError>` parse, losing every error; `{"data":null,"errors":null}` counts as valid. main: `ResponseDeserializationFailure` / `MalformedResponse`. Fix: treat as `Completion::Invalid`.
- [x] **25. Plugin validation rules see the first operation, not the requested one** (fixed 0ee0cf14d) (verified). `parser.rs` sets `operation_name` from `ops.first()`; `validation/mod.rs` passes it to `OperationView::parsed`. Anonymous first op → rules don't run. Fix: use `graphql_params.operation_name`.
- [x] **26. `arguments_to_variables` + several operations + plugin filter masks the wrong field** (fixed 34699111f: indexes moved onto the planned parse) (agent). `rejected` indexes are from the client parse, `mask_written` applies them to the planned parse, which dropped the other operations.
- [x] **27. Repeated mutation fields cost 0** (fixed 0a8c2da9e: estimate only; the actual cost reads no conditions on fragments, unaffected) (agent). Demand control reads router-made `$__none_k` vars from the client's variables; they're missing, so `when_cost` drops the field. Lets requests past `operation_cost.max`.
- [x] **28. `by_subgraph` actual cost misses multi-wave @fromContext entities** (fixed 7e3507cb1) (agent). Keys `_entities_0…` don't match the cost plan's `_entities`.
- [x] **29. Introspection `defaultValue` input objects sorted** (fixed 70ca9ada3) (verified). `introspection/resolve.rs` BTreeMap; main printed source order.
- [x] **30. Block string `"""x\\""" y"""` fails to lex** (fixed 388199823) (verified). `lex.rs` `string()` skips 2 on every `\` in a block string; only `\"""` is an escape (`string_end` gets it right).

### Gaps

- [x] **31. End hook loses subgraph headers on an unreadable body** (fixed b59f0036d) (verified). `executors/map.rs`: `deserialize_from_bytes(bytes, None)?` drops the headers taken just above. Put them in the error.
- [x] **32. Deduped entities share nested cells: error paths duplicated** (fixed e906ff3d1) (agent, plausible). `find_path` returns the first path; two errors both land at `products.0…`.
- [x] **33. New NON_NULL_VIOLATION blames an unblamed root field when `data` is null** (fixed 2dd16cf22) (agent, plausible; from 8a911ede8). `{"data":null,"errors":[{"path":["b"]}]}` adds an error at `a`.
- [x] **34. `partial_response` log wrong for queries with null data** (fixed de997619f) (agent). `data_is_null()` is false for non-mutations.
- [x] **35. `by_response_shape` actual cost charges filtered fields** (fixed b0c699d4a) (agent). Built from the whole client doc, not the filtered one.

### Keep?

- [x] **36.** (fixed f2b9e5516) Plugin rules skipped when the router's rules already failed (only the error list changes).
- [x] **37.** (fixed 56141baed) `@defer` under a literal `@skip(if:true)` still sets `has_defer` (no response change seen).
- [x] **39. A fragment spreading itself two fields down crashes the router** (fixed 85ecc658a). The validator's cycle check only looked one level below a fragment; the planner then recursed until the stack overflowed. Found while fixing 36.
- [x] **38.** Malformed subgraph data: wrong value types and unknown `__typename` null out instead of passing through; numbers copied as written; escaped keys compared raw; a missing non-null nested `@requires` key field drops the entity (main sent `null`). Escaped keys fixed in 6a1cb2641 (pipeline bench on par: parsing 22.42 vs 22.58 µs). The rest kept by design: a value of the wrong type or an unknown `__typename` is a field error and a null (spec result coercion); numbers as written are the same JSON; an entity missing a non-null `@requires` key field can't be resolved.

### Side-by-side review, 2026-12-11 (pipeline + execution agents vs main 4301bc25e)

Fixed (each with a test that fails without it):

- [x] **40. Authorization didn't null the parent before planning** (fixed 10fae582c). Only `DeniedRules` reached the planner, not the filter's `rejected_fields`, so a denied non-null field's nulled parent was still fetched (a mutation could run for a client that may not see it).
- [x] **41. `@defer` timeout dropped the parts' errors and the legacy `label`** (fixed 1616d98d8). Errors now go to the first part of their fragment, path cut to the part's (the run is gone, so no selection matching).
- [x] **42. Errors of a deferred fragment that never goes out were lost** (fixed a851bc671). They go with the payload being written (primary, or the last part).
- [x] **43. Batched `@fromContext`: alias with fewer values sent `null`; shared fragment used the first fetch's variable names** (fixed cde21f499). The second was worse: both aliases read one context value. Pieces of 2+ ctx aliases now print in place.
- [x] **44. Timeout part unmasked with plugins** (fixed cfd621e31). Came with 41.

Not a bug: the review said plugins see masked errors. They don't: `run_query_plan` skips masking when plugins are on, `plugin_errors` masks after `on_graphql_error`.

Open (decide):

- [x] **45. Span and error metric record masked errors** (fixed f1024c976) (main recorded before masking; `code`/`service` lost when masking's allow list drops them). `record_errors` reads the final body; errors added/removed by hooks change counts; `EndWithResponse` records nothing.
- [x] **46. Exposed `extensions.queryPlan` is re-planned** (fixed 3ef45d1f9): no alias splitting, no reuse, literal args; a failure there 500s the request.
- [x] **47. Subscriptions lose custom scalar raw JSON** (fixed 8780cafe0) (`custom_scalar_paths: None`; numbers become f64).
- [x] **48. Forwarded operation name missing** (fixed 848d1f65d) on multi-wave / per-type `@fromContext` requests.
- [x] **49. Present-but-null top-level key field drops the entity** (fixed 1be029785) (main sent `"id":null`).
- [x] **50. Re-entry query fetch errors** (fixed c5a02bb8e): errors now go under the merge path (main kept the subgraph's relative path, which the response doesn't have); under a list or type condition the path is dropped. Not sending it when nothing is at its path stays: its data has nowhere to go.
- [x] **51. Mutation stops on `data: null` without errors** (fixed 8ab5c05f9): stops only when there are errors, like main.
- [x] **52. Cosmetic** (fixed ad8c0148d): batched errors get their alias's `affectedPath` and `_entities` instead of `_eN`. Kept as is: `200 {}` propagates headers (main drops them only because `MalformedResponse` is built without headers; every other failure propagates), and the subgraph span doc shows the forwarded name (that is what was sent).
- [x] **53. Accepted, no change**: the planner timeout times planning only (main's also covered authorization and the coprocessor round trip); the operation type label follows the picked operation; plugin hooks see the client's full operation.

## Behavior audit, 2026-12-11 (fable-report.md at the worktree root; repros in ../audit-627520)

Numbers are 54 + (report row − 1). V = verified on both binaries, P = planning reviewer, R = reviewer run lost, code = read only.

### Bugs
- [x] **54 (row 1, V). Authz: `... on Interface` inside a union** checks only the interface's rules; the implementing type's rule is missed, field fetched and returned (reject mode 200 vs 403). (fixed e5d9c2fb6: each object type the fragment can be is walked)
- [x] **55 (row 2, V). Fragment chain of 1000 overflows the planner stack**, process aborts. Unbounded recursion in walk_spread/walk_set. (fixed fd584cf13: validation rejects more than 256 levels, spreads and inline fragments counted, MAX_DEPTH_EXCEEDED)
- [x] **56 (row 3, V). Coprocessor-replaced query not validated**: fragment cycle aborts the process. Same via plugin `on_graphql_validation` errors. (fixed 7c941025c: replaced query validated; a plugin standing in for validation still gets the cycle/depth guard)
- [x] **57 (row 4, V). `mutation { __typename }` without a Mutation type panics** (supergraph_state.rs:305); main 400. (fixed 7bd2eafac: 400 OPERATION_RESOLUTION_FAILURE; `OperationView::root_type` for plugins still panics on such an op)
- [x] **58 (row 5, P). `@join__field(type:)` narrowed field dropped** from the request, comes back null. Fixed in 76d958160: a subgraph without the supergraph type gets the field's type it has there (`sg_ret`), `__typename` kept. Same responses as main, qp_benches within ±2%.
- [x] **59 (row 6, P). Nested root re-entry returns `scope: null`** after 1 request (main 4). Fixed in d34f4bf3d: moving an entity fetch later to share a request no longer leaves a root re-entry behind it (the two had batched into one request that waited on itself). 4 requests, 4 waves, same as main.
- [x] **60 (row 7, P). QUERY_PLAN_BUILD_FAILED where main plans**: products-list "no usable key", context-basic `@fromContext` on a union. Fixed in 271664d43: a field moves to another owner at a unit's root only when that owner can be keyed; a @context on an interface/union is set by its objects. Both match main. qp_benches 59+60 within ±1%; corpus (69,189 ops) identical to 7bd2eafac.
- [x] **61 (row 8, V). Authz: same field written twice** nulls the whole parent. Fixed in bd442fe13: a field out in one place and kept in another stays. router_benches on par (extra passes only when a field ends up empty).
- [x] **62 (row 9, V). `@defer` args read as text**: `label: null`, `")"` in label, variable named `label` turn deferral off. Fixed in 73847744a: arguments read with the lexer, strings decoded. All 3 cases match main.
- [x] **63 (row 10, V). `@defer` blocks the first part**: deferred root field, `@defer` + `@skip` fragment. Fixed in 09195ba7b: a root-level block reuses the primary request only for a root field it has already, else its own request per subgraph (siblings no longer share one, part of 87); `@defer` with `@skip`/`@include` deferred, the condition in the block fetch. Matches main, corpus: 3 root-level `@defer` ops get their own request (1 loses a wave).
- [x] **64 (row 11, V). `@defer` inside a mutation** splits it into 3 requests. Fixed in 35e17e96c: deferred fetches don't count when a mutation field joins the request before it. 1 mutation request, like main.
- [x] **65 (row 12, V). `@defer(if:false)` costs an extra request**; field in both parts fetched twice. (e2e `missing_if_variable_defers`.) Fixed in 80c2357d9: `@defer(if: $v)` planned both ways under router-made conditions, missing var defers; a field the first part has already isn't fetched again (only one written before the fragment). e2e `missing_if_variable_defers` passes now.
- [x] **66 (row 13, V). Demand control counts an entity fetch under an excluded parent.** Fixed in 2726056f7: an entity request's estimate is under the @skip/@include on its paths in the operation. `dc_include_false` matches main (0).
- [x] **67 (row 14, V). Header rule failing at runtime → 500** instead of partial 200 + HEADER_PROPAGATION_FAILURE. Fixed in 7fb790602: the rule fails its requests only (null + HEADER_PROPAGATION_FAILURE + service), 200. Matches main.
- [x] **68 (row 15, V). Field conflict the validator misses is sent to the subgraph** (main failed planning). Fixed in e6289dade: the validator skips a visited fragment instead of stopping, so it finds the conflict: a validation error now, nothing sent (main: QUERY_PLAN_BUILD_FAILED).
- [x] **69 (row 16, V). Lone surrogate escape in a subgraph string forwarded** (main: malformed response). Fixed in baf320745: a lone surrogate escape makes the response malformed. Matches main.
- [x] **70 (row 17, R). Subscription root skipped by a variable + multipart** → NOT_ACCEPTABLE; SSE/WS `{"data":{}}`. Fixed per the spec in 1bdd76449: @skip/@include on a subscription root field is a SingleFieldSubscriptions validation error on every transport (f146bca10's multipart tweak undone there). Main subscribes, which the spec doesn't allow.
- [x] **71 (row 18, R). Subgraph metrics**: `graphql_response_status` always ok; `error_type` loses the code. Partly fixed in 3d301d8e1: `graphql.response.status=error` when the body has errors (memmem first, metrics on only). Left: `error.type` for a malformed body stays the status code only, the body is parsed later by the executor.
- [x] **72 (row 19, P). Overfetch: parent type condition lost** (union-overfetching: 1 → 3 requests). Fixed in 4c7a8571a: an entity fetch used from one type condition keeps it in its merge path. 1 request for an AnonymousReview, like main; corpus unchanged.
- [x] **73 (row 20, code). `on_subgraph_execute` end hook reparses without custom scalar paths.** Fixed in c5f521660: a body the hooks left alone goes on as written. Left: a hook that changes anything gets the whole body written back, big numbers rounded.

### Behavior changes
- [x] **74 (row 21, P). More requests/waves** on simple_overrides, testing (`@skip(if:true)` hop), root-reentry, iobj-typename. Partly fixed: simple_overrides in a3fa35df7 (a shared root field joins the subgraph another root field needs), testing in 123ee02f6 (a keys-only fetch runs under its dependents' conditions); both 1 request like main. Was open: root-reentry (main splits the shared root field `system` across both subgraphs, new re-enters `{healthCheck}` a wave later) and iobj-typename (`b` waits for `c`, which it doesn't need). Fixed: root-reentry in 8849a312c (a query-type field goes with its shared root field from its owner; root re-entry stays the fallback, never under a mutation) and iobj-typename in 3c83acb5b (the type condition goes to the subgraph with its fields, which also gives `__typename`). Both 1 wave fewer, same as main. Corpus both unchanged, qp_benches and per-stage bench on par, audit no change vs base (4 failures in non-resolvable-interface-object and partial-union-complex fail on base too).
- [x] **75 (row 22, V). Several operations, no operationName**: main runs the first; new 400. Finding 21's note is wrong. Kept by design (2026-12-12, user: nothing that breaks the GraphQL spec): several operations with no name is a request error per the spec, new's 400 stays.
- [x] **76 (row 23, V). Unknown `__bar` field**: main drops it; new QUERY_PLAN_BUILD_FAILED. Fixed per the spec in 0d7c8f19f: a FieldsOnCorrectType validation error (main drops the field, which the spec doesn't allow).
- [x] **77 (row 24, V). `@skip(if: $s)` with explicit null** writes the field. Kept by design: spec §6.3.2 CollectFields skips only when `@skip`'s `if` is true, so `null` writes the field (`skip_include_see_coerced_values` pins it). Main leaving it out isn't what the spec text says. graphql-js raises a field error instead; revisit only if we decide to follow it.
- [x] **78 (row 25, P). Supergraph load accepts what main refuses** (bad requires/key field sets, graph enum without @join__graph). Fixed in ffa482a67: unknown/malformed key, requires, provides field sets and a graph without @join__graph are load errors. Both corpora and every e2e fixture still load.
- [x] **79 (row 26, P). Supergraph load refuses a field of an undefined type** (main serves). Kept by design: a field of an undefined type makes the schema invalid, refusing it is right.
- [x] **80 (row 27, R). Authz: interface field + typed fragment at one key** nulls the open one. Fixed in 65ae88564: rejection narrowed to the types without an open typed selection at the key.
- [x] **81 (row 28, R). Malformed subgraph bodies**: 250 depth cap, bad UTF-8 in unread key, `errors: null`, `data: "x"`, composite key missing nested field. Kept by design: the depth cap guards the recursive reader's stack; invalid UTF-8 isn't JSON; `errors: null` read as no errors; bad `data` nulls only that subgraph's fields; a representation missing a key field can't be resolved, so the entity is dropped and not sent incomplete.
- [x] **82 (row 29, R). Unmapped entity errors keep `_entities` paths** (main: no path). Fixed in e934b6730: no path (spec: a path names a place in the response).
- [x] **83 (row 30, R). New NON_NULL_VIOLATION errors**, defer part error text/path/code changed. Kept by design: spec §6.4.4, a null in a non-null field is a field error, so the error is right.
- [x] **84 (row 31, R). Unknown/inaccessible enum values nulled** inside lists/objects. Kept by design: spec result coercion of an enum, a value outside the enum is a field error and a null.
- [x] **85 (row 32, R). Introspection in a mutation answered** (main `{}`). Fixed by 0d7c8f19f: `__schema` on the mutation type is a FieldsOnCorrectType validation error now (spec: only the query type has it). Main's `{}` isn't right either.
- [x] **86 (row 33, R). Fragment self-spread two fields down**: 200 validation error vs 400. Kept by design: a fragment cycle is a NoFragmentCycles validation error (spec); 200 for `application/json` follows GraphQL over HTTP.
- [x] **87 (row 34, R). Defer details**: sibling root defers merged, extensions in last part, x-cost-actual primary only. Kept by design: merged sibling defers send one request, not two (fewer fetches, the incremental delivery format allows parts together); `extensions` go in the last part since they come from every request; `x-cost-actual` is a header, sent before the deferred parts exist.
- [x] **88 (row 35, code). Plugin API**: `on_subgraph_execute` public fields empty, merge vs replace, dedupe flag honored, error count after hooks, no demand_control_cost with defer, queryPlan in end-hook extensions, validation rules uncached. **Partly fixed in 34e77a20a**: the end hook gets demand_control_cost with defer. Kept: the dedupe flag is honored, the error count is after hooks, queryPlan is in end-hook extensions, plugin rules are uncached (they may read the request). **Open, the user decides (with 94):** `on_subgraph_execute` public fields empty with the prebuilt body, and writes merge. **Decided 2026-12-12, done in 1adcaf2b8:** plugins read query, variables, operation name, extensions, headers and body (`query()`, `variables()`, `operation_name()`, `extensions()`, `body()`); they change only the headers, the operation name (`set_operation_name`) and add extensions (`add_request_extensions_field`); query, variables and body are crate-private.
- [x] **89 (row 36, R). `graphql.analysis` called before the 406.** Fixed in 9be9c489f: checked with the variables before the stage.
- [x] **90 (row 37, R). Logs/metrics**: partial_response, subscription errors counted, SUBSCRIPTIONS log target. Kept by design: `data: null` isn't a partial response; subscription event errors are GraphQL errors and count; the log target is cosmetic.
- [x] **91 (row 38, R). Validator linear scans** (20k variables 5x slower, debug). Fixed in 70fd56042: 20k used variables 1.95 s → 28 ms, 20k unused 540 → 15 ms (release); small op 4.49 vs 4.50 µs base.
- [x] **92 (row 39, R). Limits**: exactly `max_tokens` accepted; `timeout: 0s` fails introspection-only. Timeout part fixed in 469c52b26. `max_tokens` kept by design: the limit is "at most n", so n tokens pass.
- [x] **93 (row 40, R). Cosmetic** list in the report. Kept by design: field order follows the spec; `[1"a"]` is valid (a number may be followed by a string); duplicate JSON keys are undefined by RFC 8259; extra variables are ignored by coercion; the rest is order or text.

Also: e2e `max_aliases_per_request_splits_batches` snapshot is stale (router sends 1 like main).

## Compatibility review, 2026-12-11 (opencode router-parity/compatibility-report.md)

Same findings as above: #1 = 61, #2 = 66 (enforce mode at `max: 0` rejects what main runs), #3 = 67 (also `application/json` keeps 200 but loses data), #5 = 62 (also an escaped quote truncates the label), #6 = 63 (also a label containing `@`), #9 = 75, #12 = 65, #13 = 64, #16 = 93. Unverified there: missing root = 57, abstract-type authz = 54, DNS (hickory vs system resolver), stale batch-cap snapshot, error accounting across subscription/defer transports.

New:
- [x] **94 (#4, source). Rust plugin API**: `hive_router::graphql_tools` re-export gone; parse AST, validation-plan customization, `on_query_plan` operation/planner replacement and end-hook plan accessor, `on_execute` plan/operation AST removed; end hook data is `ResponseData`; `on_supergraph_load` SDL views instead of AST. Existing plugins don't build. **Open, the user decides** (with 88's plugin fields): the plugin API changed with the port; whether to bring back any of it. **Decided 2026-12-14:** no plan or planner replacement in `on_query_plan` (plugins don't modify plans); the plan stays out of `on_execute` (not leaked); custom validation stays as `with_rule` (OperationView + SchemaView, used by plugin_examples/root_field_limit and e2e plugin_operation_filter); removing built-in rules and swapping the validated document are not back (spec rules stay on). Views are enough (user, 2026-12-14): no `graphql_tools` re-export or parsed AST for plugins. `on_supergraph_load` SDL views are fine (user, 2026-12-14). End-hook `ResponseData` is fine (user, 2026-12-14). Nothing left open.
- [x] **95 (#7, source). `query_planner.timeout` no longer interrupts planning**: checked after the planner and program finish; cost formulas compiled after the check. Kept by design: checked once the plan and program are done (ponytail comment in query_plan.rs); plans take milliseconds, so the check inside the planner loop waits until one takes seconds.
- [x] **96 (#8, source). Benchmark workflow broken**: `.github/workflows/benchmark.yaml` asks for `graph_benches` / `executor_benches` (removed), expects 7 artifacts from 6 targets, parser bench no longer built. Fixed in ae829512f: five criterion benches built and run (checked they build locally). The non-criterion `pipeline` bench isn't in CI.
- [x] **97 (#10, suite). `graphql.normalize` span and its `cache.hit` attribute gone**, normalized-operation debug log gone. Kept by design, decided in finding 22 (c8074f76f): there is no normalize stage anymore, its span went with it; cache metrics kept.
- [x] **98 (#11, source). Subgraph span document/hash** come from the sent body text, so they move with print changes and the forwarded name (52 kept the doc; hash stability not considered). Kept by design: the span says what was sent, so document and hash follow the request the subgraph got.
- [x] **99 (#14, run). Plan cache keyed by planner input text**: a formatting-only change misses (main 2 hits/1 miss, new 1/2). Kept by design: the same text hits; a formatting-only change is a new key. ponytail: hash tokens instead of text if a client varies formatting.
- [x] **100 (#15, source). Exposed plan replans** after getting the program, even on a cache hit, outside the timeout check. Timeout part fixed in bf0ecb845. Still replans on each exposed request by design: debug-only and opt-in, and caching it would grow every cached plan.
- [x] **101 (review). Reload e2e no longer asserts plan-cache isolation**; many legacy planner/parser/validation tests deleted, coverage not shown equivalent. Kept by design: the plan cache lives on the runtime and the test checks the reload built a new runtime, so the plan cache is new too. The legacy tests went with the code they covered.

- [x] **Audit 177/199 → 199/199 (2026-12-12).** Two audit failures that were there before the 74 fixes:
  partial-union-complex (a union field more than one subgraph could answer planned members only
  one of them has; main keeps only the shared ones, `narrow_partial_union_paths`) fixed in b5e4e0fce,
  6 union.rs snapshots back to main's member sets; non-resolvable-interface-object (`b: null` for
  an interface object value when nothing implements the interface) fixed in c3294be97. The 18
  abstract-types failures in the first run were the slow-start health check. Corpus: request,
  alias and wave counts unchanged (text changes only for audit union-intersection/partial-union,
  grafbase inaccessible, and anon/8b838a38 piece ids); qp_benches, per-stage and pipeline benches
  on par.
- [x] **102 (review 2026-12-12; fixed on the Laboratory side: graphql-hive/console branch kamil-router-new-plan). Exposed `extensions.queryPlan` is a `FetchPlan`** (8d06f962b), main sends the `QueryPlan` node tree. The router's own Laboratory only reads `{kind:"QueryPlan", node}` (zod check in hive-laboratory.umd.js), so its plan view stays empty; other tools reading the plan break too. No changeset mentions it. The node-addon still converts to the `QueryPlan` shape. User decides: send the old shape, or keep `FetchPlan` and update the Laboratory.
- [x] **103 (review 2026-12-12, low). `@defer` next to a custom executable directive isn't deferred** (fixed, see git log: "a `@defer` beside another directive is deferred"; root `@defer @skip/@include` is deferred now too): `bare_defer`/`cond_defer` (fast_exec/program.rs:2865) allow only `@skip`/`@include` beside it. The spec lets a server send deferred data inline, so it's allowed; read-only finding, not traced.

## Compatibility review, 2026-12-14 (main 55f53b5ee vs kamil-fast-port 028c03d7a)

Full report: ~/Work/guild/worktrees/compat-review/REPORT.md. Every entry marked (run) has a test in
~/Work/guild/worktrees/compat-review/repro/ that passes on main and fails on the branch.

### Critical
- [x] **104 (run). Authz: the planner mask judges `... on Interface` by the interface's rule** (reopens 54/61). e5d9c2fb6 fixed the filter, not `mask_fields` (`planner/op.rs:373-460`). With one other denied field, an allowed `handle` is left out of the fetch and the null bubbles to `me: null`. The reverse case: a denied field is still sent and only nulled in the writer. Repro `authz_dc_1.rs`. Fixed in 4a814c492.
- [x] **105 (run). A narrowed field gets a fragment on an impossible type.** `media` is `[Book]` in `a`, which also has `Movie`: the branch sends `...on Movie{length}` under it, which a validating subgraph rejects. 58 covered only the subgraph without the supergraph type (`plan.rs:4219-4231`). Repro `planning_1.rs`. Fixed in d4a8b42bb.
- [x] **106 (run). `narrowed-not-implemented-here`: `title` is asked of `a` (its `Book` has none), `isbn` is dropped.** Both come back null. Repro `planning_2.rs`. Fixed in d4a8b42bb.
- [x] **107 (run). `@requires` with root inline fragments: `price` is never fetched** (the representation has no `price`). The snapshot was accepted in 2d8a0a612. Repro `planning_3.rs`. Fixed in b97fdc7bb (fetch) and 3db0ba930 (representation).
- [x] **108 (run). A provided key for a `@requires` jump (#1809) isn't fetched**: `price: null`. Repro `planning_4.rs`. Fixed in b97fdc7bb.
- [x] **109 (run). `@requires` selecting a `@fromContext` field**: `offer` is sent with no selection set and `value` is never fetched. A case main refused is now sent. Repro `planning_5.rs`. Fixed in 3db0ba930.
- [x] **110 (run). A `@fromContext` selection reading a `@requires` field**: `id2`/`id3` are never fetched (null in the representation). Repro `planning_6.rs`. Fixed in b97fdc7bb.
- [x] **111 (run). `arguments_to_variables` + a comment before `{` crashes the request.** `extract.rs` `header()` inserts at `prev_end()`, which lands inside the comment; `coerce_variables.rs:31` underflows (my 365d83159; before it, `$_v0` was left undefined). Repro `validation_201.rs`. Fixed in 14afaa792.

### Functional
- [x] **112. Not rebased on main** (done 2026-12-15: rebased onto origin/main, force-pushed 4fd81de4c): #1997 is missing (embedded `Router`/`RouterBuilder`, `parse_yaml`, `ring` feature, `Send + Sync` registry, persisted-documents CDN env at config load), plus 13 dependency bumps (Laboratory 0.4.2).
- [x] **113 (run). A custom executor's answer without `bytes` is lost** unless some plugin has a subgraph end hook (`map.rs:482-486`, `plan.rs:1788`); the WebSocket executor's error path is the same. Repro `plugins_1.rs`. Fixed in 3d445f4d5.
- [x] **114 (run). `on_subgraph_http_request` sees `query() == ""`** and empty variables, name and extensions: the body is taken before the hook (`http.rs:913-916`). Repro `plugins_2.rs`. Fixed in 3d445f4d5 (with APQ on, the hash-only attempt's body has no query, so `query()` is still empty there).
- [x] **115 (run). 45 is fixed for single responses only**: `@defer` part errors are counted after masking, so a masked code isn't counted. Repro `response_obs_1.rs`. Fixed in 98044b98c.
- [x] **116. The `on_execute` start payload's `data` is gone** (d693ae625); 94 doesn't list it. Removal was on purpose (d693ae625); documented in e95a6b2ba (`.changeset/router_plugin_hook_payloads.md`, also covers the 94 hook changes).

### Behavior changes
- [x] **117 (run). Introspection off + nested `__schema`**: 500 QUERY_PLAN_BUILD_FAILED instead of INTROSPECTION_DISABLED (the policy is checked at the root only). Repro `config_state_2.rs`. Fixed in 25bc6a56c. Still open, on main too: with introspection on, a nested `__schema`/`__type` isn't answered (here a 500 QUERY_PLAN_BUILD_FAILED, main `{"data":null}` or a subgraph error).
- [x] **118 (run). `__type` under a non-query type**: 400 FieldsOnCorrectType where main gave 200 (spec, same commit as 76/85). Repro `validation_101.rs`. Kept by design: the spec puts `__type` only on the query root type, so it is a validation error elsewhere.
- [x] **119 (run). An interface's type rule now applies to `... on Interface` inside an object or union** (main flattened first). Repro `authz_dc_2.rs`. Fixed in 4a814c492.
- [x] **120 (run). `by_response_shape` actual cost is lower** (counted over the client response: a type condition without `__typename` costs 0, nulled objects cost 0). Repro `authz_dc_3.rs` (3 vs 1). Fixed in 807ac4dc1: the cost walk reads a copy with every object's `__typename`. Nulled objects still cost 0 (they aren't in the response).
- [x] **121 (run). `max_tokens` counts string, float and block-string literals** (main didn't). Repro `http_2.rs`. Kept by design: strings, floats and block strings are lexical tokens in the spec; main undercounted them.
- [x] **122 (run). A coprocessor `body` reply runs plugin validation hooks and rules twice** (side effect of 56). Repro `plugins_3.rs`. Fixed in 8cab2a536: hooks and rules run on the client's text, the replaced text gets the router's own validation.
- [x] **123 (run). The `@defer` timeout part drops subgraph extensions** (`Incremental::fail_pending`). Repro `defer_subs_2.rs`. Fixed in e49e3554c.
- [x] **124 (run). A failed multi-fetch entity request gets the first fetch's `affectedPath`** (main: none). Repro `execution_1.rs`. Fixed in 539a99a25.
- [x] **125. DNS through hickory** (intentional): NSS, per-domain resolvers and VPN split DNS are ignored; `/etc/hosts` is read once; IPv6 first. The coprocessor and WebSocket still use the system resolver. Kept by design: hickory replaced the per-lookup DNS threads (memory-per-request work, 638→349 MB).
- [x] **126.** (done: key hashes only the filter's rejected fields; DeniedRules/mask_fields gone, checked 2026-12-15) **The plan cache key includes every rule the user fails schema-wide**: more misses for multi-role traffic (code). **Notes 2026-12-14 (left for the user):** a hit-rate cost, not a correctness bug. The planner reads `denied` only through `op::mask_fields`, so the plan depends on the masked-field vector alone. A tighter key must cover every (type, field) question `mask_fields` asks; keying on what `filter_unauthorized` looked at could miss one (abstract expansions) and share a plan across roles. Safe options: compute the mask from the parsed doc before the cache lookup and key on it, or keep the schema-wide key. **Decided 2026-12-15:** do it like main, in its own session (not on kamil-fast-port here): the filter's `rejected_fields` (already in the key) becomes the only auth input, `DeniedRules` and the planner's `mask_fields` go; must be as fast or faster, node-addon untouched (it passes no auth).
- [x] **127. Interface fields main type-expanded are judged by the interface field's rule only** (code). Kept: composition gives the interface field the AND of its implementations' rules (e2e `authorization_directives_filter.rs` SocialAccount.handle), so checking it alone is never looser than checking each object's rule. Main judged per object only where its planner type-expanded (a field some implementation can't resolve through the interface), so its answer hung on the subgraph layout; elsewhere main used the interface rule too (the same SocialAccount test is on main). Ours can deny more in those expanded cases (a `tw`-only user gets no Tw handles), never lets more through. **Decided 2026-12-15:** matches Apollo Router (interface field = AND of the implementations; per type only through fragments), and that's what we follow.
- [x] **128. A plugin skipping validation by setting `errors` no longer turns off other plugins' `with_rule` rules** (code). Kept (flag for the user): a plugin standing in for validation skips the router's rules, not other plugins' rules; a limit rule (plugin_examples/root_field_limit) shouldn't be turned off by another plugin.
- [x] **129. Override labels set in `on_query_plan` change the plan** (code). Kept as a fix: main already lets `on_query_plan` write the labels (`CanWriteProgressiveOverride for hooks::OnQueryPlan`) but never read them again, so the write did nothing. Here it takes effect (a0a49170a).

### Performance
- [x] **130 (run). Consecutive shareable mutation fields: 2 requests where main sends 1.** Repro `planning_7.rs`. Fixed in 2977be0a6 (+ 51f5b8484 putting back 06447c17e): a field any owner runs goes where the next field has to.
- [x] **131 (run). A shareable mutation root field goes to the subgraph needing 3 requests and 3 waves** (main 2 and 2). Repro `planning_8.rs`. Fixed in 2977be0a6: the hop key's subgraph counts as a request; a then c, 2 requests in 2 waves.

### Cosmetic
- [x] **132 (run). Parse error message text** (`http_1.rs`); **tab and BOM columns** in parse and token-limit locations (`http_3.rs`, `validation_1.rs`); **`affectedPath` loses `|[T]`** (`execution_2.rs`); **`@defer` parts ready together go out one payload each** (`defer_subs_1.rs`); **the "actual cost exceeds max" warning is gone for `@defer` and subscriptions** (`response_obs_2.rs`). Code only: subscription span errors masked, empty subgraph span on a header rule failure, multi-alias error order, `response_size_estimate` without the 1.2× buffer, `on_supergraph_load` hooks on an unparsable SDL, `1`/`1.0` sharing a variable, input-object key order, a plugin's `allow_expose` not read. **Progress 2026-12-14:** tab/BOM columns fixed in 606135f56 (parse errors count like validation errors); the cost warning for `@defer`/subscriptions fixed in 42445830e. Left as is, for the user: parse error message text (our wording names what was found), `affectedPath` `|[T]` (main's conditions come from its graph walk, ours only from the client's fragments; a trailing `|[T]` would match this repro but not main in general), `@defer` payload grouping (same merged data). **Decided 2026-12-15:** parse message text and `affectedPath` are fine.

Main bug found: `@defer` inside `__schema` panics on main (`selection_item.rs:371`); the branch answers.
Not re-checked: the plan corpus at HEAD, usage-report hash parity, and estimated cost on multi-subgraph plans.

## Compatibility review, 2026-12-14 (opencode, main 55f53b5ee vs kamil-fast-port 14afaa792)

Full report: ~/.local/share/opencode/worktree/114950/quiet-river/compat-report.md. (run) = checked
with `fast-qp plan` on lib/node-addon/fixture/federation-example; (code) = checked in the source.

### Functional
- [x] **133 (code). A comment or comma after `if:` in `@include`/`@skip` drops the field from the response.** `name @include(if: # note` + newline + `$show)`: the fetch is right, but `dirs()` (`fast_exec/program.rs:2503`) reads the directive as text, sees `#` (or `,`) where it wants `$`/`true` and returns NEVER, so the layout leaves `name` out. Same function: a custom directive starting with `include`/`skip` (`@includeIf(if: $x)`) is read as `@include`. Fix: read the parsed directive (like 62 did for `@defer`). Fixed in a898e8479.
- [x] **134 (run). `"$name"` inside a string literal is read as a variable use.** `me { name(x: "$s") }` with `$s` used elsewhere: the accounts fetch declares `$s` and doesn't use it, which a validating subgraph rejects (unused variable). `print.rs:239-248,453-465` scans the printed text for `$`. With `arguments_to_variables` on (default) field-argument literals are extracted first, so it hits directive-argument strings, every operation with the option off, and always in the npm addon. Fixed in c6649899e.
- [x] **135 (run). A client variable named `$__none_0` collides with the router's computed one.** `query Q($__none_0: Boolean) { me { id ... @defer(if: $__none_0) { reviews { body } } } }`: the accounts fetch declares `$__none_0` twice (`vars $__none_0, $__none_0`) and the inline reviews fetch reads the client's value as the router's condition. `cond.rs:11-18` names by index without skipping client names; main skipped declared names (`ast/defer.rs:357-375`). Fix: reserve client names before naming computed ones, one mapping for printing, runtime and the addon's `computedVariables`. Fixed in 090758236.
- [x] **136 (code, unconfirmed). `@defer(if: $d)` with explicit `null`**: deferral reads null as "not false" (deferred, `plan.rs:395-400`) but fetch conditions read it as false (`plan.rs:363-370`); main used `unwrap_or(true)` for both. Spec: `if` is `Boolean!`, so an explicit null shouldn't get this far. Needs a run to see what the client gets. Confirmed: the response was right, but the fragment's fields were fetched up front. Fixed in 80b9886de.

### npm `@graphql-hive/router-query-planner`
- [x] **137 (code). The `projection` shape changed**: `key`/`kind`/`from`/`selection.fields`/`if` and a `nonNull` array instead of `name`/`alias`/`selections`/`nonNull: true`/`itemNonNull`; `ProjectionCondition` type gone. JS consumers break at runtime (`field.alias ?? field.name` is undefined, `if (field.nonNull)` is always true). Decided 2026-12-14: release as a major (`.changeset/node_addon_projection_from_program.md`). Done in 32b09270d.
- [x] **138 (code). `computeCacheKey` no longer throws on a document that doesn't parse**: it hashes the text (`lib/node-addon/src/query_plan.rs:88-102`). Callers that relied on the throw go on to a cache lookup. Kept by design, already in `.changeset/node_addon_projection_from_program.md`: no parse per key; `queryPlan` still throws on it, so it never gets cached.

### Telemetry
- [x] **139 (code). The validation-errors debug log's `document` is the client's text** (comments and whitespace kept); main logged the printed operation (`pipeline/validation/mod.rs:211`). Also the "a mutation field made `data` null, the fields after it don't run" debug event is gone (`plan.rs:454-468`). Mutation debug event back in 444858a31. The validation log keeps the client's text: there is no printed operation anymore, and the text is what came in.

### Dev tooling
- [x] **140 (code). `cargo dev` fails**: `qp-dev-cli` has two binaries (`qp-dev-cli`, `fast-qp`) and no `default-run`. `graph`, `paths`, `fetch_graph`, `normalize` and `projection` commands are gone from `qp-dev-cli`. `cargo dev` fixed (default-run). The removed commands printed old-planner internals that no longer exist; not coming back.

Not new: Rust public API, `graphql-tools` and `hive-console-sdk` breaks (major changesets already there); plugin views and exposed plan format (94, 102).
