//! Running a subscription: the first request's events, each answered as its own run.

use super::*;

/// A subscription event as the answer of request `ticket`. Its errors go to the client as the
/// subgraph sent them.
pub(super) fn answer_with_event(
    run: &mut OperationRun,
    ticket: Ticket,
    event: &SubgraphResponse<'_>,
) {
    let mut body = b"{\"data\":".to_vec();
    let _ = sonic_rs::to_writer(&mut body, &event.data);
    body.push(b'}');
    for error in event.errors.iter().flatten() {
        run.error(&error_json(error.clone(), None));
    }
    // no data is fine when there are errors, the request is done either way
    let _ = run.complete(ticket, Bytes::from(body));
}

/// The subscription's request body, as a run sends it. `None` when it doesn't run, like when
/// its root field is skipped: then there's nothing to subscribe to.
pub(crate) fn subscription_request(
    program: &ExecutionProgram,
    schema: &crate::query_planner::planner::schema::Schema,
    variables: &[u8],
) -> Option<Vec<u8>> {
    let mut run = OperationRun::new(program, schema, variables);
    let mut outgoing = Vec::new();
    run.prepare_ready_requests(&mut outgoing);
    let index = outgoing
        .iter()
        .position(|o| program.is_subscription(run.request_of(o.ticket)))?;
    Some(outgoing.swap_remove(index).body)
}

/// Where the custom scalars are in the events of subscription request `body`
pub(super) fn subscription_scalar_paths(
    supergraph: &SelectedSupergraph,
    body: &[u8],
) -> Option<crate::query_planner::planner::plan_nodes::CustomScalarPaths> {
    let schemas = supergraph.snapshot.schemas();
    let root = schemas.metadata.subscription_type_name?;
    let text: String = sonic_rs::get(body, &["query"]).ok()?.as_str()?.to_string();
    let doc = crate::query_planner::planner::doc::parse_printed(&text).ok()?;
    crate::query_planner::planner::plan_nodes::custom_scalar_paths_for_document(
        &doc,
        Some(root),
        &schemas.supergraph_state,
    )
}

