---
hive-router: patch
node-addon: patch
---

# Plan fields that an entity key only partly covers

An operation could fail to plan with "no paths found" when it selected more of an object field than an entity key contains.

```graphql
# subgraph a
type User @key(fields: "id") { id: ID! org: Org @shareable }
type Org @shareable { id: ID! }

# subgraph b
type User @key(fields: "id org { id }") { id: ID! org: Org @shareable }
type Org @shareable { id: ID! name: String }
```

`{ users { org { id name } } }` now plans: `org { id }` is fetched from `a` for the key, and `org { id name }` from `b`.
