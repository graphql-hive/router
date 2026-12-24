---
hive-router: patch
---

# `multipart/mixed` responses start and end with a line break

The incremental delivery RFC puts a line break before the first boundary and after the last one, and the router left both out. Some clients could not read all the parts because of it:

- `fetch-multipart-graphql`, the usual choice with Relay, lost the first and the last part, so a short `@defer` response came out empty.
- Apollo iOS lost the first part of a `@defer` response, the one with the initial data.

The router now sends both line breaks, in `@defer` responses of either format (`incrementalSpec=v0.2` and `deferSpec=20220824`). Subscriptions over `multipart/mixed` with the `-` boundary change the same way. Subscriptions with the `graphql` boundary (`subscriptionSpec=1.0`) stay as they are.

Apollo Client, Apollo Kotlin, urql and `meros` (GraphiQL) read the responses before and after this change.
