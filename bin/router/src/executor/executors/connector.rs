mod entity;
pub(super) mod operation;
mod request;
mod response;
mod signing;

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet},
    hash::Hash,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, LazyLock, OnceLock,
    },
    time::Duration,
};

use bytes::Bytes;
use dashmap::DashMap;
use futures::future::join_all;
use graphql_tools::{
    parser::parse_query,
    static_graphql::{query as gql, schema},
};
use http::{response::Parts, HeaderMap, HeaderName, HeaderValue as HttpHeaderValue, Request, Uri};
use http_body_util::Full;
use sonic_rs::Value;
use tokio::{sync::Semaphore, time::Instant};
use tracing::{field::Empty, Instrument, Level};
use xxhash_rust::xxh3::Xxh3;

use self::signing::AwsSigV4Signer;
use crate::{
    config::{headers::RequestHeaderRule, traffic_shaping::AcceptEncodingConfig},
    executor::{
        execution::client_request_details::ClientRequestDetails,
        headers::{connector::ConnectorHeaderRule, request::RequestExpressionContext},
        hooks::on_supergraph_load::SupergraphOptions,
        introspection::schema::SchemaMetadata,
        request_context::{RequestContextError, SharedRequestContext},
        response::{
            graphql_error::{GraphQLError, GraphQLErrorPath},
            subgraph_response::SubgraphResponse,
            value::Value as ResponseValue,
        },
    },
    query_planner::connectors::{
        expand::SyntheticSubgraph,
        mapping::{
            keep, to_document, At, Documents, Json, Selection, SelectionExt, TemplateExt, Variables,
        },
        Connector, ConnectorGraph, Header, HeaderValue, Source,
    },
    telemetry::{
        logging::targets,
        traces::{
            disabled_span, is_level_enabled,
            spans::{
                connector::operation_span,
                http_request::{HttpClientRequestSpan, HttpInflightRequestSpan},
                kind::HiveSpanKind,
                otel_int, TARGET_NAME,
            },
        },
        TelemetryContext,
    },
    vrl::expressions::DurationOrProgram,
};

use operation::FieldGroup;

use super::{
    common::SubgraphExecutionRequest,
    dedupe::hash_request,
    error::{ConnectorBuildError, SubgraphExecutorError},
    http::{
        accept_encoding_header, acquire_slot, deduplicate, endpoint_host_port, HttpClientProvider,
    },
    inflight::{InFlightMap, InFlightRole},
    map::{
        compile_duration_or_expression, http_origin, resolve_timeout, BudgetAdmission,
        ConnectorOperationState, SubgraphCircuitBreaker,
    },
};

pub(super) struct ConnectorExecutor {
    connector: Arc<Connector>,
    url_template: String,
    static_origin: bool,
    source: Option<Arc<Source>>,
    override_url: Option<Uri>,
    aws_signer: Option<Arc<AwsSigV4Signer>>,
    mapping_config: Value,
    env: Value,
    subgraph: String,
    coordinate: String,
    interface_objects: BTreeSet<String>,
    schema: Arc<SchemaMetadata>,
    arguments: Vec<schema::InputValue>,
    batch_key: Vec<(Vec<String>, bool)>,
    input_objects: Arc<InputObjects>,
    headers: Vec<Header>,
    configured_headers: [Option<CompiledHeaders>; 2],
    header_variables: HeaderVariables,
    client: Arc<HttpClientProvider>,
    in_flight_requests: Option<ConnectorRequests>,
    max_connections: usize,
    slots: Arc<DashMap<String, Arc<Semaphore>>>,
    static_slot: OnceLock<Option<Arc<Semaphore>>>,
    telemetry: Arc<TelemetryContext>,
    circuit_breaker: Option<SubgraphCircuitBreaker>,
    budget: Option<(BudgetKey, usize)>,
    response_size_limit: Option<usize>,
    request_timeout: Option<DurationOrProgram>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ConnectorFailure {
    Request,
    Signing,
    Response,
    Transport,
    Timeout,
    SlotTimeout,
    CircuitOpen,
    RequestLimit,
    ResponseSizeLimit,
    Status,
}

static DEFAULT_ACCEPT_ENCODING: LazyLock<Option<HttpHeaderValue>> =
    LazyLock::new(|| accept_encoding_header(&AcceptEncodingConfig::default()));

pub(super) type InputObjects = HashMap<String, Vec<schema::InputValue>>;
type CompiledHeaders = Arc<[ConnectorHeaderRule]>;
type ConnectorResult = Result<(Parts, Value), (ConnectorFailure, Option<u16>)>;
type ConnectorRequests = InFlightMap<u128, (ConnectorResult, u64)>;

#[derive(Default)]
pub(super) struct ConnectorBuildCache {
    in_flight_requests: Option<ConnectorRequests>,
    tls_clients: HashMap<String, Arc<HttpClientProvider>>,
    global_headers: Option<CompiledHeaders>,
    source_headers: HashMap<String, CompiledHeaders>,
    circuit_breakers: HashMap<String, Option<SubgraphCircuitBreaker>>,
    aws_signers: HashMap<String, Arc<AwsSigV4Signer>>,
}

pub(super) fn connector_input_objects(document: &schema::Document) -> InputObjects {
    document
        .definitions
        .iter()
        .filter_map(|definition| match definition {
            schema::Definition::TypeDefinition(schema::TypeDefinition::InputObject(input)) => {
                Some((input.name.clone(), input.fields.clone()))
            }
            _ => None,
        })
        .collect()
}

pub(super) fn context_variables(
    request_context: &SharedRequestContext,
    keys: &HashSet<String>,
) -> Result<Value, RequestContextError> {
    if keys.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let context = request_context.read_lock()?;
    Ok(Value::Object(
        keys.iter()
            .filter_map(|key| {
                let value = sonic_rs::from_value(context.custom.get(key)?).ok()?;
                Some((key.clone(), value))
            })
            .collect(),
    ))
}

pub(super) fn parse_operation(query: &str) -> Option<gql::Document> {
    parse_query::<String>(query)
        .ok()
        .map(|document| document.into_static())
}

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) enum BudgetKey {
    Source(Arc<str>),
    Application(Arc<str>),
}

