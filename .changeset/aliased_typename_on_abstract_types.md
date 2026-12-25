---
hive-router: patch
node-addon: patch
---

# Return the concrete type for an aliased `__typename` on interfaces and unions

When `__typename` is selected only under an alias on an interface or union field, for example `{ media { kind: __typename } }`, the router fetches the concrete type name from the subgraph and applies the alias itself.
