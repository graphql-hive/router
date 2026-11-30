---
hive-router: patch
node-addon: patch
---

# Plans with fewer requests

- A fetch made only for what a `@requires` field needs is dropped when another fetch already returns the same data. The `@requires` call still waits for the fetch that returns its key.
- The trip a key or `@requires` needs to another subgraph counts toward a plan's cost, so the planner prefers a subgraph that already has the fields.

Some plans have one wave and one request fewer.
