use crate::config::authorization::UnauthorizedMode;
use crate::http_utils::body::read_body_stream;
use crate::pipeline::authorization::{
    collect_required_policies, filter_unauthorized, AuthorizationError,
};
use crate::pipeline::request_decompression::negotiate_request_encoding;
use crate::query_planner::{fast::PlanningInput, utils::cancellation::CancellationToken};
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
                ClientRequestDetails, JwtRequestDetails, MutableClientRequestDetails,
                OperationDetails, PathParams,
            },
            plan::{
                CoerceVariablesPayload, PlanExecutionOutput, PlanPartsOutput,
                PlanSubscriptionOutput, QueryPlanExecutionResult,
            },
        },
        executors::common::{ConnectionFingerprint, InboundRequestFingerprint},
        headers::response::{ResponseHeaderAggregator, ResponseHeaderSink},
        hooks::{
            on_graphql_analysis::{OnGraphqlAnalysisHookPayload, OnGraphqlAnalysisHookResult},
            on_graphql_params::GraphQLParams,
        },
        operation_filter::FilterTarget,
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
            ExposedPlan, PlannedRequest, Rejected, RejectedPathSegment,
        },
        execution_request::{GetQueryStr, OperationPreparation, OperationPreparationResult},
        header::{RequestAccepts, ResponseMode, StreamContentType, TEXT_HTML_MIME},
        introspection_policy::handle_introspection_policy,
        normalize::GraphQLNormalizationPayload,
        operation::{execute_operation, OperationOutcome, OperationRequest, Transport},
        progressive_override::RequestOverrideContext,
        query_plan::{plan_operation_with_cache, planning_timed_out, QueryPlanResult},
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

/// An operation that's parsed, validated and normalized, with the request it came on. It's
/// what `execute_planned_request` plans and runs.
pub(crate) struct NormalizedRequest<'a> {
    pub method: &'a Method,
    pub url: &'a ntex::url::Url,
    pub headers: HeaderMap,
    pub path_params: PathParams<'a>,
    pub graphql_params: GraphQLParams,
    pub normalize_payload: &'a Arc<GraphQLNormalizationPayload>,
    pub supergraph: &'a SelectedSupergraph,
    pub operation_span: GraphQLOperationSpan,
    pub plugin_req_state: Option<PluginRequestState<'a>>,
    pub request_context: &'a SharedRequestContext,
    pub response_mode: &'a ResponseMode,
    pub response_header_sink: ResponseHeaderSink,
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    /// When the request times out, for the deferred parts that go out after the handler is
    /// done
    pub deadline: Option<Instant>,
}

