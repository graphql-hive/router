---
hive-router: patch
node-addon: patch
---

# Return the concrete type for an aliased `__typename` on interfaces and unions

Selecting `__typename` only under an alias on an interface or union field, for example `{ media { kind: __typename } }`, returned the abstract type name instead of the concrete one. The router now fetches `__typename` from the subgraph and applies the alias itself.
