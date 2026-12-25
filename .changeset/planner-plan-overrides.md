---
node-addon: minor
---

Query plans tell which progressive overrides they depend on

`QueryPlanner.plan` and `planAsync` now give `overrides` with the `labels` and `percentages` of progressive `@override`s that decided how the plan looks. Requests with the same ones of these on get the same plan, no matter which other labels they have. This way plans can be cached for more requests, or all plans of an operation made ahead of time without going through every combination of labels in the supergraph. It's missing when no override matters for the operation.
