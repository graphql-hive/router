use ahash::{HashMap, HashMapExt};
use std::{
    collections::VecDeque,
    hash::{Hash, Hasher},
};

use petgraph::{graph::NodeIndex, Direction};
use rustc_hash::FxHasher;
use tracing::{instrument, trace};

use crate::query_planner::planner::fetch::{
    error::FetchGraphError,
    fetch_graph::FetchGraph,
    fetch_step_data::FetchStepData,
    optimize::utils::{hash_response_path, perform_fetch_step_merge, MergedSteps},
};

impl FetchGraph {
    #[instrument(level = "trace", skip_all)]
    pub(crate) fn merge_siblings(&mut self) -> Result<(), FetchGraphError> {
        let root_index = self
            .root_index
            .ok_or(FetchGraphError::NonSingleRootStep(0))?;
        // Breadth-First Search (BFS) starting from the root node.
        let mut queue = VecDeque::from([root_index]);
        let mut merged_steps = MergedSteps::default();

        while let Some(parent_index) = queue.pop_front() {
            let parent_index = merged_steps.resolve(parent_index);
            // Process siblings in mutation order, preserving the original order for ties.
            let mut siblings_with_position: Vec<(NodeIndex, Option<usize>)> = self
                .graph
                .neighbors_directed(parent_index, Direction::Outgoing)
                .map(|index| {
                    self.get_step_data(index)
                        .map(|step| (index, step.mutation_field_position))
                })
                .collect::<Result<_, _>>()?;
            siblings_with_position.sort_by_key(|(_, position)| *position);
            let siblings: Vec<NodeIndex> = siblings_with_position
                .into_iter()
                .map(|(index, _)| index)
                .collect();

            let mut group_indexes = HashMap::<u64, usize>::new();
            let mut groups = Vec::<Vec<NodeIndex>>::new();

            for sibling_index in siblings {
                queue.push_back(sibling_index);

                if self.graph.node_weight(sibling_index).is_none() {
                    continue;
                }

                let step = self.get_step_data(sibling_index)?;
                // the subgraph, and the path without the fields' arguments
                let mut hasher = FxHasher::default();
                step.service_name.hash(&mut hasher);
                hash_response_path(&step.response_path, false, true, &mut hasher);
                let group_key = hasher.finish();
                let group_index = match group_indexes.get(&group_key) {
                    Some(&group_index) => group_index,
                    None => {
                        let group_index = groups.len();
                        group_indexes.insert(group_key, group_index);
                        groups.push(Vec::new());
                        group_index
                    }
                };
                groups[group_index].push(sibling_index);
            }

            for group in groups {
                let mut targets = Vec::<NodeIndex>::new();

                for source_index in group {
                    if self.graph.node_weight(source_index).is_none() {
                        continue;
                    }

                    let mut merged = false;
                    for target_index in &targets {
                        if self.graph.node_weight(*target_index).is_none() {
                            continue;
                        }

                        trace!(
                            "checking if [{}] and [{}] can be merged",
                            target_index.index(),
                            source_index.index()
                        );

                        let can_merge = {
                            let target = self.get_step_data(*target_index)?;
                            let source = self.get_step_data(source_index)?;
                            target.can_merge_siblings(*target_index, source_index, source, self)
                        };

                        if can_merge {
                            trace!(
                                "Found siblings optimization: {} <- {}",
                                target_index.index(),
                                source_index.index()
                            );
                            perform_fetch_step_merge(*target_index, source_index, self, false)?;
                            merged_steps.record(source_index, *target_index);
                            merged = true;
                            break;
                        }
                    }

                    if !merged {
                        targets.push(source_index);
                    }
                }
            }
        }
        Ok(())
    }
}

impl FetchStepData {
    pub(crate) fn can_merge_siblings(
        &self,
        self_index: NodeIndex,
        other_index: NodeIndex,
        other: &Self,
        fetch_graph: &FetchGraph,
    ) -> bool {
        // the base conditions first, the graph search for one depending on the other only when
        // they hold
        self.can_merge(self_index, other_index, other, fetch_graph)
            && !fetch_graph.is_ancestor_or_descendant(self_index, other_index)
    }
}
