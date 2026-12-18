//! The transport-independent part of serving a GraphQL operation.
//!
//! Every entry point (the HTTP endpoint, the WebSocket subscribe flow) handles its own
//! transport concerns - reading the body, CORS, connection handshakes, resolving the
//! operation's params - and then hands the prepared operation to [`execute_operation`],
//! which parses, validates, normalizes, plans and executes it.

use std::{ops::ControlFlow, sync::Arc, time::Instant};

use hive_console_sdk::agent::usage_agent::RequestDetails;
use http::Method;
use ntex::{http::HeaderMap, url::Url, web};
use tracing::{debug, warn};

use crate::{
    executor::{
        coprocessor::runtime::MutableRequestState, execution::client_request_details::PathParams,
        executors::inflight::InFlightRole, headers::response::ResponseHeaderSink,
        hooks::on_graphql_params::GraphQLParams, plugin_context::PluginRequestState,
        request_context::SharedRequestContext,
    },
    pipeline::{
        connection_fingerprint,
        error::{ClientPipelineError, PipelineError},
        execute_planned_request, hash_graphql_extensions, hash_graphql_variables,
        header::ResponseMode,
        inbound_request_fingerprint,
        long_lived_client_limit::{try_reserve_long_lived_client, LongLivedClientGuard},
        normalize::normalize_request_with_cache,
        parser::{parse_operation_with_cache, ParseResult},
        request_extensions::GraphQLOperationMetricIdentity,
        usage_reporting,
        validation::validate_operation_with_cache,
    },
    query_planner::state::supergraph_state::OperationKind,
    schema_state::{SchemaState, SelectedSupergraph},
    shared_state::{RouterSharedState, SharedRouterResponse},
    telemetry::{
        logging::{summary, targets},
        traces::spans::graphql::GraphQLOperationSpan,
    },
};

/// A prepared operation, together with the request it arrived on.
///
/// `method`, `uri` and `headers` describe that request as the rest of the pipeline sees it
/// (JWT, header propagation, progressive override, dedupe, coprocessor stages). For
/// transports without a real HTTP request, the entry point fills them in synthetically.
pub(crate) struct OperationRequest<'exec> {
    pub method: &'exec Method,
    pub uri: &'exec Url,
    pub path_params: PathParams<'exec>,
    pub headers: HeaderMap,
    /// The operation's params, after the `on_graphql_params` hooks and persisted documents.
    pub graphql_params: GraphQLParams,
    pub resolved_document_id: Option<&'exec str>,
    pub client_name: Option<&'exec str>,
    pub client_version: Option<&'exec str>,
    pub supergraph: &'exec SelectedSupergraph,
    pub plugin_req_state: Option<PluginRequestState<'exec>>,
    pub request_context: &'exec SharedRequestContext,
    pub response_mode: &'exec ResponseMode,
    pub response_header_sink: ResponseHeaderSink,
    pub operation_span: GraphQLOperationSpan,
    /// When the operation started, for the usage report's duration.
    pub started_at: Instant,
    /// Sent with the usage report. Only needed when Hive usage reporting is enabled.
    pub usage_request_details: Option<RequestDetails>,
    pub transport: Transport<'exec>,
}

/// Where the operation came from, for the bits that only make sense on one transport.
pub(crate) enum Transport<'a> {
    /// The operation's identity goes into the request's metrics, and a subscription takes
    /// a long-lived client slot for as long as its stream is open.
    ///
    /// The identity is written to `metric_identity` rather than to the `HttpRequest` (an `Rc`),
    /// so the pipeline's future stays `Send`. The HTTP handler owns it outside the request
    /// timeout and moves it into the request afterwards, so it's kept when the operation
    /// fails or times out.
    Http {
        metric_identity: &'a mut Option<GraphQLOperationMetricIdentity>,
    },
    /// The websocket server limits connections, not operations, and has no per-operation
    /// HTTP request to attach metrics to.
    WebSocket,
    /// Executed in-process by an embedded router, on the caller's runtime. There's no HTTP
    /// request to attach metrics to, and subscriptions aren't supported yet.
    InProcess,
}

