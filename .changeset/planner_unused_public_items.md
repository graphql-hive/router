---
hive-router: minor
node-addon: patch
---

# Query planner items nothing used are gone

The planner never builds a `Defer` node, so `PlanNode::Defer`, `DeferNode`, `DeferPrimary`, `DeferredNode` and `DeferDependency` are gone, from the node addon's types too. The plan's JSON is the same.

Other public Rust items nothing in the router used are gone or changed:

- `PlanNode::as_fetch`, `as_sequence`, `as_parallel`, `as_flatten`, `as_subscription`, `as_defer`, `flatten_sequence`, `flatten_parallel` and `is_fetching_node`. Match on `PlanNode` instead.
- `QueryTree::merge_trees` and `FetchGraph::bfs`.
- `Graph::root_query_node`, `root_mutation_node` and `root_subscription_node`. `Graph::query_root`, `mutation_root` and `subscription_root` hold the root nodes.
- `FederationRules::parse_provides` and `parse_requires`.
- `planner::fetch::state` with `SingleTypeFetchStep` and `MultiTypeFetchStep`: `FetchGraph`, `FetchStepData` and `FetchStepSelections` have no type parameter now. `FetchGraph::to_multi_type` is `end_build`, and `into_multi_type` on steps and selections is gone.
- `SubgraphState::entity_type_names`, `SubgraphDefinition::is_entity_type`, `SubgraphField::is_list`, the `join_types` of subgraph object, interface, enum and union types, `SubgraphEnumType::values` with `SubgraphEnumValueType`, and `SubgraphUnionType::types`. `SubgraphDefinitionSource` is a name and a definition.
- `AuthenticatedDirective`, `RequiresScopesDirective`, `PolicyDirective`, `CostDirective` and `ListSizeDirective` don't implement `Ord` and `PartialOrd`.
- `QueryPlannerOptions::max_aliases_per_request` returns `usize`, `usize::MAX` when there's no limit.
- `minify_operation` takes the subgraph the operation goes to, `None` for the supergraph's types only. A fragment it pulls out is named after the type its fields return in that subgraph.
- `Edge::AbstractMove` and `Edge::Selfie` hold a `&str` borrowed from the supergraph instead of a `String`.
- `WalkOperationError::NoPathsFound` holds an `Unreachable`, a field with the type it was asked on or a selection as written, instead of a `String`. The message is the same.
- `Planner::supergraph` is a method, not a public field. The planner's graph borrows from it, so it can't be swapped.
