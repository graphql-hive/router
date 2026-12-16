# What's left to get the full benefit of the fast parser, planner and response storage

As of 2026-12-09, on `kamil-fast-port`. Step 7 (normalization off the request path) is coded and
passes its checks except the bench, which is still running. It isn't committed yet.

`[~]` = skipped by decision, kept for the record.

## Parser: one parse, read by everything

- [x] **Step 7, finish:** (done, 729fc02de) bench at parity, commit. After it lands, the request path reads only the
      router's parse. graphql-tools' document is built only when plugins are registered, plus once
      per new operation for the Hive hash.
- [x] (b1d035a6b) **Hive hash off the parse.** It still converts to graphql-tools' document, normalizes it with
      the Hive SDK and minifies the result, once per parse-cache miss. That costs a document build
      and two prints on every cold request. Port the SDK's normalization to the parse, then check the
      hashes match on the corpus.
- [x] **Token limit in the parser.** DONE 91a799eb0 (2026-12-09): counted in `Lex::bump`, error at the first token over the limit, no second lex. Was: count every token once, in the router's lexer. With `limits.max_tokens` set, the text is lexed twice, and
      graphql-tools parses anything near the limit. Count tokens in the parse itself, with the same
      error message and position.
      SKIPPED 2026-12-09: lexing twice only happens on a parse-cache miss, and graphql-tools only runs
      near the limit. Matching its exact counting (names at EOF, combine resets) isn't worth it.
- [x] **Parser panics on a non-ASCII character outside a string** (`{ été }`): DONE 91a799eb0, a non-token character is read whole. Was: `Lex::err` slices the
      text inside a char. Reachable from any request. Fixing with the parse-error work below.
