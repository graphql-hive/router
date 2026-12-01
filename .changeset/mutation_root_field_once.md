---
hive-router: patch
node-addon: patch
---

# Mutation and subscription fields run once, in order

- Each mutation and subscription field runs in one subgraph, the rest of its selection comes through entity calls. A shareable mutation field could run in several subgraphs, and a `@key` on `Mutation` could run it again.
- A mutation field finishes, entity calls included, before the next one starts.
- A field selected twice under one response key runs once.
- A mutation stops once a field makes `data` `null`: a non-null field that fails, or a non-null field under it that does. The fields after it don't run, the same as in a GraphQL server running the whole operation.
