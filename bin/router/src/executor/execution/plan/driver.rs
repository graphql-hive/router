//! Running a program over the transport: sending requests, taking answers, headers and costs.

use super::*;

/// The run can't go on: requests wait on ones that never finish. A program bug, never a
/// subgraph's: logged with the requests, and the response says something's missing rather
/// than passing for whole.
pub(crate) fn stuck(run: &mut OperationRun) {
    let requests = run.unfinished_requests();
    error!(
        target: targets::GRAPHQL_EXECUTION,
        ?requests,
        "subgraph requests left that never become ready"
    );
    let error = GraphQLError::from_message_and_code(
        "Internal error: some subgraph requests never ran",
        "INTERNAL_SERVER_ERROR",
    );
    run.error(&error_json(error, None));
}

/// Hands the run to `@defer`'s `progress`: what came in since the last call, `last` the request
/// answered last (taken on the first poll). True ends the run.
async fn report<'p>(
    progress: &mut Progress<'_, 'p>,
    run: &mut OperationRun<'p, 'p>,
    last: &mut Option<u32>,
    extensions: &[(Bytes, u32, u32)],
    response_headers: &mut ResponseHeaderAggregator,
    subgraph_cost: u64,
) -> bool {
    std::future::poll_fn(|_| {
        progress(
            &mut *run,
            last.take(),
            extensions,
            &mut *response_headers,
            subgraph_cost,
        )
    })
    .await
}

/// What a run of `run_query_plan` does besides sending the requests, by caller: none of it
/// is needed, so callers name only what they use
#[derive(Default)]
pub(crate) struct RunOptions<'a, 'g, 'p> {
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    /// The plan for `extensions.queryPlan`, as JSON
    pub query_plan: Option<&'a [u8]>,
    /// Members of `extensions` every subgraph request gets (forwarded JWT claims), as JSON
    pub request_extensions: Option<&'a [u8]>,
    pub plugin_req_state: Option<&'a PluginRequestState<'a>>,
    /// With the coerced variables, to price input objects
    pub demand_control: Option<(&'a DemandControlExecutionContext, &'a CoercedVariables)>,
    /// A subscription's event: the answer of its own request, which isn't sent
    pub event: Option<&'a SubgraphResponse<'a>>,
    /// `@defer`: pending hands a payload to the stream. Ready(true) ends the run.
    pub progress: Option<&'a mut Progress<'g, 'p>>,
    /// Merge identical in-flight subgraph requests (queries, unless a plugin said otherwise)
    pub dedupe: bool,
    /// The response has errors from before the run (start hooks, authorization)
    pub errors_before: bool,
    /// The root fields the router answers itself, see `OperationRun::answer_root`
    pub local: Option<Bytes>,
    /// The fields authorization or a plugin nulls: a mutation stops when they null `data`
    pub rejected: Option<&'a crate::pipeline::trie::Trie<'a>>,
}