- [x] **Parse errors.** DONE 91a799eb0 (2026-12-09): own `ParseError` with line/column, graphql-tools off the path; differential check over 228k texts: nothing graphql-tools accepts is rejected; ours still accepts a string or BOM right after a number (`5"x"`), left as is (user decision 2026-12-09). Parser ~1-10% faster. Was: our own messages (needn't match graphql-tools), no graphql-tools on the path. A text the router's parser rejects is parsed again by graphql-tools, just
      for its error message. Give the router's parser the same messages and positions, then remove
      the graphql-tools parse from the request path.
      SKIPPED 2026-12-09: error path only, and cached. Copying combine's messages buys nothing.
- [x] (6c227e6bb) **Parse and validation hooks.** These are public API that still hands plugins graphql-tools'
      `Document` and validation plan. They're why the document is kept when plugins are registered:
      - a plugin that swaps the document gets printed and re-parsed;
      - a plugin that changes validation inputs falls back to graphql-tools validation.

      Give them views over the parse, like the later hooks have. Plugin API break: plugin-api.md.
- [x] (6c227e6bb) **Validation rules from plugins** (`with_rule`) read an `OperationView` built from
      graphql-tools' document. Switch it to `OperationView::parsed`.
- [x] (b1d035a6b) **Minified document** (usage reporting, spans): it's a second pass over the text with
      graphql-tools' minifier. Print it from the parse.

## Planner

- [x] **Step 6, `arguments_to_variables`** (done) (on by default on main). The router no longer applies
      it: the plan cache is keyed on the raw text, so each literal value gets its own plan. Extract
      literals into variables in the planner and key the cache on the extracted text.
- [~] **Exposed plans and node-addon.** They print the program, then re-parse every request text
      into the old AST (`query_planner/fast.rs`, `document()`). Build the plan nodes straight from
      the program.
      FOUND 2026-12-09: `QueryPlan<Planning>` keeps an AST `Document` per fetch (public contract),
      so "from the program" still means building those documents: the work is a Doc → AST
      `Document` builder in place of the graphql-tools re-parse. Debug/addon path only, never
      per request. Exposed plans also still re-plan the client text apart from the cached
      program (same masks now). SKIPPED 2026-12-09 by the user's choice.
- [x] (b8e66876a) **Exposed plans ignore the authorization mask.** Now planned with the request's denied + rejected masks and the named operation (`FastSchema::exposed_plan`); e2e `exposed_plan_leaves_out_denied_fields`.
- [x] (66dbe9194) **Estimated demand-control cost** re-parses each cached plan's subgraph request texts with
      graphql-tools (once per plan). Read them with the router's parser, or compile the formula
      while printing.
      DONE: request texts parsed with `doc::parse`; formula and by-subgraph actual cost walk the
      Doc. Left: argument values still go Doc value → graphql-tools value → AST `Value`, because
      `CostExpr::ListSize`/`InputArgCost` hold an AST `Value` (new item below).
- [x] (ecd21fb9a: compiled into SliceArg / InputCost, no values kept) **Demand-control argument values** go through `to_graphql_tools_value` to fill the AST
      `Value` in `CostExpr` (formula.rs, demand_control/mod.rs `doc_set_plan`). Once per plan,
      off the hot path; port only if graphql-tools goes away entirely.
- [x] (3e9ed5288) **Introspection next to subgraph fields** returns NotPortedYet.
- [x] (9c04ccf86) **Introspection next to `@defer`**: answered in the primary part, also inside a deferred fragment (a deferred fragment's fields may go out early).
      DONE 2026-12-09. Found: the planner already leaves `__schema`/`__type` out of the
      subgraph requests, and the store has cells for them, but the client layout skips them. So
      the job is writing locally resolved values into those root keys, in the client's order.
      Found: the planner's root walk flagged `__schema`/`__type` as "unknown field" (the dump
      example doesn't check spots, so it looked fine). Fixed: skipped at the root like
      `__typename`. Answer: resolved after execution and spliced into `data` in client order.
      Still NotPortedYet: introspection next to `@defer` (new item below). Answer the introspection part
      locally and merge it into the planned response.
- [x] (180df9509, split kept by choice: inStock / shippingEstimate / both are 3 calls; a fold of plain+@requires fetches matched main but was dropped as more complex) **`max_aliases_per_request: 1`:** 3 requests where main sends 1. This is the
      `entity_batching` e2e failure.
- [x] (599448420) **Mutation field under many conditions:** over 30 s (2^20 combinations). It needs fetch
      conditions in CNF, with no cap. The test is ignored for now.
      PARKED 2026-12-09 by the user ("we will move back to it soon"). Test:
      `query_planner::tests::mutations::field_selected_under_too_many_conditions_is_turned_down`
      (20 × `@include(if: $aN) @skip(if: $bN)` on `create`, a field between each).
      DONE 2026-12-09: not CNF in `When` but router-computed Boolean variables. `PKind::NoneOf(k)`
      prints `@include(if: $__none_k)`; `Var::none_of` atoms computed in `read_variables`,
      written by `var_value`. Linear text, ~0.1 s for 20. Exposed-plan `vars` line lists only
      client vars (by design). Note: `none_name` leaks one name per index ever used.
- [x] (f09ec7242) **Plugin `filter_operation` results** are nulled by the writer, but the subgraphs still get
      those fields. Pass them to the planner as a mask, as authorization does.
- [ ] **Small planner items** marked `ponytail:` in `planner/plan.rs` and `planner/print.rs`:
      - fragments re-expanded at every spread;
      - one `@defer` block per fragment at two paths;
      - `@fromContext` fetches sent alone.

      Only if a profile or the corpus shows them.

- [x] (867daa8e0) **graphql-tools validation fallback** gone: the router's validator handles every request; the graphql-tools limit rules stay as `validate_diff`'s reference. (0e6a097c7: rules and validate_diff deleted, tests ported.)
- [x] (74c943cac) **`Blake3Hasher`** moved to `utils`, `ast::hash` re-exports it.
- [x] (3516f24d6) **AST `Value` in authorization**: args read into `NameGroups`; variable defaults go straight to JSON; `ast::value` + `from_doc` deleted.
- [x] (b69de6c2c) **Introspection on the graphql-tools schema**: moot, graphql-tools 0.5 is gone from the router.

- [x] **graphql-tools out of schema loading** (493f24205), SDK (bab18ddac), anonymize (f55637b27). Left: ValidationError/Options, the AST, shaped.rs, test references.

## Response data storage (writer, `ResponseData`)

- [x] (c68b556f6, no local path left: introspection is part of the run) **`on_execute` end hooks on locally answered operations:** what a plugin changes in the data
      is dropped (`pipeline/execution.rs`). Route it through the writer's patch list.
- [x] **`@defer` end-hook data edits** were dropped (lifetimes). DONE 221842250: the
      hook takes the run out of the progress callback (`Run::hollow` stands in, no allocation)
      and gets real views over the primary part; `one_run`/`one_run_hook` pin the closures to
      the run's lifetime. Hooks run before the primary write (their errors picked from the
      selection, `later_part_has`), so the part is written once with the patches; the part
      writer follows patches (`object::<CHANGED>`, off for the usual write). Later parts look
      their patch up from the raw instance path. Timed (temp harness, scratchpad
      defer_timing.rs.final): plugin-free defer write 61.0 -> 62.0 us, same 567 allocations;
      hook that reads only +0; hook that edits one field +1.5 us, +33 allocations (views).
      Part writer `i.to_string()` and per-object `vec!`s gone (2705bba9e): 567 -> 389 allocations,
      62 -> 58 us. Left: ~3 per part (stored instance path, own data buffer and its growth).
- [x] **`ResponseData` views don't know about rejected fields** (authorization or plugin filters).
      A plugin can read a field that is about to be nulled. DONE aeaa04a84: views carry their place in the
      rejected trie like the writer (e2e views_show_rejected_fields_as_null). Found with it: `@defer`
      parts ignored the rejected paths, a rejected field the router fetched for itself (a
      `@requires` input) went to the client. Part writer takes the trie now (e2e
      deferred_parts_leave_out_rejected_fields); actual cost on defer counts it too.
- [x] **Response cache example plugin** doesn't compile: it uses `payload.data` as JSON
      (`Serialize`, `as_object`). Same at HEAD. Move it to the `ResponseData` view API. DONE 38bd87d30:
      `to_json` + `walk_objects` for the ttl; it now caches a whole response (`{"data":…}`), it
      cached the bare data before and answered hits with it.
- [x] **Subscriptions with plugins:** no plugin hooks per event, same as main (main passed `plugin_req_state: None`, a TODO).
- [x] **Subgraph `variables()` view** for plugins. `SubgraphExecutionRequest::variables()` (793114d31) plus `OnSubgraphHttpRequestHookPayload::variables()` read from the outgoing body (432bbccac); there `execution_request.body` is already taken. The multipart example was broken (files not forwarded), fixed and its test passes.
- [ ] **`ResponseData` patches** are found by a scan per read. Use a map by path only if plugins make
      thousands of changes.

## Pipeline and cleanup

- [x] **Remaining `NotPortedYet` paths:** DONE d7f17d0e0, the error type is gone.
      - ~~a document only graphql-tools parses~~ (gone, 91a799eb0);
      - ~~introspection next to `@defer`~~ (9c04ccf86; next to other fields: done 3e9ed5288);
      - ~~showing this operation's plan~~ (literal `if:` and never-run fetches 07e72cb17; subscriptions, @fromContext, interface objects a1d22b9d1; @defer as Defer nodes 45d861e3e). The last refusals there are plan-build failures (d7f17d0e0);
      - ~~a subscription without its own request~~ (dbadf47e0: its root field skipped, answered once like a query, as main does);
      - ~~an operation without its text~~ (no code site left; refusals d7f17d0e0: invalid document past skipped validation = 400 validation error, labels = plan-build failure, defer run with no first part = timeout).
- [x] **`executor/introspection/partition.rs` and the old `ProjectionPlan`** are dead in the router. DONE 4da77cc29: both deleted, node-addon moved to the program (d9baa3fb4).
      Only dev-cli, node-addon, the benches and a local example still use them. Move those callers
      to the program, then delete both.
- [x] **Old AST normalization** (`query_planner/ast/normalization`) is off the request path. DONE 4da77cc29 (user OK 2026-12-09): deleted with AST minification, the per-subgraph possible types and the normalizing field-set parsers; EntityKeys read keys as written. Was: is off the request path, but
      dev-cli, node-addon and the benches still call it. It's part of the public AST contract, so
      remove it only with that decision.
- [x] (c8074f76f: span dropped; `NORMALIZE_CACHE_*` metrics kept, they still count that cache) **Telemetry:** the normalize span and cache metrics now mean "operation summary". Decide
      whether to rename them (public metric names).
- [x] **node-addon gaps:** DONE ab8643800: alias limits wired, maxContextGroups from the program, stale snapshots updated, 13/13 pass. ~~`@fromContext`, interface objects, literal `if:`~~ (done 07e72cb17, a1d22b9d1) (several operations in one document: fixed d9baa3fb4, it plans the named one). 7 of 11 JS tests
      already fail (stale fixtures), unchanged by d9baa3fb4.
- [x] **Hive Gateway on the new projection.** DONE 2026-12-09, gateway 4a0d7e6f8 on `kamil-router-runtime-new-projection` (not pushed) (executor.ts, test plans via `tests/fields.ts`, changeset). router-runtime tests: same 9 failures as before plus `reuses the in-memory query plan` (fails on the old code too with a copied-in addon: the spy and the handler get different module copies). Non-null error names an aliased field by its alias now (projection has no field names). Was: `gateway/packages/router-runtime/src/executor.ts` (`projectObject`, `trimErrorPath`, `ProjectionCondition`) still reads the old projection: move it to `key`/`from`/`if`/`nonNull`/`selection` and add `computedVariables` to the variables before running a plan. The reference projector in `lib/node-addon/tests/index.ts` is the spec.
- [ ] **Flaky under load:** `header_propagation::should_propagate_response_headers_for_deduped_follower_requests` failed 2 of 21 runs after 4da77cc29 (0 of 6 before, 0 of 10 later in a row). Looks like timing; watch it.
- [x] (906c2871b, split per supergraph, 1.6 s) **Slow under load:** `query_planner::fast::tests::plans_the_bench_operations` takes 19 s alone (same at 74c943cac) and hit the 30 s nextest timeout twice in full runs on 2026-12-10. Split it or mark it slow.
- [ ] **e2e baseline** is 1: `missing_if_variable_defers`, different on purpose
      (`max_aliases_per_request_splits_batches` accepted in 180df9509).

## Behavior diff findings (audit 2026-12-09)

- [x] (all 22 closed, last b933cc597) Work through `findings-vs-main.md` (22 entries: bugs, gaps, decisions). Tick them there.

## hive-corpus comparison (2026-12-10, corpus-vs-main.md)

- [x] **Empty inline fragments** in a planner-added abstract `@requires` input (`...on T{}`): invalid subgraph operation, 11 hive-corpus operations. Fixed e1e134a7e: the printer takes back a fragment that printed nothing (issue_1308 snapshot had one too).
- [x] **Panic: deps on a removed fetch** (plan.rs ~1874 renumbering, `compute_waves` indexes `NONE`). Fixed 8cdd16d26: `again()` also drops what reads from a dropped fetch. No synthetic test, the corpus repro is invalid as anonymized.
- [x] Planner-added field always aliased, fetched twice next to the client's own. Root fields 2d9c89d31; then 493b63c88: aliased only where the planner may add the name (key/@requires/@provides/context, worked out lazily per schema) at a type the written field can share an object with. Aliased planner copies in the corpus 65 → 7, no plan gains fetches or fields; qp_benches on par with 274b77c35, FastSchema::new on par with base.
- [x] Extra entity fetch for an abstract `@requires` input (k4y73, +1 request +1 wave). Fixed 36dfef763: `reachable` goes through an interface's objects; 16 plans lose 1-3 fetches.
- [x] Same entity, same subgraph, two calls at one path (cjng, ~19 plans). Gone with the fixes above; plans with more fetches than main 10 → 1 (that one trades a fetch for a wave). Also 274b77c35: an interface object's `__typename` goes where its siblings go.
- [x] `__typename` on abstract fields with no type conditions (259 plans, 1 field each). By design: `set_piece` asks for it so the executor can tell the type when one position is filled from several pieces (5 include_skip/interface tests pin it). Skipping it per piece broke those; reverted.

## Afterwards

- [ ] Run the plan corpus once at the end (only when asked).
- [x] **Behavior diff against main, module by module.** Done 2026-12-09, findings in their own section above. Compare the pipeline and the modules it touches with `main`, one module at a time, line by line (parse, validation, normalize/operation summary, planning, execution, response writing, errors, plugins and hooks, telemetry, caches). For each difference, write down whether the behavior changed and whether that's on purpose; anything not on purpose becomes a checklist item.
- [x] **Every router config option works on the fast pipeline.** Audited 2026-12-09: 292 fields, only `query_planner.timeout` and abstract type folding not honored (findings section); both closed since (timeout #3 5ee5a8436, folding #20 5b75a4974); ~100 fields without e2e, mostly untested on main too. Go through the whole config schema (`lib/router-config`), option by option, and make sure each one is supported and tested end to end on the fast pipeline: no option ignored, no `NotPortedYet`.
- [ ] Re-run the ChilliCream / gateways burst comparison on the finished branch: CPU per request,
      peak RSS.

- [x] (3243e4106) **`router_benches` doesn't build** since step 7 (729fc02de): it calls `hash_normalized_operation`,
      `apply_authorization_to_operation` and the old payload fields. CI's benchmark job builds it.
      Port it to the new stages or drop the stages it can't reach.
- [x] (211eba637) exposed plan stops building the AST plan tree; (1830a2e84) ResponseShape deleted.
- [x] (b1492061f, 6a6cdaa2e) **AST plan tree only for the node addon:** `with_plan` still parses every request back into `ast::Document` for `plan()`/`plan_and_program`. Scope dropping `planner::ast`.
- [x] (cd9956bc2) **Clippy errors in old code:** `e2e/src/tls.rs:178,398` (unused write amount), `pipeline/websocket_server.rs:949` (3.14 ≈ PI).

- [x] Object without `__typename` (abstract field) was nulled; now written as the declared type, like main (3d3302ae8). Found with kamil-ct payload bench: fast parse+project 0.88 ms vs main 1.87 ms, outputs byte-identical.
- [x] Null bubbling adds no error → 8a911ede8: "Cannot return null for non-nullable field Type.field." + NON_NULL_VIOLATION at the origin; explained by errors at/above/below, failed requests (entity targets, root cells, merge path), rejected/patched fields. Two-pass writer, clean path unchanged (ct parse+project 0.87 vs 0.90 ms). @defer parts name the field. Tests: fast_exec_null_errors.rs + kamil-fixz e2e. Not done: wrong types in nullable spots stay silent. Then 9922f6e21: one pass, paths built bottom-up (Clean/Dirty/Null returns + depth); 1 null 1.44 → 0.905 ms, 90 nulls 1.49 → 0.925, clean unchanged 0.90 (CGU=1). f6ef554d3: @defer writer bottom-up too (fields stack gone), 3 MB defer primary write 1.09 → 0.93 ms, same bytes (scratch defer_write example + bench_defer_primary hook, not committed).
