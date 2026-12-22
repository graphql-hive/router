//! Running a program with @defer: the primary part, then the deferred ones.

use super::*;
use crate::executor::execution::client_request_details::OwnedClientRequest;
use futures::FutureExt;
use std::task::Poll;

/// Runs the plan, each part going out once the requests it waits for are done. The primary part
/// is the head, the rest come from the stream.
pub(crate) async fn defer_query_plan(
    d: DeferRun,
    client_request: &ClientRequestDetails<'_>,
) -> Result<PlanPartsOutput, PipelineError> {
    // the stream outlives the caller's borrow of the request
    let owned_request = OwnedClientRequest::capture(client_request);
    let error_count = Arc::new(AtomicUsize::new(0));
    let counted = error_count.clone();
    let d_operation_span = d.inputs.operation_span.span.clone();
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<Result<PartsHead, PipelineError>>();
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
        let client_request = owned_request.view();
        let operation_name = owned_request.operation_name();
        let planner = &d.inputs.supergraph.snapshot.schemas().planner;
        let masking = d.inputs.supergraph.runtime.error_masking.as_ref().as_ref();
        let sink = &d.response_header_sink;
        // the fields to write as null, borrowed by the plugins' views too
        let segments = crate::pipeline::execution::borrow_rejected_paths(&d.rejected);
        let trie =
            (!segments.is_empty()).then(|| crate::pipeline::trie::Trie::from_paths(&segments));
        // plugins get a copy of the request, `on_execute` starts before the run
        let plugin_state = d.plugins.as_ref().map(|p| p.state.borrow());
        let mut errors = d.errors;
        let mut started = None;
        let mut dedupe = !d.inputs.program.kind.is_mutation();
        if let (Some(p), Some(state)) = (d.plugins.as_ref(), plugin_state.as_ref()) {
            let start = crate::pipeline::execution::start_payload(
                state,
                &p.operation,
                &p.variables,
                &d.inputs.supergraph,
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
        let mut early = None;
        // Record each batch when it's collected, before plugins edit it.
        let recorder = d
            .inputs
            .shared_state
            .telemetry_context
            .metrics
            .graphql
            .error_recorder(Some(d.inputs.supergraph.snapshot.name.clone()));
        // the errors recorded so far
        let recorded = std::sync::Mutex::new(RecordedErrors::default());
        let record = |errors: &[GraphQLError]| {
            let mut recorded = recorded.lock().unwrap_or_else(|e| e.into_inner());
            record_found_errors(
                &d.inputs.operation_span,
                recorder.as_ref(),
                errors,
                &mut recorded,
            );
        };
        let rejected = trie.as_ref();
        let errors_before = !errors.is_empty();
        let mut incremental = Incremental::new(d.format, d.inputs.program.blocks.len(), errors);
        incremental.rejected = rejected;
        incremental.masking = masking;
        incremental.record = Some(&record);
        let extensions_plan = &*d.inputs.shared_state.extensions_plan;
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
        // the actual cost known so far, for a run the deadline stops: the subgraphs' as they
        // answer, the response shape's when the primary part goes out
        let by_subgraph = d.inputs.demand_control.as_deref().is_some_and(|dc| {
            !matches!(
                dc.actual.cost_plan.as_ref(),
                CompiledActualCostPlan::ByResponseShape(_)
            )
        });
        let cost_so_far = std::sync::atomic::AtomicU64::new(0);
        // Shared by the two futures polled on this task. A read can drain
        // ready data after the deadline, but can't wait for another answer.
        let ready = std::sync::atomic::AtomicBool::new(false);
        let mut progress = one_run(|run, last, bodies, headers, cost| {
            if by_subgraph {
                cost_so_far.store(cost, std::sync::atomic::Ordering::Relaxed);
            }
            incremental.take_errors(run, last);
            incremental.take_extensions(run, last, bodies);
            let sent = incremental.primary_sent;
            if sent
                && !incremental.ready
                && d.deadline.is_some_and(|at| std::time::Instant::now() >= at)
            {
                // The timer owns the timeout payload.
                return Poll::Pending;
            }
            let expose = |run: &OperationRun, headers: &mut ResponseHeaderAggregator| {
                let dc = d.inputs.demand_control.as_deref()?;
                let vars = &d.inputs.variable_payload;
                let actual = actual_cost(run, cost, dc, vars, rejected);
                cost_so_far.store(actual, std::sync::atomic::Ordering::Relaxed);
                dc.apply_expose_headers(headers, actual);
                Some(crate::plugins::hooks::on_execute::DemandControlCost {
                    estimated: dc.evaluation.estimated_cost,
                    max: dc.operation.operation_max_cost,
                    actual,
                })
            };
            let done = match plugin_state.as_ref() {
                Some(state) => {
                    // end hooks once, before the primary part. `on_graphql_error` runs for
                    // every part, only the primary part's status counts, the head goes with it
                    let mut primary = one_run_hook(|run, errors, members, has_next| {
                        // set when the start hooks ran, which they did for any `plugin_state`; the
                        // primary part is delivered once
                        let (callbacks, extensions) = started
                            .take()
                            .expect("start hooks ran before the primary part");
                        let dc_cost = expose(run, headers);
                        cache_control::forbid(headers);
                        let ended = crate::pipeline::execution::run_deferred_end_hooks(
                            state, callbacks, extensions, run, rejected, errors, &members,
                            has_next, headers, sink, dc_cost, query_plan,
                        );
                        match ended {
                            Ok(ended) => {
                                Some((ended.errors, ended.extension_members_json, ended.patches))
                            }
                            Err(output) => {
                                early = Some(output);
                                None
                            }
                        }
                    });
                    let mut error = |error, status| {
                        crate::executor::hooks::on_graphql_error::handle_graphql_error(
                            state.plugins.as_ref(),
                            state.context.as_ref(),
                            &state.request_context,
                            error,
                            status,
                        )
                    };
                    let hooks = Hooks {
                        primary: &mut primary,
                        error: &mut error,
                    };
                    incremental.step(run, Some(hooks), &mut payloads)
                }
                None => incremental.step(run, None, &mut payloads),
            };
            if let Some(output) = early.take() {
                counted.store(output.error_count, std::sync::atomic::Ordering::Relaxed);
                let _ = tx.unbounded_send(Ok(answered(output)));
                return Poll::Ready(true);
            }
            // the response's head goes out with the primary part, never to be cached: the
            // parts after it aren't in it
            if !sent && incremental.primary_sent {
                let mut headers = std::mem::take(headers);
                if plugin_state.is_none() {
                    expose(run, &mut headers);
                }
                // Hooks can't loosen the cache policy.
                cache_control::forbid(&mut headers);
                sink.store(headers);
            }
            counted.store(
                incremental.error_count,
                std::sync::atomic::Ordering::Relaxed,
            );
            if let Some(body) = payloads.pop() {
                ready.store(incremental.ready, std::sync::atomic::Ordering::Relaxed);
                let mut head = part(body);
                head.status = incremental.status;
                let _ = tx.unbounded_send(Ok(head));
                if !done {
                    return Poll::Pending;
                }
            }
            Poll::Ready(done)
        });
        let executed = run_query_plan(
            &d.inputs.program,
            planner,
            &d.inputs.variable_payload,
            &d.inputs.supergraph,
            &d.inputs.shared_state,
            &client_request,
            RunOptions {
                connection_fingerprint: d.inputs.connection_fingerprint,
                request_extensions: d.inputs.request_extensions.as_deref(),
                plugin_req_state: plugin_state.as_ref(),
                demand_control: d
                    .inputs
                    .demand_control
                    .as_deref()
                    .map(|dc| (dc, &*d.inputs.variable_payload)),
                progress: Some(&mut progress),
                dedupe,
                errors_before,
                local: d.local.clone(),
                rejected: trie.as_ref(),
                ..Default::default()
            },
        );
        let executed = match d.deadline {
            Some(deadline) => {
                let mut delay = futures_timer::Delay::new(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                );
                let timer = std::future::poll_fn(|cx| {
                    if ready.load(std::sync::atomic::Ordering::Relaxed) {
                        return Poll::Pending;
                    }
                    if std::time::Instant::now() >= deadline {
                        return Poll::Ready(());
                    }
                    delay.poll_unpin(cx)
                });
                let executed = Box::pin(executed);
                let raced = futures::future::select(timer, executed).await;
                // The timer goes first when we're waiting for data.
                let finished = settled(raced);
                let Some(executed) = finished else {
                    let error = crate::pipeline::error::PipelineError::from(
                        crate::pipeline::error::ClientPipelineError::TimeoutError,
                    );
                    let error = GraphQLError::from_message_and_code(
                        error.graphql_error_message(),
                        error.graphql_error_code(),
                    );
                    // `on_graphql_error`, then masking, as for any part's errors
                    let mut on_error = |errors: Vec<GraphQLError>| match plugin_state.as_ref() {
                        Some(state) => crate::pipeline::execution::plugin_errors(state, errors).0,
                        None => errors,
                    };
                    // The run was cancelled. Rebuild the selection on demand
                    // to check the paths returned by the hook.
                    let selection = || {
                        OperationRun::with_variables(
                            &d.inputs.program,
                            planner.schema(),
                            &d.inputs.variable_payload,
                        )
                    };
                    if let Some(body) =
                        incremental.fail_pending(&d.inputs.program, selection, error, &mut on_error)
                    {
                        counted.store(
                            incremental.error_count,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        let _ = tx.unbounded_send(Ok(part(body)));
                    }
                    if let Some(dc) = d.inputs.demand_control.as_deref() {
                        dc.report_telemetry(
                            cost_so_far.load(std::sync::atomic::Ordering::Relaxed),
                            operation_name,
                            &d.inputs.operation_span,
                        );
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
        if let Some(dc) = d.inputs.demand_control.as_deref() {
            executed.run.buffers.effective_blocks.fill(Part::Primary);
            // the deferred fields' conditions were false for the primary part
            let buffers = &mut executed.run.buffers;
            buffers.cond_ok.copy_from_slice(&buffers.cond_vars);
            let actual = executed.actual_cost(dc, &d.inputs.variable_payload, rejected);
            dc.report_telemetry(actual, operation_name, &d.inputs.operation_span);
        }
    };
    // the execute span stays open until the last part's fetches are done
    // a span ends at its last exit, so both are entered on every poll
    let operation_span = d_operation_span;
    let run = run
        .instrument(tracing::Span::current())
        .instrument(operation_span);
    // A progress callback that sent a part yields until the next read.
    let mut run = Box::pin(run.fuse());
    let mut stream = futures::stream::poll_fn(move |cx| {
        let _ = run.poll_unpin(cx);
        rx.poll_next_unpin(cx)
    });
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

/// What the operation's span got so far: errors come in batches (the run's, then the ones
/// writing the response finds), the span keeps the count and the codes of all of them
#[derive(Default)]
pub(crate) struct RecordedErrors {
    pub(crate) count: usize,
    codes: Vec<String>,
}

/// `errors` on the operation's span (count and codes go up by them) and in the error metrics
pub(crate) fn record_found_errors(
    span: &GraphQLOperationSpan,
    recorder: Option<&crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder>,
    errors: &[GraphQLError],
    recorded: &mut RecordedErrors,
) {
    if errors.is_empty() {
        return;
    }
    recorded.count += errors.len();
    span.record_error_count(recorded.count);
    if let Some(recorder) = recorder {
        recorder.record_errors(|| errors.iter().map(|e| e.extensions.code.as_deref()));
    }
    // tracing off: no codes to keep, no error events to build
    if span.is_disabled() {
        return;
    }
    for code in errors.iter().filter_map(|e| e.extensions.code.as_deref()) {
        if !recorded.codes.iter().any(|c| c == code) {
            recorded.codes.push(code.to_owned());
        }
    }
    span.record_error_batch(
        || errors.iter().map(|e| e.into()).collect(),
        &recorded.codes,
    );
}
