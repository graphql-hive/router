//! Runs a query plan on the indexed pipeline (see `executor::indexed`). The same plan walk, job
//! preparation and error handling as the `Value` pipeline in the parent module, but subgraph
//! bodies are read into cells, representations are written from cells, and entities are merged
//! by copying cells.

use super::*;
use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::extensions::aggregator::apply_subgraph_extensions_json;
use crate::executor::indexed::compile::{
    CompiledEntityAlias, FetchProgram, IndexedResponsePlan, ObjectLayout, PathStep, Requires,
    RequiresNode, Seed, TypenameRewrite, NO_FIELD, SEED_FETCH,
};
use crate::executor::indexed::parse::{parse_aliased_body, parse_body, parse_data};
use crate::executor::indexed::store::{Arena, CellView, ValueCell};
use crate::executor::indexed::write::write_response;
use crate::executor::indexed::IndexedPlanCache;
use crate::executor::introspection::schema::PossibleTypes;
use crate::executor::plugins::hooks::on_subgraph_execute::SubgraphExtensions;
use crate::executor::utils::consts::TYPENAME_JSON_FIELD;
use crate::query_planner::ast::operation::ContextAliasTemplate;
use crate::query_planner::planner::plan_nodes::{
    BatchFetchNode, FetchContext, FetchNodePathSegment, FlattenNode, PathSegment,
};
use smallvec::SmallVec;

/// No entity for an entity target: it's null, or it has nothing to send.
const NO_ENTITY: u32 = u32::MAX;

/// Whether this request can run on the indexed pipeline. The plan decides most of it when it's
/// compiled; what's left is per router and per request.
/// A router with the indexed pipeline off gives no `indexed_plan`.
pub(super) fn usable(opts: &QueryPlanExecutionOpts<'_>) -> Option<Arc<IndexedResponsePlan>> {
    opts.indexed_plan
        .as_deref()
        .and_then(|cell: &IndexedPlanCache| {
            cell.get(
                opts.query_plan,
                &opts.projection_plan,
                &opts.introspection_context.metadata,
                &opts.operation_type_name,
                opts.document_for_introspection.as_deref(),
                opts.executors.entity_reuse_enabled(),
            )
        })
}

/// Runs the plan on the indexed pipeline, with the indexed plan [`usable`] gave. `start` is the data
/// the router has before the plan runs (see `compile::Seed`), read straight into cells.
pub(super) async fn execute<'exec>(
    mut opts: QueryPlanExecutionOpts<'exec>,
    plan: Arc<IndexedResponsePlan>,
    start: StartData<'exec>,
) -> Result<PlanExecutionOutput, PlanExecutionError> {
    let aliased_requests = AliasedRequests::default();
    let mut initial_errors = std::mem::take(&mut opts.initial_errors);
    let (mut json, event) = match start {
        StartData::Json(json) => (json, None),
        StartData::Event(event, subgraph) => (None, Some((event, subgraph))),
    };

    // plugins' `on_execute`, like the other pipeline: they may change the data the plan starts
    // from, the errors and the extensions, answer instead, or ask to see the result
    // the hook's tree, when `opts` came without one
    let mut built_tree = None;
    let mut on_end_callbacks = vec![];
    if let Some(plugin_req_state) = opts.plugin_req_state.as_ref() {
        let operation_for_plan = super::operation_tree_for_hook(
            opts.operation_for_plan.as_deref(),
            &opts.document_for_plan,
            &mut built_tree,
        );
        let mut start_payload = OnExecuteStartHookPayload {
            router_http_request: &plugin_req_state.router_http_request,
            context: &plugin_req_state.context,
            request_context: plugin_req_state
                .request_context
                .for_plugin::<hooks::OnExecute>(),
            query_plan: opts.query_plan,
            operation_for_plan,
            data: json,
            errors: initial_errors,
            extensions: opts.extensions.extensions,
            variable_values: &opts.variable_values.variables_map,
            dedupe_subgraph_requests: opts.operation_kind.is_query(),
            demand_control_estimate: opts.demand_control_context.as_ref().map(|dc| {
                DemandControlEstimatedCost {
                    estimated: dc.evaluation.estimated_cost,
                    max: dc.operation.operation_max_cost,
                }
            }),
        };
        for plugin in plugin_req_state.plugins.as_ref() {
            let result = plugin.on_execute(start_payload).await;
            start_payload = result.payload;
            match result.control_flow {
                StartControlFlow::Proceed => {}
                StartControlFlow::EndWithResponse(response) => match response {
                    OnExecuteResponse::Output(response) => return Ok(response),
                    OnExecuteResponse::EarlyResponse(response) => {
                        return Ok(early_http_response_into_execution_output(
                            response,
                            &opts.response_header_sink,
                        ));
                    }
                },
                StartControlFlow::OnEnd(callback) => on_end_callbacks.push(callback),
            }
        }
        json = start_payload.data;
        initial_errors = start_payload.errors;
        opts.extensions.extensions = start_payload.extensions;
    }

    // data a plugin put in for an operation without a seed: the request gets a plan of its own
    // that reads it in with the operation's own shape, so the fetches merge into it like on the
    // other pipeline
    let plan = if !plan.fetches.contains_key(&SEED_FETCH) && json.is_some() {
        match IndexedResponsePlan::compile(
            opts.query_plan,
            &opts.projection_plan,
            &opts.introspection_context.metadata,
            &opts.operation_type_name,
            Seed::Operation(&opts.document_for_plan),
            opts.executors.entity_reuse_enabled(),
        ) {
            Ok(compiled) => Arc::new(compiled),
            Err(reason) => {
                tracing::warn!(
                    reason = reason.0,
                    "data a plugin set before execution can't be read in, it's left out"
                );
                plan
            }
        }
    } else {
        plan
    };
    let plan_arc = plan;
    let plan = &*plan_arc;

    let executor = Executor {
        variable_values: &opts.variable_values.variables_map,
        schema_metadata: &opts.introspection_context.metadata,
        executors: &opts.executors,
        client_request: &opts.client_request,
        headers_plan: &opts.headers_plan,
        extensions_plan: &opts.extensions_plan,
        jwt_forwarding_plan: opts.jwt_auth_forwarding.clone(),
        // a mutation's subgraph calls each run, like on the other pipeline
        dedupe_subgraph_requests: opts.operation_kind.is_query(),
        demand_control_context: opts.demand_control_context.clone(),
        plugin_req_state: opts.plugin_req_state.as_ref(),
        operation_name_factory: &opts.operation_name_factory,
        connection_fingerprint: opts.connection_fingerprint,
        aliased_requests: &aliased_requests,
    };
    let mut ctx = ExecutionContext::new(Value::Null, initial_errors);
    let mut run = Run {
        plan,
        arena: Arena::take(),
        data: ValueCell::Missing,
        passthrough: opts.demand_control_context.is_none() && on_end_callbacks.is_empty(),
        shared: opts.plugin_req_state.is_some().then(|| plan_arc.clone()),
    };
    let width = plan.layouts[plan.root_layout as usize].width();
    run.data = ValueCell::Object {
        layout: plan.root_layout,
        first: run.arena.object(width),
    };

    // the start data goes into cells like a root fetch's response, read from its JSON
    if let Some(program) = plan.fetches.get(&SEED_FETCH) {
        let (layouts, shape, passthrough) = (&plan.layouts, &program.shape, run.passthrough);
        let read = match (&json, event) {
            (Some(json), _) => {
                // like on the other pipeline, anything but an object is left out, also `null`
                match parse_data(&mut run.arena, layouts, shape, json, passthrough) {
                    Some(data @ ValueCell::Object { .. }) => Some(data),
                    _ => {
                        tracing::warn!(
                            "the data a plugin set before execution isn't a JSON object, it's left out"
                        );
                        None
                    }
                }
            }
            (None, Some((event, subgraph))) => match event.bytes {
                Some(body) => {
                    match parse_body(&mut run.arena, layouts, shape, &body, passthrough) {
                        Some(parsed) => {
                            ctx.errors.extend(parsed.errors.unwrap_or_default());
                            Some(parsed.data)
                        }
                        // the stream stops, like when the subgraph's executor can't read an event
                        None => {
                            let error = match sonic_rs::from_slice::<serde::de::IgnoredAny>(&body) {
                                Err(err) => {
                                    SubgraphExecutorError::ResponseDeserializationFailure(err, None)
                                }
                                Ok(_) => SubgraphExecutorError::MalformedResponse(None),
                            };
                            return Err(error).with_plan_context(LazyPlanContext {
                                subgraph_name: || Some(subgraph.to_string()),
                                affected_path: || None,
                            });
                        }
                    }
                }
                // an event the router made: errors only, already taken out
                None => Some(ValueCell::Null),
            },
            (None, None) => None,
        };
        match (read, run.data) {
            (Some(ValueCell::Object { layout, first }), ValueCell::Object { first: root, .. }) => {
                run.arena.merge_object(&plan.layouts, layout, root, first)
            }
            // an event without `data` (only errors) is a response with `data: null`, like on the
            // other pipeline
            (Some(ValueCell::Null | ValueCell::Missing), _) => run.data = ValueCell::Null,
            _ => {}
        }
    }

    if let Some(node) = opts.query_plan.node() {
        run.node(&executor, &mut ctx, node).await;
    }

    let error_count = ctx.errors.len();
    if error_count > 0 {
        opts.span.record_error_count(error_count);
        opts.span
            .record_errors(|| ctx.errors.iter().map(|e| e.into()).collect());
        if let Some(error_recorder) = opts.graphql_error_recorder.as_ref() {
            error_recorder
                .record_errors(|| ctx.errors.iter().map(|err| err.extensions.code.as_deref()));
        }
    }
    summary::record(|s| s.set_partial_response(error_count > 0 && run.data != ValueCell::Null));
    let response_size_estimate = ctx.response_storage.estimate_final_response_size();
    let errors = std::mem::take(&mut ctx.errors);

    let mut demand_control_cost = None;
    if let Some(demand_control) = executor.demand_control_context.as_deref() {
        let actual = demand_control.calculate_actual_cost(
            CellView {
                arena: &run.arena,
                layouts: &plan.layouts,
                cell: run.data,
            },
            &opts.variable_values.variables_map,
            &ctx.subgraph_response_cost_tracker,
        );
        if actual > demand_control.operation.operation_max_cost {
            warn!(
                target: targets::DEMAND_CONTROL,
                operation_name = ?opts.document_for_plan.name.as_deref(),
                actual_cost = actual,
                estimated_cost = demand_control.evaluation.estimated_cost,
                max_cost = demand_control.operation.operation_max_cost,
                "actual cost exceeds max cost (not enforced)"
            );
        }
        demand_control.report_telemetry(actual, opts.document_for_plan.name.as_deref(), &opts.span);
        demand_control.apply_expose_headers(&mut ctx.response_headers_aggregator, actual);
        demand_control_cost = Some(DemandControlCost {
            estimated: demand_control.evaluation.estimated_cost,
            max: demand_control.operation.operation_max_cost,
            actual,
        });
    }

    cache_control::finalize(
        &mut ctx.response_headers_aggregator,
        // force no-store for mutations and errors, like the other pipeline
        opts.operation_kind.is_mutation() || !errors.is_empty(),
        ctx.response_storage.len(),
    );
    // stored into the sink only after the end callbacks, so plugin header writes
    // win over the merged cache-control, like the other pipeline
    let mut response_headers = std::mem::take(&mut ctx.response_headers_aggregator);
    std::mem::take(&mut ctx.extensions_aggregator).merge_into(&mut opts.extensions.extensions);

    // plugins that asked to see the result walk the data and may change it (see
    // `ResponseData`) before it's written
    let mut errors = errors;
    if !on_end_callbacks.is_empty() {
        let mut end_payload = OnExecuteEndHookPayload {
            data: ResponseData::from_cells(
                std::mem::take(&mut run.arena),
                run.data,
                plan_arc.clone(),
                opts.introspection_context.metadata.clone(),
                opts.variable_values.clone(),
                opts.operation_kind.clone(),
            ),
            errors,
            extensions: opts.extensions.extensions,
            response_size_estimate,
            request_context: opts
                .plugin_req_state
                .as_ref()
                .map(|state| state.request_context.for_plugin::<hooks::OnExecute>())
                .expect("end callbacks come from plugins"),
            demand_control_cost,
            response_headers,
        };
        for callback in on_end_callbacks {
            let result = callback(end_payload);
            end_payload = result.payload;
            match result.control_flow {
                EndControlFlow::Proceed => {}
                EndControlFlow::EndWithResponse(response) => {
                    end_payload.data.into_cells().0.give_back();
                    // the hook's headers replace the aggregated ones
                    opts.response_header_sink
                        .store(end_payload.response_headers);
                    return Ok(match response {
                        OnExecuteResponse::Output(response) => response,
                        OnExecuteResponse::EarlyResponse(response) => {
                            early_http_response_into_execution_output(
                                response,
                                &opts.response_header_sink,
                            )
                        }
                    });
                }
            }
        }
        opts.extensions.extensions = end_payload.extensions;
        response_headers = end_payload.response_headers;
        let (arena, data, plugin_errors) = end_payload.data.into_cells();
        run.arena = arena;
        run.data = data;
        errors = end_payload.errors;
        errors.extend(plugin_errors);
        // end hooks may have written a cacheable cache-control or added errors, so the no-store
        // rule goes on again, like the other pipeline
        if opts.operation_kind.is_mutation() || !errors.is_empty() {
            cache_control::finalize(&mut response_headers, true, 0);
        }
    }

    opts.response_header_sink.store(response_headers);
    let (errors, status_code) = plugin_errors(&opts, errors);
    let errors = masked(&opts, errors);
    let body = write_response(
        &run.arena,
        plan,
        run.data,
        errors,
        &opts.extensions,
        opts.operation_type_name.as_str(),
        &opts.variable_values.variables_map,
        response_size_estimate,
        &opts.introspection_context.metadata,
    )
    .with_plan_context(LazyPlanContext {
        subgraph_name: || None,
        affected_path: || None,
    })?;
    run.arena.give_back();

    Ok(PlanExecutionOutput {
        body,
        error_count,
        status_code,
    })
}

