# Fast planner vs main on hive-corpus (2026-12-10)

Main 839faefef against kamil-fast-port b933cc597. 33,540 operations from
`~/Work/guild/hive-corpus` (each with its target's latest composable supergraph, 193
supergraphs). Tools and dumps: `~/Work/guild/qp-corpus/hive/` (cases.py, fields.py, tokcmp.py,
shrink.js, dump_fast_tmp.rs; main uses qp-corpus's dump_tmp.rs).

## Totals

|                                  | main      | fast      |
|----------------------------------|-----------|-----------|
| time for the corpus              | 600 s     | 3.5 s     |
| planned                          | 29,566    | 32,969    |
| failed                           | 3,974     | 570 + 1 panic |
| requests (both plan: 29,551)     | 45,657    | 45,341    |
| waves                            | 39,319    | 39,237    |
| fields fetched (fragments inlined) | 1,723,006 | 1,690,176 |

Of the 29,551 both plan: 12,131 identical by tokens; 13,992 fetch exactly the same fields
(only text differs: minified operations, `_entities` header printed, fragment names, fragments
instead of `_internal_qp_alias_N`); 3,074 fetch fewer; 308 fetch more; 46 same count, other
fields.

## Failures

- main fails, fast plans: 3,418. 3,376 are "Response key X would hold two different
  fields" (fast aliases per type); 29 introspection (main's dump path); 13 "no paths found".
- fast fails, main plans: 15. 4 "nothing can fetch some of the fields": all invalid, a field
  twice with other arguments and no alias (the anonymized export dropped aliases, see
  qp-corpus dropped-invalid-alias-*). 11 "can't read its own subgraph operation back": bug 1.
- both fail: 556 (stale fields, invalid alias-stripped operations). 1 of them panics on
  fast: bug 2.

## Bugs found

1. **Empty inline fragments.** A planner-added `@requires` input of abstract type prints
   `f_x_811c9dc5:f_x{f_a __typename ...on T1{} ...on T2{}}`. `{}` isn't valid GraphQL: the
   router's parser rejects it on read-back, a subgraph would too. 11 operations, project
   k4y73 (130 `@requires`). The planner makes `On(t)` nodes with nothing in them; print.rs
   writes `...on T{` + children without checking. Fix in the planner, or the printer drops a
   fragment that printed nothing (and its keys).
2. **Panic: deps on a removed fetch.** plan.rs ~1874 renumbers `deps` with `id`, a removed
   fetch maps to `NONE`, `compute_waves` indexes with it (plan.rs:2024). `parent` has the same
   gap. Drop removed deps (inheriting the removed fetch's own deps). Main fails this
   operation too, but a panic is worse than an error.

## Where fast does worse

- **Planner field fetched twice** (6 plans): a field the planner needs for itself is always
  aliased (`name_<hash>`), even when the client selects the same field without arguments.
  The subgraph resolves it twice. Main merges.
- **Extra entity fetch for a `@requires` input** (k4y73, 11 of the 19 plans with more
  requests or waves): the abstract `@requires` input from bug 1 is fetched by its own entity
  call, a later batch waits on it (+1 request, +1 wave). Main reads it from an earlier fetch.
- **Same entity, same subgraph, two calls** (cjng, ~19 plans): a later call repeats fields of
  an earlier one at the same path (`f_kag7odbc6mp77`). Main makes one call. The project still
  has fewer requests overall on fast (5 plans: one request fewer, one wave more).
- **`__typename` on abstract fields** (244 plans, 1 field each): fast asks for `__typename`
  on a field returning an interface even with no type conditions under it.
- `@defer` (2 plans, jatqsc): the shown plan chains steps main runs side by side. The
  executor starts requests by dependencies, so the shown waves may be stricter than what runs.

## Fixes (2026-12-10, later)

On kamil-fast-port: 8cdd16d26 (panic), e1e134a7e (empty `...on T{}`), 2d9c89d31 (root field
with args aliasing planner fields), 36dfef763 (extra hop for abstract @requires input),
274b77c35 (interface object `__typename` with its siblings).

- Fast failures: 570 errors + 1 panic → 560 errors; the rest also fail on main (invalid
  anonymized ops) or are introspection / no-route.
- Plans with more fetches than main: 10 → 1 (it trades a fetch for a wave).
- Fields: fast 33.5k fewer than main overall; 310 plans fetch more, 259 of those only
  `__typename` at abstract positions (by design, the executor reads it).
- Open: per-type alias of planner fields when `x(arg)` is written under another type (6 plans).
- qp_benches base 03cc9acb0 vs new: all within ±3%, inside round-to-round noise.
- Full suite: only `defer::conditions::missing_if_variable_defers` (known).

### Same-place entity calls joined (49f04ffe6, 2026-12-10)

- 493b63c88 (alias only where a written field can meet it): aliased planner copies 65 → 7.
- 49f04ffe6: entity fetches to one subgraph, same path, same wave join into one `_entities` call
  (inputs from different fetches only when the operation has no directives). 132 corpus plans
  changed, 130 with fewer entity calls, none with more fetches, calls or fields.
- Plans fetching more non-`__typename` fields than main: 51 → 38 (cjng 20 → 6; the
  `f_kag7odbc6mp77` duplicate is gone, the rest are other shapes).
- qp_benches vs e2e1e713b-equivalent: 3–23% faster on most, heavy_query on par when rerun alone.

### Smallest key first (04bfe2fd6, 2026-12-10)

- Keys sorted by size at schema load (only types with 2+ keys). 9 corpus plans changed, all
  drop a key field from representations; none worse. "New field" group vs main 14 → 9.
- Left vs main (27 plans): route through parent vs nested entity (~7), same field from two
  fetches (13, batching around conditional calls likely), cjng f_5ieypm3lile2l (3), k4y73 rest.
- Bench: planning on par/faster; schema load on par for spotify, bfg ~+1.5%, abstract_many
  +3.5% though it runs ~21 tiny sorts (layout noise).
