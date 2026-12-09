---
node-addon: minor
---

# The response projection follows how the router writes responses

`plan()` and `planAsync()` read the projection off the same program the router writes responses with, so a gateway using it writes what the router writes.

- A field's value is read from the data at the keys in `from`. It holds the planner's per-type aliases (`name__Dog`), which the old projection didn't know about.
- A key listed in more than one place is written at the first one whose `if` holds.
- `if` is a set of variable values that must all hold, replacing the `include`/`skip`/`and`/`or` tree. `nonNull` covers the field and each list level, replacing `nonNull` and `itemNonNull`.
- An object field's `selection` says how to tell the value's type, with `objectType`, `possibleTypes` and `abstractType`.
- An enum value is checked against `enumValues`.

`query-plan.d.ts` documents the rules.

Plans now also have `computedVariables`. These are Boolean variables the router works out from the client's, used by fetch operations, `variableUsages`, `runIf` and the projection. Before, a plan could name them without saying how to compute them.

`computeCacheKey()` keys on the query text, the operation name and the override labels that apply, the same way the router keys its plans. It no longer parses the query, so it doesn't throw on one it can't parse.

A document with several operations now plans the one named by `operationName`. Planning errors now say what isn't covered.
