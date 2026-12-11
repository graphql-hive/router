mod entity;
mod operation;
mod request;
mod response;

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{Arc, LazyLock, OnceLock},
    time::Duration,
};

use bytes::Bytes;
use dashmap::DashMap;
use futures::future::join_all;
use graphql_tools::{
    parser::parse_query,
    static_graphql::{query as gql, schema},
};
use http::{
    header, response::Parts, HeaderMap, HeaderName, HeaderValue as HttpHeaderValue, Request, Uri,
};
use http_body_util::Full;
use hyper::body::Body;
use serde_json::{json, Map, Value};
use tokio::{sync::Semaphore, time::Instant};
use tracing::Instrument;

use crate::{
    config::{
        connectors::parse_override_url, headers::RequestHeaderRule,
        traffic_shaping::AcceptEncodingConfig,
    },
    executor::{
        execution::client_request_details::ClientRequestDetails,
        headers::{connector::ConnectorHeaderRule, request::RequestExpressionContext},
        hooks::on_supergraph_load::SupergraphOptions,
        introspection::schema::SchemaMetadata,
        response::{
            graphql_error::{GraphQLError, GraphQLErrorPath},
            subgraph_response::SubgraphResponse,
        },
    },
    query_planner::connectors::{
        expand::SyntheticSubgraph,
        mapping::{Selection, Variables},
        Connector, ConnectorGraph, Header, HeaderValue, Source,
    },
    telemetry::{
        logging::targets,
        traces::spans::{connector::operation_span, http_request::HttpClientRequestSpan, otel_int},
        TelemetryContext,
    },
    vrl::expressions::DurationOrProgram,
};

