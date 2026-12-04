---
graphql-tools: minor
hive-console-sdk: patch
hive-router: patch
---

# Descriptions on operations, fragments and variables

The query parser accepts a description before a named operation or a fragment, and keeps variable descriptions instead of dropping them, as the September 2025 GraphQL spec allows. `Query`, `Mutation`, `Subscription`, `FragmentDefinition` and `VariableDefinition` have a new `description` field, and `Definition::description()` / `OperationDefinition::description()` read it.

Descriptions mean nothing for execution: they aren't printed, and they don't change the operation hash in usage reports.
