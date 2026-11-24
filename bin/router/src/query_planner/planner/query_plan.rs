use smallvec::smallvec;

use petgraph::{
    graph::NodeIndex,
    visit::{EdgeRef, NodeIndexable},
};

use crate::query_planner::{
    connector_plan::ConnectorPlanBook,
    planner::{
        plan_nodes::{finish_drafts, planning::PlanNode, FetchIdList},
        query_plan::optimize::optimize_parallel_node,
        QueryPlannerOptions,
    },
    state::supergraph_state::SupergraphState,
    utils::cancellation::CancellationToken,
};

use super::{
    error::QueryPlanError, fetch::fetch_graph::FetchGraph, plan_nodes::planning::QueryPlan,
};

mod entity_reuse;
mod optimize;
mod slack;

pub static QUERY_PLAN_KIND: &str = "QueryPlan";

#[tracing::instrument(level = "trace", skip_all)]
pub fn build_query_plan_from_fetch_graph(
    fetch_graph: FetchGraph,
    supergraph: &SupergraphState,
    options: &QueryPlannerOptions,
    cancellation_token: &CancellationToken,
    connector_plan_book: Option<&ConnectorPlanBook>,
) -> Result<QueryPlan, QueryPlanError> {
    let root_index = fetch_graph.root_index.ok_or(QueryPlanError::NoRoot)?;

    // flat arrays by step index: steps are numbered densely
    let steps = fetch_graph.graph.node_bound();
    // how many of each step's parents aren't planned yet
    let mut unplanned_parents = vec![0u32; steps];
    for step_index in fetch_graph.step_indices() {
        unplanned_parents[step_index.index()] = fetch_graph
            .parents_of(step_index)
            .filter(|edge| edge.source() != root_index)
            .count() as u32;
    }
    // the steps of the next wave
    let mut queue: Vec<NodeIndex> = Vec::new();
    let mut planned_nodes_count = 0;

    // Initialize the queue with direct children of the root_index.
    // They have no other parents.
    for edge in fetch_graph.children_of(root_index) {
        let child_index = edge.target();
        if unplanned_parents[child_index.index()] == 0 {
            queue.push(child_index);
        } else {
            return Err(QueryPlanError::Internal(format!(
                "Root's child ({}) has more than one parent",
                child_index.index()
            )));
        }
    }

    let mut overall_plan_sequence: Vec<PlanNode> = Vec::new();
    // by step: the fetch ids a child waits for when it depends on that step, its own fetch, or,
    // for a step without a fetch (it never runs), what it waits for itself
    let mut provides: Vec<FetchIdList> = vec![FetchIdList::new(); steps];
    // what finished waves put in the response. An entity fetch may copy entities the fetches it
    // depends on put there.
    let mut entity_reuse =
        entity_reuse::EntityReuseIndex::new(&fetch_graph, supergraph, options.entity_reuse);

    // the wave each step runs in, when it's moved later than its parents need
    let assigned_waves = if options.merge_across_waves {
        Some(slack::schedule_entity_batches(
            &fetch_graph,
            root_index,
            options.entity_reuse,
            cancellation_token,
        )?)
    } else {
        None
    };
    // steps that are ready but wait for a later wave, by wave
    let mut later: Vec<Vec<NodeIndex>> = Vec::new();
    let mut wave: usize = 0;

    while !queue.is_empty() || later.iter().any(|steps| !steps.is_empty()) {
        if let Some(steps) = later.get_mut(wave) {
            queue.append(steps);
        }
        let mut current_wave_nodes: Vec<PlanNode> = Vec::new();
        let mut current_wave_steps = Vec::new();
        // what's ready now becomes this wave, what it makes ready goes to the next one
        for step_index in std::mem::take(&mut queue) {
            let step_data = fetch_graph.get_step_data(step_index)?;
            // the waves only keep the order, the fetch keeps what it really waits for. The root
            // provides nothing, so it doesn't add anything here
            let mut depends_on: FetchIdList = fetch_graph
                .parents_of(step_index)
                .flat_map(|edge| provides[edge.source().index()].iter().copied())
                .collect();
            depends_on.sort_unstable();
            depends_on.dedup();
            // inline for one or two ids, so the copy doesn't allocate
            let node = PlanNode::from_fetch_step(
                step_data,
                supergraph,
                options,
                depends_on.clone(),
                connector_plan_book,
            )?;
            provides[step_index.index()] = match node {
                Some(_) => smallvec![step_data.id],
                None => depends_on,
            };
            if let Some(mut node) = node {
                entity_reuse.attach(&mut node, step_index, step_data);
                current_wave_nodes.push(node);
                current_wave_steps.push((step_index, step_data));
            }
            planned_nodes_count += 1;

            cancellation_token.bail_if_cancelled()?;
            for child_edge in fetch_graph.children_of(step_index) {
                let child_index = child_edge.target();
                if child_index == root_index {
                    return Err(QueryPlanError::Internal(String::from(
                        "Visited child step is a root step. It should not happen",
                    )));
                }

                unplanned_parents[child_index.index()] -= 1;
                if unplanned_parents[child_index.index()] == 0 {
                    match assigned_waves
                        .as_ref()
                        .map(|waves| waves[child_index.index()])
                    {
                        Some(child_wave) if child_wave > wave + 1 => {
                            if later.len() <= child_wave {
                                later.resize_with(child_wave + 1, Vec::new);
                            }
                            later[child_wave].push(child_index);
                        }
                        _ => queue.push(child_index),
                    }
                }
            }
        }

        for (index, step) in current_wave_steps {
            entity_reuse.add_step(index, step);
        }

        wave += 1;
        // entity calls of a wave to one subgraph share a request
        if current_wave_nodes.len() > 1 {
            current_wave_nodes = optimize_parallel_node(current_wave_nodes, supergraph, options)?;
        }
        // a wave can end up empty when none of its fetches would ever run
        if !current_wave_nodes.is_empty() {
            overall_plan_sequence.push(PlanNode::parallel(current_wave_nodes));
        }
    }

    let total_fetch_nodes = fetch_graph
        .step_indices()
        .filter(|&idx| idx != root_index)
        .count();

    if planned_nodes_count != total_fetch_nodes {
        return Err(QueryPlanError::Internal("Cycle detected".to_string()));
    }

    if overall_plan_sequence.is_empty() {
        if total_fetch_nodes == 0 {
            return Err(QueryPlanError::EmptyPlan);
        }
        // none of the fetches would ever run, so there's nothing to send
        return Ok(QueryPlan::empty());
    }

    let mut root_node = PlanNode::sequence(overall_plan_sequence);
    finish_drafts(&mut root_node, supergraph)?;

    QueryPlan::new(Some(root_node))
}
