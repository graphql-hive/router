//! Running a program with @defer: the primary part, then the deferred ones.

use super::*;

/// Runs the plan, each part going out once the requests it waits for are done. The primary part
/// is the head, the rest come from the stream.
pub(crate) async fn defer_query_plan(
    d: DeferRun,
    client_request: &ClientRequestDetails<'_>,
) -> Result<PlanPartsOutput, PipelineError> {
    // the client request's parts, owned by the stream
    let method = client_request.method.clone();
    let url = client_request.url.clone();
    let client_headers = client_request.headers.clone();
    let name = client_request.operation.name.map(str::to_string);
    let query = client_request.operation.query.to_string();
    let kind = client_request.operation.kind;
    let jwt = client_request.jwt.clone();
    let path_params = client_request.path_params.into_owned();
    let error_count = Arc::new(AtomicUsize::new(0));
    let counted = error_count.clone();
    let d_operation_span = d.operation_span.span.clone();
    let (tx, rx) = futures::channel::mpsc::unbounded::<Result<PartsHead, PipelineError>>();
    let part = |body| PartsHead {
        body,
        status: StatusCode::OK,
        plugin_response: false,
    };
    let answered = |output: PlanExecutionOutput| PartsHead {
        body: output.body,
        status: output.status_code,
        plugin_response: true,
    };
    let run = async move {
        let client_request = ClientRequestDetails {
            method: &method,
            url: &url,
            headers: client_headers,
            operation: OperationDetails {
                name: name.as_deref(),
                query: &query,
                kind,
            },
            jwt,
            path_params,
        };
        let fast = &d.supergraph.snapshot.schemas().fast_planner;
        let masking = d.supergraph.runtime.error_masking.as_ref().as_ref();
        let sink = &d.response_header_sink;
        // the fields to write as null, borrowed by the plugins' views too
        let segments = crate::pipeline::execution::borrow_rejected_paths(&d.rejected);
        let trie =
            (!segments.is_empty()).then(|| crate::pipeline::trie::Trie::from_paths(&segments));
        // plugins get a copy of the request, `on_execute` starts before the run
        let plugin_state = d.plugins.as_ref().map(|p| p.state.borrow());
        let mut errors = d.errors;
        let mut started = None;
        let mut dedupe = !d.program.mutation;
        if let (Some(p), Some(state)) = (d.plugins.as_ref(), plugin_state.as_ref()) {
            let start = crate::pipeline::execution::start_payload(
                state,
                &p.operation,
                &p.variables,
                &d.supergraph,
                p.estimate,
                std::mem::take(&mut errors),
            );
            match crate::pipeline::execution::run_start_hooks(state, start).await {
                Ok((start, callbacks)) => {
                    errors = start.errors;
                    dedupe = start.dedupe_subgraph_requests;
                    started = Some((callbacks, start.extensions));
                }
                Err(response) => {
                    let output = crate::pipeline::execution::on_execute_output(*response, sink);
                    counted.store(output.error_count, std::sync::atomic::Ordering::Relaxed);
                    let _ = tx.unbounded_send(Ok(answered(output)));
                    return;
                }
            }
        }
        let mut status = StatusCode::OK;
        let mut early = None;
        // errors go on the operation's span and in the metrics part by part, as they go out
        let recorder = d
            .shared_state
            .telemetry_context
            .metrics
            .graphql
            .error_recorder(Some(d.supergraph.snapshot.name.clone()));
        // the errors recorded so far
        let recorded = AtomicUsize::new(0);
        let record = |errors: &[GraphQLError]| {
            let mut total = recorded.load(std::sync::atomic::Ordering::Relaxed);
            record_found_errors(&d.operation_span, recorder.as_ref(), errors, &mut total);
            recorded.store(total, std::sync::atomic::Ordering::Relaxed);
        };
        let rejected = trie.as_ref();
        let mut incremental = Incremental::new(d.format, d.program.blocks.len(), errors);
        incremental.rejected = rejected;
        incremental.masking = masking;
        incremental.record = Some(&record);
        let extensions_plan = &*d.shared_state.extensions_plan;
        let query_plan = d.query_plan.as_deref();
        let merge = |bodies: &[(Bytes, u32, u32)], primary: bool| {
            let mut merged = merged_extensions(extensions_plan, bodies);
            if let Some(plan) = query_plan.filter(|_| primary) {
                with_query_plan(&mut merged, plan);
            }
            merged
        };
        incremental.merge = Some(&merge);
        let mut payloads = Vec::new();
        let mut progress = one_run(|run, last, bodies, headers, cost| {
            incremental.take_errors(run, last);
            incremental.take_extensions(run, last, bodies);
            let sent = incremental.primary_sent;
            let done = match plugin_state.as_ref() {
                Some(state) => {
                    // end hooks once, before the primary part. `on_graphql_error` runs for
                    // every part, only the primary part's status counts, the head goes with it
                    let mut primary = one_run_hook(|run, errors, members, has_next| {
                        let (callbacks, extensions) = started.take().unwrap_or_default();
                        // the cost of the primary part, as in `x-cost-actual`
                        let dc_cost = d.demand_control.as_deref().map(|dc| {
                            let vars = &d.variable_payload.variables_map;
                            crate::plugins::hooks::on_execute::DemandControlCost {
                                estimated: dc.evaluation.estimated_cost,
                                max: dc.operation.operation_max_cost,
                                actual: actual_cost(run, cost, dc, vars, rejected),
                            }
                        });
                        let ended = crate::pipeline::execution::run_deferred_end_hooks(
                            state, callbacks, extensions, None, run, rejected, errors, &members,
                            has_next, headers, sink, dc_cost,
                        );
                        match ended {
                            Ok(ended) => {
                                status = ended.status;
                                Some((ended.errors, ended.extension_members_json, ended.patches))
                            }
                            Err(output) => {
                                early = Some(output);
                                None
                            }
                        }
                    });
                    let mut later =
                        |errors| crate::pipeline::execution::plugin_errors(state, None, errors).0;
                    let hooks = Hooks {
                        primary: &mut primary,
                        errors: &mut later,
                    };
                    incremental.step(run, Some(hooks), &mut payloads)
                }
                None => incremental.step(run, None, &mut payloads),
            };
            if let Some(output) = early.take() {
                counted.store(output.error_count, std::sync::atomic::Ordering::Relaxed);
                let _ = tx.unbounded_send(Ok(answered(output)));
                return true;
            }
            // the response's head goes out with the primary part, never to be cached: the
            // parts after it aren't in it
            if !sent && incremental.primary_sent {
                let mut headers = std::mem::take(headers);
                // the cost so far, the rest comes after the head is out
                if let Some(dc) = d.demand_control.as_deref() {
                    let vars = &d.variable_payload.variables_map;
                    dc.apply_expose_headers(
                        &mut headers,
                        actual_cost(run, cost, dc, vars, rejected),
                    );
                }
                cache_control::forbid(&mut headers);
                sink.store(headers);
            }
            counted.store(
                incremental.error_count,
                std::sync::atomic::Ordering::Relaxed,
            );
            for body in payloads.drain(..) {
                let mut head = part(body);
                head.status = status;
                let _ = tx.unbounded_send(Ok(head));
            }
            done
        });
        let executed = run_query_plan(
            &d.program,
            fast,
            &d.variables,
            &d.supergraph,
            &d.shared_state,
            &client_request,
            RunOptions {
                connection_fingerprint: d.connection_fingerprint,
                request_extensions: d.request_extensions.as_deref(),
                plugin_req_state: plugin_state.as_ref(),
                demand_control: d
                    .demand_control
                    .as_deref()
                    .map(|dc| (dc, &d.variable_payload.variables_map)),
                progress: Some(&mut progress),
                dedupe,
                local: d.local.clone(),
                ..Default::default()
            },
        );
        let executed = match d.deadline {
            Some(deadline) => {
                let timer = futures_timer::Delay::new(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                );
                let executed = Box::pin(executed);
                let raced = futures::future::select(timer, executed).await;
                // the timer goes first, when both are done the deadline wins
                let finished = settled(raced);
                let Some(executed) = finished else {
                    let error = crate::pipeline::error::PipelineError::from(
                        crate::pipeline::error::ClientPipelineError::TimeoutError,
                    );
                    let mut error = GraphQLError::from_message_and_code(
                        error.graphql_error_message(),
                        error.graphql_error_code(),
                    );
                    if incremental.has_pending() {
                        record(std::slice::from_ref(&error));
                    }
                    if let Some(masking) = masking {
                        masking.apply(&mut error);
                    }
                    let error = sonic_rs::to_string(&error).unwrap_or_default();
                    if let Some(body) = incremental.fail_pending(&d.program, &error) {
                        counted.store(
                            incremental.error_count,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        let _ = tx.unbounded_send(Ok(part(body)));
                    }
                    return;
                };
                executed
            }
            None => executed.await,
        };
        let mut executed = match executed {
            Ok(executed) => executed,
            Err(err) => {
                let _ = tx.unbounded_send(Err(err));
                return;
            }
        };
        // the cost of every part, for the telemetry
        if let Some(dc) = d.demand_control.as_deref() {
            executed.run.buffers.effective_blocks.fill(NONE);
            let actual = executed.actual_cost(dc, &d.variable_payload.variables_map, rejected);
            dc.report_telemetry(actual, name.as_deref(), &d.operation_span);
        }
    };
    // the execute span stays open until the last part's fetches are done
    // a span ends at its last exit, so both are entered on every poll
    let operation_span = d_operation_span;
    let run = run
        .instrument(tracing::Span::current())
        .instrument(operation_span);
    let mut stream = futures::stream::select(
        rx.map(Some),
        futures::stream::once(run).map(|()| None).boxed(),
    )
    .filter_map(futures::future::ready);
    let head = match stream.next().await {
        Some(Ok(head)) => head,
        Some(Err(err)) => return Err(err),
        // the run stops before its first part only when the request timed out
        None => return Err(crate::pipeline::error::ClientPipelineError::TimeoutError.into()),
    };
    let rest = stream
        .map(|part| match part {
            Ok(part) => part.body,
            Err(err) => FailedExecutionResult {
                errors: vec![GraphQLError::from_message_and_code(
                    err.graphql_error_message(),
                    err.graphql_error_code(),
                )],
            }
            .serialize(),
        })
        .boxed();
    Ok(PlanPartsOutput {
        head,
        rest,
        error_count,
    })
}

/// The errors of a part or a subscription event on the operation's span (`total`, the count so
/// far, goes up by them) and in the error metrics: its own, and those of what it delivers or
/// completes
pub(super) fn record_part_errors(
    span: &GraphQLOperationSpan,
    recorder: Option<&crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder>,
    body: &[u8],
    total: &mut usize,
) {
    #[derive(serde::Deserialize, Default)]
    struct Item {
        #[serde(default)]
        errors: Vec<GraphQLError>,
    }
    #[derive(serde::Deserialize, Default)]
    struct Part {
        #[serde(default)]
        errors: Vec<GraphQLError>,
        #[serde(default)]
        incremental: Vec<Item>,
        #[serde(default)]
        completed: Vec<Item>,
    }
    if span.is_disabled() && recorder.is_none() {
        return;
    }
    let part: Part = sonic_rs::from_slice(body).unwrap_or_default();
    let errors: Vec<GraphQLError> = part
        .errors
        .into_iter()
        .chain(part.incremental.into_iter().flat_map(|i| i.errors))
        .chain(part.completed.into_iter().flat_map(|i| i.errors))
        .collect();
    record_found_errors(span, recorder, &errors, total);
}

/// `errors` on the operation's span (`total`, the count so far, goes up by them) and in the
/// error metrics
pub(super) fn record_found_errors(
    span: &GraphQLOperationSpan,
    recorder: Option<&crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder>,
    errors: &[GraphQLError],
    total: &mut usize,
) {
    if errors.is_empty() {
        return;
    }
    *total += errors.len();
    span.record_error_count(*total);
    span.record_errors(|| errors.iter().map(|e| e.into()).collect());
    if let Some(recorder) = recorder {
        recorder.record_errors(|| errors.iter().map(|e| e.extensions.code.as_deref()));
    }
}