/// The plugins' say on the errors and the status code, like on the other pipeline
fn plugin_errors(
    opts: &QueryPlanExecutionOpts<'_>,
    errors: Vec<GraphQLError>,
) -> (Vec<GraphQLError>, StatusCode) {
    match opts.plugin_req_state.as_ref() {
        Some(plugin_req_state) if !errors.is_empty() => handle_graphql_errors_with_plugins(
            plugin_req_state.plugins.as_ref(),
            plugin_req_state.context.as_ref(),
            &plugin_req_state.request_context,
            errors,
            StatusCode::OK,
        ),
        _ => (errors, StatusCode::OK),
    }
}

fn masked(opts: &QueryPlanExecutionOpts<'_>, mut errors: Vec<GraphQLError>) -> Vec<GraphQLError> {
    if let Some(error_masking_runtime) = opts.error_masking_runtime.as_ref() {
        for error in &mut errors {
            error_masking_runtime.apply(error);
        }
    }
    errors
}

/// What [`Run::process_response`] needs of a job besides its response
#[derive(Clone, Copy)]
struct FetchProcessingContext<'exec> {
    subgraph_name: &'exec str,
    affected_path: Option<ResponsePathRef<'exec>>,
    fetch_hash: u64,
    operation_kind: Option<&'exec OperationKind>,
}

struct Run<'p> {
    plan: &'p IndexedResponsePlan,
    arena: Arena,
    /// The root object
    data: ValueCell,
    /// Whether subtrees nothing checks are kept as the subgraph wrote them. Not when something
    /// reads the data value by value: demand control counts it, plugins' end hooks walk it.
    passthrough: bool,
    /// The plan, for plugins' subgraph end hooks to walk a fetch's data with. Only with plugins.
    shared: Option<Arc<IndexedResponsePlan>>,
}

/// What a job's response gets merged with. One per job in flight, so the size difference
/// between the variants doesn't matter.
#[allow(clippy::large_enum_variant)]
enum PendingMerge<'exec, 'p> {
    /// Into the root, or the objects at a root re-entry's path
    Root {
        program: &'p FetchProgram,
        /// The fetch's id in the plan, for plugins' end hooks (see `SubgraphData`)
        fetch: i64,
        merge_path: Option<&'p [PathStep]>,
    },
    Entities {
        program: &'p FetchProgram,
        fetch: i64,
        aliases: SmallVec<[AliasMerge<'exec, 'p>; 2]>,
        /// Errors are split by alias, like a `BatchFetch`'s
        batch: bool,
        /// The request carried several context groups under aliases
        unalias: Option<ContextGroupPartition<'exec>>,
    },
}

/// An aliased context request (see `ContextAliasTemplate`): its response is read back into
/// one list of entities per response key, the groups one after another, like
/// `context::unalias_response` does.
struct ContextGroupPartition<'exec> {
    template: &'exec ContextAliasTemplate,
    groups: usize,
    /// For each response key of the template, the representations sent per group, so each
    /// group's entities land at a fixed offset
    counts: Vec<SmallVec<[u32; 4]>>,
}

impl ContextGroupPartition<'_> {
    /// Where each group's entities start in the list of response key `key`, and where the
    /// last group's end
    fn offsets(&self, key: usize) -> SmallVec<[u32; 5]> {
        let mut offsets = SmallVec::with_capacity(self.groups + 1);
        offsets.push(0);
        for group in 0..self.groups {
            let count = self.counts[key].get(group).copied().unwrap_or(0);
            offsets.push(offsets[group] + count);
        }
        offsets
    }
}

struct AliasMerge<'exec, 'p> {
    program: &'p CompiledEntityAlias,
    /// The alias in the response, for errors
    name: &'exec str,
    paths: SmallVec<[ResponsePathRef<'exec>; 4]>,
    targets: EntityTargetMap,
}

/// The entity targets of each path of an alias, in walk order, with the entity each one gets. One
/// `Vec` for all paths, from the arena's pool.
#[derive(Default)]
struct EntityTargetMap {
    entries: Vec<(ValueCell, u32)>,
    /// Where each path's entity targets end
    ends: SmallVec<[u32; 4]>,
}

impl EntityTargetMap {
    fn paths(&self) -> impl Iterator<Item = &[(ValueCell, u32)]> {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let path = &self.entries[start..end as usize];
            start = end as usize;
            path
        })
    }
}

type Job<'wave, 'exec> = BoxFuture<'wave, (usize, Result<ExecutionJob<'exec>, PlanExecutionError>)>;

impl<'p> Run<'p> {
    fn node<'a, 'exec>(
        &'a mut self,
        executor: &'a Executor<'exec>,
        ctx: &'a mut ExecutionContext<'exec>,
        node: &'exec PlanNode,
    ) -> BoxFuture<'a, ()>
    where
        'exec: 'a,
        'p: 'a,
    {
        async move {
            match node {
                PlanNode::Sequence(sequence) => {
                    for child in &sequence.nodes {
                        self.node(executor, ctx, child).await;
                    }
                }
                PlanNode::Parallel(parallel) => {
                    self.wave(executor, ctx, parallel.nodes.iter()).await;
                }
                node => self.wave(executor, ctx, std::iter::once(node)).await,
            }
        }
        .boxed()
    }

