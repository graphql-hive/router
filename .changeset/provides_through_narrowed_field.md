---
hive-router: patch
node-addon: patch
---

# Supergraphs with a `@provides` through a narrowed field load again

A field can return an interface in the supergraph and one of its object types in a subgraph, recorded as `@join__field(graph: A, type: "Book")`. When a `@provides` of that subgraph selected such a field further down, like `provides: "item { title }"`, the planner read it with the interface, which the subgraph doesn't have, and panicked while loading the supergraph. No operation could be planned.

Now a subgraph's field set is read with the types that subgraph has, and what it provides under such a field is used for planning, so those fields are read from it without another request.
