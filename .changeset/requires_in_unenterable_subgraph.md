---
hive-router: patch
node-addon: patch
---

# `@requires` fields plan through a subgraph that can resolve them

A field with `@requires` is read with an entity call into its subgraph. When the type's key there is `resolvable: false`, that call can't be made, yet the planner could still pick that subgraph for the field and fail with "Failed to find Satisfiable Key", even when another subgraph had the field.

Now such a field is only planned through subgraphs an entity call can go into, so the operation plans through the other subgraph.
