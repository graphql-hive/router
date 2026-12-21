use crate::config::authorization::UnauthorizedMode;
use crate::http_utils::body::read_body_stream;
use crate::pipeline::authorization::{
    collect_required_policies, filter_unauthorized, AuthorizationError,
};
use crate::pipeline::request_decompression::negotiate_request_encoding;
use crate::query_planner::{
    fast::PlanningInput, state::supergraph_state::OperationKind,
    utils::cancellation::CancellationToken,
};
use crate::telemetry::traces::spans::graphql::GraphQLAuthorizeSpan;
use crate::telemetry::{
    logging::{summary, targets},
    request_scope::RequestTaskScope,
    traces::spans::{graphql::GraphQLOperationSpan, http_request::HttpServerRequestSpan},
};
use crate::{
    executor::{
        coprocessor::runtime::MutableRequestState,
        execution::{
            client_request_details::{
                JwtRequestDetails, MutableClientRequestDetails, OperationDetails, PathParams,
            },
            plan::{CoerceVariablesPayload, PlanExecutionOutput, QueryPlanExecutionResult},
        },
        executors::common::{ConnectionFingerprint, InboundRequestFingerprint},
        headers::response::{ResponseHeaderAggregator, ResponseHeaderSink},
        hooks::{
            on_graphql_analysis::{OnGraphqlAnalysisHookPayload, OnGraphqlAnalysisHookResult},
            on_graphql_params::GraphQLParams,
        },
        plugin_context::{PluginContext, PluginRequestState},
        plugins::hooks,
        request_context::{RequestContextExt, SharedRequestContext},
        response::graphql_error::GraphQLError,
    },
    http_utils::body::drain_body_stream,
};
use futures::StreamExt;
use hive_console_sdk::agent::utils::hash_graphql_variables as sdk_hash_graphql_variables;
use http::{
    header::{CONTENT_TYPE, RETRY_AFTER},
    HeaderValue, Method,
};
use ntex::{
    http::{
        body::{Body, ResponseBody},
        HeaderMap,
    },
    rt,
    web::{self, HttpRequest},
};
use sonic_rs::Value;
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    ops::{ControlFlow, Deref},
    sync::Arc,
    time::Instant,
};
use tracing::{debug, error, Instrument};
use xxhash_rust::xxh3::Xxh3;

use crate::{
    pipeline::{
        active_subscriptions::SubscriptionEvent,
        client_identification::identify_client,
        coerce_variables::coerce_request_variables,
        csrf_prevention::perform_csrf_prevention,
        error::{ClientPipelineError, InternalPipelineError, PipelineError},
        execution::{
            execute_plan, expose_mode, ClientOperation, DeferDelivery, ExposeQueryPlanMode,
            ExposedPlan, PlannedRequest, RejectedPathSegment,
        },
        execution_request::{GetQueryStr, OperationPreparation, OperationPreparationResult},
        header::{RequestAccepts, ResponseMode, StreamContentType, TEXT_HTML_MIME},
        introspection_policy::handle_introspection_policy,
        normalize::GraphQLNormalizationPayload,
        operation::{execute_operation, OperationOutcome, OperationRequest, Transport},
        progressive_override::RequestOverrideContext,
        query_plan::{plan_operation_with_cache, QueryPlanResult},
        request_extensions::{
            write_graphql_response_metric_status, GraphQLOperationMetricIdentity,
        },
    },
    schema_state::{SchemaState, SelectedSupergraph},
    shared_state::{
        RouterRequestDedupeHeaderPolicy, RouterSharedState, SharedRouterPartsResponse,
        SharedRouterResponse, SharedRouterResponseGuard, SharedRouterSingleResponse,
        SharedRouterStreamResponse,
    },
};

use crate::telemetry::metrics::catalog::values::GraphQLResponseStatus;

pub mod active_subscriptions;
pub mod authorization;
pub(crate) mod client_identification;
pub mod coerce_variables;
pub mod cors;
pub mod csrf_prevention;
pub mod demand_control;
pub mod error;
pub mod execution;
pub mod execution_request;
pub mod header;
pub mod http_callback;
pub mod introspection_policy;
pub mod limiter;
pub mod long_lived_client_limit;
pub mod multipart_subscribe;
pub mod normalize;
pub(crate) mod operation;
pub mod operation_text;
pub mod parser;
pub mod persisted_documents;
pub mod progressive_override;
pub mod query_plan;
pub mod request_decompression;
pub mod request_extensions;
pub mod request_identifiers;
pub mod request_summary;
pub mod request_view;
pub mod response_compression;
pub mod sse;
pub mod timeout;
pub(crate) mod trie;
pub mod usage_reporting;
pub mod validation;
pub mod websocket_server;

