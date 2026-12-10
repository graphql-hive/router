---
node-addon: minor
---

# Entity Reuse in Query Plans

Enable entity reuse with `new QueryPlanner(supergraphSdl, { entityReuse: true })`. Eligible entity fetches and batch aliases in query plans carry `entityReuse` metadata. This tells an executor where to look for matching entities in the response and what to copy instead of making a subgraph request. The option is off by default.