/// Subscribes with the subscription's own request, then runs the rest of the plan for each
/// event. The stream ends after the first error the subgraph or a run gives: the subgraph may
/// recover, but nothing says it will.
pub(crate) async fn subscribe_query_plan<F>(
    sub: SubscriptionRun<F>,
    client_request: &ClientRequestDetails<'_>,
) -> Result<PlanSubscriptionOutput, PipelineError>
where
    F: Fn(
            Executed<'_, '_>,
            Option<&crate::pipeline::trie::Trie<'_>>,
            &mut dyn FnMut(&[GraphQLError]),
        ) -> Vec<u8>
        + Send
        + 'static,
{
    let runtime = &sub.supergraph.runtime;
    let mut body = sub.request.clone();
    if let Some(members) = &sub.request_extensions {
        with_extensions(&mut body, members);
    }
    let sg: Box<str> = (0..sub.program.requests.len() as u32)
        .find(|&i| sub.program.is_subscription(i))
        .map(|i| sub.program.requests[i as usize].sg_name.clone())
        .unwrap_or_default();
    let context = || LazyPlanContext {
        subgraph_name: || Some(sg.to_string()),
        affected_path: || None,
    };
    let mut headers = HeaderMap::new();
    modify_subgraph_request_headers(&runtime.headers_plan, &sg, client_request, &mut headers)
        .with_plan_context(context())?;
    // the events' custom scalars keep their JSON as the subgraph wrote it, like a query's
    let custom_scalar_paths = subscription_scalar_paths(&sub.supergraph, &sub.request);
    let request = SubgraphExecutionRequest {
        query: "",
        document_name_write_pos: 0,
        dedupe: false,
        operation_name: None,
        variables: None,
        headers,
        raw_variable_values: None,
        extensions: None,
        custom_scalar_paths: custom_scalar_paths.as_ref(),
        connection_fingerprint: sub.connection_fingerprint,
        query_hash: None,
        is_query: false,
        body: Some(body),
        unparsed_body: true,
    };
    let mut events = runtime
        .subgraph_executor_map
        .subscribe(&sg, request, client_request)
        .await
        .with_plan_context(context())?;

    // the client request's parts, owned by the stream
    let stream_sg = sg.clone();
    let method = client_request.method.clone();
    let url = client_request.url.clone();
    let client_headers = client_request.headers.clone();
    let name = client_request.operation.name.map(str::to_string);
    let query = client_request.operation.query.to_string();
    let kind = client_request.operation.kind;
    let jwt = client_request.jwt.clone();
    let path_params = client_request.path_params.into_owned();

    let body = Box::pin(async_stream::stream! {
        let masking = sub.supergraph.runtime.error_masking.as_ref().as_ref();
        let failure = |error: GraphQLError| {
            let mut error = error;
            if let Some(masking) = masking {
                masking.apply(&mut error);
            }
            FailedExecutionResult { errors: vec![error] }.serialize()
        };
        let fast = &sub.supergraph.snapshot.schemas().fast_planner;
        let recorder = sub
            .shared_state
            .telemetry_context
            .metrics
            .graphql
            .error_recorder(Some(sub.supergraph.snapshot.name.clone()));
        let mut recorded = super::RecordedErrors::default();
        while let Some(event) = events.next().await {
            let event = match event.with_plan_context(LazyPlanContext {
                subgraph_name: || Some(stream_sg.to_string()),
                affected_path: || None,
            }) {
                Ok(event) => event,
                Err(ref err) => {
                    error!(target: targets::SUBSCRIPTIONS, error = %err, "subscription failed");
                    yield failure(err.into());
                    return;
                }
            };
            // nothing to resolve: the event's errors, as the subgraph sent them
            if matches!(event.data, Value::Null) {
                let mut body = b"{\"data\":null".to_vec();
                let errors: Vec<GraphQLError> = event.errors.unwrap_or_default();
                // recorded as the subgraph sent them, masked after
                record_found_errors(&sub.operation_span, recorder.as_ref(), &sub.errors, &mut recorded);
                record_found_errors(&sub.operation_span, recorder.as_ref(), &errors, &mut recorded);
                if !errors.is_empty() || !sub.errors.is_empty() {
                    body.extend_from_slice(b",\"errors\":[");
                    // the request's own errors first, already masked
                    for (i, error) in sub.errors.iter().enumerate() {
                        if i > 0 {
                            body.push(b',');
                        }
                        let _ = sonic_rs::to_writer(&mut body, error);
                    }
                    for (i, error) in errors.into_iter().enumerate() {
                        if i > 0 || !sub.errors.is_empty() {
                            body.push(b',');
                        }
                        body.extend_from_slice(&error_json(error, masking));
                    }
                    body.push(b']');
                }
                body.push(b'}');
                // its cost too: nothing fetched, the root fields' own by the response shape
                if let Some(dc) = sub.demand_control.as_deref() {
                    let actual = match dc.actual.cost_plan.as_ref() {
                        CompiledActualCostPlan::ByResponseShape(plan) => {
                            estimate_actual_response_shape_cost_with_compiled_plan(
                                plan,
                                &Value::Null,
                                &sub.variable_payload.variables_map,
                                &dc.actual.supergraph.schemas().supergraph_state,
                            )
                        }
                        _ => 0,
                    };
                    dc.report_telemetry(actual, name.as_deref(), &sub.operation_span);
                }
                yield body;
                continue;
            }
            let client_request = ClientRequestDetails {
                method: &method,
                url: &url,
                headers: client_headers.clone(),
                operation: OperationDetails {
                    name: name.as_deref(),
                    query: &query,
                    kind,
                },
                jwt: jwt.clone(),
                path_params: path_params.clone(),
            };
            let executed = run_query_plan(
                &sub.program,
                fast,
                &sub.variables,
                &sub.supergraph,
                &sub.shared_state,
                &client_request,
                RunOptions {
                    connection_fingerprint: sub.connection_fingerprint,
                    request_extensions: sub.request_extensions.as_deref(),
                    demand_control: sub
                        .demand_control
                        .as_deref()
                        .map(|dc| (dc, &sub.variable_payload.variables_map)),
                    event: Some(&event),
                    ..Default::default()
                },
            )
            .await;
            match executed {
                Ok(mut executed) => {
                    // one trie per event, for the cost and the response both
                    let paths = crate::pipeline::execution::borrow_rejected_paths(&sub.rejected);
                    let trie =
                        (!paths.is_empty()).then(|| crate::pipeline::trie::Trie::from_paths(&paths));
                    if let Some(dc) = sub.demand_control.as_deref() {
                        executed.run.buffers.effective_blocks.fill(NONE);
                        let vars = &sub.variable_payload.variables_map;
                        let actual = executed.actual_cost(dc, vars, trie.as_ref());
                        dc.report_telemetry(actual, name.as_deref(), &sub.operation_span);
                    }
                    // the run's errors are recorded as found, then masked
                    let span = &sub.operation_span;
                    record_found_errors(span, recorder.as_ref(), &sub.errors, &mut recorded);
                    if executed.run.buffers.error_count > 0 {
                        let mut errors = crate::pipeline::execution::run_errors(&executed.run);
                        record_found_errors(span, recorder.as_ref(), &errors, &mut recorded);
                        if let Some(masking) = masking {
                            errors.iter_mut().for_each(|error| masking.apply(error));
                            crate::pipeline::execution::set_run_errors(&mut executed.run, &errors);
                        }
                    }
                    let mut record = |errors: &[GraphQLError]| {
                        record_found_errors(span, recorder.as_ref(), errors, &mut recorded);
                    };
                    yield (sub.finish)(executed, trie.as_ref(), &mut record);
                }
                Err(err) => {
                    error!(target: targets::SUBSCRIPTIONS, error = %err, "subscription event failed");
                    yield failure(GraphQLError::from_message_and_code(
                        err.graphql_error_message(),
                        err.graphql_error_code(),
                    ));
                    return;
                }
            }
        }
    });
    Ok(PlanSubscriptionOutput {
        body,
        // errors before the stream are the request's, see the `?`s above
        error_count: 0,
    })
}
