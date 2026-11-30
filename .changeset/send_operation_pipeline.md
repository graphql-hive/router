---
hive-router: patch
---

# Refactor: the operation pipeline is `Send`

The future that runs a GraphQL operation, from parsing to execution, is now `Send`. It no longer holds the ntex HTTP request or an ntex response across an await, so it can run on a multi-threaded Tokio runtime. This prepares for running the router in-process from another server. Nothing changes for HTTP or WebSocket clients.

Related https://github.com/graphql-hive/router/issues/1964
