# The fast pipeline

How the router plans and runs an operation since the fast-pipeline port, and why it's built
this way. Read this before changing the planner (`query_planner/planner/`), the program
(`fast_exec/`), the executor (`executor/execution/plan/`) or the response writer.

The port replaced the old planner, the old normalization step and the old execution engine with
one path: the client's text is planned straight away, the plan is compiled into a program, and
the program turns subgraph bodies into the client's bytes without building value trees. There
is no gate and no fallback; this is the only pipeline.

[`../new-pipeline.md`](../new-pipeline.md) is the original build plan and its day-by-day journal
(Dec 4–5, 2026). It describes the prototype before the port and still names old crates and
switches. Keep it as history; this doc is the current state.

## History

The port was built in about 380 commits whose messages explain each step, with numbers. They
were squashed to keep rebases on `main` simple. The full history is kept under the tag
**`fast-pipeline-history`**. Commit hashes in this doc point into it:

```bash
git log fast-pipeline-history -1 <hash>            # one decision's full story
git log fast-pipeline-history -S'<code>' --oneline # when a piece of code came or went
git log fast-pipeline-history --grep='<word>' -i   # every commit about a topic
```

## Contents

- [The shape of a request](#the-shape-of-a-request)
- [Where the code is](#where-the-code-is)
- [The model](#the-model)
- [Decisions](#decisions)
  - [Ground rules](#ground-rules)
  - [Parsing and validation](#parsing-and-validation)
  - [Planner](#planner)
  - [Program](#program)
  - [Executor and response writing](#executor-and-response-writing)
  - [Errors](#errors)
  - [Pipeline and caches](#pipeline-and-caches)
  - [Authorization](#authorization)
  - [Plugins and coprocessor](#plugins-and-coprocessor)
  - [@defer](#defer)
  - [Subscriptions](#subscriptions)
  - [Demand control](#demand-control)
  - [Schema loading and memory](#schema-loading-and-memory)
- [Different from the old pipeline on purpose](#different-from-the-old-pipeline-on-purpose)
- [Known limits and open items](#known-limits-and-open-items)
- [Evidence](#evidence)
- [Working on it](#working-on-it)

## The shape of a request

```
client text
  │  parse (router lexer + parser, token limit counted here)          pipeline/parser.rs
  │  validate (router validator, one walk, all rules)                 pipeline/validation/
  │  normalize: a per-operation summary, no rewritten operation       pipeline/normalize.rs
  │    + arguments_to_variables rewrites literals to $_vN             query_planner/planner/extract.rs
  │  coerce variables (extracted values validated in place)           pipeline/coerce_variables.rs
  │  authorization + plugin filters → rejected paths, rejected fields executor/operation_filter.rs
  ▼
plan cache (text, operation, reuse, override labels, rejected fields) pipeline/query_plan.rs
  │ miss: plan → print → build program                                query_planner/fast/
  ▼
run: condition bits → send ready requests → merge bodies → write     executor/execution/plan/
  │  the writer nulls rejected paths, applies plugin patches,         executor/projection/
  │  bubbles nulls, adds errors where nulls start
  ▼
client bytes (one response, @defer parts, or subscription events)
```

The pipeline stages keep the file names and entry points `main` has (`pipeline/mod.rs` reads the
same), so `git diff origin/main -- <file>` stays readable. Only the insides changed.

## Where the code is

| Piece | Path | What it does |
|---|---|---|
| Lexer, document, SDL, validator | `lib/graphql-tools` (0.6) | `lex`, `doc`, `sdl` and the validator. The old graphql-tools parser, AST, visitors and printer are gone. |
| Parse stage | `pipeline/parser.rs` | One parse per new operation, shared by validation, planning, authorization, demand control and plugin views. |
| Planner | `query_planner/planner/` | `plan/` (walk, root, select, requires, context, defer, escape, fetches), `print.rs` (subgraph texts), `cond.rs` (conditions), `check.rs`, `extract.rs`, `schema.rs`. |
| Plan → program | `query_planner/fast/mod.rs` | `PlannerSchemas::program`: plan, print, build. `exposed.rs` builds the plan shown in `extensions.queryPlan`. |
| Program | `fast_exec/program/` | `ExecutionProgram`: store classes, requests, conditions, entity reuse, request texts. Built once per cache entry. |
| Run | `executor/execution/plan/` | `OperationRun`. `scheduler.rs` (what's ready), `prepare.rs` (representations), `merge.rs` (bodies in), `parts.rs` (@fromContext groups), `incremental.rs` (@defer), `subscription.rs`, `driver.rs` (transport). |
| Body parser | `executor/response/subgraph_response.rs` | `parse_body`: a subgraph body into cells, keys looked up in the object's class. |
| Writer | `executor/projection/` | Client bytes from layouts; `defer.rs` for parts. |
| Entity reuse | `executor/execution/entity_reuse.rs` | Copies entities the response already has. |
| Filters | `executor/operation_filter.rs` | `filter_doc`: authorization and plugin filters over the parse. |
| Plugin views | `executor/plugins/` | `OperationView`, `SchemaView`, `ResponseData`. |
| DNS | `executor/executors/dns.rs` | hickory, with /etc/hosts first. |

## The model

**Plan.** The planner reads the client's text with its own lexer, walks it against the
supergraph and produces fetches: which subgraph, at which path, in which wave, under which
conditions, with what it depends on. Selection sets are hash-consed (`set_sig`), so a fragment
spread in 100 places is one set. A private `Planner` holds the walk's memos and goes away after
planning; `Plan` keeps only what printing, checking and building read.

**Print.** The printer writes each request's text once, at plan time. Entity fetches to one
subgraph in one wave share a request as aliased `_entities` calls (`_e0`, `_e1`, …); aliases with
the same body share one representations list. The printer also hands the builder the keys it
added and each request's variables, so nothing walks the plan twice.

**Program.** Built from the plan and the printed requests, cached with them:

- *Store classes*: every object in the response is a block of cells of its class. A class is a
  set of client selection sets plus every key a fetch writes there. Classes merge (union-find)
  when one parsed object has to fit several places.
- *Requests*: texts ready to send, dependencies, conditions, paths to walk for representations,
  representation writers, entity reuse sources.
- *Layouts*: how to write each object, per (selection, class, type set), in the order the
  spec's CollectFields gives. Layouts are shared aggressively: keyed by what they're made of,
  not by concrete type.

**Run.** Synchronous and transport-free: `prepare_ready_requests` gives the bodies to send,
`complete(ticket, body)` takes each answer, `finish` writes the response. The same code runs
under the router's transport, in benches and in tests.

1. Evaluate every `@skip`/`@include` once into a bitset. Every later check is a bit test.
2. Send every request with nothing to wait for; each finished request unblocks the ones
   waiting only for it (per request, not wave by wave).
3. For an entity request: walk paths in the store, copy entities reuse can answer, fingerprint
   the rest, write each distinct representation once.
4. Parse the body straight into cells (`parse_body`). `_entities` items are copied into every
   target that wanted that entity.
5. Write the client response from layouts, never from the data: per object pick the layout,
   per entry test the condition bit, write the key, write the value. Null bubbling cuts the
   output buffer back to the object's start.

## Decisions

Each entry: what we do, why, and the commits in `fast-pipeline-history` that tell the full
story.

### Ground rules

- **Plans never depend on variable values.** `@skip`/`@include` stay conditions in the plan and
  are evaluated per request. Literal `if: true/false` is decided at plan time. A plan that
  needs a combination of conditions gets router-made Boolean variables (`$__none_k`) computed
  per request from the client's, never a plan per value.
- **Spec over parity.** Where the old pipeline broke the GraphQL spec, we follow the spec and
  keep the difference (see [the list](#different-from-the-old-pipeline-on-purpose)).
- **Plans as efficient, not identical.** Plan text may differ from the old planner. A change
  must not add requests, waves or fetched fields; the plan corpus checks it.
- **Plans stay small.** Users hold thousands of cached plans. Never grow the plan to simplify
  code. Program sizes are in [Evidence](#evidence).
- **No cost for unused features.** No plugins means no plugin cost; a plugin pays only for what
  it uses (views build on first call, edits are patches). No @defer means no defer index.
- **No synthetic caps.** Instead of a budget that cuts work off, make the full work cheap.
  Bounds only where they're provable or protect the process (depth 256, see below).
- **One parse, one walk, one answer.** Each fact is computed in one place: one parse read by
  everything, one filter deciding what a user can't see, one place deciding when a @defer is
  off.

### Parsing and validation

- **The router owns its lexer, parser and validator; graphql-tools is off the request path.**
  Parse errors are ours, with line and column. A differential check over 228k texts found
  nothing the old parser accepts that ours rejects; parsing is 1–10% faster. The old crate's
  parser stack was deleted and graphql-tools 0.6 now holds `lex`, `doc`, `sdl` and the
  validator. (2f1938a83, 058d1743d, 303db7d47, 5210a96f6, 18a8a3284, fe6f43141, 14c2ccd6b)
- **One parse per new operation, read by validation, planning, authorization, demand control,
  usage reporting and plugin views.** Two parsers used to walk the same tokens. Planning from
  the shared document is 32–47% cheaper; cold requests 2–6% faster. (5210a96f6)
- **The token limit is counted during the parse**, every token (strings and numbers too),
  error at the first token over; exactly n tokens passes. (303db7d47)
- **The validator runs all rules in one walk, emitting the same events in the same order as
  before**, so messages, locations and order match. Where the old validator reported from a
  hash map (duplicate names, unused fragments/variables), ours reports in document order.
  (2f1938a83, 1aff5c495)
- **Validation rejects nesting deeper than 256 (`MAX_NESTING`), fragments counted.** Later
  walks recurse once per level and the parser's bracket limit doesn't count spreads; 1000
  chained fragments aborted the process. (fd584cf13)
- **Fragment cycles are found at any depth.** A cycle one level down passed, and planning
  recursed until the stack overflowed. (2f527ffe2)
- **Variable checks switch to a hash map past 16 names.** 20k variables: 1.95 s → 28 ms; small
  operations keep plain scans. (70fd56042)
- **Hive hash and minified text are computed on our parse**, same recipe as the Hive SDK; checked
  against the old path over every operation file in the repo. (2379392c8)
- **`@skip`/`@include`/`@defer` arguments are read from the parsed directive, never by text
  search.** Comments, commas, `"$x"` in strings and `@includeIf` used to fool it. (a898e8479,
  73847744a, c6649899e)

### Planner

- **The planner plans from the parse stage's text; there's no normalized operation.** The old
  normalization (~10k lines: minification, projection plan, introspection partitioning) is
  deleted. The normalize stage is now a summary: chosen operation, kind, root type, whether a
  @defer can turn on, whether only introspection is asked, variables. (0d37a1ba6, 74ebb966c,
  9436578ec)
- **`arguments_to_variables` rewrites the parse once per operation.** Literal field arguments
  become `$_v0…`, equal values of one type share a variable, directive arguments stay. The plan
  cache is keyed on the rewritten text, so `user(id: "1")` and `user(id: "2")` share a plan.
  Multi-operation documents keep only the operation being run (new variables would be undefined
  in shared fragments). A rewrite that doesn't parse is our bug: logged, client text planned.
  Extracted values go straight into the coerced variables, validated in place (~200 ns saved
  for three values). (0d37a1ba6, d5cd9cf52, 678f3ff25, 365d83159)
- **Only the named operation is planned.** Others in the document are skipped. (44cc8e35d)
- **Mutation fields keep their order.** A mutation field shares a request with the next only
  when nothing was planned after the previous one; a root mutation request waits for every
  earlier request. Before sending the next root field, the fields so far are written (dry) and
  checked: if they null `data`, the rest is never sent. A field that comes back null with no
  error doesn't stop the mutation. (26e9c47c8, b05e49307, 8ab5c05f9, 35e17e96c) A repeated
  field is one field at its first place: the later copies' selections are walked there right
  away, so the next field never joins its request or runs next to fetches below it.
- **A mutation field repeated under many conditions plans in linear size.** A later copy runs
  only when every earlier one is off; as exclusive branches that doubled per copy (20 copies =
  2^20 branches, 30+ s). Each earlier copy with 2+ directives becomes one `$__none_k` computed
  per request. The old pipeline refused these with "too many conditions"; we have no cap.
  Router variable names skip names the client declares. (28121fa0f, 090758236)
- **Conditions are computed by the planner from the planned selection** (`cond.rs`): every
  way a field is asked for, as chains of directive atoms, per fetch and per batched alias. A
  fetch that can never run is left out. Fields fetched for `@requires`, keys and keys-only
  fetches run under the conditions of the fields that need them. (8361039f0, 0447ed2c3,
  a9a5e6047, cc19991b1, 123ee02f6)
- **The smallest usable key is taken first** (keys sorted by size at load); a bigger key costs
  fetched fields and representation bytes on every request. (cfc4906e9)
- **Entity fetches at one place, subgraph and wave become one `_entities` call**, one
  representation per type, selections merged. Fetches waiting on different inputs merge only
  when the operation has no directives. qp_benches 3–23% faster on most. (ec638be49)
- **Entity fetches are keyed by the path without type conditions**, except while only one
  branch uses a fetch (`review|[UserReview].product`); branches wanting different fields under
  `... on A`/`... on B` get one fetch each, sent as aliases of one request. (ed56ca510, 4c7a8571a)
- **Planner-added fields are aliased only where a written field could share an object with
  them.** Added fields under sibling types with clashing return types get `name_<hash>_<tag>`;
  same-named leaves typed differently go out as `key__Type` (with `_2`, `_3`… when the
  operation writes that key itself); when a client aliases a field
  `__typename`, the planner's own goes under another key. The subgraph never gets an operation
  it must reject. Aliased planner copies in the corpus went 65 → 7. (09d25a114, 0ebf83f2f,
  d91a987bd, a56a8b289, 6170a84a4, fc17e07eb)
- **`__typename` is asked on abstract fields even with no type conditions.** The executor needs
  it to tell the type when a place is filled from several pieces.
- **Root fields prefer owners another root field needs anyway**; a query field goes with its
  shared root field when the owner has the fields above it; mutation owner choice counts hops
  and shared requests; each owner is scored once. (a3fa35df7, 8849a312c, 2977be0a6, 8eb8d1ea3,
  4a0b1b955)
- **Escapes whose keys come from other subgraphs are planned after the plain ones**, so a key a
  plain fetch already has rides along; a `@requires` field whose inputs are already there goes
  with the plain fields. (028c03d7a, 06447c17e, 51f5b8484)
- **A narrowed field is planned on the subgraph's own type** (`[Book]` where the supergraph says
  `[Media]`). (76d958160, d4a8b42bb)
- **A union field several subgraphs answer keeps only the members they all have**, since
  shareable fields return the same data whoever answers. (b5e4e0fce)
- **Interface objects**: the subgraph gets the interface name as `__typename`; `__typename` is
  asked from the subgraph most siblings go to; a type condition goes to the subgraph with the
  fragment's own fields. (71283d05a, 7c949341e, 3c83acb5b)
- **@fromContext**: the context selection is taken only at the nearest ancestor that sets it;
  a `@context` on a union or interface is set by its members too. Values go as `__context_<n>`
  variables; groups of entities with the same context values go in one request with a copy of
  the call per group, at most 64 copies per request (more go in more requests). A client
  variable named like a copy (`$representations_0`) sends a request per group instead.
  (184dc3984, 99f087bf5, 271664d43, cde21f499)
- **With entity reuse on, the planner doesn't batch a fetch into a later request when that would
  delay a fetch it's the first source for.** With reuse off plans are byte-identical. (5cd877fb0)
- **`max_aliases_per_request` splits batches, and fetches that ask for the same thing count as
  one alias.** Entity fetches to one subgraph in one wave share a call when their selection and
  their representations are the same, whatever paths they're at. Bench op at 1 alias: 1 inventory
  request for products at four paths. Fetches with different selections, keys or types keep a
  call each, and so do `@fromContext` ones: the limit splits those. The bench op's 2 reviews
  requests are one for users and one for products. (e05793bc5)
- **`experimental_abstract_type_folding`**: sibling fragments covering all of an interface's
  members print as one `... on I`, when every field is typed the same. Only the text
  changes. (c1de1367b, 4274ff2f4)
- **Plans over `query_planner.timeout` fail and aren't cached.** Checked once the plan and
  program are done; the planner isn't stopped midway, plans take milliseconds. `0s` doesn't
  fail operations with nothing to plan. (fd48ed2f1, 469c52b26)
- **The supergraph is refused at load when a key, `@requires` or `@provides` names a missing
  field or doesn't parse**, instead of dropping it silently. On reload the served one stays.
  (ffa482a67)
- **Plan nodes for the node addon and the exposed plan are built from the printed text**, not an
  AST; the operation AST in `query_planner::ast` is deleted. (bd33ae137, 197a4e339)

### Program

- **One program per cache entry; no per-request planning or printing.** Request texts, operation
  names (`<name>__<fetch id>`), layouts and cost formulas are built once. (6dc185e7a, 862a40754,
  c77149a68)
- **Layouts and classes are shared by content.** wfg query-2: 6384 → 654 layouts; wfg query-1
  entries 8812 → 4314. (570fe5078, 30e840d0a, cbd4d1370, 4f0f83ddb, 54a5b37f3)
- **Place masks grow past 64 words when needed.** A key at more than 64 places was written for
  every type. An interface nothing implements gets an empty layout instead of a panic.
  (155e1477f, c3294be97)
- **Each representation carries its own condition**, read off its `... on T` parts; an entity
  whose part is all off isn't sent. Representations are sent only for object types whose
  condition holds. (2077729bc, 8409b2eef)
- **Progressive override**: active labels pick a schema loaded for that label set, cached by
  label bits (64 entries); label bits are part of the cache key. More than 64 labels refuse the
  supergraph (hive-corpus max: 3). (660fddd6c)
- **Builder scratch buffers are kept per thread** between builds. Build times over the port:
  wfg query-1 6.5 ms → ~0.87 ms, bench op 42 → 8.2 µs. (e077b55db, d6a99460f, dc33743f6)

### Executor and response writing

- **No value trees.** Bodies are parsed into pooled-arena cells; `_entities` are merged by
  copying cells; the response is written from layouts. Plugins see views over the same cells.
  (6dc185e7a)
- **Representations are deduped by a keyed 64-bit hash with a per-process random key**, never
  byte-compared. The unkeyed hash could be inverted in about a million tries, letting a
  user-picked value collide with another entity's key and receive its data. (b1f884e08)
- **Only a missing key field leaves an entity out**; a null key is sent (the subgraph decides),
  a null `@requires` field is sent as null. (02ccef011, 1be029785)
- **Entity reuse** (`traffic_shaping.entity_reuse`): an alias copies entities the response
  already has, from fetches it waits for that asked the same fields (by name, arguments and
  key, not subgraph: `@shareable` means the same data). Never in mutations, never once a
  subgraph error came in (a start hook's or authorization's errors don't touch what's stored),
  never for `@provides`-only fields. A request with nothing left isn't sent.
  (59a6c1e8f, 247dc93d7, 652ae1f4b, 7049c3bda)
- **An object without `__typename` is written as its field's declared type.** (a26d4eff7)
- **A subgraph key written with escapes is matched by what it says**; a lone surrogate escape
  makes the body malformed. (6a1cb2641, baf320745)
- **A body the end hooks didn't change goes out exactly as written**, so big numbers aren't
  rounded; custom scalar values are copied raw. (c5f521660, 8780cafe0)
- **Subgraph request bodies are short**: anonymous queries go as `{…}`, no `variables` when
  there are none, literals inline, fields in selection order. Responses and request counts are
  the same. (2d625f59e, c950cbee4)
- **Plugin edits to the operation name and extensions are spliced into the prebuilt body**, not
  re-parsed: 87 KB body 160 µs → 2.8 µs, and variables go out as written. (46a86d136)
- **Subgraph host lookups use hickory, with /etc/hosts read first.** The default resolver ran
  each lookup on its own blocking thread; a burst of 500 new connections made ~2100 threads.
  Peak RSS 638 → 349 MB. A host in /etc/hosts gets only its listed addresses (localhost isn't
  also tried as `::1`). (86e193ffb, 07fc6ab38)
- **A custom HTTP client was tried and rejected** (never merged). It saved CPU in short runs but
  only ~6% in longer ones, with a lot of variance. The transport stays hyper.

### Errors

- **A null in a non-null place gets a `NON_NULL_VIOLATION` error where it started**, unless
  something already explains it (an error at, above or below it, a failed request that would
  have filled it, authorization). Built in one pass on the way back up: a response with no
  such nulls pays nothing; 3 MB with 90 nulls 1.49 → 0.925 ms. (766c42504, 82049ea42, 4ffc3f5c9)
- **A subgraph's `"data": null` with errors is a failed request**; `errors` that isn't a list
  of errors (`null` too) fails the body. Capture, the circuit breaker and an end hook's reader
  read a body the way the run does: escaped keys, a key twice, `errors`. (88ceb5152, 4bd29335c)
- **Entity errors go to every place the entity fills**; errors of a query fetched at a path go
  under that path, and the query isn't sent when nothing is at its path (its parent is null); an error pointing at no entity goes out without a path. `affectedPath` names
  the alias's own path. (54e9308ae, adfe8a70b, c5a02bb8e, ad8c0148d, e934b6730)
- **Errors are recorded (span, metric) before masking**, for responses, @defer parts and events,
  the router's own `NON_NULL_VIOLATION`s too. (f1024c976, 98044b98c)
- **The router's own `NON_NULL_VIOLATION`s are found while writing**, after the end hooks and
  `on_graphql_error` (their patches can add or remove nulls): plugins don't see them and can't
  change them or the status for them. They're recorded and reach the client. In @defer parts
  it's different: they're found before `on_graphql_error` runs for that part, so it sees them
  and can rewrite them, but the status it gives back is ignored (the head already went out).
- **A failing header rule fails only its requests** (`HEADER_PROPAGATION_FAILURE`), not the
  whole response. (7fb790602)
- **`partial_response` is read from the written response**, and so is the usage report's error
  count: after the end hooks, with the errors writing the response found. (8cc3fc3e2)

### Pipeline and caches

- **The plan cache holds programs keyed by planner text, operation name, entity reuse, override
  labels and rejected fields.** A formatting-only change is a new key (kept; hash tokens if a
  client varies formatting). (28eb6183e, adbb90041)
- **Introspection and root `__typename` are answered by the router as leaves of the run**, filled
  before the first request. Every operation goes through the same stages, so plugins, plan
  exposure, demand control and spans behave the same. The introspection policy applies wherever
  `__schema`/`__type` appears. (627f7b192, 650a195ce, 2f3d571d2, 25bc6a56c)
- **The exposed plan (`hive-expose-query-plan`) is the plan that runs**: same text, masks, alias
  limits and entity reuse. It's a flat `FetchPlan` (requests with kind, subgraph, waits-for,
  variables, operation), re-planned per exposed request since it's debug-only. (8d06f962b,
  3ef45d1f9, be8c35140)
- **Request dedupe merges identical in-flight subgraph queries**, `@defer` operations'
  included; never mutations or subscription events. A plugin's `on_execute` can turn it off
  with `dedupe_subgraph_requests = false` (the old pipeline ignored that field), never on for
  a mutation. Router dedupe of whole client requests (`traffic_shaping.router.dedupe`) leaves
  `@defer` operations alone: later parts go to one client only. (c8b73d8b7, 2ba4d426a)
- **`concurrency_limit` takes a permit only for programs that call subgraphs.** (120aaa25b)
- **An operation type the supergraph lacks is a 400**, not a panic. (7bd2eafac)
- **The `graphql.normalize` span is gone**, there's no such step; cache metric names stay.
- **With operation names forwarded, a subgraph span's document and hash are those of the text
  sent**, name included, so they differ per client operation name; the name is also on the
  span. Usage reports don't list argument coordinates of fields the schema lacks.
  (0aac37df9)

### Authorization

- **One filter decides what a user can't see.** `filter_doc` walks the client's parse and gives
  the errors, reject mode, rejected paths (the writer nulls them, and parents left empty) and
  rejected fields (written fields that are out everywhere they're used). (01d3b8aab, a97c0e04e)
- **Rejected fields are the planner's only auth input and part of the plan cache key.** The
  planner never asks subgraphs for them, so two users share a plan exactly when they lose the
  same fields. The old key hashed every rule the user failed across the schema, so users who
  differed only in fields the query never touches got separate plans. Authorize + key
  2557 → 1671 ns. (adbb90041, 10fae582c)
- **A field out at one place and in at another stays in**; the writer nulls it where it's out.
  A key written twice keeps what one occurrence has left. (bd442fe13)
- **A fragment on an interface uses each object's rules**, not the interface's (composition makes
  the interface's the strictest): ~60x faster on big operations. An interface field asked
  directly is judged by the interface field's rule. (4a814c492, e5d9c2fb6, 65ae88564)
- **Rejected fields stay null everywhere**: @defer parts, plugin views and actual cost follow
  the rejected trie, so a field the router fetched for itself (a `@requires` input) never leaks.
  (4189d857c, bca952929)

### Plugins and coprocessor

- **Router internals are `pub(crate)`; plugins get views and setters.** `QueryPlan`, the planner,
  documents and `Value` aren't public. Plugins read operations through `OperationView`, schemas
  through `SchemaView`, responses through `ResponseData`. `on_graphql_parse`'s end payload is
  read-only: a plugin can't replace the document. (fc40f0bf3, fbea32d69)
- **Plugins don't modify plans.** `on_query_plan` lost the planner and the plan; `on_execute`
  lost the plan and `data` from its start payload. Override labels set in `on_query_plan` are
  read before planning. (a0a49170a, fcd87a717)
- **`on_query_plan` and `on_execute` read the client's operation as sent**: fields that
  authorization or plugin filters removed are still in `operation`; their errors are in
  `errors`.
- **`ResponseData` edits are patches applied by the writer**, with null bubbling; a const generic
  keeps the no-plugin path at parity. (0917cbc3f, fa20580fb)
- **`on_subgraph_execute` reads the request from the prebuilt body and can change only the
  operation name, extensions and headers.** Query, variables and body are read-only. (1adcaf2b8,
  e95a6b2ba)
- **Validation rules are `with_rule` closures run after the router's rules**, also on an invalid
  operation; a plugin standing in for validation skips the router's rules, not other plugins'.
  Built-in rules can't be removed. (bd0ba7af1, 261c748f5)
- **Plugin `filter_operation` results mask the planner like authorization** and are part of the
  cache key. (ea758c6e8, 6492b13eb)
- **`on_execute` runs for router-answered operations too.** (252ccf153)
- **A coprocessor-replaced query is validated like the client's**; plugin hooks run once.
  (7c941025c, 8cab2a536)
- **Supergraph load hooks get SDL text and views** (`new_sdl`, `Supergraph::filter_with`).
  (ac28d238d)

### @defer

- **Each `@defer` fragment is a block; its fields' layout entries carry the block as a condition
  atom.** The primary part is the usual writer with those atoms off; later parts are written
  from their block's entries. (9a1f70968)
- **Only `if: false` turns a @defer off**, decided in one place (`DeferBlock::deferred`). An
  explicit `null` reads as true. `@defer(if: $v)` is planned both ways under router-made
  conditions so only one copy runs. (34b654151, 80c2357d9, 80b9886de)
- **A deferred part never holds the first one back**: a root-level block reuses the primary
  request only for a root field it already has. (09195ba7b, 5185853c1)
- **A client that can't take @defer gets a 406 before anything runs**, when the @defer is on
  whatever the variables; one turned on by a variable is refused once variables are read.
  (dcfa3ad77, 9be9c489f)
- **End hooks run once, before the primary part, and can change its data.** (925002c41, fa20580fb)
- **A part has the errors of its own nulls, also when they went with another part.** A request's error
  goes with one part, by its path or by who waits for the request. The request can serve other
  parts too: an object without a key gets its deferred fields through its parent, in a primary
  request. A deferred part with a null in a field that request asked for repeats the error, in its
  `errors`, or in its completion notice when the null fails it. The one closest above the null is
  repeated, or the ones with no path. For a request that never went out, it's the error of the one
  before it that failed. The copy is what `on_graphql_error` made of the error, masked. The hooks,
  metrics, error count and status get each error once. Which request has a field is read from its
  text, only once there's an error: a run without errors does nothing for it.
- **A timeout keeps errors pending parts already have**, each with the part its path is under;
  they and the timeout error go through `on_graphql_error`, then masking.
  (1616d98d8, cfd621e31, a851bc671)

### Subscriptions

- **The router subscribes with the plan's subscription request; each event answers it in place
  and the rest of the plan runs per event**, with authorization, filters and demand control per
  event. (e562094a4, a148b7da6)
- **No `@skip`/`@include` on a subscription's root field** (validation error): the spec's single
  root field rule needs one field to subscribe to. (1bdd76449)
- **No plugin hooks per event**, same as before.

### Demand control

- **Cost formulas are compiled once per cached plan** from each subgraph request's text, with its
  conditions; argument values compile to a number, a variable path or nothing. (c77149a68,
  b65b4d9fa, 216553775)
- **Conditions on router-made variables are turned back into conditions on the client's**, or a
  mutation repeated under conditions would cost 0 and bypass `operation_cost.max`. (951d5b381)
- **`by_response_shape` reads the client's parse, every object with `__typename`, and leaves out
  fields authorization or filters removed.** A null in a non-null place doesn't take its parent
  with it there: what was fetched around it costs. (807ac4dc1, bca952929)

### Schema loading and memory

- **Supergraphs load straight from SDL into our own document** (`Supergraph::from_sdl`); schemas
  borrow the supergraph text (`Schemas<'s>`). bfg load 2.8 s → 335 ms, peak 682 → 342 MB.
  (a4a36eb6b, dc3750060, ac28d238d, 334c2411d)
- **A supergraph field is 72 bytes instead of 360**: auth and cost directives sit behind one box
  only on fields that have them. bfg state 162 → 70 MB. (6e54c2ed6, d4addeda5)
- **The planner always loads with the supergraph**; an unreadable one fails to load. (2835aecee)

## Different from the old pipeline on purpose

Spec over parity:

- A document with several operations and no `operationName` is a 400.
- `@skip(if: $s)` with an explicit null writes the field (the spec skips only on true).
- `@include(if: null)` leaves the field out everywhere (the spec includes only on true).
- An unknown `__bar` field is a validation error.
- A null in a non-null field gets a `NON_NULL_VIOLATION` error with its path.
- Unknown or inaccessible enum values become a field error and a null, per list item too (the
  null goes up by the item's nullability). A value of the wrong
  shape (a scalar where a list or an object goes) is a null, a wrong built-in scalar is written
  as sent; neither gets an error. An unknown or `@inaccessible` `__typename` is a null (an error only where the field
  is non-null), also when the field has one possible type.
- A field skipped by `@skip`/`@include` doesn't take its response key's place: with the first
  of two same-key fields skipped, the key goes where the second one is.
- `max_tokens` counts string, float and block-string literals, and exactly n passes.
- A supergraph field of an undefined type refuses to load.
- No `@skip`/`@include` on a subscription root field.
- When authorization takes out every child of a field, the field stays an object with the
  rejected children null, each with its error. A null goes up only from a rejected non-null
  field, by the spec's field-error rule.
- Float exponents follow the spec: any digits, with or without a sign, so `1e0` and `1e9` parse.
- Block strings decode by the spec: a lone `\r` ends a line, only spaces and tabs count as
  indent, and a blank line shorter than the common indent comes out empty.

Other choices:

- Subgraph request text differs (inline literals, alias numbering, key-first representations);
  responses and request counts are the same.
- An entity missing a key field is dropped, not sent incomplete.
- Sibling root `@defer`s get a request each, so a deferred part never waits on another;
  `extensions` go with the part whose request returned them; `x-cost-actual` is the primary
  part's. After a timeout, the response-shape actual cost covers the primary part only (the
  subgraph one covers every answer in).
- A mutation field under many conditions plans instead of being refused.
- Override labels set in `on_query_plan` change the plan.
- An interface field is judged by the interface field's rule; per object only through fragments.
- A field reached twice at one response path (`secret secret @include(if: $show)`) gets one
  authorization error: it's one response field.
- Parse error wording names what was found; `affectedPath` has no trailing `|[T]`.
- The npm planner's `projection` shape changed (major release); `computeCacheKey` hashes
  unparsable text instead of throwing.
- DNS ignores NSS, per-domain resolvers and VPN split DNS; coprocessor and WebSocket still use the
  system resolver.
- `__schema.types` lists types in schema order. When the supergraph defines a built-in scalar or
  directive itself (`"My string" scalar String`), its definition wins over the built-in one.

## Known limits and open items

- **Not rebased on `main` yet.** Missing: embedded `Router`/`RouterBuilder`, `parse_yaml`, the
  `ring` feature, a `Send + Sync` registry, the persisted-documents CDN env, dependency bumps.
- A nested `__schema`/`__type` isn't answered even with introspection on (the old pipeline had
  the same gap).
- `OperationView::root_type` panics on an operation whose root type doesn't exist.
- `ResponseData` finds patches by a scan per read; a map by path only if plugins make thousands of
  edits.
- Planner shortcuts kept until a profile or the corpus shows them: fragments re-expanded at
  each spread, one @defer block per fragment at two paths, @fromContext fetches sent alone.
- The @defer plan view may show stricter waves than what runs (the executor starts by
  dependencies).
- 27 corpus plans are still worse than the old planner's (route through a parent vs a nested
  entity, the same field from two fetches).
- Not checked word for word: validation messages, usage-report hashes, estimated cost on
  multi-subgraph plans, coprocessor stages other than analysis.
- `docs/ai/query-plan-debugging.md` and `docs/ai/execution-debugging.md` still describe the old
  planner and executor (dependency graph, fetch graph, normalized operation) and need a rewrite.
- Breaking changes (Rust API, graphql-tools, hive-console-sdk, plugin payloads, exposed plan
  format) ship in major changesets.

## Evidence

Names used below: *wfg* and *bfg* are the large supergraphs and operations under
`bin/router/fixture/` that `qp_benches` plans; *bench op* is the operation the `pipeline` bench
and the load tests run (`bin/router/benches/fixtures/bench_op`); *edge0* is a large supergraph
kept outside the repo. The hive-corpus and the 69k-operation plan corpus are kept outside the
repo too.

- **hive-corpus** (33,540 operations, 193 supergraphs): planning 600 s on the old planner, 3.5 s
  on the new one. Planned 32,969 vs 29,566. Of 29,551 plans both make: 12,131 identical, 13,992
  fetch the same fields, 3,074 fetch fewer, 308 fetch more. Requests 45,341 vs 45,657, waves
  39,237 vs 39,319, fields 1.690M vs 1.723M.
- **Plan corpus** (69k operations): every planner change is checked base vs changed; no added
  requests, waves or fields.
- **Program size**: bench op 14.0 KB vs 21.4 KB for the old normalized operation + projection +
  plan; wfg query-1 1.73 MB vs 161 MB.
- **Cold**: the wfg query-1 normalize step took ~1.05 s and is gone; dropping the projection and
  check plans took a cold wfg query-1 request from 150 to 9 ms (9436578ec).
- **Warm** (bench op, in process): 103.5 → ~52 µs, allocations 419 → 28–40, peak 201 → 94 KB.
  Router CPU per request (release, 1 worker): 241 µs old pipeline, 172 µs fast.
- **Burst memory**: 500 connections, peak RSS 638 → 349 MB with hickory.

## Working on it

- Tests: `cargo test_all`, `cargo test_e2e`, `cargo test_qp` (planner), `cargo test_qpe`
  (executor). Never plain `cargo test`.
- Planner changes: run `qp_benches` and `fast_plan_benches` base vs changed, and the plan corpus;
  no added requests, waves or fields.
- Executor and pipeline changes: `pipeline` and `router_benches` benches, CPU per request and
  memory, base vs changed.
- Debugging plans: the `hive-expose-query-plan` header shows the plan a request runs, and
  `cargo dev --bin fast-qp plan <supergraph> '<operation>'` prints the plan for an operation.