/// Runs the plan: sends the subgraph requests and merges what they answer
pub(crate) async fn run_query_plan<'p>(
    program: &'p ExecutionProgram,
    planner: &'p PlannerSchemas<'_>,
    variables: &'p CoercedVariables,
    supergraph: &SelectedSupergraph,
    shared_state: &RouterSharedState,
    client_request: &ClientRequestDetails<'_>,
    options: RunOptions<'_, '_, 'p>,
) -> Result<Executed<'p, 'p>, PipelineError> {
    let RunOptions {
        connection_fingerprint,
        query_plan,
        request_extensions,
        plugin_req_state,
        demand_control,
        mut event,
        mut progress,
        dedupe,
        errors_before,
        local,
        rejected,
    } = options;
    // a plugin can turn dedupe off, never on for a mutation: two of them are two side effects
    let dedupe = dedupe && !program.kind.is_mutation();
    let executors = &supergraph.runtime.subgraph_executor_map;
    let headers_plan = &supergraph.runtime.headers_plan;
    // errors are masked after the telemetry recorded them, and after the plugins' hooks saw
    // them: by the caller, the run keeps them as found
    let mut run = OperationRun::with_variables(program, planner.schema(), variables);
    run.buffers.errors_before = errors_before;
    if let Some(local) = local {
        run.answer_root(local);
    }
    let mut outgoing = Vec::new();
    // the fetches racing each other, made on the first round with more than one
    let mut inflight = None;
    let mut response_headers = ResponseHeaderAggregator::default();
    let extensions_plan = &*shared_state.extensions_plan;
    // bodies with `extensions`, read once everything is in
    let mut extensions: Vec<(Bytes, u32, u32)> = Vec::new();
    let mut with_headers = 0usize;
    let mut subgraph_cost = 0u64;
    // a request was answered without a fetch (the event, a failed header rule): what depends
    // on it may be ready, so look again before waiting on a fetch
    let mut answered = false;
    // the request answered last, for `progress`
    let mut last = None;
    let mut stop = false;
    loop {
        run.prepare_ready_requests_with(&mut outgoing, rejected);
        // A lone fetch with nothing else in flight is awaited directly, on the caller's waker,
        // rather than through `inflight`
        let lone = outgoing.len() == 1 && inflight.as_ref().is_none_or(FuturesUnordered::is_empty);
        let mut single = None;
        for PreparedRequest {
            ticket: request,
            mut body,
        } in outgoing.drain(..)
        {
            let index = run.request_of(request);
            if program.is_subscription(index) {
                if let Some(event) = event.take() {
                    answer_with_event(&mut run, request, event);
                    answered = true;
                    continue;
                }
            }
            if let Some(members) = request_extensions {
                with_extensions(&mut body, members);
            }
            let plan = &program.requests[index as usize];
            let sg = &*plan.sg_name;
            let affected = plan.affected_path.as_deref();
            let span = subgraph_span(sg, &body);
            let mut headers = HeaderMap::new();
            let modified =
                modify_subgraph_request_headers(headers_plan, sg, client_request, &mut headers)
                    .with_plan_context(LazyPlanContext {
                        subgraph_name: || Some(sg.to_string()),
                        affected_path: || affected.map(str::to_string),
                    });
            // a header rule that fails fails this request only, like a subgraph that's down
            if let Err(err) = modified {
                log_failure(&err);
                // what came in before goes out with its own request, this error with this one
                // (`@defer` sends each request's errors in its part)
                if let Some(progress) = progress.as_deref_mut().filter(|_| last.is_some()) {
                    stop |= report(
                        progress,
                        &mut run,
                        &mut last,
                        &extensions,
                        &mut response_headers,
                        subgraph_cost,
                    )
                    .await;
                }
                run.fail_with(request, &error_json(GraphQLError::from(&err), None));
                last = Some(index);
                answered = true;
                continue;
            }
            let execution_request = SubgraphExecutionRequest {
                query: "",
                document_name_write_pos: 0,
                dedupe,
                operation_name: None,
                variables: None,
                headers,
                raw_variable_values: None,
                extensions: None,
                // only a plugin's hook reads the answer before the run does
                custom_scalar_paths: plugin_req_state.and_then(|_| {
                    program.scalar_paths(index, &supergraph.snapshot.schemas().supergraph_state)
                }),
                connection_fingerprint,
                query_hash: None,
                is_query: !program.sends_mutation(index),
                body: Some(body),
                unparsed_body: true,
            };
            let fetch = async move {
                let response = executors
                    .execute(
                        sg,
                        execution_request,
                        client_request,
                        plugin_req_state,
                        demand_control.map(|(dc, _)| dc),
                    )
                    .instrument(span.span.clone())
                    .await;
                (request, sg, response, span)
            };
            if lone {
                single = Some(fetch);
            } else {
                inflight
                    .get_or_insert_with(FuturesUnordered::new)
                    .push(fetch);
            }
        }
        if stop {
            break;
        }
        if let Some(progress) = progress.as_deref_mut() {
            if report(
                progress,
                &mut run,
                &mut last,
                &extensions,
                &mut response_headers,
                subgraph_cost,
            )
            .await
            {
                break;
            }
        }
        if run.is_done() {
            break;
        }
        if std::mem::take(&mut answered) {
            continue;
        }
        let completed = match (single, &mut inflight) {
            (Some(fetch), _) => Some(fetch.await),
            (None, Some(queue)) => queue.next().await,
            (None, None) => None,
        };
        let Some((request, sg, response, span)) = completed else {
            // not done, yet nothing in flight and nothing ready: what's left never runs
            stuck(&mut run);
            break;
        };
        // `request` is a ticket: a request sent in parts has one per part
        let index = run.request_of(request);
        last = Some(index);
        let plan = &program.requests[index as usize];
        let affected = plan.affected_path.as_deref();
        let context = || LazyPlanContext {
            subgraph_name: || Some(sg.to_string()),
            affected_path: || affected.map(str::to_string),
        };
        // the subgraph's response headers, by the header rules, failed or not
        let mut apply_headers = |headers: &http::HeaderMap, run: &mut OperationRun| {
            let applied = apply_subgraph_response_headers(
                headers_plan,
                sg,
                headers,
                client_request,
                &mut response_headers,
            )
            .with_plan_context(context());
            if let Err(err) = applied {
                log_failure(&err);
                run.error(&error_json(GraphQLError::from(&err), None));
            }
        };
        let response = match response.with_plan_context(context()) {
            Ok(response) => response,
            Err(err) => {
                if let Some(headers) = err.subgraph_response_headers() {
                    apply_headers(headers, &mut run);
                }
                log_failure(&err);
                let error = record_span_error(&span, &err);
                run.fail_with(request, &error_json(error, None));
                continue;
            }
        };
        // only a response with headers could have sent `cache-control`: a plugin's answer
        // without any doesn't take `public` away from the subgraphs that sent it
        if let Some(headers) = &response.headers {
            apply_headers(headers, &mut run);
            with_headers += 1;
        }
        let bytes = response.bytes.unwrap_or_default();
        match run.complete_ref(request, &bytes) {
            Completion::Invalid => {
                // the usual reader names what's wrong with the body
                let err = SubgraphResponse::deserialize_from_bytes(bytes, None)
                    .err()
                    .unwrap_or(SubgraphExecutorError::MalformedResponse(None));
                let err = Err::<(), _>(err).with_plan_context(context()).unwrap_err();
                log_failure(&err);
                let error = record_span_error(&span, &err);
                run.error(&error_json(error, None));
                // the usual pipeline stops at the body, the status isn't reported too
                continue;
            }
            // the run has the error already; like an invalid body, nothing more to report
            Completion::TooLarge => continue,
            Completion::Done {
                errors,
                extensions: found_extensions,
            } => {
                if let Some((dc, variables)) = demand_control {
                    subgraph_cost = subgraph_cost.saturating_add(response_cost(
                        dc,
                        index as usize,
                        &bytes,
                        variables,
                    ));
                }
                if let Some((a, b)) =
                    found_extensions.filter(|_| extensions_plan.propagate.is_some())
                {
                    extensions.push((bytes.clone(), a, b));
                }
                if let Some((a, b)) = errors {
                    subgraph_errors(
                        &mut run,
                        &span,
                        &bytes[a as usize..b as usize],
                        sg,
                        index,
                        affected,
                        matches!(plan.kind, RequestKind::Entities(_)).then_some(request),
                        progress.is_none(),
                        matches!(plan.kind, RequestKind::Query(_)),
                    );
                }
            }
        }
        if let Some(status) = response.status.filter(|s| !s.is_success()) {
            run.request_failed(index);
            let mut error = GraphQLError::create_from_status_code(&status, sg);
            if let Some(path) = affected {
                error = error.add_affected_path(path);
            }
            run.error(&error_json(error, None));
        }
    }
    let mut extensions = merged_extensions(extensions_plan, &extensions);
    if let Some(plan) = query_plan {
        with_query_plan(&mut extensions, plan);
    }
    run.ensure_root();
    Ok(Executed {
        run,
        extensions,
        response_headers,
        with_headers,
        finalized: false,
        subgraph_cost,
    })
}

