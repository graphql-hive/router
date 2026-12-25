---
hive-router: major
---

# WebSocket `complete` cancels operations at any stage

The router used to ignore a client's `complete` until a subscription or deferred response started streaming. Now, as soon as the router processes `complete` over `graphql-transport-ws`, it cancels the operation, even during hooks, coprocessor calls, preparation, planning or execution. It sends no further results for that operation. Other clients sharing the work through deduplication still get their results.

**A mutation can stop partway through.** Subgraphs may finish work they already received, and changes they made aren't rolled back. Disconnecting without sending `complete` still doesn't cancel running queries or mutations.

The router drops pending plugin hook futures, so code after an `await` and `on_end` callbacks may not run.

Reusing a running operation's id closes the connection with `4409`, even during setup. You can reuse the id as soon as you send or receive `complete`.