struct Invocation<'a, 'exec> {
    selection: &'a Selection,
    incoming: &'a HeaderMap,
    header_context: RequestExpressionContext<'a>,
    timeout: Option<Duration>,
    in_flight_requests: Option<&'a ConnectorRequests>,
    operation: &'exec ConnectorOperationState<'exec>,
    /// The number of failed calls of this fetch, for the one error line per fetch.
    failed_calls: AtomicUsize,
    /// The first failure of this fetch and its HTTP status, when it had one.
    first_failure: OnceLock<(ConnectorFailure, Option<u16>)>,
    /// The number of abstract results without a usable `__typename` in this fetch.
    unresolved: AtomicUsize,
}

impl Invocation<'_, '_> {
    fn count_failure(&self, failure: ConnectorFailure, status: Option<u16>) {
        self.failed_calls.fetch_add(1, Ordering::Relaxed);
        let _ = self.first_failure.set((failure, status));
    }
}

impl ConnectorExecutor {
    pub(super) fn subgraph(&self) -> &str {
        &self.subgraph
    }

    pub(super) fn resolve_request_timeout(
        &self,
        global_timeout: &DurationOrProgram,
        client_request: &ClientRequestDetails<'_>,
    ) -> Result<Option<Duration>, SubgraphExecutorError> {
        if self.connector.http.is_none() {
            return Ok(None);
        }
        resolve_timeout(global_timeout, client_request, None)
            .and_then(|default| match &self.request_timeout {
                Some(timeout) => resolve_timeout(timeout, client_request, Some(default)),
                None => Ok(default),
            })
            .map(Some)
    }

    pub(super) fn operation_span(&self) -> tracing::Span {
        operation_span(
            &self.subgraph,
            self.source.as_ref().map(|source| source.name.as_str()),
            &self.coordinate,
        )
    }

