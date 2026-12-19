---
hive-router: patch
---

# Demand control sizes entity fetches by the response path they extend

The estimated cost of an operation counted every entity fetch (`_entities`) as `default_list_size` entities, wherever the fetch was in the plan. A fetch that extends a single object was estimated far too high, and a fetch that extends objects in nested lists too low.

An entity fetch is now sized by the objects at its response path: the product of the list sizes of the fields on that path, and one when the path holds no list. The list sizes are the ones the rest of the estimate uses, `@listSize` (`assumedSize`, `slicingArguments`, `sizedFields`), then `default_list_size` of the subgraph that returns the list. A batched entity fetch counts the objects at every path it extends, and an entity fetch still counts at least one entity.

With `default_list_size: 10` and a field that needs an entity fetch to another subgraph:

| Operation | Entities, before | Entities, now |
| --- | --- | --- |
| `movie { rating }` | 10 | 1 |
| `movies { rating }` | 10 | 10 |
| `featuredMovies { rating }`, with `@listSize(assumedSize: 3)` | 10 | 3 |
| `recentMovies(first: 2) { rating }`, with `@listSize(slicingArguments: ["first"])` | 10 | 2 |
| `theaters { movies { rating } }` | 10 | 100 |

Estimates of operations with entity fetches go down for single objects and short lists, and up for nested lists and for batched entity fetches that extend several lists. If you run `operation_cost` or `subgraphs_budget` in `enforce` mode, check your limits against the new estimates, in `measure` mode first.
