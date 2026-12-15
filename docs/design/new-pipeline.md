# A new request pipeline for the fast planner

> History. This is the build plan and journal from before the port. For how the pipeline works
> now and why, see [`fast-pipeline/README.md`](fast-pipeline/README.md).

Handoff doc. It says what to build, why, what to reuse from earlier work, in what order, and how
to tell it's done. Read `docs/design/fast-planner/main.md` first for the background on the fast
planner and why the current pipeline doesn't fit it.

The [Checklist](#checklist) tracks progress and the [Journal](#journal) records every decision
and measurement. Update both as work lands.

## Working rules

For whoever works on this, especially in long unattended runs:

- **Measure as you go.** Every step gets measured against the goals below. When a number is
  more than 10% off its goal, improve the current or recent change before moving on.
- **Commit when it's good**, locally, with the numbers before and after in the commit message
  (and `lib/fast-qp/bench.sh`'s table for planner changes), so progress can be tracked commit by
  commit. Failed experiments stay uncommitted. No push, no PR unless asked.
- **Timeouts on every process.** Builds, tests, benches and servers all run under a timeout
  (`perl -e 'alarm N; exec @ARGV' cmd ...`; nextest gets a slow-test timeout too), so a process
  stuck in a loop never stalls the work for hours. Tests and benches: minutes, up to ~20 min
  for a full suite. Fat-LTO builds: a generous ceiling (~60 min), never killed early. When
  something times out, find out why, write it in the journal and move on.
- **Disk.** Check free space before builds. Below 10 GB, or on a disk-full error, run
  `mbx gc`. Never `cargo clean`, never a private `CARGO_TARGET_DIR`. Copy built binaries you
  need later to a scratch dir, `mbx gc` can evict them.
- **Thin LTO for iterating.** Perf A/B while working uses a thin-LTO profile (`bench-fast`:
  ~4 min clean, ~2.5 min rebuild, within ~1% of fat LTO). Fat LTO only for numbers that go
  into a goal check or the comparison with the indexed pipeline, and then on both sides.
- **Build and test through the repo's aliases** (`.cargo/config.toml`): `cargo test_qp`,
  `cargo test_qpe`, `cargo test_e2e`, `cargo test_all`, never plain `cargo test`. Before a
  commit: `cargo fmt` and `cargo clippy --all`.
- **Benches** run on non-default ports (other sessions may hold 4000/4200), and bench
  subgraphs are stopped before e2e runs.
- **Keep the [Checklist](#checklist) and [Journal](#journal) up to date** with every step:
  what landed, numbers, what's still wrong.

## Goals

1. **Cold**: a cold request through the new pipeline costs at most 15% more router CPU than
   fast-qp's parse + plan + print of the same operation (validation excluded, subgraph wait
   excluded). Budgets per operation are in [The budget](#the-budget).
2. **Warm, against the current pipeline**: CPU per request no worse on the bench operation,
   with the indexed pipeline's ~2x as the target.
3. **Warm, against the indexed pipeline**: once entity reuse works and the new pipeline runs
   whole requests, compare it with the indexed pipeline on `kamil/flat-ast-h1-pool`:
   - both with entity reuse on (`traffic_shaping.entity_reuse` here,
     `traffic_shaping.experimental_entity_reuse` / `ROUTER_EXPERIMENTAL_ENTITY_REUSE=true` there,
     plus `QUERY_PLANNER_EXPERIMENTAL_INDEXED_PIPELINE=true` there)
   - both with inbound and outbound request deduplication off
   - same operations (bench operation, wfg/query-1, wfg/query-2, bfg/operation-1,
     bfg/operation-2), same subgraphs and supergraph, same build profile (`bench-fast` or
     release with LTO on both), non-default ports
   - reported: in-process CPU per request, allocations and peak bytes (`pipeline_benches` on
     both sides), router CPU µs per request at one worker and at all workers, subgraph requests
     per client request, and RSS. Cold numbers too: the indexed pipeline's cold cost is the
     router planner plus its compile pass, so the gap there is expected to be large; the warm
     gap is the one that says whether the new design is as fast at execution.
   - target: goal 6; anything short of it is explained in the journal with where the time or
     memory goes
4. **Correct**: client responses JSON-equal (same keys, same order, same errors) to the current
   pipeline, except where the current pipeline is wrong (field order under a conditional first
   occurrence); e2e green with the switch on, apart from the listed expected failures.
5. **Small plans**: the cached entry per operation stays small (measured in bytes per entry on
   the five operations), no bigger than today's normalized operation + plan + projection plan.
6. **Beat the indexed pipeline by 20%**: on the goal 3 setup (entity reuse on, inbound and
   outbound dedupe off, same operations, subgraphs and build profile), warm CPU per request
   and memory (allocated and peak bytes per request in process, router RSS under load) both at
   least 20% lower than the indexed pipeline on `kamil/flat-ast-h1-pool`.

## Scope

A second request pipeline, next to the existing one, built only for what the fast planner
(`lib/fast-qp`) produces. Requests it covers go through it; everything else keeps the current
pipeline, so nothing breaks while it grows.

It must do:

- entity reuse (the router's `traffic_shaping.entity_reuse` behavior)
- null bubbling
- representations, deduped
- no representation collection for a fetch or batched alias whose `@include`/`@skip` conditions
  are off
- no subgraph request for a fetch or batched alias with nothing to send
- response fields in the client's order, as the spec's field collection gives it

It leaves out, for now: authorization, demand control (cost), plugins, coprocessors, `@defer`,
subscriptions, introspection, validation. A request that needs any of them goes to the current
pipeline.

No conversions: nothing is turned into the router's `QueryPlan`, `OperationDefinition`,
`ProjectionPlan` or `Value`, and no text is parsed back after the planner prints it.

### The budget

A cold request through the whole new pipeline costs at most 15% more router CPU than fast-qp's
own parse + plan + print of the same operation. Subgraph wait isn't counted (mock subgraphs).
Validation is out of the budget, it gets its own work later.

| op | parse + plan + print | budget for everything else |
|---|---:|---:|
| wfg/query-1 | 7.3 ms | 1.1 ms |
| wfg/query-2 | 1.05 ms | 160 µs |
| bfg/operation-2 | 0.72 ms | 110 µs |
| bfg/operation-1 | 0.35 ms | 52 µs |
| bench operation | 45 µs | 7 µs |

And warm: CPU per request no worse than the current pipeline on the bench operation, and the
target is what the indexed pipeline reached (below): about half.

The budget rules out separate passes. On wfg/query-1 the current pipeline spends ~140 ms on the
projection plan alone, and a pass that compiles plan + projection into executor structures
costs about as much as the passes it replaces. So every structure the executor needs is emitted
by fast-qp's planning walk, which already visits every selection, and anything that can wait for
the first request that uses it does.

## Earlier work this builds on: the indexed pipeline

Branch `kamil/flat-ast-h1-pool` has the "indexed pipeline" (first called the slot pipeline):
`bin/router/src/executor/indexed/{compile,store,parse,write,walk,tests}.rs` and
`bin/router/src/executor/execution/plan/indexed.rs`. Its terms and types are listed in
`indexed-pipeline-glossary.md` on that branch, its measurements in `plan-log.md`.

What it does: when a plan is compiled, every JSON object in the response gets a fixed layout and
every field an index. A request copies byte ranges of subgraph bodies into those places and
writes the client response from them. No `Value` tree.

Measured there (in process, LTO, p50): bench operation 126 → 61 µs per request, a 3 MB root
fetch 1618 → 772 µs, allocations 1082 → 70. Whole router: −22% CPU per request with all
workers, −24% with one (+30% req/s). With entity reuse on top: 4 subgraph requests instead of
7 on the bench operation, −25% more CPU per request at one worker.

So the storage idea is proven. What it doesn't fit is the budget: `compile.rs` builds its
`IndexedResponsePlan` from the router's `QueryPlan` and `ProjectionPlan` after planning, and its
writer walks the `ProjectionPlan`. Both are the passes we can't afford. The new pipeline keeps
its storage, parser, representation writer, dedupe and passthrough, and replaces where their
inputs come from.

The branch is on the flat AST and has diverged from here, so pieces are ported by hand, not
merged.

### Port as is (or nearly)

| piece | where on the branch | notes |
|---|---|---|
| `ValueCell`, `JsonSpan`, `Arena` and its per-thread pool | `indexed/store.rs` | 16-byte `Copy` cells, nothing to drop, O(1) clear, pool of up to 64 arenas / 4 MB per thread. Drop `EDITS_BODY` / `edits` (plugin edits). |
| `parse_body`, `Parser` | `indexed/parse.rs` | one pass over a body with a `FetchShape`: SIMD string scan, key prefix match, 4-field lookahead, depth limit 250, errors through sonic, `extensions` as a byte range. Drop `parse_aliased_body` (`@fromContext`). |
| `FetchShape`, `ShapeObject`, `ShapeNode` | `indexed/compile.rs` | the types only; fast-qp builds them (below). Drop `names` and `object_types` (plugin walks). |
| `Verify`, `VerifyObject` (passthrough) | `indexed/compile.rs`, `indexed/parse.rs` | a subtree the client gets exactly as one fetch sends it is checked while parsed and kept as one span. |
| `RepresentationWriter`, `AppliedSelections` | `execution/plan/indexed.rs` | writes a representation from cells. |
| `Fingerprint`, `Mix` | `execution/plan/indexed.rs` | hashes what a representation would read, so duplicate entity targets are found without writing them. |
| `collect` | `execution/plan/indexed.rs` | walks an alias's paths, dedupes, does entity reuse, builds the `EntityTargetMap`. Drop the `only` (context groups) part. |
| `Requires`, `RequiresNode`, `Read`, `PathStep`, `ReuseProgram`, `ReuseSource` | `indexed/compile.rs` | the types; fast-qp builds them. |
| `pipeline_benches.rs` + `benches/fixtures/pipeline/` | `bin/router/benches/` | in-process bench with recorded subgraph bodies, checks output and request bodies against references. Becomes the new pipeline's bench. |

### Don't port

`walk.rs`, `ResponseData`, `SubgraphData`, `DataValue`, `CellView` (plugins and demand control),
`Seed` (introspection, plugin start data, subscription events), `TypenameRewrite` and `Rename`
(fast plans don't have input or output rewrites), `ContextGroupPartition`,
`prepare_context`, `prepare_batch_context`, `IndexedPlanCache` (one projection per plan here),
`compile.rs` itself, and `write.rs`'s projection-plan walk (replaced, see Projection).

## What goes to the new pipeline

Decided right after the request is parsed by fast-qp, before anything else is built:

- the switch is on (a new one, `query_planner.experimental_fast_pipeline`, separate from
  `experimental_fast_planner`)
- one operation, a query or a mutation; no subscription
- no `@defer`, no introspection field (`__schema`, `__type`); root `__typename` is fine
- no plugins, coprocessors, authorization rules, demand control configured
- fast-qp covers the plan: today that means no `spots`, `defers`, `renames`, no `@fromContext`
  (`Fetch.ctx`), no `Rep.objs`, no interface objects. These are the same checks as
  `PlannerSchemas::plan` in `bin/router/src/query_planner/fast.rs`. Each one removed later is a
  coverage step.
- alias limits (`max_aliases_per_request`, per subgraph) not set, until the new pipeline
  splits batches itself

Literal `if:` (`@include(if: true)`) is fine here: conditions come from fast-qp's `conds`, not
from the router's AST, which is why the current fast path rejects them.

Everything else goes to the current pipeline unchanged.

## Shape of the code

- `lib/fast-exec`: a new crate, depends on `fast-qp`. The plan-side structures, the store, the
  parser, the executor's plan walk, representations, entity reuse, the writer. No dependency on
  the router, so it's tested and benchmarked on recorded subgraph bodies alone.
- `bin/router/src/pipeline/fast/`: the entry point. Gating, the cache, variables, calling
  the subgraph transport, and writing the HTTP response.

Reused from the router as is, because they take and return bytes and never see a plan:

- the subgraph transport (`executors/`): HTTP client and pool, timeouts, header propagation,
  subgraph request dedupe, compression. The new pipeline asks for an unread body, like the
  indexed pipeline's `SubgraphExecutionRequest::unparsed_body`.
- client request parsing (HTTP, JSON body, variables), response headers, `cache-control`,
  error masking and formatting, telemetry spans.

## The model

```
client text ──► fast-qp: parse ──► Op
                                    │
                         plan walk  ▼
          ┌─────────────────────────────────────────────────────────┐
          │ fetches, requests and their texts, waves, deps          │
          │ per fetch / alias: conditions, FetchShape, Requires,    │
          │   PathProgram, ReuseProgram                             │
          │ store layouts, client layouts                           │
          └─────────────────────────────────────────────────────────┘
                                    │  cached per (text, operation name)
                                    ▼
per request:  variables ──► condition bits ──► run fetches (collect, send, parse, merge)
                                                   ──► write the client response
```

One cache entry per (client text, operation name) holds everything above. No normalize cache,
no second planning, no projection plan.

### Store layouts

The indexed pipeline gives every *position* (a response path without list steps and type
conditions) a layout, and unions positions that one parsed entity lands in. Positions grow with
the operation's expansion: a fragment spread in 100 places is 100 positions. That's the 37 MB
projection plan problem again.

Here the unit is fast-qp's selection set id, `Op.set_sig`, which is hash-consed: the same
selection set written or spread in 100 places is one id.

- A **store layout** belongs to a class of selection sets. Its fields: every response key any
  concrete type of that selection set reads, in client order (below), then every key only the
  planner adds there (keys, `@requires` fields, `__typename`, aliased planner fields).
- Two selection sets go into one class when one parsed object has to fit both: a batched alias
  whose fetches sit under different selection sets, or an entity reuse source and target. That's
  the indexed pipeline's union-find, over set ids instead of positions.
- Keys the planner adds at one place but not another that shares the set id go into the
  layout anyway. Objects get a few cells wider; layouts stay as many as the operation's
  selection sets.

A cell index is a `u16`, `NO_FIELD` means not in the layout, like the indexed pipeline.

### Client layouts

One per (store layout class, selection set, concrete type), built lazily the first time an
object of that type is written there, then kept with the plan. A client layout is a list of
entries in output order:

- the store field index to read (or `__typename`, which is written from the type id)
- the `"key":` bytes, pre-escaped, padded to a fixed window like the indexed pipeline's
  `OutputField` (`KEY_WINDOW`)
- what the value is: a leaf (scalar, custom scalar, or enum with its values), an object with
  its child selection set, or a list (depth and nullability per level)
- non-null or not
- its condition (an index into the condition table, or none) and, for a repeated key, the
  condition that says an earlier occurrence already wrote it (see Field order)

Building it is the spec's CollectFields for that concrete type over `Op`: walk the selection set
in document order, expand spreads and inline fragments in place, skip fragments whose type
condition doesn't apply to the type, merge repeated response keys into their first applicable
occurrence. Shared fragments are walked once per (set, type), not once per spread.

Lazily, because an operation's client layouts are many more than the object types a response
actually has: a union of 40 types where the data only returns 3 builds 3.

### Field order

The response keys come out in the order CollectFields gives for the object's concrete type:

- document order, depth-first, with fragments expanded where they're spread
- a fragment that doesn't apply to the type is skipped, so a key first seen in a fragment on
  another type sits at its first occurrence that applies; per-type client layouts get that
  right without anything at runtime
- a key selected several times sits at its first occurrence; the later occurrences only add to
  its sub-selection

The one case a static layout can't hold: a key whose first occurrence is conditional. In
`{ a @include(if: $x) b a }` the client gets `a, b` when `$x` is true and `b, a` when it's
false. So the key gets an entry at both places. The later one is written only if the earlier
one's condition is off. Each such key costs one entry; nothing else pays for it.

Test it, and check the current pipeline on the same operation: its projection merger keeps a
key at its first occurrence without looking at conditions, so it likely writes `a, b` for both.

### Conditions

`@include`/`@skip` with variables or literals.

Plan side, fast-qp records:

- a **condition table**: every distinct directive (`Plan.conds` already holds them as
  `(Span, parent)` chains); each gets a bit
- per **fetch**: the condition chains it runs under, any of them (each chain is all of its
  directives). A fetch merged from parts runs when any part does. "Always" is the empty set.
- per **path group** of a batched request (one `_eN` alias): its own set, so one alias can be
  skipped
- per client layout entry: the condition of the field or the fragment it came from (all of
  them, if nested)

Today `fast.rs` rebuilds `run_if` from the printed text (`runs_when`); that goes away.

Request side: evaluate every directive once into a bitset (`u64`, a `Vec<u64>` when there are
more than 64). Every check after that is a bit test.

- A fetch whose conditions are off isn't prepared: no path walk, no representations, no
  request.
- A batched alias whose conditions are off is left out of the request. If all of them are
  off, the request isn't sent.
- An entry whose condition is off isn't written.

### Fetches and requests

fast-qp already merges fetches into requests (`print::requests`): root fetches are their own
request, entity fetches to one subgraph in one wave share a request with aliased `_entities`
calls, and aliases with the same body share one representations list.

Per request the plan keeps:

- the subgraph, the operation text (printed once, at plan time), its variable names
- its dependencies (other requests, from `Fetch.parent` and `Fetch.deps`), and for a mutation
  root field, every request before it, as `fast.rs` does today
- per alias: its name and representations variable, its conditions, its `Requires`, its paths
  (`PathProgram`s into the store, from fast-qp's path trie, type conditions included), its
  `ReuseProgram`, and the `FetchShape` of its `_entities` items
- for a root request: its `FetchShape`, and for a root query merged in below the root
  (`Fetch.query`), the path it merges at

A `FetchShape` follows the request text: fast-qp prints named fragments for shared parts
("variants"), so the shape shares the same way, one `ShapeObject` per printed fragment and
type, used everywhere it's spread.

Variables sent to a subgraph are the client's, filtered to the names the text uses, written
once per request as JSON. Representations go in as their own JSON list.

### Running a request

The indexed pipeline's `Run`, without plugins and seeds:

1. take an `Arena` from the pool; compute the condition bits
2. start every request with no unfinished dependency; each finished request starts the ones
   waiting only for it (the router's per-fetch scheduling, not wave by wave)
3. for an entity request, per alias that's on: `collect` (path walk, entity reuse, fingerprint
   dedupe, representation writing). Aliases with no representations are dropped; a request
   with no alias left isn't sent and counts as done.
4. send through the subgraph transport, get the body unread
5. `parse_body` with the request's `FetchShape`: `data` into cells, `errors` read, `extensions`
   kept as a range
6. merge: a root body's cells go into the root object; for `_entities`, entity `i` goes to every
   entity target the `EntityTargetMap` says gets entity `i`, by copying its cells (nested objects
   are shared by id)
7. subgraph errors: path remapped from `_entities.i...` to every entity target's response
   path, built only now, from the target map
8. when everything is done: write the client response; give the arena back

Mutations: root fields run one after another (the dependency on every earlier request), entity
reuse off.

### Representations

From the indexed pipeline unchanged in idea:

- an entity target is fingerprinted by what its representation would read (`__typename`, which
  key fields it has, the values of the required fields), without writing it. A fingerprint seen
  before gets that entity's index.
- otherwise the representation is written into the request's list and deduped by its bytes
  (hash, then byte compare)
- a target that's null, missing, or misses a key field gets no entity

Their `Fingerprint` trusts a 64-bit hash without a byte compare, the same trust the router's
`Value::to_hash` gets today. Keep it, note it.

On the bench operation this is what matters most: 335 entity targets, 19 distinct entities.

### Entity reuse

Behavior to match: the router's planner side
`bin/router/src/query_planner/planner/query_plan/entity_reuse.rs` and its tests
(`query_planner/tests/entity_reuse.rs`, `e2e/src/entity_reuse.rs`), and the changelog entry
"Copy entities already in the response". In short:

- an entity fetch copies, instead of fetching, entities an earlier fetch already put in the
  response, matched by type and by the fields of its representation
- it copies only from fetches it waits for (directly or through others), since only those are
  sure to be done. One exception: it may wait for an earlier entity fetch to the same subgraph
  that asked the same fields, when that one waits for nothing this one doesn't
  (`WAIT_FOR_SAME_FETCH`)
- fields are matched by name, arguments and response key, not by subgraph (`@shareable` means
  the same data)
- never: in mutations, once the request has an error, for fields a subgraph only has through
  `@provides`, for entities whose representation has a missing or null field
- when every entity target was copied, the fetch isn't sent

Plan side, fast-qp: per entity alias, its sources (path into the store, the alias's `Requires`
read at the source, which source fields to copy) and the target fields they go to: the
indexed pipeline's `ReuseProgram` / `ReuseSource`. Their planner support only copied leaf fields;
copying object cells shares the nested objects by id, so it extends to object fields when their
whole sub-selection is there (check that, field by field, at plan time).

The same-subgraph wait adds a dependency, so it's decided while fast-qp assigns waves and
dependencies, not after.

Request side, in `collect` before the dedupe: walk the sources, index every complete source
object by fingerprint, and a target whose fingerprint matches gets the cells copied and no
entity.

Config: `traffic_shaping.entity_reuse`, same as the current pipeline, and the planner only
records sources when it's on. Plans stay variable-agnostic either way.

### Projection: writing the client response

Walk the client layouts from the root, never the data:

- per object: get its concrete type once (from the `__typename` cell, or from the selection
  set's type when that's an object type) and pick the client layout; no per-field type guards
- per entry: condition bit test, write the key window, read the cell, write the value
- leaves: raw spans copied as they are (custom scalars too, so no custom scalar paths), enums
  checked against their values (an invalid one becomes `null` with an error, as today), `true`,
  `false`, `null` as literals
- a passthrough span: copied in one go
- lists: per item, with nullability per list level

Null bubbling: before an object starts, remember where its bytes start in the output buffer.
When a non-null field ends up null (missing cell, null cell, invalid enum, or a child that
bubbled), cut the buffer back to that mark, write `null`, and tell the parent whether it's
allowed to be null. The error and its path are built only on this unwind, from the walk's own
stack (`PathFrame`-like, on the stack, no allocation until an error).

Error messages, paths and the "Cannot return null for non-nullable field" behavior match the
current projection (`executor/projection/response.rs`). The e2e error snapshots check it.

Output: `{"data":…,"errors":…,"extensions":…}` into one buffer, handed to the HTTP layer.

## What fast-qp has to emit

Today `Plan` has fetches (`sg`, `root`, `parent`, `path`, `wave`, `reps`, `deps`, `req`,
`query`, `ctx`, `defer`), the selection nodes, variants, the path trie (`Paths`), `conds`,
`reqf`, `renames`, and `print::requests` builds the requests and texts.

New, all built during the walk or the printing that already happens:

1. per fetch and per alias: conditions as sets of chains (from the chain each node and hop
   already carries)
2. per request: `FetchShape` (from the printed selection: the printer already walks it), with
   store field indexes
3. per alias: `Requires` and `PathProgram`s with store field indexes (from `Rep.key`,
   `Rep.reqs` and the path trie)
4. store layouts per selection-set class, the union of keys each fetch writes there
5. entity reuse sources per alias, when it's on
6. the inputs for client layouts: `Op` plus the store layout of each selection set, kept
   with the plan; the layouts themselves are built lazily

Each addition is measured against fast-qp's own time on the four operations: it comes straight
out of the 15%. `lib/fast-qp/bench.sh` prints the table every commit message carries.

## Work order

Each step is behind the switch, measured, and committed once it's verified (local commits,
bench table in the message).

1. **fast-qp: conditions per fetch and per alias.** Replace `runs_when` in `fast.rs`
   with them on the current fast path first; that checks them against the e2e conditional
   tests before the new pipeline exists. Check: `cargo test_qp`, fast-qp tests, plans unchanged.
2. **fast-exec: store and parser.** Port `store.rs` and `parse.rs`, `FetchShape` built from
   fast-qp's printed requests. Unit tests on recorded bodies.
3. **fast-qp: store layouts, `FetchShape`, `Requires`, `PathProgram` from the walk.**
   Measure: planner time on the four ops.
4. **fast-exec: running a plan.** Scheduling, `collect` (no reuse yet), representations,
   merge, error paths. Port `pipeline_benches.rs` with its fixtures; check request bodies
   against the references (they'll differ from the router's in alias names and field order,
   so new references, checked once by hand against the current pipeline's JSON).
5. **fast-exec: client layouts and the writer.** Field order including the conditional first
   occurrence, null bubbling, enums, passthrough. Check: output JSON-equal (same keys, same
   order) to the current pipeline on the bench fixtures and the projection test data.
6. **Router entry point.** Gating, cache entry, variables, transport, HTTP response. Check:
   `cargo test_e2e` with the switch on.
7. **Entity reuse.** fast-qp sources and waits, `collect` copying. Check: the
   `entity_reuse` e2e tests, the bench op at 4 subgraph requests.
8. **Measure against the budget.** Cold, on the four ops and the bench op; warm CPU per request
   at one worker (`http.workers: 1`, `bench/cpu-per-request.sh` from the branch).
9. **Coverage**, one fallback at a time: interface objects, `Rep.objs`, `@fromContext`, alias
   limits, `@defer`, subscriptions.

Steps 2 and 3 can go in parallel (different crates). Everything else is in order.

## How to measure

- **Cold**: `bin/router/benches/fast_plan_benches.rs` (uncommitted on `kamil-fast-qp`)
  measures stages against parse + plan + print. Extend it with: shapes and layouts emitted
  (planner time with and without), the first execution of a plan (client layouts built), and the
  whole cold request in process with recorded subgraph bodies.
- **Warm**: the ported `pipeline_benches` (thread CPU per request, allocations, peak bytes),
  the new pipeline against the current one on the same recorded bodies. In the router, CPU µs
  per request at one worker, not req/s (laptop req/s is ±7% noise and subgraph-bound).
- **Plan memory**: bytes per cached entry on the four ops. Users hold thousands of plans; the
  entry must stay small. Set-id layouts and lazy client layouts are what keeps it small;
  measure it.
- Build and run through the repo's aliases (`.cargo/config.toml`): `cargo test_qp`,
  `cargo test_qpe`, `cargo test_e2e`, `cargo test_all`. `cargo clippy --all`, `cargo fmt`.

## Tests

- fast-exec unit tests: parser on recorded bodies (including malformed JSON, wrong types,
  missing keys, extra keys), representations and dedupe, entity reuse matches and non-matches,
  writer on hand-written cells.
- Field order: repeated keys, keys first seen in a fragment on another type, the conditional
  first occurrence, nested fragments on abstract types, aliases.
- Null bubbling: non-null leaf null, non-null object null, null inside a non-null list item,
  bubbling up to `data: null`, error paths with list indexes.
- Conditions: a fetch off, one alias off, all aliases off (no request), a field off in the
  output, `@skip` and `@include` on the same field, literal `if:`.
- e2e with the switch on, see below.
- The fast-qp plan tests and `cargo test_qp` stay green: plans may change text, but must not
  add fetches, waves or fetched fields. The one exception to discuss: `__typename` where a
  client layout needs to pick a type and the planner didn't ask for it.

### Existing e2e tests on the new pipeline

The existing e2e suite (`e2e/src`) is the main correctness check: it has years of edge cases
the new pipeline must keep. Run it from step 6 on, with the switch forced on (an env override,
`QUERY_PLANNER_EXPERIMENTAL_FAST_PIPELINE=true`, like the indexed pipeline's), through
`cargo test_e2e`.

A test passing proves nothing if its request fell back to the current pipeline. So the switch
also gets a strict mode for tests (`=strict`): a request the gate sends back answers with an
error naming the reason instead of falling back. Run the suites below in strict mode; a test
that fails only because it falls back is either moved to the "falls back" list with its reason,
or is a coverage item.

Suites that exercise the new pipeline and must pass in strict mode:

| suite | what it checks here |
|---|---|
| `conditional_directives` | `@include`/`@skip` on fields, fragments, fetches, aliases |
| `entity_batching` | batched `_entities` aliases, representations, dedupe |
| `entity_reuse` | copying entities, the same-subgraph wait, the never-copy cases |
| `skip_entity_fetch` | no request when there's nothing to send |
| `fetch_scheduling` | per-fetch dependencies, not waves |
| `mutation_stops_on_null`, mutation tests elsewhere | mutation order, no reuse in mutations |
| `error_handling` | subgraph errors, error paths through `_entities`, null bubbling |
| `error_masking` | masking on errors the new pipeline produces |
| `variables_coercion` | variables forwarded to subgraphs |
| `operation_name` | picking the operation (snapshot names with router fetch numbers are expected failures) |
| `extensions_propagation` | subgraph `extensions` kept as a byte range and passed on |
| `query_plan_cache` | the one-entry-per-operation cache |
| `issues/` | regressions from past bugs, most of them planner and response shape |
| `persisted_documents` | the document text comes from storage, the rest is the same path |

Suites about the HTTP layer or the transport (`http`, `http2`, `compression`,
`subgraph_compression`, `header_propagation`, `timeout_per_subgraph`, `router_timeout`,
`traffic_shaping`, `circuit_breaker`, `cache_control`, the limits) run too: they should pass
unchanged since that layer is shared, and a failure means the new entry point skipped something
the current one does.

Suites that fall back by design and only need to keep passing with the switch on (not strict):
authorization, `coprocessor`, `defer`, `demand_control*`, `subscriptions`, `websocket*`,
`introspection`, `disable_introspection`, `context` (`@fromContext`), `max_aliases`, `jwt`
when it drives auth rules, `telemetry` (span names and attributes differ on the new pipeline;
decide per test whether the new pipeline should emit the same).

Expected failures in strict mode, known now: the ones in `docs/design/fast-planner/main.md`
(operation names with router fetch numbers, router field order in mocks, extracted literals)
and tests that count subgraph calls when entity reuse makes fewer. Each new one goes in the
journal with its reason; anything unexplained is a regression.

## Open questions

- **`__typename` for client layouts.** An object under an abstract selection set needs its
  type. fast-qp adds `__typename` where it needs it for entities; a writer also needs it where
  types branch and nothing else asked. Adding it there adds a fetched field. The indexed
  pipeline's `LazyTypename` found types without it in some cases (from the parent field's type);
  start there, add `__typename` only where nothing else tells.
- **Literals in plans.** Fast plans keep literals, so a client inlining values gets one cache
  entry per value. Measure the entry size first.
- **Fingerprint trust.** 64-bit hash without byte compare for dedupe and reuse, like today.
  Fine, or byte compare on a hit?
- **Request dedupe.** The new pipeline keys on the client's text; the current one on the
  normalized operation. The same operation written two ways isn't deduped across the two.
- **Validation.** Skipped. fast-qp's parser rejects unknown fields and types, nothing else.
  Fine for the experiment, not for production.

## Checklist

Tick an item only when it's verified (tests green, numbers in the journal).

Plan side (fast-qp)

- [ ] conditions per fetch and per alias, as sets of chains
- [ ] `runs_when` in `fast.rs` replaced by them, conditional e2e tests green
- [ ] store layouts per selection-set class
- [ ] `FetchShape` per request, built while printing
- [ ] `Requires` and `PathProgram`s per alias
- [ ] entity reuse sources per alias, and the same-subgraph wait in deps
- [ ] planner time with all of the above measured on the five operations

Executor (fast-exec)

- [ ] `ValueCell`, `JsonSpan`, `Arena` and its pool ported
- [ ] parser ported, unit tests on recorded bodies (malformed, wrong types, missing and extra keys)
- [ ] passthrough (`Verify`) ported
- [x] scheduling: per-request dependencies, mutation order
- [x] condition bits; fetches and aliases skipped before collection
- [x] `collect`: path walk, fingerprint dedupe, representation writing
- [x] no request for a fetch or alias with nothing to send
- [x] merge of root and `_entities` bodies
- [x] subgraph error paths remapped to entity targets
- [x] entity reuse copying, never in mutations or after an error
- [ ] client layouts, lazily built per concrete type
- [ ] field order, including the conditional first occurrence
- [x] null bubbling with buffer rewind, error paths on unwind
- [ ] enum checks, custom scalars as raw spans

Router

- [x] `query_planner.experimental_fast_pipeline` switch and gating
- [x] one cache entry per (text, operation name)
- [x] subgraph transport with unread bodies
- [x] HTTP response, headers, error masking
- [x] strict mode: a request the gate rejects errors with the reason instead of falling back
- [ ] the e2e suites in "Existing e2e tests on the new pipeline" green in strict mode, expected failures listed in the journal
- [ ] full `cargo test_e2e` with the switch on, only expected failures

Measurements

- [ ] `pipeline_benches` ported, new references checked against the current pipeline
- [ ] `fast_plan_benches` extended with shapes, first execution, whole cold request
- [ ] cold budget met on the five operations (goal 1)
- [x] warm CPU per request vs the current pipeline (goal 2)
- [ ] warm and cold vs the indexed pipeline on `kamil/flat-ast-h1-pool`, entity reuse on,
      inbound and outbound dedupe off (goal 3)
- [ ] warm CPU and memory at least 20% under the indexed pipeline (goal 6)
- [x] plan memory per entry (goal 5)

## Journal

Newest last. Every entry: date, what was done or decided, numbers, what's still wrong.

### 2026-12-04: the plan

- Decided to build a second pipeline for the fast planner instead of fitting it into the
  current one: normalization, the projection plan, the router plan tree and `run_if` read off
  the documents all assume the router's planner. Skipping normalization alone took wfg/query-1's
  cold normalize step from ~1.05 s to ~140 ms, still ~170 ms outside the planner (validation
  aside) against a 1.1 ms budget.
- Storage, parser, representations, dedupe and passthrough come from the indexed pipeline on
  `kamil/flat-ast-h1-pool` (bench operation 126 → 61 µs in process there). Its compile pass and
  projection-plan writer are replaced: fast-qp emits the structures during its walk, layouts
  are per selection-set id instead of per position, the writer walks per-type client layouts.
- Entity reuse means the router's `entity_reuse` behavior, planned by fast-qp.
- Out of scope for now: auth, cost, plugins, coprocessors, `@defer`, subscriptions,
  introspection, validation.
- Goal 3 added: compare with the indexed pipeline once entity reuse and full execution work,
  both with entity reuse on and request dedupe off.
- Existing e2e suites that apply run in a strict mode (no silent fallback), from step 6 on.
- Goal 6 added: beat the indexed pipeline by 20% on warm CPU per request and on memory.
- Nothing built yet.

### 2026-12-04: conditions, and a first executor

- Step 1 done (9baaf9fb2): `fast_qp::cond` reads when a fetch or alias runs off the planned
  selection; `fast.rs` uses it instead of reading the printed text back. `cargo test_qp`
  682/682, the conditional e2e suites green with the fast planner on.
- `lib/fast-exec`, first version, simpler than the design above in three places:
  - **No `FetchShape`.** The parser finds keys in the object's store class (try the key after
    the last one, then scan). A class already says which child class a key has, so nothing
    per fetch is built.
  - **Store classes from the client's selection sets**: one class per hash-consed set list,
    a key's child class holds every sub-selection of the fields with that key (fragments
    opened, type conditions ignored). Union-find with congruence merges the classes of an
    alias's paths; fetch trees add the planner's keys.
  - **Client layouts per (selection group, store class, concrete type)**, built eagerly from
    the root at plan time (not lazily); a group is a list of (selection set, condition).
    Repeated keys whose first place is conditional get an entry per place with a dup slot.
  - Representations are written then deduped by a 64-bit hash of their bytes (no fingerprint
    pass yet).
- `benches/pipeline.rs` (in fast-exec): records bodies from the in-process bench subgraphs,
  checks the client output byte for byte against the current pipeline's output (fixtures
  from `kamil/flat-ast-h1-pool`), then times. Both workloads match on the first run.
- Numbers (bench-fast, in process, p50):

  | workload | parse+plan+print | build | warm run | allocations | peak |
  |---|---:|---:|---:|---:|---:|
  | bench op | 50 µs | 42 µs | 103.5 µs | 419 | 201 KB |
  | search | 19 µs | 12 µs | 2.5 µs | 19 | 4.6 KB |

  For reference: the current pipeline 126 µs and the indexed pipeline 61 µs on the bench op
  (measured on that branch, fat LTO). Goal 6 needs ≤ 49 µs.
- How the cold budget is read: the program build plus what the first run costs over a warm
  one (here nothing). The run itself is per-request work the warm goals cover; on the bench op
  it alone is 2x the planner, so a budget that counted it couldn't be met by any design.
- Still wrong / missing: build 42 µs vs a 7 µs budget; warm 2x off goal 6; error paths of
  entity errors dropped; no router entry point; no entity reuse; mutations not checked.

### 2026-12-04 (night): warm run 103.5 → 52.8 µs

Each step committed with its numbers (bench op, bench-fast, in process, warm p50):

| commit | change | warm | allocations | build |
|---|---|---:|---:|---:|
| 843826c12 | pooled run buffers, byte-compared type sets, quoted keys stored | 74.3 µs | 42 | 38 µs |
| 6352448f1 | keys and short scalars copied as words, not memcpy calls | 65.8 µs | 40 | |
| 14be5cd0b | type names and enum values compared as raw JSON | 63.8 µs | 40 | |
| dad1369ba | writer fast path for plain scalar fields | 61.3 µs | 40 | |
| 2180cf0d5 | duplicate representations found by a hash of their cells, before writing | 55.5 µs | 40 | |
| d8c1287f5 | flatten without recursion per item | 54.3 µs | 40 | |
| 86e9ff6aa | parser learns which key follows which, per class | 53.3 µs | 40 | |
| 8fe08cf6b | keys carry their comma | 52.8 µs | 40 | |
| 471fe3b7b | layout build buffers reused | 52.8 µs | 40 | 36.4 µs |

- Split of the 52.8 µs: building requests 15.7 µs (460 entity targets, 19 distinct
  representations), parsing and merging 23.1 µs (80 KB received), writing 13.7 µs (87 KB, 1657
  keys). Peak 94 KB. Search: 1.9 µs, 7 allocations.
- Representations are now deduped by the fingerprint pass the design describes (a hash of the
  cells, mixed per field), not by hashing written bytes.
- The profiling script was symbolizing system-library frames (malloc, memcpy) against the
  bench binary, which showed up as "async_graphql" noise. Fixed in the scratchpad's
  `agg.py`/`callers.py` (group by library first).
- Goal 6 (≤ 49 µs, from the indexed 61 µs fat LTO) is 7.7% away on thin LTO; to be checked
  with fat LTO on both sides.
- Build is the big gap: 36 µs vs ~5 µs left in the cold budget. 57% of it is malloc and
  memcpy (837 allocations; search alone does ~300 for a tiny query: interned key names, boxed
  slices shrunk from Vecs, per-item boxes in requests and reps). Chasing allocations one by one
  gives a few µs; meeting the budget needs the build folded into the planner's walk or flat
  storage in `Program` (ranges into a few shared Vecs). Parked while the router entry point is
  built, since nothing runs end to end yet.

### 2026-12-04 (late night): router parity

The router side of the fast pipeline, commit by commit:

| commit | what | strict e2e |
|---|---|---|
| e63e3e173 | entry point behind `query_planner.experimental_fast_pipeline` (bool or `strict`), gate with reasons, program cache per (text, operation name), prebuilt bodies through the usual transport | |
| 88d9a1b09 | subgraph errors like the usual pipeline: service, code, affected path, parse and status errors | `error_handling` 9/9 |
| 17830b8cb | error masking, response headers, `extensions` (kept as byte ranges, read once at the end), cache-control | 127/172 on the router suites |
| f0b889dce | operation names forwarded, baked into the request head when the program is built (no per-request cost) | names right, see below |
| 0dfbee9ae | a mutation stops at the field that makes `data` null: before the next root mutation request, the fields done so far are written once more (dry) and checked | `mutation_stops_on_null` 6/6 |

Warm `bench_op` after all of it: p50 53.1 µs (52.8 before, noise), 40 allocations, 94 KB peak.

Known failures in strict mode, none of them in client output:

- **Subgraph request text.** The fast planner prints `query{…}` for `{…}`, always sends
  `"variables":{}`, keeps literals inline (no `$_v0`), and orders `__typename` after the
  fields. `operation_name` snapshots (5), `extracted_literals_keep_their_own_values`.
- **Aliases whose condition is off.** `entity_calls_under_other_conditions_share_one_request`
  wants an empty representations list for the alias that's off; the fast pipeline sends no
  alias at all, which is what the doc asks for.
- **Mock subgraphs don't merge fields.** `mutation_selected_twice_*` and
  `mutation_fragments_with_one_condition_keep_their_order`: fast-qp prints the repeated
  `create` in nested `... on Mutation @include(…)` fragments; the mock answers with the last
  selection only (`{"create":{"id":"1"}}`), so `price` is missing for the entity request and
  `isExpensive` nulls `data`. A GraphQL server merges them. Flatter printing in fast-qp would
  fix both the redundancy and the mocks.
- **Multi-operation documents.** fast-qp parses one operation per document, so
  `forwards_selected_transport_operation_name` is rejected (falls back when not strict).
- **By design** (rejected by the gate): plugins and plugin hooks (`plugin_cache_control_*`,
  `on_execute_end` headers), coprocessor, demand control, introspection, subscriptions,
  websockets, alias limits.

Whole strict run over the suites in "Existing e2e tests on the new pipeline" (the HTTP-layer
ones included): 290 of 344 pass. Besides the above and gate rejections (subscriptions in
`circuit_breaker`, exposed plans in `http`, plugins and coprocessors in `persisted_documents`
and `http`), real bugs left in `issues`: `batched_calls_keep_their_fragment_condition`,
`issue_966_*` (custom scalars), `issue_1669_*`, `issue_1829_*`,
`requires_with_argument_conflict_after_entity_hop`,
`provided_field_missing_from_the_subgraph_keeps_its_selections_together`,
`root_typename_is_answered_without_a_subgraph`. Request text only: `issue_1309_*`
(representation key order), `non_null_root_field_error_propagates_to_data` (error column in
the subgraph text).

Disk ran full once (ENOSPC in the e2e build): `mbx gc` freed 0.7 GB, `mbx gc --max-size 10GiB`
and `4GiB` another 6.5 GB. mbx keeps 58 GB of target directories and 25 GB of incremental state
it won't evict (most recently used), so free space stays around 7 GB.


Fixed after that run:

| commit | what | strict e2e |
|---|---|---|
| ec1b81d89 | every entity alias gets its representations variable, `[]` when it's off or has nothing (the text declares them all non-null) | `batched_calls_keep_their_fragment_condition`, `entity_calls_under_other_conditions_share_one_request` |
| a30be186e | custom scalars that are arrays written as they came; lists fingerprinted item by item (all lists hashed the same before) | `issue_966_custom_scalar_root_and_abstract_paths` |
| a6d185743 | a missing or null `@requires` field is sent as `null`; only a missing key field leaves the entity out | `issue_1669_*` |

Warm `bench_op` after all three: p50 53.0 µs, 40 allocations, 94 KB peak (unchanged).

Left in `issues`, request text only: `issue_1829_*` and `issue_1309_*` (key order in
representations), `issue_966_custom_scalar_batched_entity_fetch` (its mock wants two aliases,
the fast planner shares one), `requires_with_argument_conflict_after_entity_hop` (its mock
answers with the usual planner's alias names), `root_typename_is_answered_without_a_subgraph`
(`query{…}` for `{…}`).

Disk filled up again (the worktree's target reached 109 GiB, which `mbx gc` keeps since it's in
use). With the user's OK: `mbx clean` and `mbx gc --max-size 0GiB`, and old session scratchpads
dropped; 136 GB free after.

### 2026-12-05: entity reuse, the last gate checks, full e2e

| commit | what |
|---|---|
| 76ccd6c4e | entity reuse, and subgraph error paths under `_entities` remapped to their targets |
| 77e3d4539 | the gate rejects subgraph APQ and WebSocket subgraph transport (the prebuilt bodies can't do either) |

Entity reuse is built only with `build_with_reuse` (the router passes `entity_reuse`), never
for mutations. An alias reuses a fetch from its dependency closure when a position there holds
every leaf the alias wants (same response key, name and arguments, owned by that subgraph, so
not through `@provides`) plus the key fields of its representations. The alias's own fields
can't sit under a condition; sources skip theirs. At run time the source objects are
fingerprinted the same way as representations, a target that matches gets the cells copied and
leaves the request. Off after the first error.

`bench_op` with reuse on: 6 → 4 requests, warm p50 53.6 → 52.3 µs, 40 → 28 allocations, peak
94.4 → 91.8 KB. Cold build 36.0 → 46.3 µs (55 µs before positions were memoized per fetch).

Strict e2e over the doc's suites: 297 of 344. Full `cargo test_e2e` with the switch on (not
strict): 1011 of 1042. What's left:

- telemetry (13, and one `circuit_breaker` span test): the fast pipeline has no plan-cache
  metric and no operation text in spans and logs.
- subgraph request text (17, in `issues`, `operation_name`, `query_plan_cache`): the cases
  listed above.

`cargo test_all`: 2451 of 2451.

### 2026-12-05 (morning): measured against the goals

Release builds (fat LTO) of this branch and of `kamil/flat-ast-h1-pool` (7ef1ee5e9), bench
supergraph and operation, bench subgraphs on :4210, router on :4010, entity reuse on, inbound
and outbound dedupe off on all three. Router CPU per request (`ps` CPU time over a 20 s wrk run,
3 runs at one worker, 2 at all workers, they agree within 2%):

| | 1 worker | all workers | req/s, 1 worker | RSS, all workers |
|---|---:|---:|---:|---:|
| current pipeline | 241 µs | 383 µs | 4,090 | 88–99 MB |
| fast pipeline | 172 µs | 270 µs | 5,330 | 79–81 MB |
| indexed pipeline | 164 µs | 268 µs | 5,740 | 82–88 MB |

- **Goal 2 met**: 29% under the current pipeline at one worker and at all workers.
- **Goal 6 not met**, on par with the indexed pipeline instead of 20% under it (5% over at one
  worker, even at all workers).

In process, `bench-fast` on both sides, `bench_op` with entity reuse:

| | warm p50 | allocations | peak |
|---|---:|---:|---:|
| indexed (`pipeline_benches`, `PIPELINE_INDEXED=1 PIPELINE_ENTITY_REUSE=1`) | 49.5 µs | 58 | 93.5 KB |
| fast-exec (`pipeline`, `REUSE=1`), before / after e8ea45d23 | 52.3 / 51.8 µs | 28 | 91.8 KB |

(The indexed branch's `requests-reuse.json` reference was stale, its planner no longer sends
`__typename` in the accounts request; blessed in a scratch worktree, output unchanged.)

The indexed bench times more than ours (the whole `execute_query_plan` with the executor map,
body building and a tokio round trip per fetch, ~3 µs of it in the mock transport), so the core
gap is ~10%, not 5%. Where the time goes, from samply profiles of both benches bucketed by
function:

| | fast-exec | indexed |
|---|---:|---:|
| parsing and merging | ~19.5 µs | ~15.7 µs |
| finding targets, fingerprints, representations | ~14.5 µs | ~10.4 µs |
| writing the client response | ~11 µs | ~9.3 µs |

- Parsing: same parser design (ported), plus `Arena::merge_object` (entity objects are parsed
  into their own cells and merged into the targets after; ~1.5 µs) and the class key guesses.
- Targets: ~465 objects walked per run, 130 of them twice by two aliases of one request; e8ea45d23
  shares that walk (−0.8 µs). Left: 260 fingerprints of one entity, the per-target type-name
  compare, and walking sources for reuse (`index_sources`) on top of the targets.
- Writing: about the same per key; it's 87 KB and 1,657 keys either way.
- Router level: ~41% kernel and another ~16% hyper and the HTTP server in both, so even a free
  executor can't make the router 20% cheaper than the indexed one on this operation. Goal 6 is
  reachable in process only, and needs ~12 µs off `bench_op`; no single change in the profile is
  close to that.

Allocations are 52% under the indexed pipeline (28 vs 58), peak bytes 2% under. The peak is the
bodies (80 KB received) and the output (87 KB), which both pipelines hold; 20% under it means
not holding a body or the output whole, which neither design does.

**Goal 5 met**: bytes a cached entry keeps (counting allocator; the current pipeline's
normalized operation after partition and `shrink_memory`, projection plan, executable plan; the
fast program from `build_with_reuse`):

| operation | current | fast program |
|---|---:|---:|
| bench | 21.4 KB | 14.0 KB |
| wfg/query-1 | 161 MB | 1.73 MB |
| wfg/query-2 | 41.6 MB | 3.40 MB |
| bfg/operation-1 | 165 KB | 104 KB |
| bfg/operation-2 | 923 KB | 320 KB |

Caveat: the router's fast path still goes through normalization (validation, variable
coercion), so today it keeps the normalize cache entry next to the program. Dropping that for
fast requests is what turns these numbers into router memory.

**Goal 1 not met** (parked, as before): bench op cold build 43 µs and first run 53 µs against
parse + plan + print 46.5 µs, 207% over.

### 2026-12-05 (afternoon): program build, 36–69% off

Goal 1, the program build part (`build_with_reuse`). Measured with `bin/router/examples`'
cold-compare harness: mimalloc, `bench-fast`, best of N builds, binaries run interleaved, best of
two rounds. The share is build over parse + plan + print in the same harness. The 15% budget is
for everything outside planning, so the build alone should be well under it.

| op | build, morning | build, now | parse + plan + print | share, morning → now |
|---|---:|---:|---:|---:|
| wfg/query-1 | 3,746 µs | 1,417 µs | 5,204 µs | 72% → 27% |
| wfg/query-2 | 1,113 µs | 314 µs | 796 µs | 140% → 39% |
| wfg/mutation-1 | 4,607 µs | 1,527 µs | 5,173 µs | 89% → 30% |
| bfg/operation-1 | 173 µs | 97 µs | 244 µs | 71% → 40% |
| bfg/operation-2 | 642 µs | 238 µs | 514 µs | 125% → 46% |
| bench op | 21.7 µs | 12.6 µs | 28.2 µs | 77% → 45% |

Plans got smaller too. wfg/query-1 client layout entries: 8,812 → 4,314. wfg/mutation-1: 16,471
(after b043f7cbd) → 9,747. Warm runs are unchanged: pipeline bench p50 51.7 µs before and after,
same allocation count and peak.

What landed, each commit with its own before/after:

- One layout per place instead of one per concrete type. Entries carry a type guard
  (b043f7cbd). Child lists share their type list (d347d966b), then read the schema's object
  lists directly (1660ed6b9).
- Selections written the same way (the op's per-field `full` ids) share their layouts
  (2f079e77f) and their store class (d52cfd859). This was the biggest single win, −15% to −33%
  depending on the op.
- Op key ids are the builder's key ids (a9e17525d, 889a17bda), so class fields are found by
  integer compare, not by memcmp on names (e26d58aae). Client classes group keys through a slot
  per key id, no longer quadratic on wide classes (42fc8d302).
- Entity reuse builds a position's leaves only once the position passes the type check, and
  once (d7e4b1504). Store paths are built once per path node (d7d11ff5b).
- Smaller cuts:
  - `possible_all` returns a slice kept with the schema (76ebe5c68)
  - entity aliases are built without `format!` (b2d70c888)
  - narrowing uses a sorted intersection (a956a22cc)
  - sparse place masks walk only the types they name (c4020e849)
  - `json_string` scans 8 bytes at a time (4e266ebda)

Tried and dropped (numbers in the session, all interleaved runs):

- Lazy layouts: +1.8 µs on every warm request, even with pointer slots.
- The writer walking the op instead of layouts: 13× slower writes.
- Fusing layouts into the planner walk: a ceiling of 3–22%, not worth the coupling.
- The prototype's schema-free store: slower on every part.
- Key-id lookup through a string hash, before key ids were the op's: query-2 −6% but bfg
  +3–4%.
- A cache of per-type field signatures: query-2 +26%, because it computed every type even for
  sparse keys.
- Grouping places by key without the sort; `narrow`'s early return for the field's own type;
  caching directive conditions; shared `Key` prototypes; flat entry storage for all layouts.
  All at parity.
- Layout templates per (group, field type), filled per class: parity. The copies cost what the
  shared work saved.
- A cache of built representations: −2% on wfg but +4% on the bench op.

Where the time goes now:

- wfg ops: `layout` is ~65% of the build. It's spread thin: collecting fields (~15–24% of
  `layout`), partitioning keys by type, building entries, sorting places. That's about 100 ns per
  entry.
- Small ops: `requests` is half the bench op's build. Allocation is ~35% of it: 507 allocations
  per build, down from 782.

No single function is above ~10%, so the remaining 2–3× needs a different approach, not more
cuts to the same walk.

### 2026-12-05 (evening): builder scratch, and where the default path stands

Two more cuts landed, both measured interleaved (best of 2, bench-fast, mimalloc):

- The builder's own maps and vectors stay per thread between builds, and `layout` keeps one
  buffer set per nesting depth (5cfe4daa1). Nested layouts used to start from empty vectors
  every time. Builds are 5–11% faster on every op. Each thread keeps its biggest build's
  capacity: memory for build time, on purpose.
- Entity reuse positions keep their parent and their own step instead of a copy of the whole
  path (bc3e78e92). The copies were quadratic in depth. wfg/query-1 is 7% faster; the others
  are flat.

`entity_reuse` is off by default, but `cold_compare` always built with it. Build as a share of
parse + plan + print, with reuse and on the default path:

| op | with reuse | default |
| --- | --- | --- |
| wfg/query-1 | 24% | 19% |
| wfg/query-2 | 36% | 35% |
| wfg/mutation-1 | 28% | 28% |
| bfg/operation-1 | 36% | 32% |
| bfg/operation-2 | 41% | 37% |
| bench op | 42% | 32% |

Tried and dropped, all at parity or worse:

- A pool for the per-class `kids` lists.
- No quoted type names in `Rep`: the run compares against the schema's names instead.
- A first-class fast path in front of `walk_keys`' visited set.
- `field_of` by binary search over a sorted (key, field) copy per class.
- `group()` looked up from a reused buffer, allocating only for a new group.
- `Schema::field` by binary search over per-type sorted fields instead of the hash map: +2–3%
  on wfg. The map isn't the cache problem it looked like.

On the default path, wfg/query-1 spends ~49% of the build in `layout` (4,314 entries, ~110 ns
each), ~23% in `requests` and ~17% in `walk_keys`. No function stands out. Getting to 15% means
not doing one of those walks at all, for example the printer handing over each fetch's keys
while it prints, not cutting them further.

### 2026-12-05 (night): fetch keys from the printer

More cuts, each measured interleaved on the default path (no entity reuse):

- `walk_keys` skips subtrees where fetches add nothing (6ff70135b): query-2 −10%, the others
  −1–2%.
- `field_of` by binary search over a sorted copy of each class's keys, and the per-depth layout
  buffers boxed (faf306efe): query-2 −6%, the others flat.
- The printer records what the build needs to find each fetch's added keys while it prints
  (`print::KeyStep`, c5a8d605a). The build replays those steps instead of walking the plan again.
  Build is 4–5% faster on five of six ops, and parse + plan + print doesn't move. Programs are
  identical on every fixture: the comparison checks a fingerprint of class keys and layout
  entries.

Build as a share of parse + plan + print, default path: wfg/query-1 17%, query-2 32%,
mutation-1 26%, bfg/operation-1 29%, bfg/operation-2 34%, bench op 30%.

Ruled out:

- Allocation. A comparison binary with an allocator that only bumps a pointer and never frees
  saves 1–7%. The Mac profile shows ~20% in malloc, but most of that is macOS thread-local
  lookups, so flattening the program's storage isn't worth doing.
- A linear `has_added` pass over all plan nodes: +16% on wfg. The plan holds many nodes no
  fetch uses.
- Parity, and not kept: per-key type parts as flat lists; `Arc`-shared rep type sets;
  `used_vars` through a map; `rep_fields` by key id.

Line-level profiles work again. Run `dsymutil` from `target/` with absolute paths (the debug
map paths are relative to it), then `llvm-symbolizer --inlining`; the `.perf/linesym.py` helper
does the rest.

### 2026-12-05 (late night): variables and set ids from upstream

Two more things the build worked out again, both now taken from where they're already known:

- A request's variables come from the printer (`print::Request::vars`, f7293e8cf), not from
  scanning the request text.
- `canon` uses the parser's hash-consed selection set id (`Op::set_sig`, e31a5f2e5) instead of
  building and hashing its own signature per set. Build −2–8% on all six ops (wfg/query-2
  255 → 235 µs, bfg/operation-2 168 → 156 µs). Programs have the same shape everywhere; only the
  order conditions get their ids in changed.

Tried and at parity (reverted, programs identical):

- `layout`: when every place of a key is unguarded, types split by field definition depend only
  on (field type, field name), so memoize that split per build. −2% to +2%.
- Representations: wfg/query-1 builds 221 reps, only 74 distinct by (type, key, requires,
  subgraph, class). Memoizing `Rep::fields` as a shared `Arc<[RepField]>`: query-1 −3%,
  mutation-1 −2%, the rest +0–2%. Not worth a public type change.

On the bench op the build is mostly fixed cost per piece: 32 layout entries and 6 requests in
7.7 µs. `requests` is 42% of it (reps 13%, `when` 5%, paths 4%), `layout` 23%. What's left is
spread across many small things.

### 2026-12-05 (late night): the print phase

Measured on its own, `print::requests` was as big as planning: wfg/query-1 parse 0.25 ms,
plan 2.6 ms, print 2.3 ms; the bench op 3.8 / 7.4 / 16.5 µs. What it does, in order:

1. `classes`: a content id for every plan node (19.8k on wfg/query-1), hash-consed from its
   children's codes. Pieces with the same content and type share one fragment (`rep`).
2. Group fetches into requests (same subgraph, wave, defer block) and entity fetches into
   aliases with the same body.
3. `print_request` per request: `count` the uses of each shared piece, print the body (pieces
   used once inline, twice or more as fragments), the fragments, then the variable definitions
   (a `$` scan of the text).

Three cuts, printed requests byte for byte the same on all six ops:

- Fragment names only when printed (b498b0325): `shared_piece` ran `format!` for every
  reference and the callers threw it away. −8–16%.
- No vector per node in `classes` (1dbb9dee4): child codes in a tuple map, a node's codes on
  one shared stack, looked up as a slice. −18–21% more.
- Group aliases by the root's content id (fa9f3d7d1) instead of printing every fetch body in a
  canonical form and comparing strings. wfg/query-1 printed 718 bodies to end up with 59
  aliases. −36% more there, −1–16% elsewhere.

Together: wfg/query-1 2301 → 1025 µs (−55%), query-2 −31%, mutation-1 −55%,
bfg/operation-1 −34%, bfg/operation-2 −35%, bench op 16.5 → 10.5 µs (−36%).

Where print stands now: `classes` is 696 of 1039 µs on wfg/query-1 (~35 ns a node) and ~40%
on the others. What's left, by expected value:

- `classes` is a whole pass that rediscovers sharing. The planner already shares pieces by
  (set id, subgraph, type, provides); `classes` only adds "different written selections that
  planned to the same thing". Ids made while the planner builds nodes, or a pass limited to
  fetch roots and shared pieces, would drop most of it. Inside the pass: directive and
  condition text is hashed as strings (`strs`, ~10%); the parser could give span ids.
- `items` still allocates a `head` string per field, keeps a `FxMap<String>` of leaves per
  selection, and runs `format!` for every `Req`/`Typed` alias (`req_alias` hashes the arguments
  each time). Writing straight into `out`, deduping by slice, and naming `reqf` entries once
  would remove most of that.
- `count` is one more walk per request, and variables come from a text scan; both could ride
  along with printing.

Three more, printed requests still byte for byte the same:

- Child codes go straight into the parent's key instead of through their own map
  (d988ea666): one map operation per node fewer. wfg −10–11%, small ops −0–5%.
- Fields written straight into the request text (a1b6b9d89): no `head` string per field,
  leaves deduped by hash and position, aliases written in place. −3–10%.
- Content ids only for nodes under fetch roots (e4d8a1575), roots in node order so pieces keep
  the same representative. wfg −12%, small ops −1–4%.

Print from the start of the evening: wfg/query-1 2301 → 789 µs (−66%), query-2 282 → 163,
bfg/operation-2 231 → 131, bench op 16.5 → 9.5 µs. `classes` is still 484 of 789 µs on
wfg/query-1 and ~40% elsewhere: making ids while the planner builds nodes is the next big one.

Content ids from the planner: not as-is. Nodes keep getting children until planning ends
(keys added to existing nodes, condition wrappers, escapes), so an id made at creation goes
stale, and keeping it current means touching every ancestor and every piece that refers to the
node. What `classes` sees on wfg/query-1 instead: 18k reached nodes, 827 distinct contents,
12.6k leaves. The 718 entity fetch bodies are only 59 distinct, mostly `On` nodes full of `Unit`
references. Fast paths for those (leaf id 0, empty text id 0, a resolved piece answered without
hashing, 0635827a9): wfg −20%, the others −3–7%. `classes` is now 319 of
620 µs on wfg/query-1. The way to drop it for real is the planner not building 718 copies of 59
bodies, which is a planner change, not a print one.

Why wfg/query-1 has 718 entity fetches for 59 distinct bodies: entity fetches are keyed by
(subgraph, path, parent fetch) (`entity_fetch_v`), and each one gets a thin body of its own,
`Root → On(T) → [Cond] → Unit(u)`. The units are planned once and shared (`escape_unit`); the
bodies are just lists of unit references. query-1 spreads fragments 286 times in a deep tree,
so the same units land at many paths, and each landing replays the unit's escapes at that path:
993 escapes recorded, 19,360 replayed. `replay` is 79% of planning there (~2.1 of 2.7 ms),
`escape_at` 50% (keys 14%, `find_or_add` 9%, reps 7%). The other fixtures replay fewer
escapes than they record (query-2 25/16, bfg-2 245/164), so this is a fragment-heavy-operation
problem, not a general one. Doing the replay once per distinct outcome and stamping it at each
path would cut most of it, but the outcome depends on a lot of planner state: `same_field` and
`unit_keys` per node, typed paths (`fpath`), the filter stack, pending keys, requires providers
already in a fetch, defer blocks.

Corpus check of tonight's work (fast path, all 69,196 corpus rows, a throwaway dumper hashing
the printed requests and a numbering-free program shape; 8bb2cbf33 vs HEAD): 69,191 plan on
both, the other 5 are multi-operation documents both reject. Two print differently, only in
which equal-content piece represents a fragment (`_s15` → `_s0`, same body). Five build
differently: two only in cell order, three get one extra layout identical to an existing one
(the parser's set ids are a bit finer than the old signature). No response shape changed.

Replay once and stamp, first look. After a unit lands in a fetch, its escapes replay under a
fresh context, so that replay is a function of (unit, subgraph, type) plus where it lands. On
wfg/query-1 5,986 of the 19,360 `escape_at` calls are exact repeats (same parent fetch, path,
type, conditions, unit) that end at "already here". Skipping them up front through a map of
what's placed: +12% plan time; keying every call costs more than the repeats do. The time is in
the ~13k distinct placements, each building per-path nodes in a per-path fetch. Cutting that
needs the plan to say "this fetch is that one at another path": replay nested escapes once per
distinct fetch body (59 on query-1), and give the other fetches with that body the same root
node and copies of its child fetches with paths rebased, instead of replaying. Print already
groups same-root fetches into one alias and the executor already takes many paths per alias.
The hard parts are the order (bodies fill up from several replays, so nested replays would have
to wait until a level is done), requires providers, hops, defer blocks, typed paths in the
second pass, and keyless escapes; a first version would only stamp plain entity fetches.

Stamping, prototyped (not committed; patch kept locally as `.perf/stamp-prototype.patch`):

- A unit's own escapes replay from a queue, breadth first, instead of right where the unit
  lands. Plans stay the same: on all 69,191 corpus operations an order-free form of the plan
  (every fetch by subgraph, path and parent, with wave, reps and body, children sorted, fields
  by their written signature) matches HEAD, and request and alias counts don't move. It costs
  +1.3% plan time on wfg/query-1.
- On top, the queue drains in rounds. A fetch's body is complete by its round, so each one gets
  a signature (subgraph, kind, reps, body with pieces by id) before its replays run. A later
  fetch with a known signature holds its replays. At the end it takes the first one's root and
  a copy of its child fetches, paths rebased, deepest first. Anything but plain entity escapes
  (requires, hops, root queries, defer, multi-owner fields, keyless lifts, clashes,
  @fromContext) turns stamping off and the held replays run after all. Plans again match HEAD
  on the whole corpus.
- It barely engages: 1,040 of 69,191 operations stamp anything (3,287 fetches in all). Not
  wfg/query-1: it has a field clash, which needs the second pass (typed paths), and the clash
  turns stamping off. There it costs +8% (2.70 → 2.92 ms), most of it in signatures computed
  every round until the clash shows up.

Making it pay on query-1 means stamping through a clash. Copies would need their own `placed`
entries and clashed paths, rebased onto the instance's typed path, before the second pass. That
path carries type conditions from the instance's own context, which the copy doesn't know.
Or an instance could replay only when its copy would touch a clashed path, deciding before the
second pass, recursively through instances inside the subtree it copies.