    pub(super) async fn execute<'exec>(
        &self,
        service: &str,
        mut request: SubgraphExecutionRequest<'exec>,
        timeout: Option<Duration>,
        state: &'exec ConnectorOperationState<'exec>,
        client_request: &ClientRequestDetails<'_>,
    ) -> Result<SubgraphResponse<'exec>, SubgraphExecutorError> {
        let parsed;
        let pruned;
        let (document, selection) = match state.plan.parsed_fetch(request.query, service) {
            Some(fetch) => fetch,
            None => {
                parsed = parse_operation(request.query).ok_or(
                    SubgraphExecutorError::ConnectorInvalidOperation(
                        "the fetch document could not be parsed",
                    ),
                )?;
                pruned = self.response_selection(&parsed);
                (&parsed, &pruned)
            }
        };
        let documents = Documents::new();
        let operation =
            operation::Operation::new(document, &mut request, &documents).map_err(|_| {
                SubgraphExecutorError::ConnectorInvalidOperation(
                    "the fetch operation could not be read",
                )
            })?;
        let (mutation, selections, _) = operation.root().map_err(|_| {
            SubgraphExecutorError::ConnectorInvalidOperation("the fetch has no query or mutation")
        })?;
        let mutation = matches!(kind, OperationKind::Mutation);
        let root_type = match kind {
            OperationKind::Mutation => &self.schema.mutation_type_name,
            OperationKind::Query => &self.schema.query_type_name,
            OperationKind::Subscription => {
                return Err(SubgraphExecutorError::ConnectorSubscriptionUnsupported)
            }
        }
        .as_deref()
        .ok_or(SubgraphExecutorError::ConnectorInvalidOperation(
            "the schema has no root type for the fetch",
        ))?;
        let fields = operation.fields([selections], &self.schema, root_type);
        let context = if self.header_variables.context.is_empty() {
            Vec::new()
        } else {
            let context = state
                .request_context
                .read_lock()
                .map_err(SubgraphExecutorError::ConnectorRequestContextUnavailable)?;
            self.header_variables
                .context
                .iter()
                .filter_map(|key| {
                    let value = context.custom.get(key)?.clone();
                    Some((
                        Cow::Borrowed(key.as_str()),
                        Json::Doc(keep(&documents, value)),
                    ))
                })
                .collect()
        };
        let mut vars = Variables::new(&documents);
        vars.insert(
            "request",
            header_variable(&request.headers, &self.header_variables.request),
        );
        // apollo treats these namespaces as empty when no values are supplied.
        vars.insert("context", Json::Object(context));
        vars.insert("args", Json::Object(Vec::new()));
        vars.insert("this", Json::Object(Vec::new()));
        vars.insert("batch", Json::Array(Vec::new()));
        vars.insert("config", At::Doc(&self.mapping_config));
        vars.insert("env", At::Doc(&self.env));
        let invocation = Invocation {
            selection,
            incoming: &request.headers,
            header_context: RequestExpressionContext {
                subgraph_name: &self.subgraph,
                client_request,
            },
            timeout,
            in_flight_requests: self.in_flight_requests.as_ref().filter(|_| request.dedupe),
            operation: state,
            failed_calls: AtomicUsize::new(0),
            first_failure: OnceLock::new(),
            unresolved: AtomicUsize::new(0),
        };
        let (entities, fields): (Vec<_>, Vec<_>) = fields
            .into_iter()
            .partition(|(_, group)| group[0].name == "_entities");
        let (mut data, mut errors) = if entities.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            self.entities(
                &operation,
                entities,
                &vars,
                &invocation,
                request.custom_scalar_paths,
            )
            .await?
        };
        let mut calls = fields.into_iter().map(|(key, group)| {
            let operation = &operation;
            let invocation = &invocation;
            let vars = &vars;
            let paths = request.custom_scalar_paths.and_then(|p| p.child(key));
            async move {
                let mut projection = self.projection(operation, state);
                let name = projection.name(key);
                let field = group[0];
                if field.name == "__typename" {
                    let value = ResponseValue::String(root_type.to_owned().into());
                    return (name, Ok(value), Vec::new());
                }
                // the response is freed once its values are in the output
                let documents = Documents::new();
                let mut vars = vars.overlay(&documents);
                vars.insert(
                    "args",
                    operation.arguments(field, &self.arguments, &self.input_objects),
                );
                let field_type = self
                    .schema
                    .get_type_fields(root_type)
                    .and_then(|fields| fields.get(&field.name));
                let mut group = FieldGroup::new(group, &self.schema, field_type, paths);
                let result = self.invoke(invocation, vars).await;
                let result = result
                    .map(|mapped| projection.field(mapped.at(), &mut group))
                    .map_err(|err| (err, group.null()));
                (name, result, projection.untyped)
            }
        });
        let results = if mutation {
            let mut results = Vec::new();
            for call in &mut calls {
                results.push(call.await);
            }
            results
        } else {
            join_all(calls).await
        };
        for (key, result, untyped) in results {
            if !untyped.is_empty() {
                let mut path = GraphQLErrorPath::with_capacity(1);
                path.push_field(key);
                self.push_untyped_errors(&mut errors, &path, untyped, &invocation);
            }
            let value = match result {
                Ok(value) => value,
                Err((mut err, null)) => {
                    let mut path = GraphQLErrorPath::with_capacity(1);
                    path.push_field(key);
                    err.path = Some(path);
                    errors.push(*err);
                    null
                }
            };
            data.push((key, value));
        }
        let result = SubgraphResponse {
            data: ResponseValue::Object(data),
            errors: (!errors.is_empty()).then_some(errors),
            // cache-control counts responses with a buffer, even when no bytes were needed
            bytes: Some(Bytes::new()),
            ..Default::default()
        };
        let connector_source = self.source.as_ref().map(|source| source.name.as_str());
        let unresolved = invocation.unresolved.load(Ordering::Relaxed);
        if unresolved > 0 {
            tracing::debug!(target: targets::EXECUTOR, subgraph = %self.subgraph, connector_source, coordinate = %self.coordinate, count = unresolved, "connector response has unresolved abstract types");
        }
        if let Some((failure, http_status)) = invocation.first_failure.get() {
            let failed_calls = invocation.failed_calls.load(Ordering::Relaxed);
            tracing::error!(target: targets::GRAPHQL_EXECUTION, subgraph = %self.subgraph, connector_source, coordinate = %self.coordinate, ?failure, http_status, failed_calls, "connector fetch failed");
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        name: String,
        synthetic: &SyntheticSubgraph,
        graph: &ConnectorGraph,
        schema: Arc<SchemaMetadata>,
        document: &schema::Document,
        client: Arc<HttpClientProvider>,
        input_objects: Arc<InputObjects>,
        max_connections: usize,
        slots: Arc<DashMap<String, Arc<Semaphore>>>,
        telemetry: Arc<TelemetryContext>,
        circuit_breaker: Option<SubgraphCircuitBreaker>,
        options: &SupergraphOptions,
        cache: &mut ConnectorBuildCache,
    ) -> Result<Self, ConnectorBuildError> {
        let connector = graph
            .connectors
            .get(synthetic.connector_index)
            .ok_or_else(|| ConnectorBuildError::Build(name.clone(), "missing connector".into()))?
            .clone();
        let source = connector
            .source
            .as_ref()
            .and_then(|name| graph.sources.get(name))
            .cloned();
        let arguments = connector
            .position
            .field_name
            .as_ref()
            .and_then(|name| {
                document
                    .definitions
                    .iter()
                    .find_map(|definition| match definition {
                        schema::Definition::TypeDefinition(schema::TypeDefinition::Object(
                            object,
                        )) if object.name == connector.position.type_name => object
                            .fields
                            .iter()
                            .find(|field| field.name == *name)
                            .map(|field| field.arguments.clone()),
                        _ => None,
                    })
            })
            .unwrap_or_default();
        let headers: Vec<_> = connector
            .effective_headers(source.as_deref().map(|source| &source.http))
            .cloned()
            .collect();
        let source_key = source
            .as_ref()
            .map(|source| format!("{}.{}", synthetic.origin_name, source.name));
        // a source is one upstream api, so its connectors must fail fast together
        let circuit_breaker = match &source_key {
            Some(key) => cache
                .circuit_breakers
                .entry(key.clone())
                .or_insert(circuit_breaker)
                .clone(),
            None => circuit_breaker,
        };
        let configured_headers = if connector.http.is_some() {
            let config = &options.headers.connector;
            let compile = |rules: &[RequestHeaderRule]| {
                rules
                    .iter()
                    .map(|rule| {
                        ConnectorHeaderRule::compile(rule).map_err(|err| {
                            ConnectorBuildError::Build(
                                synthetic.coordinate.clone(),
                                err.to_string(),
                            )
                        })
                    })
                    .collect::<Result<CompiledHeaders, _>>()
            };
            if cache.global_headers.is_none() && !config.all.request.is_empty() {
                cache.global_headers = Some(compile(&config.all.request)?);
            }
            let scoped = if let Some((key, source)) = source_key
                .as_ref()
                .and_then(|key| Some((key, config.sources.0.get(key)?)))
                .filter(|(_, source)| !source.request.is_empty())
            {
                use std::collections::hash_map::Entry;
                Some(match cache.source_headers.entry(key.clone()) {
                    Entry::Occupied(entry) => entry.get().clone(),
                    Entry::Vacant(entry) => entry.insert(compile(&source.request)?).clone(),
                })
            } else {
                None
            };
            [cache.global_headers.clone(), scoped]
        } else {
            [None, None]
        };
        let source_config = source_key
            .as_ref()
            .and_then(|key| options.connectors.sources.0.get(key));
        let budget = source_config
            .and_then(|config| config.max_requests_per_operation)
            .or(options.connectors.max_requests_per_operation_per_source)
            .map(|limit| {
                let key = source_key.as_deref().map_or_else(
                    || BudgetKey::Application(Arc::from(name.as_str())),
                    |key| BudgetKey::Source(Arc::from(key)),
                );
                (key, limit)
            });
        let override_url = source_config.and_then(|config| config.override_url.clone());
        let aws_signer = if let Some((key, config)) = source_key
            .as_ref()
            .zip(source_config.and_then(|config| config.aws_sig_v4.as_ref()))
            .filter(|_| connector.http.is_some())
        {
            if override_url.is_none()
                && !source
                    .as_ref()
                    .is_some_and(|source| source.http.base_url.has_static_url_origin())
            {
                return Err(ConnectorBuildError::Build(
                    key.clone(),
                    "AWS SigV4 requires a static HTTP(S) origin".into(),
                ));
            }
            match cache.aws_signers.entry(key.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => Some(entry.get().clone()),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let signer = AwsSigV4Signer::new(config).map_err(|err| {
                        ConnectorBuildError::Build(key.clone(), format!("AWS SigV4: {err}"))
                    })?;
                    Some(entry.insert(Arc::new(signer)).clone())
                }
            }
        } else {
            None
        };
        let response_limits = &options.connector_limits;
        let response_size_limit = source_key
            .as_ref()
            .and_then(|key| response_limits.sources.0.get(key)?.http_max_response_size)
            .or(response_limits.all.http_max_response_size)
            .map(|size| usize::try_from(size.to_bytes()).unwrap_or(usize::MAX));
        let traffic = &options.traffic_shaping;
        let source_traffic = source_key
            .as_ref()
            .and_then(|key| traffic.connector.sources.0.get(key));
        let request_timeout = source_traffic
            .and_then(|source| source.request_timeout.as_ref())
            .map(|timeout| {
                compile_duration_or_expression(timeout, None).map_err(|err| {
                    SubgraphExecutorError::RequestTimeoutExpressionBuild(
                        source_key.clone().unwrap_or_default(),
                        err.diagnostics,
                    )
                })
            })
            .transpose()?;
        let client = if let Some((key, tls)) = source_key
            .as_ref()
            .zip(source_traffic.and_then(|source| source.tls.as_ref()))
        {
            if tls.client_auth.is_some() {
                let static_https_origin = override_url.as_ref().map_or_else(
                    || {
                        source
                            .as_ref()
                            .is_some_and(|source| source.http.base_url.has_static_https_origin())
                    },
                    |url| url.scheme_str() == Some("https"),
                );
                if !static_https_origin {
                    return Err(ConnectorBuildError::Build(
                        key.clone(),
                        "client authentication requires a static HTTPS origin".into(),
                    ));
                }
            }
            match cache.tls_clients.entry(key.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    if tls.insecure_skip_ca_verification {
                        tracing::warn!(target: targets::SUPERGRAPH, source_key = %key, "connector source disables TLS certificate verification");
                    }
                    let client = HttpClientProvider::new(
                        traffic,
                        Some(tls),
                        traffic.all.pool_idle_timeout,
                        false,
                    )
                    .map_err(|err| {
                        ConnectorBuildError::Build(
                            key.clone(),
                            format!("could not build TLS client: {err}"),
                        )
                    })?;
                    entry.insert(Arc::new(client)).clone()
                }
            }
        } else {
            client
        };
        let mapping_config = source_config.map_or_else(Value::new_object, |config| {
            to_document(&config.mapping_config)
        });
        let header_variables = HeaderVariables::new(
            &connector,
            source.as_deref(),
            &headers,
            override_url.is_some(),
        );
        let env = to_document(&Json::Object(
            header_variables
                .env
                .iter()
                .filter_map(|key| {
                    std::env::var(key)
                        .ok()
                        .map(|value| (Cow::Borrowed(key.as_str()), Json::String(value.into())))
                })
                .collect(),
        ));
        let url_template = connector.http.as_ref().map_or_else(String::new, |http| {
            http.url.telemetry_path_template(source.is_none())
        });
        let static_origin = override_url.is_some()
            || source.as_ref().map_or_else(
                || {
                    connector
                        .http
                        .as_ref()
                        .is_some_and(|http| http.url.has_static_url_origin())
                },
                |source| source.http.base_url.has_static_url_origin(),
            );
        let batch_key = synthetic
            .batch_key
            .iter()
            .map(|path| {
                let ty = path
                    .iter()
                    .try_fold(connector.position.type_name.as_str(), |ty, name| {
                        let field = schema.get_type_fields(ty)?.get(name)?;
                        Some(field.output_type_name.as_str())
                    });
                (path.clone(), ty == Some("ID"))
            })
            .collect();
        let in_flight_requests = (traffic.all.dedupe_enabled && connector.http.is_some())
            .then(|| cache.in_flight_requests.get_or_insert_default().clone());
        Ok(Self {
            connector,
            url_template,
            static_origin,
            source,
            override_url,
            aws_signer,
            mapping_config,
            env,
            subgraph: synthetic.origin_name.clone(),
            coordinate: synthetic.coordinate.clone(),
            interface_objects: synthetic.interface_objects.clone(),
            schema,
            arguments,
            batch_key,
            input_objects,
            headers,
            configured_headers,
            header_variables,
            client,
            in_flight_requests,
            max_connections,
            slots,
            static_slot: OnceLock::new(),
            telemetry,
            circuit_breaker,
            budget,
            response_size_limit,
            request_timeout,
        })
    }

    pub(super) fn copy_request_headers(&self, from: &ntex::http::HeaderMap, to: &mut HeaderMap) {
        to.clear();
        for name in &self.header_variables.incoming {
            for value in from.get_all(name) {
                if let Ok(value) = http::HeaderValue::from_bytes(value.as_bytes()) {
                    to.append(name, value);
                }
            }
        }
    }

    async fn invoke<'v>(
        &self,
        invocation: &Invocation<'v, '_>,
        mut vars: Variables<'_, 'v>,
    ) -> Result<Json<'v>, Box<GraphQLError>> {
        let connector = &self.connector;
        let source = self.source.as_deref();
        let failure = |kind, context: Option<(u16, At<'_, '_>, &Variables<'_, '_>)>| {
            if !matches!(kind, ConnectorFailure::RequestLimit) {
                invocation.count_failure(kind, context.map(|(status, _, _)| status));
            }
            Box::new(self.failure(kind, context, &mut 0))
        };
        let mapping_failure = |reason: &'static str, context| {
            let mut error = failure(ConnectorFailure::Response, context);
            error.message = reason.into();
            error
        };
        let Some(http) = connector.http.as_ref() else {
            let mut problems = MappingProblems {
                executor: self,
                phase: "virtual",
                count: 0,
            };
            return Ok(invocation
                .selection
                .apply(Json::Object(Vec::new()).at(), &vars, &mut problems.count)
                .map_err(|reason| mapping_failure(reason, None))?
                .unwrap_or(Json::Null));
        };
        let mut problems = MappingProblems {
            executor: self,
            phase: "request",
            count: 0,
        };
        let request = request::build(
            source.map(|source| &source.http),
            self.override_url.as_ref(),
            http,
            &self.headers,
            invocation.incoming,
            &vars,
            &mut problems.count,
            |headers| {
                for rule in self
                    .configured_headers
                    .iter()
                    .flatten()
                    .flat_map(|rules| rules.iter())
                {
                    rule.apply(&invocation.header_context, headers)?;
                }
                Ok(())
            },
        )
        .map_err(|err| {
            self.log_failure(ConnectorFailure::Request, None, Some(&err));
            failure(ConnectorFailure::Request, None)
        })?;
        drop(problems);
        if let Some((key, limit)) = &self.budget {
            if let BudgetAdmission::Rejected { first } = invocation.operation.admit(key, *limit) {
                if first {
                    tracing::warn!(target: targets::EXECUTOR, subgraph = %self.subgraph, connector_source = source.map(|source| source.name.as_str()), coordinate = %self.coordinate, limit = *limit, "connector request budget exhausted");
                }
                return Err(failure(ConnectorFailure::RequestLimit, None));
            }
        }
        let send_failure = |(err, status): (ConnectorFailure, Option<u16>)| {
            failure(
                err,
                status.map(|status| (status, At::Built(&Json::Null), &vars)),
            )
        };
        let (shared, role);
        let single;
        let result = if let Some(requests) = invocation.in_flight_requests {
            let mut hasher = Xxh3::new();
            // never share across tls clients or let a larger response bypass a source's cap
            Arc::as_ptr(&self.client).hash(&mut hasher);
            self.response_size_limit.hash(&mut hasher);
            hash_request(
                request.method(),
                request.uri(),
                request.headers(),
                request.body(),
                &mut hasher,
            );
            let span = HttpInflightRequestSpan::for_connector(&self.url_template);
            (shared, role) = deduplicate(
                requests.claim(hasher.digest128()),
                invocation.timeout,
                &span,
                |_| (ConnectorFailure::Timeout, None),
                |timeout| {
                    Box::pin(async move {
                        use ConnectorFailure::{CircuitOpen, SlotTimeout, Timeout};
                        // joiners have their own deadlines and breakers
                        match self.send(request, timeout).await {
                            Err(err @ (Timeout | SlotTimeout | CircuitOpen, _)) => Err(err),
                            result => Ok(result),
                        }
                    })
                },
            )
            .instrument(span.span.clone())
            .await
            .map_err(send_failure)?;
            &shared.0
        } else {
            role = InFlightRole::Leader;
            single = self.send(request, invocation.timeout).await;
            &single
        };
        let (parts, data) = result.as_ref().map_err(|&err| send_failure(err))?;
        // the output refers to the response
        let data = At::Doc(keep(vars.documents, data.clone()));
        let status = parts.status.as_u16();
        vars.insert("status", Json::Number(status.into()));
        vars.insert(
            "response",
            header_variable(&parts.headers, &self.header_variables.response),
        );
        let mut problems = MappingProblems {
            executor: self,
            phase: "response",
            count: 0,
        };
        let success = connector
            .is_success
            .as_ref()
            .or_else(|| source.and_then(|source| source.is_success.as_ref()));
        let reason = if success.is_some() {
            "is_success"
        } else {
            "http_status"
        };
        let mapping_failure = |reason| mapping_failure(reason, Some((status, data, &vars)));
        let success = if let Some(selection) = success {
            match selection
                .apply(data, &vars, &mut problems.count)
                .map_err(mapping_failure)?
                .and_then(|value| value.at().as_bool())
            {
                Some(success) => success,
                None => {
                    problems.count += 1;
                    false
                }
            }
        } else {
            parts.status.is_success()
        };
        if success {
            Ok(invocation
                .selection
                .apply(data, &vars, &mut problems.count)
                .map_err(mapping_failure)?
                .unwrap_or(Json::Null))
        } else {
            if role == InFlightRole::Leader {
                tracing::debug!(target: targets::EXECUTOR, subgraph = %self.subgraph, connector_source = source.map(|source| source.name.as_str()), coordinate = %self.coordinate, http_status = status, reason, "connector response rejected");
            }
            // client errors are the api answering, only server errors count as a failed fetch
            if parts.status.is_server_error() {
                invocation.count_failure(ConnectorFailure::Status, Some(status));
            }
            Err(Box::new(self.failure(
                ConnectorFailure::Status,
                Some((status, data, &vars)),
                &mut problems.count,
            )))
        }
    }

    fn log_failure(
        &self,
        failure: ConnectorFailure,
        http_status: Option<u16>,
        reason: Option<&str>,
    ) {
        let connector_source = self.source.as_ref().map(|source| source.name.as_str());
        if matches!(
            failure,
            ConnectorFailure::Request
                | ConnectorFailure::SlotTimeout
                | ConnectorFailure::CircuitOpen
                | ConnectorFailure::RequestLimit
        ) {
            tracing::debug!(target: targets::EXECUTOR, subgraph = %self.subgraph, connector_source, coordinate = %self.coordinate, ?failure, http_status, reason, "connector request failed");
        } else {
            tracing::debug!(target: targets::HTTP_CLIENT, subgraph = %self.subgraph, connector_source, coordinate = %self.coordinate, ?failure, http_status, reason, "connector request failed");
        }
    }

    async fn send(
        &self,
        mut request: Request<Bytes>,
        timeout: Option<Duration>,
    ) -> ConnectorResult {
        let fail = |kind, status, reason| {
            self.log_failure(kind, status, reason);
            (kind, status)
        };
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let lookup = || {
            (self.max_connections > 0).then(|| {
                self.slots
                    .entry(http_origin(request.uri()))
                    .or_insert_with(|| Arc::new(Semaphore::new(self.max_connections)))
                    .clone()
            })
        };
        let slot = if self.static_origin {
            self.static_slot.get_or_init(lookup).clone()
        } else {
            lookup()
        };
        let remaining =
            || deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let send = async {
            let authority = self
                .static_origin
                .then(|| endpoint_host_port(request.uri()));
            let wait = self
                .telemetry
                .metrics
                .connection_limit
                .slot_wait(&self.subgraph, authority);
            let (_permit, _) = acquire_slot(slot.as_deref(), remaining(), &wait)
                .await
                .map_err(|_| fail(ConnectorFailure::SlotTimeout, None, None))?;
            if remaining().is_some_and(|time| time.is_zero()) {
                return Err(fail(ConnectorFailure::SlotTimeout, None, None));
            }
            let source = self.source.as_ref().map(|source| source.name.as_str());
            let span = HttpClientRequestSpan::for_connector(
                &request,
                &self.subgraph,
                source,
                &self.url_template,
                authority,
            );
            let mut capture = self.telemetry.metrics.http_client.capture_request(
                &request,
                request.body().len() as u64,
                Some(&self.subgraph),
                source,
                authority,
            );
            let started = Instant::now();
            let (result, size, error_type) = async {
                self.telemetry
                    .inject_context_into_http_headers(request.headers_mut());
                let result = async {
                    if let Some(signer) = &self.aws_signer {
                        // boxed so the aws credential future does not grow every connector call
                        let sign = Box::pin(signer.sign(&mut request));
                        let result = match deadline {
                            Some(deadline) => tokio::time::timeout_at(deadline, sign)
                                .await
                                .map_err(|_| {
                                    fail(ConnectorFailure::Timeout, None, Some("signing_timeout"))
                                })?,
                            None => sign.await,
                        };
                        result.map_err(|reason| {
                            fail(ConnectorFailure::Signing, None, Some(reason))
                        })?;
                    }
                    let response = self
                        .client
                        .request(request.map(Full::new), remaining())
                        .await
                        .map_err(|_| fail(ConnectorFailure::Timeout, None, Some("request_timeout")))?
                        .map_err(|err| {
                            // the client error only names its kind, the cause chain tells dns from tls
                            // from refused. none of it carries the url or headers
                            // but tls name errors quote the host, so dynamic origins get a fixed reason
                            let reason = if self.static_origin {
                                Cow::Owned(
                                    std::iter::successors(
                                        Some(&err as &dyn std::error::Error),
                                        |err| err.source(),
                                    )
                                    .map(ToString::to_string)
                                    .collect::<Vec<_>>()
                                    .join(": "),
                                )
                            } else if err.is_connect() {
                                Cow::Borrowed("connect_failed")
                            } else {
                                Cow::Borrowed("send_failed")
                            };
                            self.log_failure(ConnectorFailure::Transport, None, Some(&reason));
                            (ConnectorFailure::Transport, None)
                        })?;
                    let (parts, body) = response.into_parts();
                    let status = parts.status.as_u16();
                    tracing::debug!(target: targets::HTTP_CLIENT, subgraph = %self.subgraph, connector_source = source, coordinate = %self.coordinate, url_template = %self.url_template, status, "connector http request completed");
                    capture.record_connector_response_head(status, parts.version);
                    span.record("http.response.status_code", otel_int(status));
                    span.record(
                        "network.protocol.version",
                        crate::telemetry::utils::http::HttpVersionAsStr::as_static_str(
                            &parts.version,
                        ),
                    );
                    let (bytes, size) = response::read_http_body(
                        &parts.headers,
                        body,
                        self.response_size_limit,
                        deadline,
                    )
                    .await
                    .map_err(|(kind, reason)| fail(kind, Some(status), Some(reason)))?;
                    Ok::<_, (ConnectorFailure, Option<u16>)>((parts, bytes, size))
                }
                .await;
                match result {
                    Ok((parts, bytes, size)) => {
                        if parts.status.is_client_error() || parts.status.is_server_error() {
                            span.record_error(parts.status.as_str());
                        } else {
                            span.record("otel.status_code", "Ok");
                        }
                        span.record("http.response.body.size", otel_int(size));
                        (Ok((parts, bytes)), Some(size), None)
                    }
                    Err((kind, status)) => (
                        Err((kind, status)),
                        None,
                        Some(match kind {
                            ConnectorFailure::Timeout => "timeout",
                            ConnectorFailure::Signing => "aws_sig_v4",
                            ConnectorFailure::ResponseSizeLimit => "response_size_limit",
                            ConnectorFailure::Response => "response_body_error",
                            _ => "http_client_error",
                        }),
                    ),
                }
            }
            .instrument(span.span.clone())
            .await;
            if let Some(error) = error_type {
                span.record_error(error);
            }
            capture.finish_connector(size, started.elapsed(), error_type);
            // decode inside the breaker so garbage bodies count as failures
            let (parts, bytes) = result?;
            let data = response::decode(&parts.headers, &bytes).map_err(|(reason, position)| {
                let http_status = parts.status.as_u16();
                let (line, column) = position.map(|[line, column]| (line, column)).unzip();
                tracing::debug!(target: targets::HTTP_CLIENT, subgraph = %self.subgraph, connector_source = source, coordinate = %self.coordinate, failure = ?ConnectorFailure::Response, http_status, reason, line, column, "connector request failed");
                (ConnectorFailure::Response, Some(http_status))
            })?;
            Ok((parts, data))
        };
        if let Some(breaker) = &self.circuit_breaker {
            // the slot wait runs inside the breaker so an open circuit rejects without queueing
            let result = breaker
                .call(
                    async {
                        let fetched = send.await;
                        let failed = match &fetched {
                            Ok((parts, _)) => breaker.is_failure_status(parts.status),
                            Err((ConnectorFailure::ResponseSizeLimit, status)) => status
                                .and_then(|status| http::StatusCode::from_u16(status).ok())
                                .is_some_and(|status| breaker.is_failure_status(status)),
                            Err(_) => true,
                        };
                        if failed {
                            Err(fetched)
                        } else {
                            Ok(fetched)
                        }
                    },
                    |fetched| matches!(fetched, Err((ConnectorFailure::SlotTimeout, _))),
                )
                .await;
            let metrics = &self.telemetry.metrics.circuit_breaker;
            match result {
                Err(slot_timeout) => slot_timeout,
                Ok(Ok(fetched)) => fetched,
                Ok(Err(recloser::Error::Inner(fetched))) => {
                    metrics.count_failure(&self.subgraph);
                    fetched
                }
                Ok(Err(recloser::Error::Rejected)) => {
                    metrics.count_short_circuit(&self.subgraph);
                    Err(fail(ConnectorFailure::CircuitOpen, None, None))
                }
            }
        } else {
            send.await
        }
    }
}