impl Transport<'_> {
    #[inline]
    fn record_operation_identity(
        &mut self,
        name: Option<&str>,
        operation_type: Option<&'static str>,
    ) {
        if let Transport::Http { metric_identity } = self {
            **metric_identity = Some(GraphQLOperationMetricIdentity {
                operation_name: name.map(str::to_owned),
                operation_type,
            });
        }
    }
}

pub(crate) enum OperationOutcome {
    /// A plugin, a coprocessor or a limit ended the operation with its own response.
    EarlyResponse(web::HttpResponse),
    Executed {
        response: SharedRouterResponse,
        /// Held for as long as the client stream is open.
        long_lived_client_guard: Option<LongLivedClientGuard>,
    },
}

pub(crate) async fn execute_operation<'exec>(
    request: OperationRequest<'exec>,
    shared_state: &'exec Arc<RouterSharedState>,
    schema_state: &'exec Arc<SchemaState>,
) -> Result<OperationOutcome, PipelineError> {
    let OperationRequest {
        method,
        uri,
        path_params,
        mut headers,
        mut graphql_params,
        resolved_document_id,
        client_name,
        client_version,
        supergraph,
        plugin_req_state,
        request_context,
        response_mode,
        response_header_sink,
        operation_span,
        started_at,
        usage_request_details,
        mut transport,
    } = request;

    // set as early as possible, so metrics are attributed even when the operation fails
    transport.record_operation_identity(graphql_params.operation_name.as_deref(), None);

    // matched in place, so the early response (not `Send`) isn't held across the next await
    let mut parser_payload =
        match parse_operation_with_cache(shared_state, &graphql_params, &plugin_req_state).await? {
            ParseResult::Payload(payload) => payload,
            ParseResult::EarlyResponse(response) => {
                return Ok(OperationOutcome::EarlyResponse(response));
            }
        };

    summary::record(|s| {
        s.set_operation_name(parser_payload.operation_name.as_deref());
        s.set_operation_type(parser_payload.operation_type.as_str());
        s.set_operation_hash(Some(parser_payload.hive_operation_hash.as_str()));
    });

    operation_span.record_details(
        &parser_payload.minified_document,
        (&parser_payload).into(),
        client_name,
        client_version,
        &parser_payload.hive_operation_hash,
    );

    if let Some(response) = validate_operation_with_cache(
        supergraph,
        schema_state,
        shared_state,
        &parser_payload,
        &plugin_req_state,
    )
    .await?
    {
        return Ok(OperationOutcome::EarlyResponse(response));
    }

    request_context.update(|ctx| {
        ctx.operation.update(
            parser_payload.operation_name.clone(),
            Some(parser_payload.operation_type.clone()),
        );

        // Set initial state for progressive overrides in request context
        let progressive_overrides = &supergraph
            .snapshot
            .planner
            .supergraph()
            .progressive_overrides;
        if !progressive_overrides.flags.is_empty() {
            ctx.progressive_override.unresolved_labels = Some(progressive_overrides.flags.clone());
        }
    })?;

    if let Some(coprocessor_runtime) = shared_state.coprocessor.as_ref() {
        let performed_mutations = match coprocessor_runtime
            .on_graphql_request(
                MutableRequestState {
                    method,
                    uri,
                    headers: &mut headers,
                },
                &mut graphql_params,
                request_context,
                || supergraph.snapshot.public_schema.sdl.clone(),
            )
            .await?
        {
            ControlFlow::Break(response) => return Ok(OperationOutcome::EarlyResponse(response)),
            ControlFlow::Continue(performed_mutations) => performed_mutations,
        };

        if performed_mutations.body {
            parser_payload =
                match parse_operation_with_cache(shared_state, &graphql_params, &plugin_req_state)
                    .await?
                {
                    ParseResult::Payload(payload) => payload,
                    ParseResult::EarlyResponse(response) => {
                        return Ok(OperationOutcome::EarlyResponse(response));
                    }
                };

            request_context.update(|ctx| {
                ctx.operation.update(
                    parser_payload.operation_name.clone(),
                    Some(parser_payload.operation_type.clone()),
                );
            })?;
        }
    }

    let normalize_payload = normalize_request_with_cache(
        &supergraph.snapshot,
        &supergraph.runtime,
        schema_state,
        &graphql_params,
        &parser_payload,
    )
    .await?;

    transport.record_operation_identity(
        normalize_payload.operation_identity.name.as_deref(),
        Some(normalize_payload.operation_identity.operation_type.as_str()),
    );

    // Update the request context if the operation name or type has changed
    if parser_payload.operation_name.as_ref() != normalize_payload.operation_identity.name.as_ref()
        || parser_payload.operation_type != normalize_payload.operation_identity.operation_type
    {
        request_context.update(|ctx| {
            ctx.operation.update(
                normalize_payload.operation_identity.name.clone(),
                Some(normalize_payload.operation_identity.operation_type.clone()),
            );
        })?;
    }

    if method == Method::GET {
        if let Some(OperationKind::Mutation) = normalize_payload.operation_for_plan.operation_kind {
            warn!(
                target: targets::GRAPHQL_VALIDATION,
                "Mutation is not allowed over GET, stopping"
            );

            return Err(ClientPipelineError::MutationNotAllowedOverHttpGet.into());
        }
    }

    let is_subscription = matches!(
        normalize_payload.operation_for_plan.operation_kind,
        Some(OperationKind::Subscription)
    );

    // in-process subscriptions aren't supported yet: their streams spawn on the ntex runtime,
    // which the caller's thread doesn't have
    if is_subscription
        && (!shared_state.router_config.subscriptions.enabled
            || !response_mode.can_stream()
            || matches!(transport, Transport::InProcess))
    {
        // check early, even though we check again planned execution below
        return Err(ClientPipelineError::SubscriptionsNotSupported.into());
    }

    // subscriptions over HTTP hold a streaming response open, so they count
    // toward the long-lived client limit. the slot is reserved here - before
    // any planning or execution work - and released when the client stream
    // ends. the parsed operation kind is used instead of the `Accept` header
    // because clients like urql advertise streaming support on every
    // operation, and regular queries must not count toward the limit.
    // TODO: SharedRouterResponse::Stream should be used for long-lived connection count
    // once we add support for things like @stream and @defer
    let long_lived_client_guard = if is_subscription && matches!(transport, Transport::Http { .. })
    {
        match try_reserve_long_lived_client(shared_state) {
            Ok(guard) => guard,
            Err(error) => {
                debug!(
                    target: targets::HTTP_SERVER,
                    "rejecting subscription, long-lived client limit reached"
                );
                return Ok(OperationOutcome::EarlyResponse(error.into()));
            }
        }
    } else {
        None
    };

    let usage_variables = usage_reporting::usage_report_variables(
        supergraph.runtime.hive_usage_agent.as_ref(),
        &graphql_params.variables,
    );

    let request_dedupe_enabled = shared_state
        .router_config
        .traffic_shaping
        .router
        .dedupe
        .enabled;
    let websocket_reuse_enabled = supergraph
        .snapshot
        .options
        .traffic_shaping
        .any_websocket_connection_reuse_enabled();

    // establish a connection fingerprint only if dedupe or multiplexing is enabled
    let connection_fingerprint = (request_dedupe_enabled || websocket_reuse_enabled).then(|| {
        connection_fingerprint(
            method,
            uri.path().as_str(),
            &headers,
            &shared_state.in_flight_requests_header_policy,
            supergraph.snapshot.cache_id,
        )
    });

    // no dedupe for `@defer`, clients with different `Accept` headers want different bytes
    let fingerprint = if request_dedupe_enabled
        && normalize_payload.defer_plans.is_none()
        && matches!(
            normalize_payload.operation_for_plan.operation_kind,
            // same deduplication applies for queries and subscriptions
            None | Some(OperationKind::Query) | Some(OperationKind::Subscription)
        ) {
        let variables_hash = hash_graphql_variables(&graphql_params.variables);
        let extensions_hash = graphql_params
            .extensions
            .as_ref()
            .map_or(0, hash_graphql_extensions);
        let partition = plugin_req_state
            .as_ref()
            .and_then(|state| state.context.inbound_dedupe_partition());

        Some(inbound_request_fingerprint(
            // let chains are only allowed in Rust 2024 or later... so we assert
            // connection_fingerprint because it will be present when request_dedupe_enabled
            connection_fingerprint.expect("dedupe computes a connection fingerprint"),
            normalize_payload.normalized_operation_hash,
            variables_hash,
            extensions_hash,
            partition,
        ))
    } else {
        None
    };

    // the deferred parts of an HTTP response stop where the request timeout does, they go out
    // after the handler is done. A websocket operation has no request timeout
    let deadline = matches!(transport, Transport::Http { .. }).then(|| {
        started_at
            + shared_state
                .router_config
                .traffic_shaping
                .router
                .request_timeout
    });
    let exec = |guard| {
        execute_planned_request(
            method,
            uri,
            headers,
            path_params,
            graphql_params,
            &normalize_payload,
            supergraph,
            shared_state,
            schema_state,
            operation_span,
            plugin_req_state,
            request_context,
            response_mode,
            guard,
            response_header_sink.clone(),
            connection_fingerprint,
            deadline,
        )
    };

    let shared_response = if let Some(fp) = fingerprint {
        // the leader's pre-subscribed receiver, kept out of the dedupe entry
        let mut leader_receiver = None;
        let (shared_response, role) = if is_subscription {
            shared_state
                .in_flight_requests
                .claim(fp)
                .get_or_try_init_with_guard(|guard| async {
                    let mut response = exec(Some(guard)).await?;
                    // the dedupe entry lives until the upstream ends, and the upstream ends
                    // when the channel has no receivers left - a receiver stored in the entry
                    // would keep the upstream alive after the last client is gone
                    if let SharedRouterResponse::Stream(stream) = &mut response {
                        leader_receiver = stream.receiver.take();
                    }
                    Ok::<_, PipelineError>(response)
                })
                .await?
        } else {
            shared_state
                .in_flight_requests
                .claim(fp)
                .get_or_try_init(|| exec(None))
                .await?
        };
        if role == InFlightRole::Joiner {
            shared_state
                .telemetry_context
                .metrics
                .request_dedupe
                .record_joined(normalize_payload.operation_kind.as_str());
        }
        let mut response = Arc::unwrap_or_clone(shared_response);
        if let SharedRouterResponse::Stream(stream) = &mut response {
            // joiners subscribe now rather than when the response is consumed, so they are
            // counted as receivers as early as possible
            stream.receiver = Some(
                leader_receiver
                    .take()
                    .unwrap_or_else(|| stream.body.subscribe()),
            );
        }
        response
    } else {
        exec(None).await?
    };

    // usage, the log line and the summary, right away or after the last `@defer` part
    let usage =
        supergraph
            .runtime
            .hive_usage_agent
            .is_some()
            .then(|| usage_reporting::CompletionUsage {
                runtime: supergraph.runtime.clone(),
                schema: supergraph.snapshot.supergraph_schema.clone(),
                started_at,
                client_name: client_name.map(str::to_string),
                client_version: client_version.map(str::to_string),
                operation_name: normalize_payload.operation_for_plan.name.clone(),
                operation_kind: normalize_payload.operation_for_plan.operation_kind.clone(),
                document: parser_payload.minified_document.clone(),
                request_details: usage_request_details,
                persisted_document_id: resolved_document_id.map(str::to_string),
                variables: usage_variables,
            });
    let shared_response = usage_reporting::report_on_completion(usage, shared_response).await;

    Ok(OperationOutcome::Executed {
        response: shared_response,
        long_lived_client_guard,
    })
}

/// Fails to compile when `execute_operation`'s future stops being `Send`, so the pipeline
/// can run on a multi-threaded runtime and not only on ntex's per-thread one. When this
/// breaks, look for a non-`Send` value (an `Rc`, an ntex request or response) held across
/// an await in the pipeline.
const _: () = {
    fn assert_send<T: Send>(_: T) {}

    #[allow(dead_code)]
    fn execute_operation_is_send<'exec>(
        request: OperationRequest<'exec>,
        shared_state: &'exec Arc<RouterSharedState>,
        schema_state: &'exec Arc<SchemaState>,
    ) {
        assert_send(execute_operation(request, shared_state, schema_state));
    }
};
