use super::*;
use crate::query_planner::ast::{document::Document, selection_item::SelectionItem};

impl QueryPlan<Planning> {
    /// Drops the parsed documents the planner used,
    /// and keeps the operation text that execution sends.
    pub fn into_executable(self, supergraph: &SupergraphState) -> QueryPlan {
        // the nodes keep their shape, so the schedule stays right
        let schedule = self.schedule().clone();
        let mutation_fields = self
            .node
            .as_ref()
            .map(|node| {
                dependencies::plan_fetches(node)
                    .iter()
                    .enumerate()
                    .filter_map(|(index, fetch)| match fetch {
                        // a deferred part never runs a root mutation field, `@defer` can't be on
                        // one, so only the primary part's fetches count
                        PlanNode::Fetch(fetch)
                            if fetch.operation_kind == Some(OperationKind::Mutation)
                                && fetch.defer.is_none() =>
                        {
                            Some((index as u32, root_response_keys(&fetch.operation.document)))
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut plan = QueryPlan::with_schedule(
            self.node.map(|node| node.into_executable(supergraph)),
            schedule,
        );
        plan.mutation_fields = mutation_fields;
        plan
    }
}

/// The response keys of the root fields `document` selects, through its fragments.
fn root_response_keys(document: &Document) -> Box<[String]> {
    fn collect(items: &[SelectionItem], document: &Document, out: &mut Vec<String>) {
        for item in items {
            match item {
                SelectionItem::Field(field) => {
                    let key = field.selection_identifier();
                    if !out.iter().any(|seen| seen == key) {
                        out.push(key.to_string());
                    }
                }
                SelectionItem::InlineFragment(fragment) => {
                    collect(&fragment.selections.items, document, out)
                }
                SelectionItem::FragmentSpread(name) => {
                    if let Some(fragment) = document.fragments.iter().find(|f| f.name == *name) {
                        collect(&fragment.selection_set.items, document, out)
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    collect(&document.operation.selection_set.items, document, &mut out);
    out.into()
}

impl FetchNode<Planning> {
    fn into_executable(self, supergraph: &SupergraphState) -> FetchNode {
        FetchNode {
            id: self.id,
            service_name: self.service_name,
            variable_usages: self.variable_usages,
            operation_kind: self.operation_kind,
            operation: self
                .operation
                .into_executable(supergraph, self.custom_scalar_paths.as_ref()),
            custom_scalar_paths: self.custom_scalar_paths,
            requires: self.requires,
            planner_requires: (),
            input_rewrites: self.input_rewrites,
            output_rewrites: self.output_rewrites,
            context: self.context,
            run_if: self.run_if,
            defer: self.defer,
            depends_on: (),
            reuse_waits: (),
            entity_reuse: self.entity_reuse,
            connector_label: self.connector_label,
            connector_lookup_key: self.connector_lookup_key,
            connector_transport: self.connector_transport,
        }
    }
}

impl PlanNode<Planning> {
    fn into_executable(self, supergraph: &SupergraphState) -> PlanNode {
        let boxed = |node: PlanNode<Planning>| Box::new(node.into_executable(supergraph));
        match self {
            Self::Fetch(fetch) => PlanNode::Fetch(Box::new(fetch.into_executable(supergraph))),
            Self::BatchFetch(batch) => PlanNode::BatchFetch(Box::new(BatchFetchNode {
                id: batch.id,
                service_name: batch.service_name,
                variable_usages: batch.variable_usages,
                operation_kind: batch.operation_kind,
                operation: batch
                    .operation
                    .into_executable(supergraph, batch.custom_scalar_paths.as_ref()),
                custom_scalar_paths: batch.custom_scalar_paths,
                entity_batch: batch.entity_batch,
                defer: batch.defer,
                depends_on: (),
                completes: (),
            })),
            Self::Flatten(flatten) => PlanNode::Flatten(FlattenNode {
                path: flatten.path,
                node: boxed(*flatten.node),
            }),
            Self::Sequence(sequence) => PlanNode::Sequence(SequenceNode {
                nodes: sequence
                    .nodes
                    .into_iter()
                    .map(|node| node.into_executable(supergraph))
                    .collect(),
            }),
            Self::Parallel(parallel) => PlanNode::Parallel(ParallelNode {
                nodes: parallel
                    .nodes
                    .into_iter()
                    .map(|node| node.into_executable(supergraph))
                    .collect(),
            }),
            Self::Subscription(subscription) => {
                PlanNode::Subscription(Box::new(SubscriptionNode {
                    primary: subscription.primary.into_executable(supergraph),
                }))
            }
            Self::Defer(defer) => PlanNode::Defer(Box::new(DeferNode {
                primary: DeferPrimary {
                    subselection: defer.primary.subselection,
                    node: defer.primary.node.map(|node| boxed(*node)),
                },
                deferred: defer
                    .deferred
                    .into_iter()
                    .map(|node| DeferredNode {
                        depends: node.depends,
                        label: node.label,
                        query_path: node.query_path,
                        subselection: node.subselection,
                        node: node.node.map(|node| boxed(*node)),
                    })
                    .collect(),
            })),
        }
    }
}