    /// Sends the jobs of `nodes` together and merges each response as it arrives.
    async fn wave<'exec>(
        &mut self,
        executor: &Executor<'exec>,
        ctx: &mut ExecutionContext<'exec>,
        nodes: impl Iterator<Item = &'exec PlanNode>,
    ) {
        let mut jobs: FuturesUnordered<Job<'_, 'exec>> = FuturesUnordered::new();
        let mut merges: SmallVec<[Option<PendingMerge<'exec, 'p>>; 4]> = SmallVec::new();
        for node in nodes {
            if let PlanNode::BatchFetch(batch) = node {
                if batch_with_context(batch) {
                    for (job, merge) in self.prepare_batch_context(executor, batch, merges.len()) {
                        jobs.push(job);
                        merges.push(Some(merge));
                    }
                    continue;
                }
            }
            if let Some((flatten, fetch)) = with_context(node) {
                for (job, merge) in self.prepare_context(executor, flatten, fetch, merges.len()) {
                    jobs.push(job);
                    merges.push(Some(merge));
                }
                continue;
            }
            // nothing is copied once the request has an error: a null from an error isn't data
            let reuse = ctx.errors.is_empty();
            if let Some((job, merge)) = self.prepare(executor, node, merges.len(), reuse) {
                jobs.push(job);
                merges.push(Some(merge));
            }
        }
        while let Some((index, job)) = jobs.next().await {
            let merge = merges[index].take().expect("each job finishes once");
            match job {
                Err(ref err) => executor.handle_job_error(ctx, err),
                Ok(job) => self.process(executor, ctx, job, merge),
            }
        }
    }

    /// An entity fetch with `@fromContext` arguments: its entities are grouped by their
    /// context values, and each group is a request of its own with its values as variables,
    /// like the other pipeline sends them without aliasing. The jobs get `first_index` on.
    fn prepare_context<'wave, 'exec>(
        &mut self,
        executor: &'wave Executor<'exec>,
        flatten: &'exec FlattenNode,
        fetch: &'exec FetchNode,
        first_index: usize,
    ) -> Vec<(Job<'wave, 'exec>, PendingMerge<'exec, 'p>)> {
        let plan = self.plan;
        if !executor.runs(fetch.run_if.as_deref()) {
            return Vec::new();
        }
        let Some(program) = plan.fetches.get(&i64::from(fetch.id.0)) else {
            return Vec::new();
        };
        let Some(alias) = program.aliases.first() else {
            return Vec::new();
        };
        let path = flatten.path.as_ref();
        let possible_types = &executor.schema_metadata.possible_types;
        let keys = executor
            .schema_metadata
            .entity_keys
            .of_subgraph(&fetch.service_name);
        let (groups, group_of_target) = self.context_groups(alias, &fetch.context, possible_types);
        // every group with something to send: its variables, representations, count, targets
        let mut sent = Vec::with_capacity(groups.len());
        for (group, variables) in groups.into_iter().enumerate() {
            let (representations, count, targets) = self.collect(
                alias,
                possible_types,
                keys,
                false,
                Some((&group_of_target, group as u32)),
            );
            if count == 0 {
                self.arena.give_back_targets(targets.entries);
            } else {
                sent.push((variables, representations, count, targets));
            }
        }
        // like the other pipeline: up to `max_context_groups` per request, aliased when a
        // request carries more than one
        let per_request = fetch.operation.max_context_groups().max(1);
        let template = fetch.operation.context_alias_template();
        let mut out = Vec::new();
        let mut sent = sent.into_iter().peekable();
        while sent.peek().is_some() {
            let chunk: Vec<_> = sent.by_ref().take(per_request).collect();
            let job = |index: usize, operation, variables, custom_scalar_paths| {
                executor
                    .prepare_execution_job(PrepareExecutionJobOpts {
                        subgraph_name: &fetch.service_name,
                        variable_usages: fetch.variable_usages.as_ref(),
                        operation_name: executor
                            .operation_name_factory
                            .generate(&fetch.service_name, fetch.id),
                        operation_kind: fetch.operation_kind.as_ref(),
                        operation,
                        output_rewrites: None,
                        custom_scalar_paths,
                        raw_variable_values: Some(variables),
                        affected_path: Some(path),
                        // the body as it came: plugins' end hooks run on the cells it's read into
                        unparsed_body: true,
                    })
                    .map(move |job| (index, job))
                    .boxed()
            };
            let merge = |targets, unalias| PendingMerge::Entities {
                program,
                fetch: i64::from(fetch.id.0),
                aliases: smallvec::smallvec![AliasMerge {
                    program: alias,
                    name: "_entities",
                    paths: smallvec::smallvec![path],
                    targets,
                }],
                batch: false,
                unalias,
            };
            match template.filter(|_| chunk.len() > 1) {
                None => {
                    for (mut variables, representations, _, targets) in chunk {
                        variables.push(("representations", representations));
                        let job = job(
                            first_index + out.len(),
                            &fetch.operation,
                            variables,
                            fetch.custom_scalar_paths.as_ref(),
                        );
                        out.push((job, merge(targets, None)));
                    }
                }
                Some(template) => {
                    // the entity targets of every group in the request, the entity offset by where the
                    // group's entities start in the response read back as one list
                    let mut counts = SmallVec::new();
                    let mut values = Vec::with_capacity(chunk.len());
                    let mut combined: Option<EntityTargetMap> = None;
                    let mut offset = 0;
                    for (mut variables, representations, count, targets) in chunk {
                        variables.push(("representations", representations));
                        values.push(variables);
                        counts.push(count);
                        match &mut combined {
                            None => {
                                let mut targets = targets;
                                for (_, entity) in &mut targets.entries {
                                    if *entity != NO_ENTITY {
                                        *entity += offset;
                                    }
                                }
                                combined = Some(targets);
                            }
                            Some(combined) => {
                                for (into, (_, entity)) in
                                    combined.entries.iter_mut().zip(&targets.entries)
                                {
                                    if *entity != NO_ENTITY {
                                        into.1 = *entity + offset;
                                    }
                                }
                                self.arena.give_back_targets(targets.entries);
                            }
                        }
                        offset += count;
                    }
                    let (operation, variables) = executor.aliased_requests.write(template, values);
                    out.push((
                        job(
                            first_index + out.len(),
                            operation,
                            variables,
                            template.custom_scalar_paths(),
                        ),
                        merge(
                            combined.expect("a chunk has groups"),
                            Some(ContextGroupPartition {
                                template,
                                groups: counts.len(),
                                counts: vec![counts; template.response_keys.len()],
                            }),
                        ),
                    ));
                }
            }
        }
        out
    }

    /// A `BatchFetch` whose aliases have `@fromContext` arguments, like the other pipeline: each
    /// alias groups its entity targets by their context values, and wave `n` sends group `n` of every
    /// alias (an alias with fewer groups sends its first group's values and no
    /// representations). Up to `max_context_groups` waves go in one request, aliased when
    /// there's more than one. The jobs get `first_index` on.
    fn prepare_batch_context<'wave, 'exec>(
        &mut self,
        executor: &'wave Executor<'exec>,
        batch: &'exec BatchFetchNode,
        first_index: usize,
    ) -> Vec<(Job<'wave, 'exec>, PendingMerge<'exec, 'p>)> {
        let plan = self.plan;
        let Some(program) = plan.fetches.get(&i64::from(batch.id.0)) else {
            return Vec::new();
        };
        let possible_types = &executor.schema_metadata.possible_types;
        let keys = executor
            .schema_metadata
            .entity_keys
            .of_subgraph(&batch.service_name);
        let specs = &batch.entity_batch.aliases;
        // each alias's groups and the group of each of its entity targets, none when it's off
        let grouped: Vec<_> = specs
            .iter()
            .zip(&program.aliases)
            .map(|(spec, alias)| {
                if executor.runs(spec.run_if.as_deref()) {
                    self.context_groups(alias, &spec.context, possible_types)
                } else {
                    (Vec::new(), Vec::new())
                }
            })
            .collect();
        let wave_count = grouped
            .iter()
            .map(|(groups, _)| groups.len())
            .max()
            .unwrap_or(0);
        // every wave: its variables, its aliases' merges and how many entities each sends
        let mut waves = Vec::with_capacity(wave_count);
        for wave in 0..wave_count {
            let mut variables: Vec<(&'exec str, Vec<u8>)> = Vec::new();
            let mut aliases: SmallVec<[AliasMerge<'exec, 'p>; 2]> = SmallVec::new();
            let mut counts: SmallVec<[u32; 4]> = SmallVec::new();
            let mut any = false;
            for ((spec, alias), (groups, group_of_target)) in
                specs.iter().zip(&program.aliases).zip(&grouped)
            {
                match groups.get(wave).or(groups.first()) {
                    Some(values) => variables.extend(values.iter().cloned()),
                    None => {
                        for name in FetchContext::group_variables(&spec.context) {
                            if !variables.iter().any(|(existing, _)| *existing == name) {
                                variables.push((name, b"null".to_vec()));
                            }
                        }
                    }
                }
                let (representations, count, targets) = if wave < groups.len() {
                    self.collect(
                        alias,
                        possible_types,
                        keys,
                        false,
                        Some((group_of_target, wave as u32)),
                    )
                } else {
                    (b"[]".to_vec(), 0, EntityTargetMap::default())
                };
                any |= count > 0;
                let name = spec.representations_variable_name.as_str();
                if !variables.iter().any(|(existing, _)| *existing == name) {
                    variables.push((name, representations));
                }
                counts.push(count);
                aliases.push(AliasMerge {
                    program: alias,
                    name: spec.alias.as_str(),
                    // an alias that runs keeps its paths even with nothing to send (for error
                    // paths), like on the other pipeline
                    paths: if executor.runs(spec.run_if.as_deref()) {
                        spec.merge_paths.iter().collect()
                    } else {
                        SmallVec::new()
                    },
                    targets,
                });
            }
            if any {
                waves.push((variables, aliases, counts));
            } else {
                for alias in aliases {
                    self.arena.give_back_targets(alias.targets.entries);
                }
            }
        }

        let per_request = batch.operation.max_context_groups().max(1);
        let template = batch.operation.context_alias_template();
        let job = |index: usize, operation, variables, custom_scalar_paths| {
            executor
                .prepare_execution_job(PrepareExecutionJobOpts {
                    subgraph_name: &batch.service_name,
                    variable_usages: batch.variable_usages.as_ref(),
                    operation_name: executor
                        .operation_name_factory
                        .generate(&batch.service_name, batch.id),
                    operation_kind: batch.operation_kind.as_ref(),
                    operation,
                    output_rewrites: None,
                    custom_scalar_paths,
                    raw_variable_values: Some(variables),
                    affected_path: None,
                    // the body as it came: plugins' end hooks run on the cells it's read into
                    unparsed_body: true,
                })
                .map(move |job| (index, job))
                .boxed()
        };
        let mut out = Vec::new();
        let mut waves = waves.into_iter().peekable();
        while waves.peek().is_some() {
            let chunk: Vec<_> = waves.by_ref().take(per_request).collect();
            let Some(template) = template.filter(|_| chunk.len() > 1) else {
                for (variables, aliases, _) in chunk {
                    let job = job(
                        first_index + out.len(),
                        &batch.operation,
                        variables,
                        batch.custom_scalar_paths.as_ref(),
                    );
                    out.push((
                        job,
                        PendingMerge::Entities {
                            program,
                            fetch: i64::from(batch.id.0),
                            aliases,
                            batch: true,
                            unalias: None,
                        },
                    ));
                }
                continue;
            };
            // the aliases of the first wave take the entities of the others, at offsets
            let groups = chunk.len();
            let mut values = Vec::with_capacity(groups);
            let mut merged: SmallVec<[AliasMerge<'exec, 'p>; 2]> = SmallVec::new();
            // representations per alias and wave
            let mut alias_counts: Vec<SmallVec<[u32; 4]>> = vec![SmallVec::new(); specs.len()];
            for (wave, (variables, aliases, counts)) in chunk.into_iter().enumerate() {
                values.push(variables);
                for (index, (alias, count)) in aliases.into_iter().zip(counts).enumerate() {
                    let offset: u32 = alias_counts[index].iter().sum();
                    alias_counts[index].push(count);
                    if wave == 0 {
                        merged.push(alias);
                        continue;
                    }
                    let into = &mut merged[index];
                    if into.targets.entries.is_empty() {
                        // the first wave had nothing for this alias: these entity targets stand in
                        let mut targets = alias.targets;
                        for (_, entity) in &mut targets.entries {
                            if *entity != NO_ENTITY {
                                *entity += offset;
                            }
                        }
                        into.targets = targets;
                        into.paths = alias.paths;
                        continue;
                    }
                    for (target, (_, entity)) in
                        into.targets.entries.iter_mut().zip(&alias.targets.entries)
                    {
                        if *entity != NO_ENTITY {
                            target.1 = *entity + offset;
                        }
                    }
                    self.arena.give_back_targets(alias.targets.entries);
                }
            }
            let counts = template
                .response_keys
                .iter()
                .map(|key| {
                    specs
                        .iter()
                        .position(|spec| spec.alias == *key)
                        .map_or_else(
                            || smallvec::smallvec![0; groups],
                            |alias| std::mem::take(&mut alias_counts[alias]),
                        )
                })
                .collect();
            let (operation, variables) = executor.aliased_requests.write(template, values);
            out.push((
                job(
                    first_index + out.len(),
                    operation,
                    variables,
                    template.custom_scalar_paths(),
                ),
                PendingMerge::Entities {
                    program,
                    fetch: i64::from(batch.id.0),
                    aliases: merged,
                    batch: true,
                    unalias: Some(ContextGroupPartition {
                        template,
                        groups,
                        counts,
                    }),
                },
            ));
        }
        out
    }

    /// Groups the entity targets of the alias's paths by their context values: the variables of
    /// each group, and each entity target's group in walk order (`u32::MAX` for an entity target that isn't an
    /// object). See `context::collect_context_entities`, which does this for `Value`s.
    #[allow(clippy::type_complexity)]
    fn context_groups<'exec>(
        &self,
        alias: &CompiledEntityAlias,
        context: &'exec Option<Box<FetchContext>>,
        possible_types: &PossibleTypes,
    ) -> (Vec<Vec<(&'exec str, Vec<u8>)>>, Vec<u32>) {
        let names = FetchContext::group_variables(context);
        let rewrites = FetchContext::rewrites(context).unwrap_or_default();
        // where each variable's value is read: so many objects up from the entity target, then a path
        let sources: Vec<Vec<(usize, &[FetchNodePathSegment])>> = names
            .iter()
            .map(|name| {
                rewrites
                    .iter()
                    .filter(|rewrite| rewrite.rename_key_to == *name)
                    .map(|rewrite| {
                        let up = rewrite
                            .path
                            .iter()
                            .take_while(|s| matches!(s, FetchNodePathSegment::Parent))
                            .count();
                        (up, &rewrite.path[up..])
                    })
                    .collect()
            })
            .collect();
        let mut groups: Vec<Vec<(&'exec str, Vec<u8>)>> = Vec::new();
        let mut by_values: AHashMap<Vec<Vec<u8>>, u32> = AHashMap::default();
        let mut group_of_target = Vec::new();
        let arena = &self.arena;
        let layouts = &self.plan.layouts;
        for path in &alias.paths {
            walk_with_ancestors(
                arena,
                layouts,
                possible_types,
                self.data,
                path,
                &mut Vec::new(),
                &mut |target, objects| {
                    if !matches!(target, ValueCell::Object { .. }) {
                        group_of_target.push(u32::MAX);
                        return;
                    }
                    let ancestor = |up: usize| match up {
                        0 => Some(target),
                        up => objects.get(objects.len().checked_sub(up)?).copied(),
                    };
                    let values: Vec<Vec<u8>> = sources
                        .iter()
                        .map(|sources| {
                            sources
                                .iter()
                                .find_map(|(up, path)| {
                                    let mut out = Vec::new();
                                    select_value(
                                        arena,
                                        layouts,
                                        possible_types,
                                        ancestor(*up)?,
                                        path,
                                        &mut out,
                                    )
                                    .then_some(out)
                                })
                                // null like Apollo; the subgraph checks the argument's
                                // nullability
                                .unwrap_or_else(|| b"null".to_vec())
                        })
                        .collect();
                    let group = *by_values.entry(values).or_insert_with_key(|values| {
                        groups.push(names.iter().copied().zip(values.iter().cloned()).collect());
                        groups.len() as u32 - 1
                    });
                    group_of_target.push(group);
                },
            );
        }
        (groups, group_of_target)
    }

    fn prepare<'wave, 'exec>(
        &mut self,
        executor: &'wave Executor<'exec>,
        node: &'exec PlanNode,
        index: usize,
        reuse: bool,
    ) -> Option<(Job<'wave, 'exec>, PendingMerge<'exec, 'p>)> {
        let plan = self.plan;
        let send = |fetch: &'exec FetchNode,
                    variables: Option<Vec<(&'exec str, Vec<u8>)>>,
                    affected_path: Option<ResponsePathRef<'exec>>|
         -> Job<'wave, 'exec> {
            executor
                .prepare_execution_job(PrepareExecutionJobOpts {
                    subgraph_name: &fetch.service_name,
                    variable_usages: fetch.variable_usages.as_ref(),
                    operation_name: executor
                        .operation_name_factory
                        .generate(&fetch.service_name, fetch.id),
                    operation_kind: fetch.operation_kind.as_ref(),
                    operation: &fetch.operation,
                    output_rewrites: None,
                    custom_scalar_paths: fetch.custom_scalar_paths.as_ref(),
                    raw_variable_values: variables,
                    affected_path,
                    // the body as it came: plugins' end hooks run on the cells it's read into
                    unparsed_body: true,
                })
                .map(move |job| (index, job))
                .boxed()
        };
        match node {
            PlanNode::Fetch(fetch) => {
                if !executor.runs(fetch.run_if.as_deref()) {
                    return None;
                }
                let program = plan.fetches.get(&i64::from(fetch.id.0))?;
                Some((
                    send(fetch, None, None),
                    PendingMerge::Root {
                        program,
                        fetch: i64::from(fetch.id.0),
                        merge_path: None,
                    },
                ))
            }
            PlanNode::Flatten(flatten) => {
                let PlanNode::Fetch(fetch) = flatten.node.as_ref() else {
                    return None;
                };
                if !executor.runs(fetch.run_if.as_deref()) {
                    return None;
                }
                let program = plan.fetches.get(&i64::from(fetch.id.0))?;
                let path = flatten.path.as_ref();
                if fetch.requires.is_none() {
                    return Some((
                        send(fetch, None, Some(path)),
                        PendingMerge::Root {
                            program,
                            fetch: i64::from(fetch.id.0),
                            merge_path: program.merge_path.as_deref(),
                        },
                    ));
                }
                let alias = program.aliases.first()?;
                let keys = executor
                    .schema_metadata
                    .entity_keys
                    .of_subgraph(&fetch.service_name);
                let (representations, count, targets) = self.collect(
                    alias,
                    &executor.schema_metadata.possible_types,
                    keys,
                    reuse,
                    None,
                );
                if count == 0 {
                    self.arena.give_back_targets(targets.entries);
                    return None;
                }
                Some((
                    send(
                        fetch,
                        Some(vec![("representations", representations)]),
                        Some(path),
                    ),
                    PendingMerge::Entities {
                        program,
                        fetch: i64::from(fetch.id.0),
                        aliases: smallvec::smallvec![AliasMerge {
                            program: alias,
                            name: "_entities",
                            paths: smallvec::smallvec![path],
                            targets,
                        }],
                        batch: false,
                        unalias: None,
                    },
                ))
            }
            PlanNode::BatchFetch(batch) => {
                let program = plan.fetches.get(&i64::from(batch.id.0))?;
                let keys = executor
                    .schema_metadata
                    .entity_keys
                    .of_subgraph(&batch.service_name);
                let mut variables: Vec<(&'exec str, Vec<u8>)> =
                    Vec::with_capacity(batch.entity_batch.aliases.len());
                let mut aliases: SmallVec<[AliasMerge<'exec, 'p>; 2]> = SmallVec::new();
                let mut any = false;
                for (spec, alias) in batch.entity_batch.aliases.iter().zip(&program.aliases) {
                    // an alias that's off sends `[]` and has nowhere to merge
                    let (representations, count, targets) = if executor.runs(spec.run_if.as_deref())
                    {
                        self.collect(
                            alias,
                            &executor.schema_metadata.possible_types,
                            keys,
                            reuse,
                            None,
                        )
                    } else {
                        (b"[]".to_vec(), 0, EntityTargetMap::default())
                    };
                    any |= count > 0;
                    let name = spec.representations_variable_name.as_str();
                    if !variables.iter().any(|(existing, _)| *existing == name) {
                        variables.push((name, representations));
                    }
                    aliases.push(AliasMerge {
                        program: alias,
                        name: spec.alias.as_str(),
                        paths: if targets.ends.is_empty() {
                            SmallVec::new()
                        } else {
                            spec.merge_paths.iter().collect()
                        },
                        targets,
                    });
                }
                if !any {
                    for alias in aliases {
                        self.arena.give_back_targets(alias.targets.entries);
                    }
                    return None;
                }
                let job = executor
                    .prepare_execution_job(PrepareExecutionJobOpts {
                        subgraph_name: &batch.service_name,
                        variable_usages: batch.variable_usages.as_ref(),
                        operation_name: executor
                            .operation_name_factory
                            .generate(&batch.service_name, batch.id),
                        operation_kind: batch.operation_kind.as_ref(),
                        operation: &batch.operation,
                        output_rewrites: None,
                        custom_scalar_paths: batch.custom_scalar_paths.as_ref(),
                        raw_variable_values: Some(variables),
                        affected_path: None,
                        // the body as it came: plugins' end hooks run on the cells it's read into
                        unparsed_body: true,
                    })
                    .map(move |job| (index, job))
                    .boxed();
                Some((
                    job,
                    PendingMerge::Entities {
                        program,
                        fetch: i64::from(batch.id.0),
                        aliases,
                        batch: true,
                        unalias: None,
                    },
                ))
            }
            _ => None,
        }
    }

    /// Walks the alias's paths and writes a representation for every distinct entity. Returns
    /// the representations as a JSON list, how many there are, and the entity of every entity target.
    /// With `reuse`, an entity target that matches an entity already in the response gets its fields
    /// copied from it instead, and no entity.
    /// `only`: the group of every entity target and the one to send, when the fetch has context (see
    /// [`Self::prepare_context`]); entity targets of other groups get no entity.
    fn collect(
        &mut self,
        alias: &CompiledEntityAlias,
        possible_types: &PossibleTypes,
        keys: Option<&KeysByType>,
        reuse: bool,
        only: Option<(&[u32], u32)>,
    ) -> (Vec<u8>, u32, EntityTargetMap) {
        let layouts = &self.plan.layouts;
        let arena = &mut self.arena;
        let mut found = std::mem::take(&mut arena.found);
        let mut frontier = std::mem::take(&mut arena.frontier);
        let mut seen = std::mem::take(&mut arena.seen);
        let mut ranges = std::mem::take(&mut arena.ranges);
        let mut prints = std::mem::take(&mut arena.prints);
        seen.clear();
        ranges.clear();
        prints.clear();
        let mut reps = Vec::with_capacity(256);
        reps.push(b'[');
        let mut count = 0u32;
        let hasher = ahash::RandomState::with_seeds(7, 11, 13, 17);
        let mut targets = EntityTargetMap {
            entries: arena.targets.pop().unwrap_or_default(),
            ends: SmallVec::new(),
        };
        let mut known = std::mem::take(&mut arena.known);
        known.clear();
        let mut key_field_cache = SmallVec::new();
        let reuse = alias.reuse.as_ref().filter(|_| reuse);
        if let Some(reuse) = reuse {
            // the entities already in the response, by what their representation would read
            for (index, source) in reuse.sources.iter().enumerate() {
                walk(
                    arena,
                    layouts,
                    possible_types,
                    self.data,
                    &source.path,
                    &mut found,
                    &mut frontier,
                );
                for &object in &found {
                    let ValueCell::Object { first, .. } = object else {
                        continue;
                    };
                    if !holds_representation(arena, &source.requires, first)
                        || source.copy.iter().any(|&field_index| {
                            arena.cells[(first + field_index as u32) as usize] == ValueCell::Missing
                        })
                    {
                        continue;
                    }
                    let mut print = Fingerprint {
                        arena,
                        layouts,
                        requires: &source.requires,
                        hasher: Mix::new(),
                    };
                    print.value(object, source.requires.reads_root.clone(), None);
                    known
                        .entry(print.hasher.finish())
                        .or_insert((first, index as u32));
                }
            }
        }
        let mut target_number = 0usize;
        for path in &alias.paths {
            found.clear();
            walk(
                arena,
                layouts,
                possible_types,
                self.data,
                path,
                &mut found,
                &mut frontier,
            );
            let path_targets = &mut targets.entries;
            for &target in &found {
                let nth = target_number;
                target_number += 1;
                if only.is_some_and(|(groups, group)| groups.get(nth) != Some(&group)) {
                    path_targets.push((target, NO_ENTITY));
                    continue;
                }
                if let (Some(reuse), ValueCell::Object { layout, first }) = (reuse, target) {
                    if layout == reuse.target_layout && !known.is_empty() {
                        // without the key mask: it depends on the layout, and the source's
                        // isn't the entity target's
                        let mut print = Fingerprint {
                            arena,
                            layouts,
                            requires: &alias.requires,
                            hasher: Mix::new(),
                        };
                        print.value(target, alias.requires.reads_root.clone(), None);
                        if let Some(&(from, source)) = known.get(&print.hasher.finish()) {
                            let from_fields = &reuse.sources[source as usize].copy;
                            for (&to, &from_field) in reuse.copy.iter().zip(from_fields.iter()) {
                                arena.cells[(first + to as u32) as usize] =
                                    arena.cells[(from + from_field as u32) as usize];
                            }
                            path_targets.push((target, NO_ENTITY));
                            continue;
                        }
                    }
                }
                let entity = match target {
                    ValueCell::Null | ValueCell::Missing => NO_ENTITY,
                    _ => {
                        // most entity targets repeat an entity another entity target already sent: tell them
                        // apart by what the representation would read, without writing it
                        let mut print = Fingerprint {
                            arena,
                            layouts,
                            requires: &alias.requires,
                            hasher: Mix::new(),
                        };
                        let key_fields = match (keys, target) {
                            (Some(keys), ValueCell::Object { layout, .. }) => {
                                Some(key_fields(&mut key_field_cache, layouts, keys, layout))
                            }
                            _ => None,
                        };
                        print.value(target, alias.requires.reads_root.clone(), key_fields);
                        let fingerprint = print.hasher.finish();
                        if let Some(&entity) = prints.get(&fingerprint) {
                            path_targets.push((target, entity));
                            continue;
                        }
                        let before = reps.len();
                        let first_rep = count == 0;
                        let written = RepresentationWriter {
                            arena,
                            layouts,
                            requires: &alias.requires,
                            possible_types,
                            typename_rewrite: &alias.typename,
                            buffer: &mut reps,
                        }
                        .value(
                            target,
                            alias.requires.root.clone(),
                            first_rep,
                            None,
                            false,
                            keys,
                        );
                        let entity = if !written {
                            reps.truncate(before);
                            NO_ENTITY
                        } else {
                            let start = if first_rep { before } else { before + 1 };
                            let hash = hasher.hash_one(&reps[start..]);
                            match seen.get(&hash).copied().filter(|&index| {
                                let (s, l) = ranges[index as usize];
                                reps[s as usize..(s + l) as usize] == reps[start..]
                            }) {
                                Some(index) => {
                                    reps.truncate(before);
                                    index
                                }
                                None => {
                                    seen.insert(hash, count);
                                    ranges.push((start as u32, (reps.len() - start) as u32));
                                    count += 1;
                                    count - 1
                                }
                            }
                        };
                        prints.insert(fingerprint, entity);
                        entity
                    }
                };
                path_targets.push((target, entity));
            }
            targets.ends.push(targets.entries.len() as u32);
        }
        reps.push(b']');
        arena.found = found;
        arena.frontier = frontier;
        arena.seen = seen;
        arena.ranges = ranges;
        arena.prints = prints;
        arena.known = known;
        (reps, count, targets)
    }

    fn process<'exec>(
        &mut self,
        executor: &Executor<'exec>,
        ctx: &mut ExecutionContext<'exec>,
        job: ExecutionJob<'exec>,
        merge: PendingMerge<'exec, 'p>,
    ) {
        let subgraph_name = job.subgraph_name();
        let affected_path = job.affected_path();
        let fetch_hash = job.operation().hash;
        let (response, end_hooks, operation_kind) = job.into_parts();
        self.process_response(
            executor,
            ctx,
            FetchProcessingContext {
                subgraph_name,
                affected_path,
                fetch_hash,
                operation_kind,
            },
            response,
            end_hooks,
            merge,
        );
    }

    /// Counts a subgraph's response: its bytes for cache control, its data for demand control
    fn count<'exec>(
        &self,
        executor: &Executor<'exec>,
        ctx: &mut ExecutionContext<'exec>,
        subgraph_name: &'exec str,
        fetch_hash: u64,
        bytes: Option<bytes::Bytes>,
        data: ValueCell,
    ) {
        if let Some(bytes) = bytes {
            ctx.response_storage.add_response(bytes);
        }
        if let Some(demand_control) = executor.demand_control_context.as_deref() {
            demand_control.record_subgraph_data_cost(
                &mut ctx.subgraph_response_cost_tracker,
                subgraph_name,
                fetch_hash,
                CellView {
                    arena: &self.arena,
                    layouts: &self.plan.layouts,
                    cell: data,
                },
                executor.variable_values,
            );
        }
    }

    /// [`Self::process`], for a response and the end hooks still to run on it
    fn process_response<'exec>(
        &mut self,
        executor: &Executor<'exec>,
        ctx: &mut ExecutionContext<'exec>,
        job: FetchProcessingContext<'exec>,
        response: SubgraphResponse<'exec>,
        end_hooks: Vec<OnSubgraphExecuteEndCallback<'exec>>,
        merge: PendingMerge<'exec, 'p>,
    ) {
        let FetchProcessingContext {
            subgraph_name,
            affected_path,
            fetch_hash,
            operation_kind,
        } = job;
        // with end hooks, the response's headers and bytes count only once the hooks kept it: a
        // response a hook ends with counts instead, like on the other pipeline
        let hooked = !end_hooks.is_empty();
        if !hooked {
            if let Some(ref headers) = response.headers {
                executor.apply_job_headers(ctx, subgraph_name, affected_path, headers);
            }
        }
        let program = match &merge {
            PendingMerge::Root { program, .. } | PendingMerge::Entities { program, .. } => *program,
        };

        // a response with no body is one the router made, errors and no data: nothing to read,
        // and only real subgraph bytes are counted (for cache control), like on the other
        // pipeline
        let subgraph_bytes = response.bytes.clone();
        // errors a plugin set next to its JSON body (`from_json`) come after the body's
        let mut errors = response.errors;
        let (bytes, rebuilt) = match response.bytes {
            Some(bytes) => (bytes, false),
            None => {
                debug_assert!(response.data.is_null(), "a response with data has its body");
                (bytes::Bytes::from_static(b"{\"data\":null}"), true)
            }
        };
        let status_errors = response
            .status
            .filter(|status| !status.is_success())
            .map(|status| GraphQLError::create_from_status_code(&status, subgraph_name));
        let layouts = &self.plan.layouts;
        // demand control counts the lists of a response, which a passed-through subtree hides,
        // and end hooks walk it
        let passthrough = self.passthrough && end_hooks.is_empty();
        let parsed = match &merge {
            PendingMerge::Entities {
                unalias: Some(unalias),
                ..
            } => self.unaliased(program, &bytes, passthrough, unalias),
            _ => parse_body(
                &mut self.arena,
                layouts,
                &program.shape,
                &bytes,
                passthrough,
            ),
        };
        let Some(parsed) = parsed else {
            // sonic says what's wrong with the JSON, like it does for the other pipeline, without
            // building anything; JSON that isn't a response is malformed
            let error = match sonic_rs::from_slice::<serde::de::IgnoredAny>(&bytes) {
                Err(err) => SubgraphExecutorError::ResponseDeserializationFailure(
                    err,
                    response.headers.clone(),
                ),
                Ok(_) => SubgraphExecutorError::MalformedResponse(response.headers.clone()),
            };
            let error = Err::<(), _>(error)
                .with_plan_context(LazyPlanContext {
                    subgraph_name: || Some(subgraph_name.to_string()),
                    affected_path: || affected_path.map(|p| p.to_string()),
                })
                .expect_err("an error");
            executor.handle_job_error(ctx, &error);
            return;
        };
        if !hooked {
            self.count(
                executor,
                ctx,
                subgraph_name,
                fetch_hash,
                subgraph_bytes.clone(),
                parsed.data,
            );
        }
        if !rebuilt
            && matches!(parsed.data, ValueCell::Missing | ValueCell::Null)
            && parsed.errors.is_none()
            && errors.is_none()
        {
            let error = Err::<(), _>(SubgraphExecutorError::MalformedResponse(None))
                .with_plan_context(LazyPlanContext {
                    subgraph_name: || Some(subgraph_name.to_string()),
                    affected_path: || affected_path.map(|p| p.to_string()),
                })
                .expect_err("an error");
            executor.handle_job_error(ctx, &error);
            return;
        }
        errors = match (parsed.errors, errors) {
            (Some(mut body), Some(set)) => {
                body.extend(set);
                Some(body)
            }
            (body, set) => body.or(set),
        };
        let mut data = parsed.data;
        if let (false, Some(plugin_req_state), Some(plan)) = (
            end_hooks.is_empty(),
            executor.plugin_req_state,
            self.shared.clone(),
        ) {
            let fetch = match &merge {
                PendingMerge::Root { fetch, .. } | PendingMerge::Entities { fetch, .. } => *fetch,
            };
            let subgraph_data = SubgraphData::from_cells(
                std::mem::take(&mut self.arena),
                data,
                plan,
                fetch,
                executor.schema_metadata,
                operation_kind.unwrap_or(&OperationKind::Query),
            );
            let extensions = match parsed.extensions {
                Some((start, end)) => {
                    SubgraphExtensions::Json(bytes.slice(start as usize..end as usize))
                }
                None => SubgraphExtensions::None,
            };
            let outcome = run_end_hooks(
                end_hooks,
                plugin_req_state,
                subgraph_data,
                errors.take().unwrap_or_default(),
                response.headers.clone(),
                response.status,
                extensions,
            );
            let (arena, walked, attached) = outcome.data.into_cells();
            self.arena = arena;
            data = walked;
            // a hook's own response is read instead, like a subgraph's
            if let Some(replaced) = outcome.replaced {
                return self.process_response(executor, ctx, job, replaced, Vec::new(), merge);
            }
            let mut hook_errors = outcome.errors;
            hook_errors.extend(attached);
            errors = (!hook_errors.is_empty()).then_some(hook_errors);
            if let Some(ref headers) = response.headers {
                executor.apply_job_headers(ctx, subgraph_name, affected_path, headers);
            }
            self.count(
                executor,
                ctx,
                subgraph_name,
                fetch_hash,
                subgraph_bytes,
                data,
            );
        }
        if let Some(status_error) = status_errors {
            errors.get_or_insert_with(Vec::new).push(status_error);
        }
        if let Some((start, end)) = parsed.extensions {
            // only the extensions, and only when the router passes them on
            apply_subgraph_extensions_json(
                executor.extensions_plan,
                &bytes[start as usize..end as usize],
                &mut ctx.extensions_aggregator,
            );
        }

        match merge {
            PendingMerge::Root { merge_path, .. } => {
                let source = data;
                match merge_path {
                    None => {
                        if let (
                            ValueCell::Object { layout, first },
                            ValueCell::Object { first: root, .. },
                        ) = (source, self.data)
                        {
                            self.arena.merge_object(layouts, layout, root, first);
                        }
                    }
                    Some(steps) => {
                        let mut found = std::mem::take(&mut self.arena.found);
                        let mut frontier = std::mem::take(&mut self.arena.frontier);
                        walk(
                            &self.arena,
                            layouts,
                            &executor.schema_metadata.possible_types,
                            self.data,
                            steps,
                            &mut found,
                            &mut frontier,
                        );
                        self.arena.frontier = frontier;
                        if let ValueCell::Object { layout, first } = source {
                            for target in &found {
                                if let ValueCell::Object {
                                    layout: target_layout,
                                    first: target_first,
                                } = *target
                                {
                                    if target_layout == layout {
                                        self.arena.merge_object(
                                            layouts,
                                            layout,
                                            target_first,
                                            first,
                                        );
                                    }
                                }
                            }
                        }
                        self.arena.found = found;
                    }
                }
                ctx.handle_errors(subgraph_name, affected_path, errors, None);
            }
            PendingMerge::Entities { aliases, batch, .. } => {
                let mut by_alias: SmallVec<[Option<Vec<GraphQLError>>; 4]> =
                    smallvec::smallvec![None; aliases.len()];
                let mut unmatched = Vec::new();
                if batch {
                    for mut error in errors.into_iter().flatten() {
                        let alias =
                            error
                                .path
                                .as_ref()
                                .and_then(|path| match path.segments.first() {
                                    Some(GraphQLErrorPathSegment::String(name)) => {
                                        aliases.iter().position(|alias| alias.name == name)
                                    }
                                    _ => None,
                                });
                        match alias {
                            Some(index) => {
                                if let Some(GraphQLErrorPathSegment::String(first)) = error
                                    .path
                                    .as_mut()
                                    .and_then(|path| path.segments.first_mut())
                                {
                                    *first = "_entities".to_string();
                                }
                                by_alias[index].get_or_insert_with(Vec::new).push(error);
                            }
                            None => unmatched.push(error),
                        }
                    }
                } else if let Some(first) = by_alias.first_mut() {
                    *first = errors;
                }

                for (alias, alias_errors) in aliases.iter().zip(by_alias) {
                    let entities = match data {
                        ValueCell::Object { first, .. }
                            if alias.program.field_index != NO_FIELD =>
                        {
                            match self.arena.cells
                                [(first + alias.program.field_index as u32) as usize]
                            {
                                ValueCell::List { start, len } => Some((start, len)),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    // where each entity went, for errors that point into `_entities`
                    let mut error_map: Option<HashMap<usize, Vec<GraphQLErrorPath>>> =
                        (batch && alias_errors.is_some()).then(HashMap::new);
                    if let Some((start, len)) = entities {
                        if alias_errors.is_some() {
                            let map = error_map.get_or_insert_with(HashMap::new);
                            for (path, targets) in alias.paths.iter().zip(alias.targets.paths()) {
                                let mut error_paths = Vec::with_capacity(targets.len());
                                error_walk(
                                    &self.arena,
                                    layouts,
                                    &executor.schema_metadata.possible_types,
                                    self.data,
                                    path.as_slice(),
                                    &mut GraphQLErrorPath::with_capacity(path.len() + 2),
                                    &mut error_paths,
                                );
                                for ((_, entity), error_path) in targets.iter().zip(error_paths) {
                                    if *entity != NO_ENTITY {
                                        map.entry(*entity as usize).or_default().push(error_path);
                                    }
                                }
                            }
                        }
                        {
                            for &(target, entity) in &alias.targets.entries {
                                if entity == NO_ENTITY || entity >= len {
                                    continue;
                                }
                                let item = self.arena.items[(start + entity) as usize];
                                if let (
                                    ValueCell::Object { layout, first },
                                    ValueCell::Object {
                                        layout: target_layout,
                                        first: target_first,
                                    },
                                ) = (item, target)
                                {
                                    if layout == target_layout && first != target_first {
                                        self.arena.merge_object(
                                            layouts,
                                            layout,
                                            target_first,
                                            first,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    let alias_path = if batch {
                        (alias.paths.len() == 1).then(|| alias.paths[0])
                    } else {
                        affected_path
                    };
                    ctx.handle_errors(subgraph_name, alias_path, alias_errors, error_map);
                }
                if !unmatched.is_empty() {
                    ctx.handle_errors(subgraph_name, None, Some(unmatched), None);
                }
                for alias in aliases {
                    self.arena.give_back_targets(alias.targets.entries);
                }
            }
        }
    }
}

impl Run<'_> {
    /// Reads the response of an aliased context request back as the fetch's own response:
    /// for each response key, the entities of all groups in one list, each group's at its
    /// offset, padded with null or cut to what it was sent; error paths point into that list.
    /// See `context::unalias_response`.
    fn unaliased(
        &mut self,
        program: &FetchProgram,
        bytes: &bytes::Bytes,
        passthrough: bool,
        unalias: &ContextGroupPartition<'_>,
    ) -> Option<crate::executor::indexed::parse::ParsedBody> {
        let shape = &program.shape;
        let layouts = &self.plan.layouts;
        let template = unalias.template;
        let groups = unalias.groups;
        let (nodes_start, nodes_end) = shape.objects[0].nodes;
        // the node, among `data`'s, of each response key
        let node_of_key: SmallVec<[Option<u32>; 2]> = template
            .response_keys
            .iter()
            .map(|key| {
                (nodes_start..nodes_end)
                    .position(|node| {
                        let quoted = shape.key(&shape.nodes[node as usize]);
                        &quoted[1..quoted.len() - 1] == key.as_bytes()
                    })
                    .map(|position| position as u32)
            })
            .collect();
        let body = parse_aliased_body(
            &mut self.arena,
            layouts,
            shape,
            bytes,
            passthrough,
            |alias| {
                let (key, group) = template.response_key(alias)?;
                (group < groups).then_some((node_of_key[key]?, group))
            },
        )?;
        let data = if body.no_data {
            ValueCell::Null
        } else {
            let layout = shape.objects[0].layout;
            let first = self.arena.object(layouts[layout as usize].width());
            for (key, node) in node_of_key.iter().enumerate() {
                let Some(node) = node else {
                    continue;
                };
                let field_index = shape.nodes[(nodes_start + node) as usize].field_index;
                if field_index == NO_FIELD {
                    continue;
                }
                let offsets = unalias.offsets(key);
                let total = offsets[groups];
                let start = self.arena.items.len();
                self.arena
                    .items
                    .resize(start + total as usize, ValueCell::Null);
                for &(value_field, group, value) in &body.values {
                    if value_field != field_index as u32 {
                        continue;
                    }
                    if let ValueCell::List { start: from, len } = value {
                        let take = len.min(offsets[group + 1] - offsets[group]) as usize;
                        let to = start + offsets[group] as usize;
                        self.arena
                            .items
                            .copy_within(from as usize..from as usize + take, to);
                    }
                }
                self.arena.cells[first as usize + field_index as usize] = ValueCell::List {
                    start: start as u32,
                    len: total,
                };
            }
            ValueCell::Object { layout, first }
        };
        let mut errors = body.errors;
        for error in errors.iter_mut().flatten() {
            let Some(path) = error.path.as_mut() else {
                continue;
            };
            let Some(GraphQLErrorPathSegment::String(first)) = path.segments.first() else {
                continue;
            };
            let Some((key, group)) = template
                .response_key(first)
                .filter(|(_, group)| *group < groups)
            else {
                continue;
            };
            if let Some(GraphQLErrorPathSegment::Index(index)) = path.segments.get_mut(1) {
                let offsets = unalias.offsets(key);
                if *index >= (offsets[group + 1] - offsets[group]) as usize {
                    error.path = None;
                    continue;
                }
                *index += offsets[group] as usize;
            }
            path.segments[0] = GraphQLErrorPathSegment::String(template.response_keys[key].clone());
        }
        Some(crate::executor::indexed::parse::ParsedBody {
            data,
            errors,
            extensions: body.extensions,
        })
    }
}

/// Collects the values at the end of `steps`, like `traverse_and_callback`: a list at the end
/// gives its items, a missing field or a value of the wrong kind gives nothing. It goes one
/// step at a time over all values at that depth (`frontier` is scratch space); expanding each
/// level in order keeps the document order a depth-first walk has.
fn walk(
    arena: &Arena,
    layouts: &[ObjectLayout],
    possible_types: &PossibleTypes,
    root: ValueCell,
    steps: &[PathStep],
    out: &mut Vec<ValueCell>,
    frontier: &mut Vec<ValueCell>,
) {
    out.clear();
    out.push(root);
    for step in steps {
        std::mem::swap(out, frontier);
        out.clear();
        for &value in frontier.iter() {
            match step {
                PathStep::Field(field_index) => {
                    if let ValueCell::Object { first, .. } = value {
                        if *field_index != NO_FIELD {
                            let child = arena.cells[(first + *field_index as u32) as usize];
                            if child != ValueCell::Missing {
                                out.push(child);
                            }
                        }
                    }
                }
                PathStep::List => {
                    if let ValueCell::List { start, len } = value {
                        out.extend_from_slice(arena.list_items(start, len));
                    }
                }
                PathStep::TypeCondition(condition) => type_condition(
                    arena,
                    layouts,
                    possible_types,
                    value,
                    condition.names(),
                    out,
                ),
            }
        }
    }
    // a list at the end gives its items
    if out
        .iter()
        .any(|value| matches!(value, ValueCell::List { .. }))
    {
        std::mem::swap(out, frontier);
        out.clear();
        for &value in frontier.iter() {
            match value {
                ValueCell::List { start, len } => {
                    out.extend_from_slice(arena.list_items(start, len))
                }
                value => out.push(value),
            }
        }
    }
}

/// The flatten fetch of `node` when it has `@fromContext` arguments, see
/// [`Run::prepare_context`]
fn with_context(node: &PlanNode) -> Option<(&FlattenNode, &FetchNode)> {
    let PlanNode::Flatten(flatten) = node else {
        return None;
    };
    let PlanNode::Fetch(fetch) = flatten.node.as_ref() else {
        return None;
    };
    (fetch.requires.is_some()
        && (fetch.context.is_some() || fetch.operation.context_alias_template().is_some()))
    .then_some((flatten, fetch))
}

/// Whether the batch's aliases have `@fromContext` arguments, see
/// [`Run::prepare_batch_context`]
fn batch_with_context(batch: &BatchFetchNode) -> bool {
    batch.operation.context_alias_template().is_some()
        || batch
            .entity_batch
            .aliases
            .iter()
            .any(|alias| alias.context.is_some())
}

/// [`walk`] one value at a time, with the objects a field was read from on the way (the
/// entity target's ancestors, the nearest last), like `traverse_and_callback`.
fn walk_with_ancestors(
    arena: &Arena,
    layouts: &[ObjectLayout],
    possible_types: &PossibleTypes,
    value: ValueCell,
    steps: &[PathStep],
    objects: &mut Vec<ValueCell>,
    found: &mut impl FnMut(ValueCell, &[ValueCell]),
) {
    let Some((step, rest)) = steps.split_first() else {
        match value {
            ValueCell::List { start, len } => {
                for &item in arena.list_items(start, len) {
                    found(item, objects);
                }
            }
            value => found(value, objects),
        }
        return;
    };
    match (step, value) {
        (PathStep::Field(field_index), ValueCell::Object { first, .. })
            if *field_index != NO_FIELD =>
        {
            let child = arena.cells[(first + *field_index as u32) as usize];
            if child != ValueCell::Missing {
                objects.push(value);
                walk_with_ancestors(arena, layouts, possible_types, child, rest, objects, found);
                objects.pop();
            }
        }
        (PathStep::List, ValueCell::List { start, len }) => {
            for &item in arena.list_items(start, len) {
                walk_with_ancestors(arena, layouts, possible_types, item, rest, objects, found);
            }
        }
        (PathStep::TypeCondition(condition), ValueCell::Object { layout, first }) => {
            if satisfies(
                arena,
                layouts,
                possible_types,
                layout,
                first,
                condition.names(),
            ) {
                walk_with_ancestors(arena, layouts, possible_types, value, rest, objects, found);
            }
        }
        (PathStep::TypeCondition(_), ValueCell::List { start, len }) => {
            for &item in arena.list_items(start, len) {
                walk_with_ancestors(arena, layouts, possible_types, item, steps, objects, found);
            }
        }
        _ => {}
    }
}

/// Writes the JSON of the value at `path` from `value`, for a context variable. `false` when
/// there's none (a key missing, a type that doesn't match); then `out` is left as it was. See
/// `context::select_value`: a list gives a list, with null for an item that has none.
fn select_value(
    arena: &Arena,
    layouts: &[ObjectLayout],
    possible_types: &PossibleTypes,
    value: ValueCell,
    path: &[FetchNodePathSegment],
    out: &mut Vec<u8>,
) -> bool {
    if path.is_empty() || value == ValueCell::Null {
        arena.write_whole(layouts, value, out);
        return true;
    }
    match value {
        ValueCell::List { start, len } => {
            out.push(b'[');
            for (i, &item) in arena.list_items(start, len).iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                if !select_value(arena, layouts, possible_types, item, path, out) {
                    out.extend_from_slice(b"null");
                }
            }
            out.push(b']');
            true
        }
        ValueCell::Object { layout, first } => match &path[0] {
            FetchNodePathSegment::Key(key) => {
                let field_index = layouts[layout as usize].field_index(key);
                if field_index == NO_FIELD {
                    return false;
                }
                match arena.cells[(first + field_index as u32) as usize] {
                    ValueCell::Missing => false,
                    child => select_value(arena, layouts, possible_types, child, &path[1..], out),
                }
            }
            FetchNodePathSegment::TypenameEquals(names) => {
                let typename = layouts[layout as usize].typename;
                let name = (typename != NO_FIELD)
                    .then(|| arena.plain_str(arena.cells[(first + typename as u32) as usize]))
                    .flatten();
                name.is_some_and(|name| {
                    names.iter().any(|condition| {
                        possible_types.entity_satisfies_type_condition(name, condition)
                    })
                }) && select_value(arena, layouts, possible_types, value, &path[1..], out)
            }
            FetchNodePathSegment::Parent => false,
        },
        _ => false,
    }
}

/// An object passes when it meets the condition; a list is checked item by item.
fn type_condition(
    arena: &Arena,
    layouts: &[ObjectLayout],
    possible_types: &PossibleTypes,
    value: ValueCell,
    names: &[Box<str>],
    out: &mut Vec<ValueCell>,
) {
    match value {
        ValueCell::Object { layout, first } => {
            if satisfies(arena, layouts, possible_types, layout, first, names) {
                out.push(value);
            }
        }
        ValueCell::List { start, len } => {
            for i in 0..len {
                let item = arena.items[(start + i) as usize];
                type_condition(arena, layouts, possible_types, item, names, out);
            }
        }
        _ => {}
    }
}

/// The error path of every entity target `walk` finds, in the same order. Only run for a response
/// with errors.
fn error_walk(
    arena: &Arena,
    layouts: &[ObjectLayout],
    possible_types: &PossibleTypes,
    value: ValueCell,
    path: &[PathSegment],
    error_path: &mut GraphQLErrorPath,
    out: &mut Vec<GraphQLErrorPath>,
) {
    let Some((step, rest)) = path.split_first() else {
        match value {
            ValueCell::List { len, .. } => {
                for i in 0..len {
                    error_path.push_index(i as usize);
                    out.push(error_path.clone());
                    error_path.pop();
                }
            }
            _ => out.push(error_path.clone()),
        }
        return;
    };
    match step {
        PathSegment::Field(key) => {
            if let ValueCell::Object { layout, first } = value {
                let field_index = layouts[layout as usize].field_index(key);
                if field_index != NO_FIELD {
                    let child = arena.cells[(first + field_index as u32) as usize];
                    if child != ValueCell::Missing {
                        error_path.push_field(key);
                        error_walk(arena, layouts, possible_types, child, rest, error_path, out);
                        error_path.pop();
                    }
                }
            }
        }
        PathSegment::List => {
            if let ValueCell::List { start, len } = value {
                for i in 0..len {
                    error_path.push_index(i as usize);
                    let item = arena.items[(start + i) as usize];
                    error_walk(arena, layouts, possible_types, item, rest, error_path, out);
                    error_path.pop();
                }
            }
        }
        PathSegment::TypeCondition(condition) => match value {
            ValueCell::Object { layout, first } => {
                if satisfies(
                    arena,
                    layouts,
                    possible_types,
                    layout,
                    first,
                    condition.names(),
                ) {
                    error_walk(arena, layouts, possible_types, value, rest, error_path, out);
                }
            }
            ValueCell::List { start, len } => {
                for i in 0..len {
                    error_path.push_index(i as usize);
                    let item = arena.items[(start + i) as usize];
                    error_walk(arena, layouts, possible_types, item, path, error_path, out);
                    error_path.pop();
                }
            }
            _ => {}
        },
    }
}

/// Whether an object's `__typename` meets one of `names`. One without `__typename` does.
fn satisfies(
    arena: &Arena,
    layouts: &[ObjectLayout],
    possible_types: &PossibleTypes,
    layout: u32,
    first: u32,
    names: &[Box<str>],
) -> bool {
    let field_index = layouts[layout as usize].typename;
    let typename = (field_index != NO_FIELD)
        .then(|| arena.string(arena.cells[(first + field_index as u32) as usize]))
        .flatten();
    typename.is_none_or(|typename| {
        names
            .iter()
            .any(|name| possible_types.entity_satisfies_type_condition(&typename, name))
    })
}

/// What the selections that apply to an object asked for, see `projection::request`.
#[derive(Default)]
struct AppliedSelections {
    typename: bool,
    missing_field: bool,
}

/// Writes representations from cells. A port of `projection::request::project_requires`: the
/// same rules, read from cells.
struct RepresentationWriter<'r> {
    arena: &'r Arena,
    layouts: &'r [ObjectLayout],
    requires: &'r Requires,
    possible_types: &'r PossibleTypes,
    /// The planner's input rewrite of the entity target's `__typename`, see [`TypenameRewrite`]
    typename_rewrite: &'r [TypenameRewrite],
    buffer: &'r mut Vec<u8>,
}

impl<'r> RepresentationWriter<'r> {
    fn key(&mut self, first: bool, response_key: Option<&str>) {
        if !first {
            self.buffer.push(b',');
        }
        if let Some(key) = response_key {
            self.buffer.push(b'"');
            self.buffer.extend_from_slice(key.as_bytes());
            self.buffer.extend_from_slice(b"\":");
        }
    }

    fn typename_field(&mut self, type_name: &str) {
        self.buffer.extend_from_slice(TYPENAME_JSON_FIELD);
        crate::executor::json_writer::write_and_escape_string(self.buffer, type_name);
    }

    fn typename_of(&self, layout: u32, first: u32) -> Option<&'r str> {
        let arena: &'r Arena = self.arena;
        let field_index = self.layouts[layout as usize].typename;
        if field_index == NO_FIELD {
            return None;
        }
        arena.plain_str(arena.cells[(first + field_index as u32) as usize])
    }

    #[allow(clippy::too_many_arguments)]
    fn value(
        &mut self,
        value: ValueCell,
        selections: std::ops::Range<u32>,
        first: bool,
        response_key: Option<&str>,
        nested: bool,
        keys: Option<&KeysByType>,
    ) -> bool {
        match value {
            ValueCell::Missing | ValueCell::Null => return false,
            ValueCell::True | ValueCell::False | ValueCell::RawJson(_) => {
                self.key(first, response_key);
                self.arena.write_whole(self.layouts, value, self.buffer);
            }
            ValueCell::List { start, len } => {
                self.key(first, response_key);
                self.buffer.push(b'[');
                let mut first = true;
                for i in 0..len {
                    let item = self.arena.items[(start + i) as usize];
                    if self.value(item, selections.clone(), first, None, nested, keys) {
                        first = false;
                    } else if nested {
                        if !first {
                            self.buffer.push(b',');
                        }
                        self.buffer.extend_from_slice(b"null");
                        first = false;
                    }
                }
                self.buffer.push(b']');
            }
            ValueCell::Object {
                layout,
                first: object,
            } => {
                if selections.is_empty() {
                    self.key(first, response_key);
                    self.arena.write_whole(self.layouts, value, self.buffer);
                    return true;
                }
                let width = self.layouts[layout as usize].width() as u32;
                if (object..object + width)
                    .all(|i| self.arena.cells[i as usize] == ValueCell::Missing)
                {
                    return false;
                }
                let parent_first = first;
                let mut first = true;
                // the planner doesn't ask for `__typename` where the field's type is an object
                // type, the object is then of the one type its selection has a fragment for
                let mut type_name = self
                    .typename_of(layout, object)
                    .or_else(|| self.only_fragment_type(selections.clone()));
                // the entity target is sent as another type (an `@interfaceObject`'s interface), like the
                // other pipeline's input rewrites: when it has a `__typename` that matches
                for rewrite in self.typename_rewrite.iter().filter(|_| !nested) {
                    if type_name.is_some_and(|name| {
                        rewrite.types.iter().any(|condition| {
                            self.possible_types
                                .entity_satisfies_type_condition(name, condition)
                        })
                    }) {
                        type_name = Some(&rewrite.to);
                    }
                }
                let type_keys =
                    keys.and_then(|keys| type_name.and_then(|type_name| keys.get(type_name)));
                let start = self.buffer.len();
                let applied = self.map(
                    selections,
                    object,
                    type_name,
                    &mut first,
                    response_key,
                    parent_first,
                    type_keys.is_some(),
                );
                if let Some(type_keys) = type_keys {
                    let keys = &self.layouts[layout as usize];
                    let complete = type_keys.iter().any(|fields| {
                        fields.iter().all(|field| {
                            let field_index = keys.field_index(field);
                            field_index != NO_FIELD
                                && self.arena.cells[(object + field_index as u32) as usize]
                                    != ValueCell::Missing
                        })
                    });
                    if !complete {
                        self.buffer.truncate(start);
                        return false;
                    }
                }
                // `__typename` alone only finds an entity when the subgraph can find it by type:
                // its keys aren't known, or one of them is empty. Otherwise an entity of none of
                // the selection's types is left out, like `project_requires` does
                let typename_finds_it =
                    type_keys.is_none_or(|type_keys| type_keys.iter().any(|key| key.is_empty()));
                if first
                    && !applied.missing_field
                    && (nested || (applied.typename && typename_finds_it))
                {
                    if let Some(type_name) = type_name {
                        self.key(parent_first, response_key);
                        self.buffer.push(b'{');
                        self.typename_field(type_name);
                        first = false;
                    }
                }
                if first {
                    return false;
                }
                self.buffer.push(b'}');
            }
        }
        true
    }

    /// The type condition of the selection's only inline fragment
    fn only_fragment_type(&self, selections: std::ops::Range<u32>) -> Option<&'r str> {
        let requires = self.requires;
        let mut fragments = requires.nodes[selections.start as usize..selections.end as usize]
            .iter()
            .filter_map(|node| match node {
                RequiresNode::InlineFragment { type_condition, .. } => Some(&**type_condition),
                _ => None,
            });
        let only = fragments.next()?;
        fragments.next().is_none().then_some(only)
    }

    #[allow(clippy::too_many_arguments)]
    fn map(
        &mut self,
        selections: std::ops::Range<u32>,
        object: u32,
        type_name: Option<&'r str>,
        first: &mut bool,
        parent_key: Option<&str>,
        parent_first: bool,
        keys_known: bool,
    ) -> AppliedSelections {
        let mut applied = AppliedSelections::default();
        let requires = self.requires;
        for node in &requires.nodes[selections.start as usize..selections.end as usize] {
            match node {
                RequiresNode::Field {
                    response_key,
                    by_name,
                    by_alias,
                    children,
                    ..
                } => {
                    if &**response_key == "__typename" {
                        applied.typename = true;
                        continue;
                    }
                    let read = |field_index: u16| {
                        (field_index != NO_FIELD)
                            .then(|| self.arena.cells[(object + field_index as u32) as usize])
                            .filter(|value| *value != ValueCell::Missing)
                    };
                    let original = match read(*by_name).or_else(|| read(*by_alias)) {
                        Some(value) => value,
                        None if keys_known => ValueCell::Null,
                        None => {
                            applied.missing_field = true;
                            continue;
                        }
                    };
                    let mut object_start = None;
                    if *first {
                        object_start = Some(self.buffer.len());
                        self.key(parent_first, parent_key);
                        self.buffer.push(b'{');
                        if let Some(type_name) = type_name {
                            self.typename_field(type_name);
                            *first = false;
                        }
                    }
                    if original == ValueCell::Null {
                        self.key(*first, Some(response_key));
                        self.buffer.extend_from_slice(b"null");
                        *first = false;
                        continue;
                    }
                    if self.value(
                        original,
                        children.clone(),
                        *first,
                        Some(response_key),
                        true,
                        None,
                    ) {
                        *first = false;
                    } else if *first {
                        if let Some(offset) = object_start {
                            self.buffer.truncate(offset);
                        }
                    }
                }
                RequiresNode::InlineFragment {
                    type_condition,
                    children,
                } => {
                    let name = type_name.unwrap_or(type_condition);
                    if self
                        .possible_types
                        .entity_satisfies_type_condition(name, type_condition)
                        || self
                            .possible_types
                            .entity_satisfies_type_condition(type_condition, name)
                    {
                        let fragment = self.map(
                            children.clone(),
                            object,
                            type_name,
                            first,
                            parent_key,
                            parent_first,
                            keys_known,
                        );
                        applied.typename |= fragment.typename;
                        applied.missing_field |= fragment.missing_field;
                    }
                }
            }
        }
        applied
    }
}

/// Whether every field a representation reads at the top is in the object and not null. One
/// with a missing or null field can't be told apart from another one like it, so nothing is
/// copied from it.
fn holds_representation(arena: &Arena, requires: &Requires, first: u32) -> bool {
    requires.reads[requires.reads_root.start as usize..requires.reads_root.end as usize]
        .iter()
        .all(|read| {
            let get = |field_index: u16| {
                (field_index != NO_FIELD)
                    .then(|| arena.cells[(first + field_index as u32) as usize])
                    .filter(|value| *value != ValueCell::Missing)
            };
            matches!(get(read.by_name).or_else(|| get(read.by_alias)), Some(value) if value != ValueCell::Null)
        })
}

/// The field indexes in `layout` of every key field of every type in `keys`, sorted. An entity target's
/// complete-key check reads the presence of some of these, depending on its type.
fn key_fields<'c>(
    cache: &'c mut SmallVec<[(u32, Vec<u16>); 2]>,
    layouts: &[ObjectLayout],
    keys: &KeysByType,
    layout: u32,
) -> &'c [u16] {
    let index = match cache.iter().position(|(cached, _)| *cached == layout) {
        Some(index) => index,
        None => {
            let layout_keys = &layouts[layout as usize];
            let mut fields: Vec<u16> = keys
                .values()
                .flatten()
                .flatten()
                .map(|field| layout_keys.field_index(field))
                // a key field the layout has no field index for is never there
                .filter(|field_index| *field_index != NO_FIELD)
                .collect();
            fields.sort_unstable();
            fields.dedup();
            cache.push((layout, fields));
            cache.len() - 1
        }
    };
    &cache[index].1
}

/// Hashes everything [`RepresentationWriter`] reads to write an entity target: its `__typename`, which key
/// fields it has, and the values of the selected fields, recursively. The writer is a function
/// of these, so two entity targets with the same fingerprint get the same representation (64-bit hash,
/// the same trust `Value::to_hash` gets today).
struct Fingerprint<'r> {
    arena: &'r Arena,
    layouts: &'r [ObjectLayout],
    requires: &'r Requires,
    hasher: Mix,
}

impl<'r> Fingerprint<'r> {
    /// `reads` are the fields to hash when `value` is an object, see `Requires::reads`
    /// `key_fields`: the entity target's field indexes of every key field of the subgraph, see [`key_fields`]
    fn value(&mut self, value: ValueCell, reads: std::ops::Range<u32>, key_fields: Option<&[u16]>) {
        match value {
            ValueCell::Missing => self.hasher.word(0),
            ValueCell::Null => self.hasher.word(1),
            ValueCell::True => self.hasher.word(2),
            ValueCell::False => self.hasher.word(3),
            ValueCell::RawJson(span) => self.hasher.bytes(4, self.arena.json(span)),
            ValueCell::List { start, len } => {
                self.hasher.word(5 | (len as u64) << 8);
                for i in 0..len {
                    let item = self.arena.items[(start + i) as usize];
                    self.value(item, reads.clone(), key_fields);
                }
            }
            ValueCell::Object { layout, first } => {
                let width = self.layouts[layout as usize].width() as u32;
                if reads.is_empty() {
                    // written whole: every cell counts
                    self.hasher.word(6);
                    for i in first..first + width {
                        self.value(self.arena.cells[i as usize], 0..0, None);
                    }
                    return;
                }
                // the typename as written: equal bytes mean an equal name, so the same
                // fragments apply; different bytes only make the fingerprint differ, which is
                // always safe
                let typename = self.layouts[layout as usize].typename;
                match (typename != NO_FIELD)
                    .then(|| self.arena.cells[(first + typename as u32) as usize])
                {
                    Some(ValueCell::RawJson(span)) => self.hasher.bytes(7, self.arena.json(span)),
                    _ => self.hasher.word(8),
                }
                // what else the representation looks at: whether the object has anything at
                // all, and which key fields it has (the complete-key check)
                if let Some(key_fields) = key_fields {
                    let block = &self.arena.cells[first as usize..(first + width) as usize];
                    let mut mask = block.iter().any(|cell| *cell != ValueCell::Missing) as u64;
                    let mut bit = 1;
                    for &field_index in key_fields {
                        if bit == 64 {
                            self.hasher.word(mask);
                            (mask, bit) = (0, 0);
                        }
                        mask |= ((block[field_index as usize] != ValueCell::Missing) as u64) << bit;
                        bit += 1;
                    }
                    self.hasher.word(mask);
                }
                let requires = self.requires;
                for read in &requires.reads[reads.start as usize..reads.end as usize] {
                    let get = |field_index: u16| {
                        (field_index != NO_FIELD)
                            .then(|| self.arena.cells[(first + field_index as u32) as usize])
                            .filter(|value| *value != ValueCell::Missing)
                    };
                    match get(read.by_name).or_else(|| get(read.by_alias)) {
                        Some(value) => self.value(value, read.children.clone(), None),
                        // not a value: `value` never hashes 9
                        None => self.hasher.word(9),
                    }
                }
            }
        }
    }
}

/// A small word-at-a-time hash for fingerprints: a folded 128-bit multiply per 8 bytes, like
/// ahash's fallback, without its per-call bookkeeping. Seeded once per process.
struct Mix(u64);

const MIX: u64 = 0x9E37_79B9_7F4A_7C15;

static MIX_SEED: std::sync::LazyLock<u64> =
    std::sync::LazyLock::new(|| ahash::RandomState::new().hash_one(0u64) | 1);

impl Mix {
    fn new() -> Self {
        Self(*MIX_SEED)
    }

    #[inline(always)]
    fn word(&mut self, word: u64) {
        let product = ((self.0 ^ word) as u128).wrapping_mul(MIX as u128);
        self.0 = (product as u64) ^ ((product >> 64) as u64);
    }

    /// A tag and the length in one word, then the bytes 8 at a time. The last few bytes are
    /// read with overlapping loads instead of a copy (with the length known, they still cover
    /// every byte exactly).
    #[inline(always)]
    fn bytes(&mut self, tag: u64, bytes: &[u8]) {
        let len = bytes.len();
        self.word(tag | (len as u64) << 8);
        let load8 = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
        let load4 =
            |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes")) as u64;
        if len >= 8 {
            let mut at = 0;
            while at + 8 <= len {
                self.word(load8(at));
                at += 8;
            }
            if at < len {
                self.word(load8(len - 8));
            }
        } else if len >= 4 {
            self.word(load4(0) | load4(len - 4) << 32);
        } else if len > 0 {
            self.word(
                bytes[0] as u64 | (bytes[len / 2] as u64) << 8 | (bytes[len - 1] as u64) << 16,
            );
        }
    }

    fn finish(&self) -> u64 {
        let product = (self.0 as u128).wrapping_mul(0xA076_1D64_78BD_642F_u128);
        (product as u64) ^ ((product >> 64) as u64)
    }
}
