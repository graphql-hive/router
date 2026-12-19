---
hive-router: patch
---

# Run `on_subgraph_execute` during subscription setup

Plugins can now modify subscription requests before the router sends them to a GraphQL subgraph or subscribes to event channels. For example, a plugin can inject an authorization header. If a plugin returns a response instead, the router delivers it once and ends the subscription without contacting the subgraph.
