# The fast planner in Hive Router

The fast planner (`lib/fast-qp`) plans a big operation in milliseconds where the router's own
planner takes seconds, and its plans are as good or better (on the plan corpus: 376 better, 1
worse, the rest the same). It runs behind `query_planner.experimental_fast_planner`.

Plugging it into the existing pipeline works, but the pipeline was built around the router's
planner, and most of a cold request now goes to steps that only exist to feed that planner or to
convert to its formats. This doc says which concepts don't fit, what replaces them, and in what
order to build it.

## Where a cold request goes today

wfg/query-1, cold (nothing cached), release build, ms:

| step | router planner | fast planner today |
|---|---:|---:|
| parse | 0.7 | 0.7 |
| validate | 49 | 49 |
| normalize (inline fragments, expand types) | 560 | skipped |
| projection plan | 430 | 140 |
| defer plans | 1,310 → 4 (fixed for both) | — |
| plan | 5,600 | 3 (fast-qp) + 4 (print) |
| convert to the router's plan, `into_executable` | — | 7 + 6 |
| plan a second time (normalize only checks it can) | — | ~20 |
| **total** | **~6,700** | **~230** |

The planner's own work is 7 ms. The rest is the pipeline around it.

Warm requests hit the caches and skip all of this, so the work here is about cold requests:
new operations, deploys, cache evictions, schema reloads.

## Concepts that don't fit

| concept | what it assumes | why it doesn't fit |
|---|---|---|
| normalized operation | every step reads one operation with fragments inlined and abstract types expanded | the fast planner keeps fragments and types as written and shares them. On query-1 the normalized operation is 7 MB of text |
| projection plan | built field by field from the expanded operation | a fragment spread in 100 places is projected 100 times, so it costs what the expansion costs (37 MB plan on query-1) |
| literal extraction (`$_vN`) | plans are shared across argument values | fast plans keep literals, so they're cached by the client's text |
| router plan tree (Fetch / Flatten / BatchFetch) | the planner hands over a tree of documents | fast-qp already has requests, waves and paths. Converting means printing text, parsing it back into the router's AST and printing it again |
| `run_if` read off the operation | conditions are found by reading the documents after planning | fast-qp knows the conditions while planning (`Plan.conds`), it just doesn't put them on fetches |
| separate validation | a pass over a separate parse | fast-qp's parser already resolves every field and type against the schema |
| custom scalar paths per fetch document | worked out from the fetch documents after planning | depends on how responses are stored and projected, see open questions |

## The model

One parse of the client's text into fast-qp's `Op` is the center of a request. Everything else is
built from it, once per operation, and cached together:

```
client text ──► Op (parse + validate) ──┬──► plan: fetches, waves, conditions, request texts
                                        ├──► projection: one shared part per selection set
                                        └──► (on demand) legacy structures:
                                               OperationDefinition, QueryPlan
```

### Op

`Op` already hash-conses selection sets (`set_sig`) and fields (`sig` covers a field with its whole
sub-selection). Those ids are what the projection shares on, and a natural key for anything else
that's built per selection set.

### Plan

The executor runs fast-qp's plan directly, no conversion to the router's plan tree:

- request texts are printed once, when the plan is built, and never parsed back
- every fetch, and every path group inside a batched request, carries its conditions (see
  below)
- custom scalars, mutation order and waves come from the planner, nothing is worked out from
  the texts afterwards

### Conditions

The router's planner gives the executor `run_if` on a fetch and on each batched alias (`_e0`,
`_e1`, ...), so the executor skips a fetch or an alias before it builds any representations.

fast-qp tracks conditions while planning: `Plan.conds` is a chain of `(directive, parent)`, every
planning node and entity hop carries its chain, and the printer wraps the fields it carries into
another subgraph's request in `... @include(if: $x)`. But `Fetch` has no condition field.

So today `fast.rs` rebuilds `run_if` from the printed text. The planner should record instead:

- per fetch: the set of condition chains it runs under (any of, each chain all of). A fetch
  merged from several parts runs when any part does
- per path group of a batched request: its own set, so a single alias can be skipped
- `Some(empty)` (never runs) shouldn't happen: a planner that knows a fetch never runs drops it

### Executor

An enum at the plan level, with both variants sharing the executor's lower layer:

```rust
enum ExecutablePlan {
    Router(QueryPlan<Executable>),
    Fast(FastPlan),
}
```

The executor already works in two layers:

- plan-shaped: `prepare_job_future` matches on Fetch / BatchFetch / Flatten, reads
  representations through the requires tree, walks flatten paths to collect entities, and decides
  where results merge
- shape-free: sending a subgraph request (`prepare_execution_job` takes a service name, operation
  text, variables, scalar paths), merging `_entities` results into collected targets, errors,
  and the fetch schedule (ready fetches and their dependencies)

`Fast` gets its own job preparation and calls the same shape-free layer. It covers:

- representations built from fast-qp's key and requires selections
- entity collection along the path trie (list depth, type conditions)
- condition checks per fetch and per alias
- merging batched aliases back into their paths
- the schedule from waves and deps, mutation order included

Fallbacks keep going to `Router` until the fast planner covers them.

### Projection