pub(crate) async fn execute_planned_request(
    request: NormalizedRequest<'_>,
    shared_state: &Arc<RouterSharedState>,
    schema_state: &Arc<SchemaState>,
    guard: Option<SharedRouterResponseGuard>,
) -> Result<SharedRouterResponse, PipelineError> {
    let NormalizedRequest {
        method,
        url,
        headers,
        path_params,
        mut graphql_params,
        normalize_payload,
        supergraph,
        operation_span,
        plugin_req_state,
        request_context,
        response_mode,
        response_header_sink,
        connection_fingerprint,
        deadline,
    } = request;
    let jwt_request_details = authenticate(shared_state, &headers).await?;
    jwt_request_details.update_request_context(request_context)?;

    let variable_payload = coerce_request_variables(
        &supergraph.snapshot,
        &mut graphql_params.variables,
        normalize_payload,
        shared_state.validation_options,
    )?;
    let defer = defer_delivery(normalize_payload, response_mode, deadline);

    let client_request_details = MutableClientRequestDetails {
        method,
        url,
        headers,
        operation: OperationDetails {
            name: normalize_payload.op().name,
            kind: normalize_payload.operation_kind.as_str(),
            query: graphql_params.get_query()?,
        },
        jwt: jwt_request_details.into(),
        path_params,
    };
    let result = execute_pipeline(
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
    )
    .await?;
    match result {
        QueryPlanExecutionResult::Stream(result) => subscription_response(
            result,
            shared_state,
            supergraph,
            guard,
            response_mode,
            &response_header_sink,
        ),
        QueryPlanExecutionResult::Parts(result) => {
            Ok(parts_response(result, response_mode, &response_header_sink))
        }
        // The `guard` is dropped as soon as the response is ready.
        QueryPlanExecutionResult::Single(result) => {
            // That protocol is only for subscriptions. It fails here, so the request isn't
            // reported as a success.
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

/// Who sent the request, as the `jwt` module finds it in the headers
async fn authenticate(
    shared_state: &RouterSharedState,
    headers: &HeaderMap,
) -> Result<JwtRequestDetails, PipelineError> {
    let Some(jwt_auth_runtime) = &shared_state.jwt_auth_runtime else {
        return Ok(JwtRequestDetails::Unauthenticated);
    };
    let Some(jwt_context) = jwt_auth_runtime
        .validate_headers(headers, &shared_state.jwt_claims_cache)
        .await?
    else {
        return Ok(JwtRequestDetails::Unauthenticated);
    };
    Ok(JwtRequestDetails::Authenticated {
        scopes: jwt_context.extract_scopes(),
        claims: jwt_context.get_claims_value()?,
        token: jwt_context.token_raw,
        prefix: jwt_context.token_prefix,
    })
}

/// How the deferred parts of the response would go out. It's decided before anything runs.
/// A client that can't take parts is refused at the start of `execute_pipeline`, once the
/// variables say something is really deferred, so it costs no subgraph calls.
fn defer_delivery(
    normalize_payload: &GraphQLNormalizationPayload,
    response_mode: &ResponseMode,
    deadline: Option<Instant>,
) -> DeferDelivery {
    if !normalize_payload.may_defer {
        return DeferDelivery::Disabled;
    }
    match response_mode
        .stream_content_type()
        .and_then(StreamContentType::defer_format)
    {
        Some(format) => DeferDelivery::Supported { format, deadline },
        None => DeferDelivery::Unsupported,
    }
}

/// Starts pumping the subscription's events to the clients that share it, and answers with
/// the stream
fn subscription_response(
    result: PlanSubscriptionOutput,
    shared_state: &RouterSharedState,
    supergraph: &SelectedSupergraph,
    guard: Option<SharedRouterResponseGuard>,
    response_mode: &ResponseMode,
    response_header_sink: &ResponseHeaderSink,
) -> Result<SharedRouterResponse, PipelineError> {
    // The stream content type isn't used, because subscriptions can be deduplicated across
    // transports. The header value is still stored in the shared response, because the user
    // might choose not to deduplicate across transport boundaries.
    let stream_content_type = response_mode
        .stream_content_type()
        .ok_or(ClientPipelineError::SubscriptionsTransportNotSupported)?;

    let (producer_handle, receiver) = shared_state.active_subscriptions.register(guard);

    // The sender is subscribed before the pump is spawned, so the channel always has at least
    // one receiver. Otherwise events could be lost between the spawn and the consumer calling
    // subscribe().
    let sender = producer_handle.sender().clone();

    let mut body_stream = result.body;
    let supergraph = supergraph.clone();
    // The pump drives the execution of each event (entity resolution), so it keeps the logging
    // context of the request that created the subscription.
    let request_scope = RequestTaskScope::capture();
    rt::spawn(request_scope.scope(async move {
        loop {
            tokio::select! {
                chunk = body_stream.next() => {
                    let Some(chunk) = chunk else {
                        break;
                    };
                    if !producer_handle.send(SubscriptionEvent::Raw(bytes::Bytes::from(chunk))) {
                        // All receivers are gone, so there's no one to drain for.
                        break;
                    }
                }
                _ = producer_handle.sender().closed() => {
                    debug!(target: targets::SUBSCRIPTIONS, "all downstream clients disconnected, closing upstream subscription");
                    break;
                }
                _ = supergraph.snapshot.retired() => {
                    // The supergraph this subscription was selected from was retired (a
                    // configured reload, or the plugin that owns it dropped or replaced it).
                    // The subscription ends with the same error a full reload sends.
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
        // Dropping `producer_handle` here closes the broadcast channel.
    }));

    let headers =
        materialize_shared_response_headers(stream_content_type.as_ref(), response_header_sink);
    Ok(SharedRouterResponse::Stream(SharedRouterStreamResponse {
        body: sender,
        headers,
        error_count: result.error_count,
        receiver: Some(receiver),
    }))
}

/// The response of an operation with `@defer`: its primary part, and the stream of later parts.
/// The primary part already ran, so the response headers come from its fetches.
fn parts_response(
    result: PlanPartsOutput,
    response_mode: &ResponseMode,
    response_header_sink: &ResponseHeaderSink,
) -> SharedRouterResponse {
    let head = result.head;
    if head.plugin_response {
        let output = PlanExecutionOutput {
            body: head.body,
            error_count: result
                .error_count
                .load(std::sync::atomic::Ordering::Relaxed),
            status_code: head.status,
        };
        return single_response(output, response_mode, response_header_sink);
    }
    let content_type = response_mode
        .stream_content_type()
        .expect("parts only go to a client that takes a stream, see defer_delivery")
        .defer_content_type(true);
    let headers = materialize_shared_response_headers(content_type, response_header_sink);
    SharedRouterResponse::Parts(SharedRouterPartsResponse {
        status: head.status,
        primary: crate::utils::vec_into_ntex_bytes(head.body),
        rest: Arc::new(std::sync::Mutex::new(Some(result.rest))),
        headers,
        error_count: result.error_count,
    })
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
async fn execute_pipeline<'exec>(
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
) -> Result<QueryPlanExecutionResult, PipelineError> {
    // A client that can't take parts is refused when the variables turn a `@defer` on. That
    // happens before any stage or plugin sees the operation, and before the introspection
    // check. A `@defer` that's on whatever the variables say is always refused here.
    if matches!(defer, DeferDelivery::Unsupported)
        && normalize_payload.defer_enabled_for(&variable_payload)
    {
        return Err(ClientPipelineError::DeferTransportNotSupported.into());
    }
    if normalize_payload.introspects {
        handle_introspection_policy(&shared_state.introspection_policy, &client_request_details)?;
    }
    publish_required_policies(
        shared_state,
        normalize_payload,
        supergraph,
        &variable_payload,
        request_context,
    )?;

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
    let client_operation = ClientOperation {
        parsed: normalize_payload.parsed.clone(),
        name: graphql_params.operation_name.clone(),
    };

    let mut filtered = Filtered::default();
    if let Some(plugin_req_state) = &plugin_req_state {
        let analysis = analyze_with_plugins(
            plugin_req_state,
            &client_operation,
            &client_request_details,
            graphql_params,
            normalize_payload,
            supergraph,
            &variable_payload,
        )
        .await?;
        filtered = match analysis {
            ControlFlow::Continue(filtered) => filtered,
            ControlFlow::Break(response) => return Ok(QueryPlanExecutionResult::Single(response)),
        };
    }
    // Authorization runs after the analysis stage, so the `@policy` decisions and the
    // authentication state that a coprocessor or a plugin set are in.
    let unauthorized = authorize(
        shared_state.router_config,
        normalize_payload,
        &supergraph.runtime.authorization,
        &supergraph.snapshot.schemas().metadata,
        &variable_payload,
        request_context,
    )?;
    let Filtered {
        rejected,
        rejected_fields,
    } = filtered.with_unauthorized(unauthorized);

    let planner_rejected = normalize_payload.remap_rejected_fields(&rejected_fields);
    // What the plan is made from, for the cached program and the plan shown to the client. The
    // override labels are only known once the plugins' `on_query_plan` hooks ran.
    let planning = |labels| PlanningInput {
        parsed: normalize_payload.planner_document(),
        name: graphql_params.operation_name.as_deref(),
        labels,
        rejected: &planner_rejected,
        reuse: supergraph.snapshot.options.query_planner.entity_reuse,
        defer: normalize_payload.may_defer,
    };
    let planned = plan_operation_with_cache(
        supergraph,
        schema_state,
        normalize_payload,
        &planning,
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
    let (planned, labels) = match planned {
        QueryPlanResult::QueryPlan { planned, labels } => (planned, labels),
        QueryPlanResult::EarlyResponse(response) => {
            return Ok(QueryPlanExecutionResult::Single(response));
        }
    };

    let demand_control = match (
        supergraph.runtime.demand_control_runtime.as_ref(),
        planned.demand_control.as_deref(),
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
        mode => Some(expose_plan(
            mode,
            supergraph,
            shared_state,
            &planning(labels),
            &planned.program,
        )?),
    };

    let variable_payload = Arc::new(variable_payload);
    let introspection_data = normalize_payload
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
        program: planned.program,
        variable_payload,
        client_request_details,
        connection_fingerprint,
        exposed_plan,
        plugin_req_state,
        client_operation,
        operation_kind: normalize_payload.operation_kind.clone(),
        rejected,
        demand_control,
        defer,
        introspection_data,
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

/// Publishes the `@policy` policies the operation depends on to the request context. They're
/// decided outside of the router: a coprocessor or a plugin reads them in the analysis stage,
/// and authorization reads its decisions back after it.
fn publish_required_policies(
    shared_state: &RouterSharedState,
    normalize_payload: &GraphQLNormalizationPayload,
    supergraph: &SelectedSupergraph,
    variable_payload: &CoerceVariablesPayload,
    request_context: &SharedRequestContext,
) -> Result<(), PipelineError> {
    let required_policies = collect_required_policies(
        shared_state.router_config,
        normalize_payload,
        &supergraph.runtime.authorization,
        &supergraph.snapshot.schemas().metadata,
        variable_payload,
    )?;
    if required_policies.is_empty() {
        return Ok(());
    }
    request_context.update(|ctx| {
        ctx.authorization.required_policies = Some(
            required_policies
                .into_iter()
                .map(|policy| (policy, None))
                .collect(),
        );
    })?;
    Ok(())
}

/// What the plugins' operation filters and authorization took out of the operation
#[derive(Default)]
struct Filtered {
    /// The paths written as null, with their errors
    rejected: Option<Rejected>,
    /// The fields the planner leaves out of the subgraph requests, as indexes into the
    /// client's parse
    rejected_fields: Vec<u32>,
}

impl Filtered {
    /// Adds authorization's rejections, which go before the plugins'
    fn with_unauthorized(mut self, unauthorized: Option<AuthorizeOutput>) -> Filtered {
        let Some(unauthorized) = unauthorized else {
            return self;
        };
        self.rejected_fields.extend(unauthorized.rejected_fields);
        self.rejected_fields.sort_unstable();
        self.rejected_fields.dedup();
        // When authorization only took out fields this request skips anyway, they're left
        // out of the plan and the writer has nothing to do.
        if unauthorized.rejected.is_empty() {
            return self;
        }
        self.rejected = Rejected::merge(Some(unauthorized.rejected), self.rejected);
        self
    }
}

/// Runs the plugins' `on_graphql_analysis` hooks, then the operation filters they registered.
/// Gives back what the filters took out, or the response a plugin ended the operation with.
async fn analyze_with_plugins<'a>(
    plugin_req_state: &'a PluginRequestState<'a>,
    client_operation: &'a ClientOperation,
    client_request_details: &Arc<ClientRequestDetails<'a>>,
    graphql_params: &'a GraphQLParams,
    normalize_payload: &'a GraphQLNormalizationPayload,
    supergraph: &'a SelectedSupergraph,
    variable_payload: &'a CoerceVariablesPayload,
) -> Result<ControlFlow<PlanExecutionOutput, Filtered>, PipelineError> {
    let metadata = &supergraph.snapshot.schemas().metadata;
    let mut analysis_payload = OnGraphqlAnalysisHookPayload::new(
        &plugin_req_state.router_http_request,
        &plugin_req_state.context,
        plugin_req_state
            .request_context
            .for_plugin::<hooks::OnGraphqlAnalysis>(),
        client_operation.view(metadata, &variable_payload.variables_map),
        client_request_details.clone(),
        graphql_params,
        metadata,
        variable_payload,
        FilterTarget {
            doc: normalize_payload.doc(),
            operation_name: graphql_params.operation_name.as_deref(),
            root_type_name: &normalize_payload.root_type_name,
            defer: normalize_payload.may_defer,
        },
    );
    for plugin in plugin_req_state.plugins.iter() {
        match plugin.on_graphql_analysis(&mut analysis_payload).await {
            OnGraphqlAnalysisHookResult::Proceed => {}
            OnGraphqlAnalysisHookResult::EndWithResponse(response) => {
                return Ok(ControlFlow::Break(response));
            }
        }
    }
    let filtered = analysis_payload.run_operation_filters()?;
    if !filtered.has_changes() {
        return Ok(ControlFlow::Continue(Filtered::default()));
    }
    // The planner leaves these fields out of the subgraph requests. The writer nulls their
    // paths and adds the errors.
    let paths = filtered
        .rejected_paths
        .iter()
        .map(|path| path.iter().map(RejectedPathSegment::from).collect())
        .collect();
    Ok(ControlFlow::Continue(Filtered {
        rejected: Some(Rejected {
            paths,
            errors: filtered.errors,
        }),
        rejected_fields: filtered.rejected_fields,
    }))
}

/// The plan the client asked to see with `EXPOSE_QUERY_PLAN_HEADER`, planned from the same
/// input as the request's program. It isn't cached, so it's planned under
/// `query_planner.timeout` like the request's own plan.
fn expose_plan(
    mode: ExposeQueryPlanMode,
    supergraph: &SelectedSupergraph,
    shared_state: &RouterSharedState,
    planning: &PlanningInput<'_>,
    program: &crate::fast_exec::ExecutionProgram,
) -> Result<ExposedPlan, PipelineError> {
    let fast = &supergraph.snapshot.schemas().fast_planner;
    let options = &supergraph.snapshot.options.query_planner;
    let timeout = CancellationToken::with_timeout(shared_state.router_config.query_planner.timeout);
    // An operation with nothing to plan isn't timed, see `planning_timed_out`.
    let deadline = if program.requests.is_empty() {
        None
    } else {
        timeout.deadline()
    };
    let plan = fast.exposed_plan(
        planning,
        &|sg| options.max_aliases_per_request(sg),
        deadline,
    );
    if planning_timed_out(program, &timeout) {
        return Err(
            InternalPipelineError::QueryPlanBuildFailed("query planning timed out".into()).into(),
        );
    }
    let plan = plan.map_err(|why| {
        // The request's program planned fine from the same input, so this is the router's
        // own bug.
        tracing::error!(why, "can't show the operation's plan");
        InternalPipelineError::QueryPlanBuildFailed("can't show the operation's plan".into())
    })?;
    let json =
        sonic_rs::to_vec(&plan).map_err(InternalPipelineError::QueryPlanSerializationFailed)?;
    Ok(ExposedPlan {
        dry_run: matches!(mode, ExposeQueryPlanMode::DryRun),
        json,
    })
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

/// What authorization takes out of a request it lets through
struct AuthorizeOutput {
    /// The paths the request may not see, with their errors
    rejected: Rejected,
    /// The fields the request goes without everywhere (`OperationFilterOutput::rejected_fields`).
    /// They go to the planner and the plan cache key. The planner leaves out exactly these, so a
    /// denied non-null field takes its nulled parent out of the subgraph requests too.
    rejected_fields: Vec<u32>,
}

/// What authorization takes out of the request. It's `None` when authorization lets all of it
/// through, and an error when it turns the request down in reject mode.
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
    Ok(Some(AuthorizeOutput {
        rejected: Rejected {
            paths,
            errors: output.errors,
        },
        rejected_fields: output.rejected_fields,
    }))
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
