---
hive-router: patch
node-addon: patch
---

# Plan fields that an entity key only partly covers

The planner finds a path when an operation selects more of an object field than an entity key contains.

```graphql
# subgraph a
type User @key(fields: "id") { id: ID! org: Org @shareable }
type Org @shareable { id: ID! }

# subgraph b
type User @key(fields: "id org { id }") { id: ID! org: Org @shareable }
type Org @shareable { id: ID! name: String }
```

For `{ users { org { id name } } }`, the router fetches `org { id }` from `a` for the key, and `org { id name }` from `b`.
