use super::*;
use crate::query_planner::planner::doc::{self, Doc, Range, Sel};

impl QueryPlan<Planning> {
    /// Drops the parsed documents the planner used,
    /// and keeps the operation text that execution sends.
    pub fn into_executable(self) -> QueryPlan {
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
                            Some((
                                index as u32,
                                root_response_keys(&fetch.operation.document_str),
                            ))
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut plan =
            QueryPlan::with_schedule(self.node.map(|node| node.into_executable()), schedule);
        plan.mutation_fields = mutation_fields;
        plan
    }
}

/// The response keys of the root fields `text` selects, through its fragments.
fn root_response_keys(text: &str) -> Box<[String]> {
    fn collect(doc: &Doc, set: Range, out: &mut Vec<String>) {
        for &sel in doc.set(set) {
            match sel {
                Sel::Field(i) => {
                    let field = &doc.fields[i as usize];
                    let key = field.alias.unwrap_or(field.name);
                    if !out.iter().any(|seen| seen == key) {
                        out.push(key.to_string());
                    }
                }
                Sel::Inline(i) => collect(doc, doc.inlines[i as usize].set, out),
                Sel::Spread(i) => {
                    let name = doc.spreads[i as usize].name;
                    if let Some(frag) = doc.frags.iter().rfind(|f| f.name == name) {
                        collect(doc, frag.set, out)
                    }
                }
            }
        }
    }
    let Ok(doc) = doc::parse_printed(text) else {
        return Box::default();
    };
    let mut out = Vec::new();
    if let Some(op) = doc.ops.first() {
        collect(&doc, op.set, &mut out);
    }
    out.into()
}

impl FetchNode<Planning> {
    fn into_executable(self) -> FetchNode {
        FetchNode {
            id: self.id,
            service_name: self.service_name,
            variable_usages: self.variable_usages,
            operation_kind: self.operation_kind,
            operation: self.operation,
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
        }
    }
}

impl PlanNode<Planning> {
    fn into_executable(self) -> PlanNode {
        let boxed = |node: PlanNode<Planning>| Box::new(node.into_executable());
        match self {
            Self::Fetch(fetch) => PlanNode::Fetch(Box::new(fetch.into_executable())),
            Self::BatchFetch(batch) => PlanNode::BatchFetch(Box::new(BatchFetchNode {
                id: batch.id,
                service_name: batch.service_name,
                variable_usages: batch.variable_usages,
                operation_kind: batch.operation_kind,
                operation: batch.operation,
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
                    .map(|node| node.into_executable())
                    .collect(),
            }),
            Self::Parallel(parallel) => PlanNode::Parallel(ParallelNode {
                nodes: parallel
                    .nodes
                    .into_iter()
                    .map(|node| node.into_executable())
                    .collect(),
            }),
            Self::Subscription(subscription) => {
                PlanNode::Subscription(Box::new(SubscriptionNode {
                    primary: subscription.primary.into_executable(),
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