Built from `Op`, one part per (selection set, type set) and shared by every place that uses it,
so the plan grows with the operation's text, not with its expansion. Spreads and inline fragments
on abstract types stay as type sets instead of one copy per concrete type. Null propagation,
`__typename`, aliases, enum checks and `@include`/`@skip` keep working as they do now.

What a shared part looks like depends on the response store, see open questions.

### Legacy structures, on demand

Some parts of the router read the router's own structures, and some of those are public API:

- plugins get the router's `OperationDefinition` (analysis hook) and `QueryPlan`
  (`on_query_plan`, `on_execute`)
- authorization rules and response-shape cost walk `OperationDefinition`
- query plan exposure shows the router's plan format

These are built from `Op` and the fast plan only when one of them is configured, and cached with
the operation. A router with none of them configured never builds them.

Authorization and cost can move onto `Op` later, the conversion is only there so they don't block
anything.

### Caching

One cache entry per (operation text, operation name): `Op`, plan, projection, and whatever legacy
structures were asked for. That replaces today's separate normalize cache and plan cache for fast
requests, and with it the second planning.

Fast plans keep literals, so a client that writes values into the text instead of variables gets
one entry per value. Plan memory has to stay low (routers hold thousands of plans), so this needs
a measurement, see open questions.

## Work order

Each step is behind the switch, keeps e2e green with the switch on (the 13 known failures aside,
see below), and gets measured on wfg/query-1, wfg/query-2, bfg/operation-1 and bfg/operation-2.
Warm request CPU is measured in µs per request (`http.workers: 1`), not req/s.

0. **Done.** Skip normalization for requests the fast planner plans, projection follows spreads
   (4798225e7). Defer plans skip their walk without `@defer` (194c9489a).
1. **Projection from `Op`, with shared parts.** Measure: cold projection time and plan memory.
   Check: same response bytes as today's projection on the projection test data and the e2e
   suite.
2. **Conditions in fast-qp's plan.** Per fetch and per path group. Drop `runs_when` from
   `fast.rs`. Check: plans unchanged (`cargo test_qp`, fast-qp tests), conditional e2e tests.
3. **`ExecutablePlan::Fast`.** The executor runs fast plans directly. Drop the text reparse and
   `into_executable` for fast plans. Measure: cold convert + exec (~13 ms on query-1) gone, warm
   CPU per request no worse than the router variant on the bench.
4. **One cache entry per operation.** `Op`, plan and projection together, planned once. Measure:
   cold total.
5. **Validation through `Op`.** Measure: cold validation (49 ms on query-1). Check: the same
   errors as today's rules (e2e error snapshots, validation tests).
6. **Legacy structures on demand.** `OperationDefinition` for plugins, auth and cost; `QueryPlan`
   for plugin hooks and plan exposure. Each one replaces a fallback condition in
   `pipeline/operation.rs`.
7. **Coverage.** Remove fallbacks one at a time: `@defer`, subscriptions, `@fromContext`,
   interface objects, typed aliases (renames), entity reuse, alias limits, progressive override,
   literal `if:`.

## Target

A cold request through the whole pipeline costs at most 15% more than fast-qp's parse + plan +
print of the same operation, for a router with no plugins, auth rules or response-shape cost
(their legacy structures are the price of those features). Validation is left out of the budget
for now, it gets its own work later:

| op | parse + plan + print | budget for everything else |
|---|---:|---:|
| wfg/query-1 | 7.3 ms | 1.1 ms |
| wfg/query-2 | 1.05 ms | 160 µs |
| bfg/operation-2 | 0.72 ms | 110 µs |
| bfg/operation-1 | 0.35 ms | 52 µs |
| bench operation | 45 µs | 7 µs |

Today everything else is ~170 ms on wfg/query-1 (validation aside), so separate passes can't get there. Each stage
has to come out of a walk that already happens:

- projection emitted by the planner's walk, not built by a second pass over `Op`
- the plan is the executor's input as it is, nothing built per fetch up front that can wait for
  its first run
- cache, `Arc`s, hashing, spans counted too: on the bench operation 7 µs is a few allocations

`fast_plan_benches` measures every stage against parse + plan + print on these operations.

## Known e2e failures with the switch on

13 of 1042, none a wrong response to a client:

- 3 fail without the switch too (telemetry ×2, `override_subgraph_urls`)
- 4 snapshot operation names with the router's fetch numbers (`__1` vs `__2`)
- 1 expects extracted literals (`extracted_literals_keep_their_own_values`)
- 2 expect the router's order of representation keys (issue_1309, issue_1829)
- 3 use mocks written for the router's own aliases or field order (issue_966,
  requires_with_argument_conflict, provided_field_missing)

## Open questions

- **Response store and projection.** Shared projection parts need a format the executor can walk
  quickly. Whether custom scalar paths stay per request or move into projection follows from
  this.
- **Literals in plans.** How much plan memory do clients that inline values cost, and do we want
  literal extraction back for the fast planner (as a fast-qp feature, not a normalize step)?
- **Validation.** Rules on `Op`, or keep today's rules for errors and use `Op` only for operations
  that pass? The second is less work but keeps the 49 ms on cold requests.
- **Plugins and fast plans.** Should plugins ever see the fast plan itself, or only the legacy
  `QueryPlan`?
- **Request dedupe.** Fast requests hash the client's text where others hash the normalized
  operation, so the same operation written two ways isn't deduped across the two paths. Fine, or
  hash `Op` instead?