use super::{
    common::SubgraphExecutionRequest,
    error::SubgraphExecutorError,
    http::{accept_encoding_header, acquire_slot, endpoint_host_port, HttpClientProvider},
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
    mapping_config: Value,
    env: Value,
    service: String,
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
enum ConnectorFailure {
    Request,
    Response,
    Transport,
    Timeout,
    CircuitOpen,
    RequestLimit,
    ResponseSizeLimit,
    Status,
}

static DEFAULT_ACCEPT_ENCODING: LazyLock<Option<HttpHeaderValue>> =
    LazyLock::new(|| accept_encoding_header(&AcceptEncodingConfig::default()));

type InputObjects = HashMap<String, Vec<schema::InputValue>>;
type CompiledHeaders = Arc<[ConnectorHeaderRule]>;

#[derive(Default)]
pub(super) struct ConnectorBuildCache {
    tls_clients: HashMap<String, Arc<HttpClientProvider>>,
    global_headers: Option<CompiledHeaders>,
    source_headers: HashMap<String, CompiledHeaders>,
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

struct Invocation<'a> {
    incoming: &'a HeaderMap,
    header_context: RequestExpressionContext<'a>,
    timeout: Option<Duration>,
    operation: &'a ConnectorOperationState<'a>,
}

impl ConnectorExecutor {
    pub(super) fn service(&self) -> &str {
        &self.service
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
            &self.service,
            self.source.as_ref().map(|source| source.name.as_str()),
            &self.coordinate,
        )
    }

    pub(super) async fn execute(
        &self,
        request: SubgraphExecutionRequest<'_>,
        timeout: Option<Duration>,
        state: &ConnectorOperationState<'_>,
        client_request: &ClientRequestDetails<'_>,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        let parsed;
        let document = match state.parsed_fetch(request.query) {
            Some(document) => document.as_ref(),
            None => {
                parsed = parse_operation(request.query);
                parsed.as_ref()
            }
        }
        .ok_or(SubgraphExecutorError::ConnectorInvalidOperation(
            "the fetch document could not be parsed",
        ))?;
        let operation = operation::Operation::new(document, &request).map_err(|_| {
            SubgraphExecutorError::ConnectorInvalidOperation(
                "the fetch operation could not be read",
            )
        })?;
        let (mutation, selections, _) = operation.root().map_err(|_| {
            SubgraphExecutorError::ConnectorInvalidOperation("the fetch has no query or mutation")
        })?;
        let root_type = (if mutation {
            &self.schema.mutation_type_name
        } else {
            &self.schema.query_type_name
        })
        .as_deref()
        .ok_or(SubgraphExecutorError::ConnectorInvalidOperation(
            "the schema has no root type for the fetch",
        ))?;
        let fields = operation.fields([selections], &self.schema, root_type);
        let context = if self.header_variables.context.is_empty() {
            Map::new()
        } else {
            let context = state
                .request_context()
                .read_lock()
                .map_err(SubgraphExecutorError::ConnectorRequestContextUnavailable)?;
            self.header_variables
                .context
                .iter()
                .filter_map(|key| {
                    let value = sonic_rs::from_value(context.custom.get(key)?).ok()?;
                    Some((key.clone(), value))
                })
                .collect()
        };
        let mut vars = Variables::from([
            (
                "request".into(),
                header_variable(&request.headers, &self.header_variables.request),
            ),
            ("context".into(), Value::Object(context)),
            ("args".into(), json!({})),
            ("this".into(), json!({})),
            ("batch".into(), json!([])),
        ]);
        // apollo treats these namespaces as empty when no values are supplied.
        vars.insert_borrowed("config".into(), &self.mapping_config);
        vars.insert_borrowed("env".into(), &self.env);
        let invocation = Invocation {
            incoming: &request.headers,
            header_context: RequestExpressionContext {
                subgraph_name: &self.service,
                client_request,
            },
            timeout,
            operation: state,
        };
        let (entities, fields): (Vec<_>, Vec<_>) = fields
            .into_iter()
            .partition(|(_, group)| group[0].name == "_entities");
        let (mut data, mut errors) = if entities.is_empty() {
            (Map::new(), Vec::new())
        } else {
            self.entities(&operation, entities, &vars, &invocation)
                .await?
        };
        let mut calls = fields.into_iter().map(|(key, group)| {
            let operation = &operation;
            let invocation = &invocation;
            let mut vars = vars.clone();
            async move {
                let field = group[0];
                let mut untyped = operation::Untyped::new(&self.interface_objects);
                if field.name == "__typename" {
                    return (key, Ok(Value::from(root_type)), untyped);
                }
                vars.insert(
                    "args".into(),
                    operation.arguments(field, &self.arguments, &self.input_objects),
                );
                let result = self.invoke(invocation, vars).await;
                let result = result.map(|mapped| {
                    let field_type = self
                        .schema
                        .get_type_fields(root_type)
                        .and_then(|fields| fields.get(&field.name));
                    operation.project(&mapped, &group, &self.schema, field_type, &mut untyped)
                });
                (key, result, untyped)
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
            if !untyped.found.is_empty() {
                let mut path = GraphQLErrorPath::with_capacity(1);
                path.push_field(key);
                self.push_untyped_errors(&mut errors, &path, untyped);
            }
            let value = match result {
                Ok(value) => value,
                Err(mut err) => {
                    let mut path = GraphQLErrorPath::with_capacity(1);
                    path.push_field(key);
                    err.path = Some(path);
                    errors.push(*err);
                    Value::Null
                }
            };
            data.insert(key.to_owned(), value);
        }
        // json! would deep copy data via to_value, so build the wrapper by moving it
        let bytes =
            Value::Object(Map::from_iter([("data".into(), Value::Object(data))])).to_string();
        let mut result = SubgraphResponse::deserialize_from_bytes(
            bytes.into_bytes().into(),
            request.custom_scalar_paths,
        )?;
        result.errors = (!errors.is_empty()).then_some(errors);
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
    ) -> Result<Self, SubgraphExecutorError> {
        let connector = graph
            .connectors
            .get(synthetic.connector_index)
            .ok_or_else(|| {
                SubgraphExecutorError::ConnectorBuildFailure(
                    name.clone(),
                    "missing connector".into(),
                )
            })?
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
        let configured_headers = if connector.http.is_some() {
            let config = &options.headers.connector;
            let compile = |rules: &[RequestHeaderRule]| {
                rules
                    .iter()
                    .map(|rule| {
                        ConnectorHeaderRule::compile(rule).map_err(|err| {
                            SubgraphExecutorError::ConnectorBuildFailure(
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
        let override_url = source_config
            .and_then(|config| config.override_url.as_deref())
            .map(|url| {
                parse_override_url(url).ok_or_else(|| {
                    SubgraphExecutorError::ConnectorBuildFailure(
                        source_key.clone().unwrap_or_default(),
                        "invalid source URL override".into(),
                    )
                })
            })
            .transpose()?;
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
                    return Err(SubgraphExecutorError::ConnectorBuildFailure(
                        key.clone(),
                        "client authentication requires a static HTTPS origin".into(),
                    ));
                }
            }
            match cache.tls_clients.entry(key.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    if tls.insecure_skip_ca_verification {
                        tracing::warn!(target: targets::SUPERGRAPH, source = %key, "connector source disables TLS certificate verification");
                    }
                    let client = HttpClientProvider::new(
                        traffic,
                        Some(tls),
                        traffic.all.pool_idle_timeout,
                        false,
                    )
                    .map_err(|err| {
                        SubgraphExecutorError::ConnectorBuildFailure(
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
        let mapping_config = Value::Object(
            source_config.map_or_else(Map::new, |config| config.mapping_config.clone()),
        );
        let header_variables = HeaderVariables::new(
            &connector,
            source.as_deref(),
            &headers,
            override_url.is_some(),
        );
        let env = Value::Object(
            header_variables
                .env
                .iter()
                .filter_map(|key| {
                    std::env::var(key)
                        .ok()
                        .map(|value| (key.clone(), Value::String(value)))
                })
                .collect(),
        );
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
        Ok(Self {
            connector,
            url_template,
            static_origin,
            source,
            override_url,
            mapping_config,
            env,
            service: synthetic.origin_name.clone(),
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

    async fn invoke(
        &self,
        invocation: &Invocation<'_>,
        mut vars: Variables<'_>,
    ) -> Result<Value, Box<GraphQLError>> {
        let connector = &self.connector;
        let source = self.source.as_deref();
        let Some(http) = connector.http.as_ref() else {
            let mut problems = MappingProblems {
                executor: self,
                phase: "virtual",
                count: 0,
            };
            return Ok(
                evaluate(&connector.selection, &json!({}), &vars, &mut problems.count)
                    .unwrap_or(Value::Null),
            );
        };
        let failure = |kind, context: Option<(u16, &Value, &Variables<'_>)>| {
            Box::new(response::failure(self, kind, context, &mut 0))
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
            self.log_failure(ConnectorFailure::Request, Some(&err));
            failure(ConnectorFailure::Request, None)
        })?;
        drop(problems);
        if let Some((key, limit)) = &self.budget {
            if let BudgetAdmission::Rejected { first } = invocation.operation.admit(key, *limit) {
                if first {
                    tracing::debug!(target: targets::GRAPHQL_EXECUTION, subgraph = %self.service, source = self.source.as_ref().map(|source| source.name.as_str()), "connector request budget exhausted");
                }
                return Err(failure(ConnectorFailure::RequestLimit, None));
            }
        }
        let (parts, data) =
            self.send(request, invocation.timeout)
                .await
                .map_err(|(err, status)| {
                    failure(err, status.map(|status| (status, &Value::Null, &vars)))
                })?;
        let status = parts.status.as_u16();
        vars.insert("status".into(), Value::from(status));
        vars.insert(
            "response".into(),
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
        let success = success.map_or_else(
            || parts.status.is_success(),
            |selection| match evaluate(selection, &data, &vars, &mut problems.count) {
                Some(Value::Bool(success)) => success,
                _ => {
                    problems.count += 1;
                    false
                }
            },
        );
        if success {
            Ok(
                evaluate(&connector.selection, &data, &vars, &mut problems.count)
                    .unwrap_or(Value::Null),
            )
        } else {
            Err(Box::new(response::failure(
                self,
                ConnectorFailure::Status,
                Some((status, &data, &vars)),
                &mut problems.count,
            )))
        }
    }

    fn log_failure(&self, failure: ConnectorFailure, reason: Option<&str>) {
        tracing::debug!(target: targets::GRAPHQL_EXECUTION, subgraph = %self.service, source = self.source.as_ref().map(|source| source.name.as_str()), coordinate = %self.coordinate, ?failure, reason, "connector request failed");
    }

    async fn send(
        &self,
        mut request: Request<Full<Bytes>>,
        timeout: Option<Duration>,
    ) -> Result<(Parts, Value), (ConnectorFailure, Option<u16>)> {
        let fail = |kind, status| {
            self.log_failure(kind, None);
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
        let authority = self
            .static_origin
            .then(|| endpoint_host_port(request.uri()));
        let wait = self
            .telemetry
            .metrics
            .connection_limit
            .slot_wait_attributed(&self.service, authority);
        let (_permit, _) = acquire_slot(slot.as_deref(), remaining(), &wait)
            .await
            .map_err(|_| fail(ConnectorFailure::Timeout, None))?;
        if remaining().is_some_and(|time| time.is_zero()) {
            return Err(fail(ConnectorFailure::Timeout, None));
        }
        let send = async {
            let authority = self
                .static_origin
                .then(|| endpoint_host_port(request.uri()));
            let source = self.source.as_ref().map(|source| source.name.as_str());
            let span = HttpClientRequestSpan::for_connector(
                &request,
                &self.service,
                source,
                &self.url_template,
                authority,
            );
            let mut capture = self.telemetry.metrics.http_client.capture_attributed(
                &request,
                request.body().size_hint().exact().unwrap_or_default(),
                Some(&self.service),
                source,
                authority,
            );
            let started = Instant::now();
            let (result, size, error_type) = async {
                self.telemetry
                    .inject_context_into_http_headers(request.headers_mut());
                if let Some(value) = DEFAULT_ACCEPT_ENCODING.as_ref() {
                    request
                        .headers_mut()
                        .entry(header::ACCEPT_ENCODING)
                        .or_insert_with(|| value.clone());
                }
                let result = async {
                    let response = self
                        .client
                        .request(request, remaining())
                        .await
                        .map_err(|_| fail(ConnectorFailure::Timeout, None))?
                        .map_err(|_| fail(ConnectorFailure::Transport, None))?;
                    let (parts, body) = response.into_parts();
                    let status = parts.status.as_u16();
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
                    .map_err(|kind| fail(kind, Some(status)))?;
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
            let data = response::decode(&parts.headers, &bytes).map_err(|err| {
                self.log_failure(ConnectorFailure::Response, Some(&err));
                (ConnectorFailure::Response, Some(parts.status.as_u16()))
            })?;
            Ok((parts, data))
        };
        if let Some(breaker) = &self.circuit_breaker {
            let result = breaker
                .call(async {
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
                })
                .await;
            let metrics = &self.telemetry.metrics.circuit_breaker;
            match result {
                Ok(fetched) => fetched,
                Err(recloser::Error::Inner(fetched)) => {
                    metrics.count_failure(&self.service);
                    fetched
                }
                Err(recloser::Error::Rejected) => {
                    metrics.count_short_circuit(&self.service);
                    Err(fail(ConnectorFailure::CircuitOpen, None))
                }
            }
        } else {
            send.await
        }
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
        let mut record = |selection: &Selection| {
            for reference in selection.variable_paths() {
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
        };
        record(&connector.selection);
        for errors in source
            .and_then(|source| source.errors.as_ref())
            .into_iter()
            .chain(connector.errors.as_ref())
        {
            errors
                .message
                .iter()
                .chain(&errors.extensions)
                .for_each(&mut record);
        }
        source
            .and_then(|source| source.is_success.as_ref())
            .into_iter()
            .chain(connector.is_success.as_ref())
            .for_each(&mut record);
        if let Some(http) = &connector.http {
            http.url
                .expressions()
                .chain(&http.path)
                .chain(&http.query_params)
                .chain(&http.body)
                .for_each(&mut record);
            if let Some(source) = source {
                if !has_override_url {
                    source.http.base_url.expressions().for_each(&mut record);
                }
                source
                    .http
                    .path
                    .iter()
                    .chain(&source.http.query_params)
                    .for_each(&mut record);
            }
        }
        for header in headers {
            match &header.value {
                HeaderValue::From(name) => {
                    variables.incoming.insert(name.clone());
                }
                HeaderValue::Value(template) => template.expressions().for_each(&mut record),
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

fn header_variable(headers: &HeaderMap, allowed: &HashSet<String>) -> Value {
    let headers = headers
        .keys()
        .filter(|name| allowed.contains(name.as_str()))
        .map(|name| {
            let values = headers
                .get_all(name)
                .iter()
                .filter_map(|value| std::str::from_utf8(value.as_bytes()).ok())
                .map(Value::from)
                .collect();
            (name.to_string(), Value::Array(values))
        })
        .collect::<Map<_, _>>();
    json!({"headers": headers})
}

fn evaluate(
    selection: &Selection,
    input: &Value,
    vars: &Variables<'_>,
    count: &mut usize,
) -> Option<Value> {
    let (value, problems) = selection.apply(input, vars);
    *count += problems.len();
    value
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
            tracing::debug!(target: targets::GRAPHQL_EXECUTION,
                subgraph = %self.executor.service,
                source = self.executor.source.as_ref().map(|source| source.name.as_str()),
                coordinate = %self.executor.coordinate,
                phase = self.phase,
                count = self.count,
                "connector mapping reported problems"
            );
        }
    }
}
