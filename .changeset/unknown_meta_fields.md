---
graphql-tools: patch
hive-router: patch
---

# Unknown `__` fields fail validation

Validation used to let any field starting with `__` through, so `{ __bogus }` passed and returned nothing. Only `__typename`, `__schema` and `__type` are skipped now. Any other `__` field has to be in the schema, or it fails with "Cannot query field".
