---
hive-router: major
---

# `query_planner::ast` keeps only what plans hold

Plans are built from the planner's own text, so the operation AST that used to sit between them is gone: `document`, `selection_set`, `selection_item`, `fragment`, `arguments`, `hash`, `semantic_eq`, `fragment_expansion` and `shrink`, plus `OperationDefinition`, `VariableDefinition`, the `@fromContext` alias template on `SubgraphFetchOperation` and the AST-based `executor::operation_filter::OperationFilter` (`filter_doc` stays).

What's left is what a plan holds: `SubgraphFetchOperation`, `RequiresSelectionSet` (now built with `from_doc`), the `@defer` part types, merge paths and `Value`.
