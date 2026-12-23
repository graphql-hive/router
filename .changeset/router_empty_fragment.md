---
hive-router: patch
node-addon: patch
---

# No empty fragments in subgraph requests

When a field was written twice and both had the same fragment, a subgraph could be sent that fragment with nothing in it. For example, when `id` of `Cat` comes from another subgraph:

```graphql
{ book { animals { ...F1 ...F2 } animals { ...F1 } } }

fragment F0 on Cat { id }
fragment F1 on Cat { ...F0 }
fragment F2 on Dog { id }
```

The request had `fragment F1 on Cat {}`, which isn't valid GraphQL: a subgraph rejects the whole request. The Node addon threw an error for such an operation. The fragment is now left out.
