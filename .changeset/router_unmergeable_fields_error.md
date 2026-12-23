---
hive-router: patch
node-addon: patch
---

# An error instead of a panic for fields the planner can't merge

Some operations made the query planner panic, and the client's connection was closed without a response. For example, when `animals` has to be fetched again from another subgraph:

```graphql
{ book { animals { ... on Cat { x: name } ... on Dog { x: nick } } } }
```

Such an operation now gets a GraphQL error with the code `QUERY_PLAN_BUILD_FAILED`, like the others the planner can't plan. The Node addon throws an error instead of aborting the process.
