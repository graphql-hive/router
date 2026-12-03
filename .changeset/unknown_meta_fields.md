---
graphql-tools: patch
hive-router: patch
---

# Unknown `__` fields fail validation

Validation used to let any field starting with `__` through, on any type, so `{ __bogus }` passed and returned nothing. Now `__typename` is allowed on any type, `__schema` and `__type` only on the query root, and any other `__` field has to be in the schema, or it fails with "Cannot query field".