/// The actual cost: what the subgraphs' responses cost (`subgraph_cost`), or the shape of what
/// the run writes
pub(super) fn actual_cost(
    run: &OperationRun<'_, '_>,
    subgraph_cost: u64,
    demand_control: &DemandControlExecutionContext,
    variables: &CoercedVariables,
    rejected: Option<&crate::pipeline::trie::Trie<'_>>,
) -> u64 {
    let CompiledActualCostPlan::ByResponseShape(plan) = demand_control.actual.cost_plan.as_ref()
    else {
        return subgraph_cost;
    };
    let mut body = b"{\"data\":".to_vec();
    crate::executor::projection::response::typed_data(run, rejected, &mut body);
    body.push(b'}');
    let Ok(response) = SubgraphResponse::deserialize_from_bytes(body.into(), None) else {
        return 0;
    };
    estimate_actual_response_shape_cost_with_compiled_plan(
        plan,
        &response.data,
        variables,
        &demand_control.actual.supergraph.schemas().supergraph_state,
    )
}

/// A `progress` callback for one run's lifetime. Written as a closure's own parameter type,
/// `Run<'_, '_>` would take any lifetime, and the plugins it hands the run to need this one.
pub(super) fn one_run<'p, F>(f: F) -> F
where
    F: FnMut(
        &mut OperationRun<'p, 'p>,
        Option<u32>,
        &[(Bytes, u32, u32)],
        &mut ResponseHeaderAggregator,
        u64,
    ) -> std::task::Poll<bool>,
{
    f
}