#[inline]
#[allow(clippy::too_many_arguments)]
pub async fn graphql_request_handler(
    req: &mut HttpRequest,
    mut body_stream: web::types::Payload,
    shared_state: &Arc<RouterSharedState>,
    schema_state: &Arc<SchemaState>,
    http_server_request_span: &HttpServerRequestSpan,
    response_mode: &mut ResponseMode,
    response_header_sink: ResponseHeaderSink,
    metric_identity: &mut Option<GraphQLOperationMetricIdentity>,
) -> Result<web::HttpResponse, PipelineError> {
    // If an early CORS response is needed, return it immediately.
    if let Some(early_response) = shared_state
        .cors_runtime
        .as_ref()
        .and_then(|cors| cors.get_early_response(req))
    {
        debug!(target: targets::HTTP_SERVER, "returning early CORS response");

        return Ok(early_response);
    }

    // agree on the response content type. when Laboratory is disabled, negotiation
    // ignores the `text/html` preference and falls through to regular GraphQL handling,
    // so browser GETs still get a valid response instead of a 404.
    *response_mode = req.negotiate(shared_state.router_config.laboratory.enabled)?;
    debug!(target: targets::HTTP_SERVER, response_mode = response_mode.as_str(), "response mode was negotiated");
    summary::record(|s| s.set_response_mode(response_mode.as_str()));

    // `negotiate` only returns `Laboratory` when it is enabled.
    if *response_mode == ResponseMode::Laboratory {
        return Ok(web::HttpResponse::Ok()
            .header(CONTENT_TYPE, TEXT_HTML_MIME)
            .body(shared_state.laboratory_page()));
    }

    let started_at = Instant::now();
    let operation_span = GraphQLOperationSpan::new();
    let span_clone = operation_span.clone();

    async {
        let max_request_header_size = shared_state
            .router_config
            .limits
            .max_request_header_size
            .to_bytes() as usize;
        let request_headers_size: usize = req
            .headers()
            .iter()
            // `+ 4` accounts for the on-wire overhead of each header line (": " and CRLF),
            // so the limit approximates the raw size of the header block
            .map(|(name, value)| name.as_str().len() + value.len() + 4)
            .sum();
        if request_headers_size > max_request_header_size {
            // drain a small amount of the body so the connection can be closed
            // cleanly instead of being reset (see `read_body_stream`)
            drain_body_stream(&mut body_stream).await;
            return Err(ClientPipelineError::RequestHeadersTooLarge.into());
        }

        perform_csrf_prevention(req, &shared_state.router_config.csrf)?;

        let content_encoding = match negotiate_request_encoding(
            req.headers(),
            &shared_state
                .router_config
                .traffic_shaping
                .router
                .compression
                .request,
        ) {
            Ok(content_encoding) => content_encoding,
            Err(err) => {
                // drain a small amount of the body so the connection can be closed
                // cleanly instead of being reset (see `read_body_stream`)
                drain_body_stream(&mut body_stream).await;
                return Err(err.into());
            }
        };

        let body_bytes = read_body_stream(
            req,
            body_stream,
            shared_state
                .router_config
                .limits
                .max_request_body_size
                .to_bytes() as usize,
            shared_state
                .router_config
                .traffic_shaping
                .router
                .body_read_timeout,
            content_encoding,
        )
        .await?;

        let req_body_size = body_bytes.len();
        http_server_request_span.record_body_size(req_body_size);

        let request_headers = req.headers().clone();
        let request_context = req.read_request_context()?;

        let client = identify_client(
            &request_headers,
            &request_context,
            &shared_state.router_config.telemetry.client_identification,
        )?;
        let client_name = client.name.as_deref();
        let client_version = client.version.as_deref();

        summary::record(|s| s.set_client_info(client_name, client_version));

        let mut plugin_req_state = None;

        if let (Some(plugins), Some(plugin_context)) = (
            shared_state.plugins.as_ref(),
            req.extensions().get::<Arc<PluginContext>>(),
        ) {
            plugin_req_state = Some(PluginRequestState {
                plugins: plugins.clone(),
                router_http_request: req.deref().into(),
                context: plugin_context.clone(),
                request_context: request_context.clone(),
            });
        }

        let Some(supergraph) = schema_state.select_supergraph(req).await? else {
            return Err(InternalPipelineError::NoSupergraphAvailable {
                response_headers: vec![(RETRY_AFTER, HeaderValue::from_static("10"))],
            }
            .into());
        };
        operation_span.record_supergraph_name(&supergraph.snapshot.name);
        operation_span.record_hive_target(supergraph.snapshot.options.hive_target.as_deref());

        let operation_preparation_result = OperationPreparation::prepare_http(
            (&*req).into(),
            &request_context,
            shared_state,
            &supergraph,
            &plugin_req_state,
            body_bytes,
            client_name,
            client_version,
        )
        .await?;

        let prepared_operation = match operation_preparation_result {
            OperationPreparationResult::Operation(prepared_operation) => prepared_operation,
            OperationPreparationResult::EarlyResponse(response) => {
                return Ok(response);
            }
        };

        summary::record(|s| {
            s.set_persisted_document_id(prepared_operation.resolved_document_id.as_deref())
        });

        let graphql_params = prepared_operation.graphql_params;

        debug!(
            target: targets::GRAPHQL_EXECUTION,
            client_name,
            client_version,
            operation_name = graphql_params.operation_name.as_deref(),
            body_size = req_body_size,
            operation = graphql_params.query.as_deref(),
            "graphql request started",
        );

        let usage_request_details = supergraph
            .runtime
            .hive_usage_agent
            .is_some()
            .then(|| usage_reporting::request_details_from_ntex_request(req));

        let outcome = execute_operation(
            OperationRequest {
                method: req.method(),
                uri: req.uri(),
                path_params: req.match_info().into(),
                headers: request_headers,
                graphql_params,
                resolved_document_id: prepared_operation.resolved_document_id.as_deref(),
                client_name,
                client_version,
                supergraph: &supergraph,
                plugin_req_state,
                request_context: &request_context,
                response_mode,
                response_header_sink,
                operation_span,
                started_at,
                usage_request_details,
                transport: Transport::Http { metric_identity },
            },
            shared_state,
            schema_state,
        )
        .await?;

        let (shared_response, long_lived_client_guard) = match outcome {
            OperationOutcome::EarlyResponse(response) => return Ok(response),
            OperationOutcome::Executed {
                response,
                long_lived_client_guard,
            } => (response, long_lived_client_guard),
        };

        // the status as of the response's head. For `@defer` that's the primary part's, the HTTP
        // metrics then wait for the last part and take every part's errors
        if let SharedRouterResponse::Parts(parts) = &shared_response {
            request_extensions::write_deferred_response_error_count(req, parts.error_count.clone());
        }
        write_graphql_response_metric_status(
            req,
            if shared_response.error_count() > 0 {
                GraphQLResponseStatus::Error
            } else {
                GraphQLResponseStatus::Ok
            },
        );

        shared_response.into_response(
            response_mode,
            &shared_state.telemetry_context.metrics,
            long_lived_client_guard,
        )
    }
    .instrument(span_clone)
    .await
    .inspect_err(|_| {
        write_graphql_response_metric_status(req, GraphQLResponseStatus::Error);
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_planned_request<'exec>(
    method: &'exec Method,
    url: &'exec ntex::url::Url,
    headers: HeaderMap,
    path_params: PathParams<'exec>,
    mut graphql_params: GraphQLParams,
    normalize_payload: &Arc<GraphQLNormalizationPayload>,
    supergraph: &'exec SelectedSupergraph,
    shared_state: &'exec Arc<RouterSharedState>,
    schema_state: &'exec Arc<SchemaState>,
    operation_span: GraphQLOperationSpan,
    plugin_req_state: Option<PluginRequestState<'exec>>,
    request_context: &SharedRequestContext,
    response_mode: &'exec ResponseMode,
    guard: Option<SharedRouterResponseGuard>,
    response_header_sink: ResponseHeaderSink,
    connection_fingerprint: Option<ConnectionFingerprint>,
    // when the request times out, for the deferred parts that go out after the handler is done
    deadline: Option<Instant>,
) -> Result<SharedRouterResponse, PipelineError> {
    let client_operation = ClientOperation {
        parsed: normalize_payload.parsed.clone(),
        name: graphql_params.operation_name.clone(),
    };
    let jwt_request_details = match &shared_state.jwt_auth_runtime {
        Some(jwt_auth_runtime) => match jwt_auth_runtime
            .validate_headers(&headers, &shared_state.jwt_claims_cache)
            .await?
        {
            Some(jwt_context) => JwtRequestDetails::Authenticated {
                scopes: jwt_context.extract_scopes(),
                claims: jwt_context.get_claims_value()?,
                token: jwt_context.token_raw,
                prefix: jwt_context.token_prefix,
            },
            None => JwtRequestDetails::Unauthenticated,
        },
        None => JwtRequestDetails::Unauthenticated,
    };
    jwt_request_details.update_request_context(request_context)?;

    let variable_payload = coerce_request_variables(
        &supergraph.snapshot,
        &mut graphql_params.variables,
        normalize_payload,
        shared_state.validation_options,
    )?;

    // decided before anything runs, so a client that can't take the parts costs no subgraph calls
    // the format goes with the plans it's for
    // a client that can't take parts is refused once the variables say something is deferred
    let defer = if !normalize_payload.may_defer {
        DeferDelivery::Disabled
    } else {
        match response_mode
            .stream_content_type()
            .and_then(StreamContentType::defer_format)
        {
            Some(format) => DeferDelivery::Supported { format, deadline },
            None => DeferDelivery::Unsupported,
        }
    };
    if normalize_payload.has_unconditional_defer && matches!(defer, DeferDelivery::Unsupported) {
        return Err(ClientPipelineError::DeferTransportNotSupported.into());
    }

    let client_request_details = MutableClientRequestDetails {
        method,
        url,
        headers,
        operation: OperationDetails {
            name: normalize_payload.op().name,
            kind: match normalize_payload.operation_kind {
                OperationKind::Query => "query",
                OperationKind::Mutation => "mutation",
                OperationKind::Subscription => "subscription",
            },
            query: graphql_params.get_query()?,
        },
        jwt: jwt_request_details.into(),
        path_params,
    };
    match execute_pipeline(
        client_request_details,
        &graphql_params,
        normalize_payload,
        variable_payload,
        supergraph,
        shared_state,
        schema_state,
        operation_span,
        plugin_req_state,
        request_context,
        response_header_sink.clone(),
        connection_fingerprint,
        defer,
        client_operation,
    )
    .await?
    {
        QueryPlanExecutionResult::Stream(result) => {
            // we dont use the stream content type because subscriptions
            // can be deduplicated across transports - but we do store
            // the header value in the shared response because the user
            // might choose to not deduplicate across transport boundaries
            let stream_content_type = response_mode
                .stream_content_type()
                .ok_or(ClientPipelineError::SubscriptionsTransportNotSupported)?;

            let (producer_handle, receiver) = shared_state.active_subscriptions.register(guard);

            // subscribe the sender before spawning the pump so the channel always has
            // at least one receiver - prevents events from being lost in the window
            // between spawn and the consumer calling subscribe()
            let sender = producer_handle.sender().clone();

            let mut body_stream = result.body;
            let supergraph = supergraph.clone();
            // the pump drives per-event execution (entity resolution), so it keeps the logging
            // context of the request that created the subscription
            let request_scope = RequestTaskScope::capture();
            rt::spawn(request_scope.scope(async move {
                loop {
                    tokio::select! {
                        chunk = body_stream.next() => {
                            match chunk {
                                Some(chunk) => {
                                    if !producer_handle.send(SubscriptionEvent::Raw(bytes::Bytes::from(chunk))) {
                                        // all receivers gone, stop draining
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                        _ = producer_handle.sender().closed() => {
                            debug!(target: targets::SUBSCRIPTIONS, "all downstream clients disconnected, closing upstream subscription");
                            break;
                        }
                        _ = supergraph.snapshot.retired() => {
                            // the supergraph this subscription was selected from has been
                            // retired (configured reload, or the owning plugin dropped/replaced
                            // its variant) - terminate with the same error a full reload used to
                            // broadcast, then stop draining.
                            producer_handle.send(SubscriptionEvent::Error(vec![
                                GraphQLError::from_message_and_code(
                                    "subscription has been closed due to a schema reload",
                                    "SUBSCRIPTION_SCHEMA_RELOAD",
                                )
                            ]));
                            break;
                        }
                    }
                }
                // dropping producer_handle closes the broadcast channel
                drop(supergraph);
            }));

            let headers = materialize_shared_response_headers(
                stream_content_type.as_ref(),
                &response_header_sink,
            );

            Ok(SharedRouterResponse::Stream(SharedRouterStreamResponse {
                body: sender,
                headers,
                error_count: result.error_count,
                receiver: Some(receiver),
            }))
        }
        QueryPlanExecutionResult::Parts(result) => {
            // the primary part already ran, response headers come from its fetches
            let head = result.head;
            if head.plugin_response {
                return Ok(single_response(
                    PlanExecutionOutput {
                        body: head.body,
                        error_count: result
                            .error_count
                            .load(std::sync::atomic::Ordering::Relaxed),
                        status_code: head.status,
                    },
                    response_mode,
                    &response_header_sink,
                ));
            }
            // a defer transport, `defer` above checked it
            let content_type = response_mode
                .stream_content_type()
                .map(|stream| stream.defer_content_type(true))
                .unwrap_or_default();
            let headers = materialize_shared_response_headers(content_type, &response_header_sink);
            Ok(SharedRouterResponse::Parts(SharedRouterPartsResponse {
                status: head.status,
                primary: crate::utils::vec_into_ntex_bytes(head.body),
                rest: Arc::new(std::sync::Mutex::new(Some(result.rest))),
                headers,
                error_count: result.error_count,
            }))
        }
        // drop the `guard` as soon as the response is ready
        QueryPlanExecutionResult::Single(result) => {
            // that protocol is for subscriptions, fail here so the request isn't reported as a success
            if matches!(
                response_mode,
                ResponseMode::StreamOnly(StreamContentType::ApolloMultipartHTTP)
            ) {
                return Err(ClientPipelineError::NotAcceptable.into());
            }
            Ok(single_response(
                result,
                response_mode,
                &response_header_sink,
            ))
        }
    }
}

/// A whole response at once. A client that only takes streams gets it as one part, see
/// `into_response`.
fn single_response(
    result: PlanExecutionOutput,
    response_mode: &ResponseMode,
    response_header_sink: &ResponseHeaderSink,
) -> SharedRouterResponse {
    let single_content_type = response_mode
        .single_content_type()
        .cloned()
        .unwrap_or_default();
    let headers =
        materialize_shared_response_headers(single_content_type.as_ref(), response_header_sink);
    SharedRouterResponse::Single(SharedRouterSingleResponse {
        body: crate::utils::vec_into_ntex_bytes(result.body),
        headers,
        status: result.status_code,
        error_count: result.error_count,
    })
}

fn materialize_shared_response_headers(
    content_type: &str,
    response_header_sink: &ResponseHeaderSink,
) -> Arc<HeaderMap> {
    let mut builder = web::HttpResponse::Ok();
    builder.content_type(content_type);
    let mut response = builder.build();

    // Deduped requests reuse this shared response, but header sinks are per-request,
    // so propagated headers must be finalized here instead of relying on each sink.
    if let Err(err) = response_header_sink
        .take()
        .modify_client_response_headers(response.headers_mut())
    {
        error!(target: targets::HEADER_MANIPULATION, error = ?err, "Failed to apply response header rules to client response");
    }

    Arc::new(response.headers().clone())
}

type Rejected = (Vec<Vec<RejectedPathSegment>>, Vec<GraphQLError>);

/// Authorization's rejections first, then the plugins'
fn merge_rejected(
    unauthorized: Option<Rejected>,
    plugin_filtered: Option<Rejected>,
) -> Option<Rejected> {
    match (unauthorized, plugin_filtered) {
        (None, None) => None,
        (a, b) => {
            let (mut paths, mut errors) = a.unwrap_or_default();
            if let Some((more_paths, more_errors)) = b {
                paths.extend(more_paths);
                errors.extend(more_errors);
            }
            Some((paths, errors))
        }
    }
}

/// What a coprocessor that ended the operation at the analysis stage answers with
fn coprocessor_early_output(
    response: &ntex::web::HttpResponse,
    response_header_sink: &ResponseHeaderSink,
) -> PlanExecutionOutput {
    let body = match response.body() {
        ResponseBody::Body(Body::Bytes(bytes)) => bytes.to_vec(),
        _ => Vec::new(),
    };
    if !response.headers().is_empty() {
        // an early return: the coprocessor's headers all go to the response, no
        // header propagation rules apply
        response_header_sink.store(ResponseHeaderAggregator::from_early_response(
            response.headers(),
        ));
    }
    PlanExecutionOutput {
        body,
        error_count: 0,
        status_code: response.status(),
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub async fn execute_pipeline<'exec>(
    mut client_request_details: MutableClientRequestDetails<'exec>,
    graphql_params: &GraphQLParams,
    normalize_payload: &Arc<GraphQLNormalizationPayload>,
    variable_payload: CoerceVariablesPayload,
    supergraph: &SelectedSupergraph,
    shared_state: &Arc<RouterSharedState>,
    schema_state: &Arc<SchemaState>,
    operation_span: GraphQLOperationSpan,
    plugin_req_state: Option<PluginRequestState<'exec>>,
    request_context: &SharedRequestContext,
    response_header_sink: ResponseHeaderSink,
    connection_fingerprint: Option<ConnectionFingerprint>,
    defer: DeferDelivery,
    client_operation: ClientOperation,
) -> Result<QueryPlanExecutionResult, PipelineError> {
    // a client that can't take parts, and the variables turn a `@defer` on: refused before any
    // stage or plugin sees the operation, and before the introspection check (a literal
    // `if: true` is refused before it too)
    if matches!(defer, DeferDelivery::Unsupported)
        && normalize_payload.defer_enabled_for(&variable_payload)
    {
        return Err(ClientPipelineError::DeferTransportNotSupported.into());
    }
    if normalize_payload.introspects {
        handle_introspection_policy(&shared_state.introspection_policy, &client_request_details)?;
    }

    // `@policy` requirements are decided outside of the router: published to the request
    // context before the analysis stage, read back after it
    let required_policies = collect_required_policies(
        shared_state.router_config,
        normalize_payload,
        &supergraph.runtime.authorization,
        &supergraph.snapshot.schemas().metadata,
        &variable_payload,
    )?;
    if !required_policies.is_empty() {
        request_context.update(|ctx| {
            ctx.authorization.required_policies = Some(
                required_policies
                    .into_iter()
                    .map(|policy| (policy, None))
                    .collect(),
            );
        })?;
    }

    let mut progressive_override_ctx = RequestOverrideContext::new(
        &supergraph.runtime.override_labels_evaluator,
        &client_request_details,
        request_context,
    )?;

    if let Some(coprocessor_runtime) = shared_state.coprocessor.as_ref() {
        match coprocessor_runtime
            .on_graphql_analysis(
                MutableRequestState {
                    method: client_request_details.method,
                    uri: client_request_details.url,
                    headers: &mut client_request_details.headers,
                },
                graphql_params,
                request_context,
                || supergraph.snapshot.public_schema.sdl.clone(),
            )
            .await?
        {
            ControlFlow::Continue(performed_mutations) => {
                if performed_mutations.context {
                    progressive_override_ctx.update_from(request_context)?;
                }
            }
            ControlFlow::Break(response) => {
                return Ok(QueryPlanExecutionResult::Single(coprocessor_early_output(
                    &response,
                    &response_header_sink,
                )));
            }
        }
    }
    let client_request_details = Arc::new(client_request_details.freeze());

    let mut plugin_filtered = None;
    let mut rejected_fields = Vec::new();
    if let Some(plugin_req_state) = &plugin_req_state {
        let doc = normalize_payload.doc();
        let mut analysis_payload = OnGraphqlAnalysisHookPayload::new(
            &plugin_req_state.router_http_request,
            &plugin_req_state.context,
            plugin_req_state
                .request_context
                .for_plugin::<hooks::OnGraphqlAnalysis>(),
            client_operation.view(
                &supergraph.snapshot.schemas().metadata,
                &variable_payload.variables_map,
            ),
            client_request_details.clone(),
            graphql_params,
            &supergraph.snapshot.schemas().metadata,
            &variable_payload,
            (
                doc,
                graphql_params.operation_name.as_deref(),
                &normalize_payload.root_type_name,
                normalize_payload.may_defer,
            ),
        );
        for plugin in plugin_req_state.plugins.iter() {
            match plugin.on_graphql_analysis(&mut analysis_payload).await {
                OnGraphqlAnalysisHookResult::Proceed => {}
                OnGraphqlAnalysisHookResult::EndWithResponse(response) => {
                    return Ok(QueryPlanExecutionResult::Single(response));
                }
            }
        }
        let mut filtered = analysis_payload.run_operation_filters()?;
        if filtered.has_changes() {
            // the planner leaves these out of the subgraph requests, the writer nulls their
            // paths and adds the errors
            rejected_fields = std::mem::take(&mut filtered.rejected_fields);
            let paths: Vec<Vec<RejectedPathSegment>> = filtered
                .rejected_paths
                .iter()
                .map(|path| path.iter().map(RejectedPathSegment::from).collect())
                .collect();
            plugin_filtered = Some((paths, filtered.errors));
        }
    }

    // after the analysis stage, so the `@policy` decisions and the authentication state a
    // coprocessor or a plugin set are in
    let unauthorized = authorize(
        shared_state.router_config,
        normalize_payload,
        &supergraph.runtime.authorization,
        &supergraph.snapshot.schemas().metadata,
        &variable_payload,
        request_context,
    )?;
    let unauthorized = unauthorized.and_then(|(paths, errors, fields)| {
        rejected_fields.extend(fields);
        rejected_fields.sort_unstable();
        rejected_fields.dedup();
        // only skipped fields left out of the plan: nothing for the writer
        (!errors.is_empty() || !paths.is_empty()).then_some((paths, errors))
    });
    let rejected = merge_rejected(unauthorized, plugin_filtered);

    let planner_rejected = normalize_payload.remap_rejected_fields(&rejected_fields);
    // what the plan is made from, for the cached program and the plan shown to the client
    let mut planning = PlanningInput {
        parsed: normalize_payload.planner_document(),
        name: graphql_params.operation_name.as_deref(),
        // set once the plugins' `on_query_plan` ran
        labels: 0,
        rejected: &planner_rejected,
        reuse: supergraph.snapshot.options.query_planner.entity_reuse,
        defer: normalize_payload.may_defer,
    };
    let prepared_query_plan = plan_operation_with_cache(
        supergraph,
        schema_state,
        normalize_payload,
        &mut planning,
        &mut progressive_override_ctx,
        &CancellationToken::with_timeout(shared_state.router_config.query_planner.timeout),
        &plugin_req_state,
        plugin_req_state.is_some().then(|| {
            client_operation.view(
                &supergraph.snapshot.schemas().metadata,
                &variable_payload.variables_map,
            )
        }),
    )
    .await?;
    let prepared_query_plan = match prepared_query_plan {
        QueryPlanResult::QueryPlan(prepared) => prepared,
        QueryPlanResult::EarlyResponse(response) => {
            return Ok(QueryPlanExecutionResult::Single(response));
        }
    };

    let demand_control = match (
        supergraph.runtime.demand_control_runtime.as_ref(),
        prepared_query_plan.demand_control.as_deref(),
    ) {
        (Some(runtime), Some(formula)) => Some(Arc::new(runtime.evaluate(
            &supergraph.snapshot,
            &variable_payload,
            formula,
            (&normalize_payload.operation_identity).into(),
        )?)),
        _ => None,
    };

    let exposed_plan = match expose_mode(shared_state, &client_request_details) {
        ExposeQueryPlanMode::No => None,
        mode => {
            let fast = &supergraph.snapshot.schemas().fast_planner;
            let options = &supergraph.snapshot.options.query_planner;
            // under `query_planner.timeout` like the request's own plan (it isn't cached)
            let timeout =
                CancellationToken::with_timeout(shared_state.router_config.query_planner.timeout);
            // planned from what the request's program was
            let plan = fast
                .exposed_plan(&planning, &|sg| options.max_aliases_per_request(sg))
                .map_err(|why| {
                    // the request's program planned fine, so this is the router's own bug
                    tracing::error!(why, "can't show the operation's plan");
                    InternalPipelineError::QueryPlanBuildFailed(
                        "can't show the operation's plan".into(),
                    )
                })?;
            // one with nothing to plan isn't timed, as for the request's own
            let nothing = prepared_query_plan.program.requests.is_empty();
            if !nothing && timeout.bail_if_cancelled().is_err() {
                return Err(InternalPipelineError::QueryPlanBuildFailed(
                    "query planning timed out".into(),
                )
                .into());
            }
            let json = sonic_rs::to_vec(&plan)
                .map_err(InternalPipelineError::QueryPlanSerializationFailed)?;
            Some(ExposedPlan {
                dry_run: matches!(mode, ExposeQueryPlanMode::DryRun),
                json,
            })
        }
    };

    let variable_payload = Arc::new(variable_payload);
    let local = normalize_payload
        .has_introspection
        .then(|| {
            execution::introspection_body(
                normalize_payload,
                supergraph,
                Arc::clone(&variable_payload),
            )
        })
        .flatten();
    let planned_request = PlannedRequest {
        program: prepared_query_plan.program,
        variable_payload,
        client_request_details,
        connection_fingerprint,
        exposed_plan,
        plugin_req_state,
        client_operation,
        rejected,
        demand_control,
        defer,
        introspection_data: local,
    };

    execute_plan(
        supergraph,
        shared_state,
        planned_request,
        operation_span,
        response_header_sink,
    )
    .await
}

pub fn connection_fingerprint(
    method: &Method,
    path: &str,
    request_headers: &HeaderMap,
    header_policy: &RouterRequestDedupeHeaderPolicy,
    schema_checksum: u64,
) -> ConnectionFingerprint {
    let mut hasher = Xxh3::new();

    let mut headers: Vec<(&str, &str)> = request_headers
        .iter()
        .filter(|(name, _)| header_policy.should_include(name.as_str()))
        .filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str(), value)))
        .collect();
    headers.sort_unstable();

    method.hash(&mut hasher);
    path.hash(&mut hasher);
    headers.hash(&mut hasher);
    schema_checksum.hash(&mut hasher);
    ConnectionFingerprint::from_hash(hasher.finish())
}

pub fn inbound_request_fingerprint(
    connection: ConnectionFingerprint,
    normalized_operation_hash: u64,
    variables_hash: u64,
    extensions_hash: u64,
    partition: Option<u64>,
) -> InboundRequestFingerprint {
    let mut hasher = Xxh3::new();
    connection.hash(&mut hasher);
    normalized_operation_hash.hash(&mut hasher);
    variables_hash.hash(&mut hasher);
    extensions_hash.hash(&mut hasher);
    partition.hash(&mut hasher);
    InboundRequestFingerprint::from_hash(hasher.finish())
}

pub fn hash_graphql_variables(variables: &HashMap<String, Value>) -> u64 {
    let mut hasher = Xxh3::new();
    sdk_hash_graphql_variables(&mut hasher, variables, true);
    hasher.finish()
}

pub fn hash_graphql_extensions(extensions: &HashMap<String, Value>) -> u64 {
    // reused as hash_graphql_variables has the same function signature
    hash_graphql_variables(extensions)
}

/// The paths this request may not see, with their errors, or the request turned down in reject
/// mode. `None` when authorization lets all of it through.
/// The written fields it goes without everywhere (`OperationFilterOutput::rejected_fields`) go
/// to the planner and the plan cache key: they're all the planner leaves out, so a denied
/// non-null field takes its nulled parent out of the requests too.
type AuthorizeOutput = (Vec<Vec<RejectedPathSegment>>, Vec<GraphQLError>, Vec<u32>);

fn authorize(
    router_config: &crate::config::HiveRouterConfig,
    normalize_payload: &GraphQLNormalizationPayload,
    auth_metadata: &crate::pipeline::authorization::metadata::AuthorizationMetadata,
    schema_metadata: &crate::executor::introspection::schema::SchemaMetadata,
    variable_payload: &CoerceVariablesPayload,
    // who sent the request (what the `jwt` module found, or what a plugin or a coprocessor set)
    // and the `@policy` decisions
    request_context: &SharedRequestContext,
) -> Result<Option<AuthorizeOutput>, PipelineError> {
    if !router_config.authorization.directives.enabled || auth_metadata.is_empty() {
        return Ok(None);
    }
    // opted out of `@authenticated`/`@requiresScopes` without the `jwt` module: only `@policy`,
    // which is resolved externally, is left to enforce
    let enforce_authentication_rules = router_config.jwt.enabled
        || !router_config
            .authorization
            .directives
            .skip_authentication_rules_without_jwt;
    if !enforce_authentication_rules && !auth_metadata.has_policies() {
        return Ok(None);
    }
    // the lock is held only to read these out, not while the operation is filtered
    let user_context = {
        let context = request_context.read_lock()?;
        let granted_policies = context
            .authorization
            .required_policies
            .iter()
            .flatten()
            .filter_map(|(policy, granted)| (*granted == Some(true)).then_some(policy.as_str()));
        context
            .authentication
            .user_auth_context(auth_metadata)
            .with_granted_policies(granted_policies, auth_metadata)
    };
    let span = GraphQLAuthorizeSpan::new();
    let _guard = span.span.enter();
    let Some(output) = filter_unauthorized(
        normalize_payload,
        auth_metadata,
        schema_metadata,
        variable_payload,
        &user_context,
        enforce_authentication_rules,
    )?
    else {
        return Ok(None);
    };
    // only fields this request skips anyway: nothing to reject
    if router_config.authorization.directives.unauthorized.mode == UnauthorizedMode::Reject
        && !output.errors.is_empty()
    {
        tracing::warn!(target: targets::AUTHORIZATION, "request rejected due to unauthorized fields and reject mode being set");
        let errors = output.errors.iter().map(AuthorizationError::from).collect();
        return Err(ClientPipelineError::AuthorizationFailed(errors).into());
    }
    let paths = output
        .rejected_paths
        .iter()
        .map(|path| path.iter().map(RejectedPathSegment::from).collect())
        .collect();
    Ok(Some((paths, output.errors, output.rejected_fields)))
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn connection_fingerprint_is_order_independent_and_separate_from_operation() {
        let policy = RouterRequestDedupeHeaderPolicy::Include(HashSet::from([
            "authorization".to_string(),
            "x-tenant".to_string(),
        ]));
        let mut first = HeaderMap::new();
        first.insert("authorization".parse().unwrap(), "token".parse().unwrap());
        first.insert("x-tenant".parse().unwrap(), "one".parse().unwrap());
        first.insert("ignored".parse().unwrap(), "a".parse().unwrap());
        let mut second = HeaderMap::new();
        second.insert("ignored".parse().unwrap(), "b".parse().unwrap());
        second.insert("x-tenant".parse().unwrap(), "one".parse().unwrap());
        second.insert("authorization".parse().unwrap(), "token".parse().unwrap());

        let connection = connection_fingerprint(&Method::POST, "/graphql", &first, &policy, 7);
        assert_eq!(
            connection,
            connection_fingerprint(&Method::POST, "/graphql", &second, &policy, 7)
        );
        assert_ne!(
            inbound_request_fingerprint(connection, 1, 2, 3, None),
            inbound_request_fingerprint(connection, 2, 2, 3, None)
        );
        assert_eq!(
            connection,
            connection_fingerprint(&Method::POST, "/graphql", &first, &policy, 7)
        );
    }

    #[test]
    fn partition_changes_the_fingerprint() {
        let policy = RouterRequestDedupeHeaderPolicy::None;
        let connection =
            connection_fingerprint(&Method::POST, "/graphql", &HeaderMap::new(), &policy, 7);

        assert_eq!(
            inbound_request_fingerprint(connection, 1, 2, 3, None),
            inbound_request_fingerprint(connection, 1, 2, 3, None)
        );
        assert_ne!(
            inbound_request_fingerprint(connection, 1, 2, 3, None),
            inbound_request_fingerprint(connection, 1, 2, 3, Some(42))
        );
        assert_ne!(
            inbound_request_fingerprint(connection, 1, 2, 3, Some(42)),
            inbound_request_fingerprint(connection, 1, 2, 3, Some(43))
        );
        assert_eq!(
            inbound_request_fingerprint(connection, 1, 2, 3, Some(42)),
            inbound_request_fingerprint(connection, 1, 2, 3, Some(42))
        );
    }
}