impl HttpInflightRequestSpan {
    fn for_connector(template: &str) -> Self {
        if !is_level_enabled(Level::INFO) {
            return Self {
                span: disabled_span(),
            };
        }
        let span = tracing::info_span!(target: TARGET_NAME, "http.inflight",
            "hive.kind" = HiveSpanKind::HttpInflightRequest.as_str(),
            "otel.kind" = "Internal",
            "hive.inflight.role" = Empty,
            "hive.inflight.key" = Empty,
            "connector.url.template" = template,
        );
        Self { span }
    }
}

#[derive(Default)]
struct HeaderVariables {
    request: HashSet<String>,
    response: HashSet<String>,
    incoming: HashSet<HeaderName>,
    env: HashSet<String>,
    context: HashSet<String>,
}

impl HeaderVariables {
    fn new(
        connector: &Connector,
        source: Option<&Source>,
        headers: &[Header],
        has_override_url: bool,
    ) -> Self {
        let mut variables = Self::default();
        let source_http = source
            .filter(|_| connector.http.is_some())
            .map(|source| &source.http);
        let errors = source
            .and_then(|source| source.errors.as_ref())
            .into_iter()
            .chain(connector.errors.as_ref())
            .flat_map(|errors| errors.message.iter().chain(&errors.extensions));
        let references = connector
            .request_selections(source_http, !has_override_url)
            .chain(source.and_then(|source| source.is_success.as_ref()))
            .chain(connector.is_success.as_ref())
            .chain(errors)
            .flat_map(Selection::variable_paths);
        for reference in references {
            if let Some(name) = reference.path.first() {
                match reference.variable.as_str() {
                    "env" => {
                        variables.env.insert(name.clone());
                    }
                    "context" => {
                        variables.context.insert(name.clone());
                    }
                    _ => {}
                }
            }
            if let [headers, name, ..] = reference.path.as_slice() {
                if headers == "headers" {
                    match reference.variable.as_str() {
                        "request" => {
                            variables.request.insert(name.clone());
                        }
                        "response" => {
                            variables.response.insert(name.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
        for header in headers {
            if let HeaderValue::From(name) = &header.value {
                variables.incoming.insert(name.clone());
            }
        }
        variables.incoming.extend(
            variables
                .request
                .iter()
                .filter_map(|name| HeaderName::try_from(name.as_str()).ok()),
        );
        variables
    }
}

fn header_variable(headers: &HeaderMap, allowed: &HashSet<String>) -> Json<'static> {
    let headers = headers
        .keys()
        .filter(|name| allowed.contains(name.as_str()))
        .map(|name| {
            let values = headers
                .get_all(name)
                .iter()
                .filter_map(|value| std::str::from_utf8(value.as_bytes()).ok())
                .map(|value| Json::String(value.to_owned().into()))
                .collect();
            (Cow::Owned(name.to_string()), Json::Array(values))
        })
        .collect();
    Json::Object(vec![("headers".into(), Json::Object(headers))])
}

struct MappingProblems<'a> {
    executor: &'a ConnectorExecutor,
    phase: &'static str,
    count: usize,
}

impl Drop for MappingProblems<'_> {
    fn drop(&mut self) {
        if self.count != 0 {
            // messages and paths can contain values from the upstream response.
            tracing::debug!(target: targets::EXECUTOR,
                subgraph = %self.executor.subgraph,
                connector_source = self.executor.source.as_ref().map(|source| source.name.as_str()),
                coordinate = %self.executor.coordinate,
                phase = self.phase,
                count = self.count,
                "connector mapping reported problems"
            );
        }
    }
}