/// The primary part's plugin hook, for one run's lifetime: see `one_run`
#[allow(clippy::type_complexity)]
pub(super) fn one_run_hook<'p, F>(f: F) -> F
where
    F: FnMut(
        &mut OperationRun<'p, 'p>,
        Vec<GraphQLError>,
        Vec<u8>,
        bool,
    ) -> Option<(
        Vec<GraphQLError>,
        Vec<u8>,
        Option<crate::executor::projection::response::Patch>,
    )>,
{
    f
}

/// The subgraph request's failure on its span; the error for the response
fn record_span_error(
    span: &GraphQLSubgraphOperationSpan,
    err: &crate::executor::execution::error::PlanExecutionError,
) -> GraphQLError {
    let error = GraphQLError::from(err);
    span.record_error_count(1);
    span.record_errors(|| vec![(&error).into()]);
    error
}

/// What a race of the deadline and the run gave: the run's result, `None` when the deadline
/// came first. Takes the race by value, so the run is dropped here.
pub(super) fn settled<T, R, D>(
    raced: futures::future::Either<(T, R), (R::Output, D)>,
) -> Option<R::Output>
where
    R: std::future::Future,
{
    match raced {
        futures::future::Either::Right((output, _)) => Some(output),
        futures::future::Either::Left(_) => None,
    }
}

/// A subgraph request that failed (sending it, its body, its headers), for the operators: it's
/// in the response too
pub(super) fn log_failure(err: &crate::executor::execution::error::PlanExecutionError) {
    match err.subgraph_name() {
        Some(subgraph) => error!(
            target: targets::GRAPHQL_EXECUTION,
            subgraph = ?subgraph,
            error = ?err,
            "Error executing step",
        ),
        None => error!(target: targets::GRAPHQL_EXECUTION, error = ?err, "Error executing step"),
    }
}

/// `{"query":…,"variables":{…}}` gets `,"extensions":{…}` before its last brace
pub(super) fn with_extensions(body: &mut Vec<u8>, members: &[u8]) {
    body.pop();
    body.extend_from_slice(b",\"extensions\":{");
    body.extend_from_slice(members);
    body.extend_from_slice(b"}}");
}
