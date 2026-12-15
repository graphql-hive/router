---
hive-router: major
---

# Plugin hooks no longer hand out the query plan or the operation AST

`on_query_plan` and `on_execute` changed with the new planner and executor. Plugins that read the plan or the operation, or seed the response, need updating.

`on_query_plan`:

- The start payload has no `filtered_operation_for_plan` and no `planner`: plugins can't replace the operation or the planner. Read the operation with `payload.operation()`, an `OperationView`.
- The end payload has no `query_plan()`.

`on_execute`:

- The start payload has no `query_plan`, no `operation_for_plan` and no `data`. Read the operation with `payload.operation()`. Errors and extensions added at the start still go into the response, but there's no root value to merge into the data anymore.
- The end payload's `data` is a `ResponseData` instead of a `Value`: views over the response as it's written. Read fields with `root()`, change them through `root_mut()` and `field_mut()` (`set`, `set_null`) or `walk_objects`, and get the JSON with `to_json()`. A null set in a non-null place makes its parent null, like any other null.
