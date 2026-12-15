//! `@defer` in plans: which part each fetch is for (the plan's schedule and the executor use it),
//! and how a `Defer` node serializes.

use serde::ser::{Serialize, Serializer};

use super::{FetchId, FlattenNodePath, PlanNode, PlanState};
use crate::query_planner::ast::defer::{DeferId, DeferPart};

/// The id and deferred part of the fetch a node runs: a `Fetch` or a `BatchFetch`, under any
/// `Flatten`s. `None` for nodes that aren't fetches.
fn leaf_fetch<S: PlanState>(node: &PlanNode<S>) -> Option<(FetchId, Option<DeferId>)> {
    match node {
        PlanNode::Fetch(fetch) => Some((fetch.id, fetch.defer)),
        PlanNode::Flatten(flatten) => leaf_fetch(&flatten.node),
        PlanNode::BatchFetch(batch) => Some((batch.id, batch.defer)),
        _ => None,
    }
}

/// The deferred part a fetch is for, `None` for the primary part and for nodes that aren't
/// fetches.
pub fn part_of_fetch<S: PlanState>(node: &PlanNode<S>) -> Option<DeferId> {
    leaf_fetch(node).and_then(|(_, part)| part)
}

/// Whether `part` is `outer` or nested in it. Everything is in the primary part, `None`.
pub fn is_within(parts: &[DeferPart], mut part: Option<DeferId>, outer: Option<DeferId>) -> bool {
    loop {
        if part == outer {
            return true;
        }
        match part {
            Some(id) => part = parts[id.index()].parent,
            None => return false,
        }
    }
}

/// A plan node serialized with its fetch ids. Fetch ids are left out of plans, a `Defer` node
/// shows them for what's in it: its `depends` point at them.
pub(crate) struct WithIds<'p, S: PlanState>(pub &'p PlanNode<S>);

/// For `#[serde(serialize_with)]` on the nodes in a `Defer` node.
pub(crate) fn with_ids<S: PlanState, Se: Serializer>(
    node: &Option<Box<PlanNode<S>>>,
    serializer: Se,
) -> Result<Se::Ok, Se::Error> {
    node.as_deref().map(WithIds).serialize(serializer)
}

impl<S: PlanState> Serialize for WithIds<'_, S> {
    fn serialize<Se: Serializer>(&self, serializer: Se) -> Result<Se::Ok, Se::Error> {
        // the same JSON as `PlanNode`'s, `kind` first, with `id` added to fetches
        #[derive(serde::Serialize)]
        struct Fetch<'n, T: Serialize> {
            kind: &'static str,
            id: FetchId,
            #[serde(flatten)]
            node: &'n T,
        }
        #[derive(serde::Serialize)]
        #[serde(bound = "")]
        struct Flatten<'n, S: PlanState> {
            kind: &'static str,
            path: &'n FlattenNodePath,
            node: WithIds<'n, S>,
        }
        #[derive(serde::Serialize)]
        #[serde(bound = "")]
        struct Nodes<'n, S: PlanState> {
            kind: &'static str,
            nodes: Vec<WithIds<'n, S>>,
        }
        fn nodes<'n, S: PlanState>(kind: &'static str, nodes: &'n [PlanNode<S>]) -> Nodes<'n, S> {
            Nodes {
                kind,
                nodes: nodes.iter().map(WithIds).collect(),
            }
        }
        match self.0 {
            PlanNode::Fetch(fetch) => Fetch {
                kind: "Fetch",
                id: fetch.id,
                node: fetch.as_ref(),
            }
            .serialize(serializer),
            PlanNode::BatchFetch(batch) => Fetch {
                kind: "BatchFetch",
                id: batch.id,
                node: batch.as_ref(),
            }
            .serialize(serializer),
            PlanNode::Flatten(flatten) => Flatten {
                kind: "Flatten",
                path: &flatten.path,
                node: WithIds(&flatten.node),
            }
            .serialize(serializer),
            PlanNode::Sequence(sequence) => {
                nodes("Sequence", &sequence.nodes).serialize(serializer)
            }
            PlanNode::Parallel(parallel) => {
                nodes("Parallel", &parallel.nodes).serialize(serializer)
            }
            // a nested `Defer` node shows its own ids, a subscription can't be deferred
            node @ (PlanNode::Defer(_) | PlanNode::Subscription(_)) => node.serialize(serializer),
        }
    }
}
