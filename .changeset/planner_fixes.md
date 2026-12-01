---
hive-router: patch
node-addon: patch
---

# Query planner fixes

- A field one subgraph narrows, like `media: [Book]` where another has `[Media]`, holds only the types every subgraph the operation can reach returns there. A fragment on another type reads `__typename` only.
- A fetch only names types its subgraph has. A fragment on an interface or union the subgraph doesn't define goes on the type the field holds there, or on the interface it returns there when it holds several, `@skip`/`@include` included, and a fragment the planner pulls out to share a selection is named after the type in that subgraph.
- A conditional fragment under a narrowed field keeps its fields, and one that normalization leaves empty no longer fails planning.
- A field on an interface without a key reaches data in another subgraph through the types that implement it, instead of failing with `NoPathsFound`.
- Entity calls whose fields only differ in order share one alias, and a provided field the supergraph doesn't mark `external` no longer makes the planner panic.
- A field that reads `@context` under a field with `@skip`/`@include` no longer fails planning when getting the context takes another fetch.
- Errors the planner used to turn into a wrong answer or a panic are returned.
