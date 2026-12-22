---
hive-router: patch
---

# Object defaults of variables are sent with their fields in a fixed order

When a request left out a variable whose default is an input object, the router sent subgraphs that object with its fields in a random order: it differed between router processes, and could change when the operation was cached again. The fields are now always sorted by name, at every level, so the same request gives the same subgraph request body everywhere.
