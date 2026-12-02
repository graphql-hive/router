mod operation;
mod request;
mod response;

use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    sync::{Arc, LazyLock},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use futures::{future::join_all, stream::BoxStream};
use graphql_tools::static_graphql::schema;
use http::{
    header, response::Parts, HeaderMap, HeaderName, HeaderValue as HttpHeaderValue, Request, Uri,
};
use http_body_util::Full;
use serde_json::{json, Map, Value};
use tokio::{sync::Semaphore, time::Instant};

use crate::{
    config::traffic_shaping::AcceptEncodingConfig,
    executor::{
        introspection::schema::SchemaMetadata,
        plugin_context::PluginRequestState,
        response::{graphql_error::GraphQLError, subgraph_response::SubgraphResponse},
    },
    query_planner::connectors::{
        expand::SyntheticSubgraph,
        mapping::{Problem, Selection, Variables},
        Connector, ConnectorGraph, Header, HeaderValue, Source,
    },
    telemetry::{logging::targets, TelemetryContext},
};

use super::{
    common::{SubgraphExecutionRequest, SubgraphExecutor},
    error::SubgraphExecutorError,
    http::{
        accept_encoding_header, acquire_slot, decode_content_encoding, endpoint_host_port,
        read_body, until, HttpClientProvider,
    },
    map::{http_origin, SubgraphCircuitBreaker},
};

pub(super) struct ConnectorExecutor {
    name: String,
    connector: Arc<Connector>,
    source: Option<Arc<Source>>,
    service: String,
    coordinate: String,
    schema: Arc<SchemaMetadata>,
    arguments: Vec<schema::InputValue>,
    input_objects: Arc<InputObjects>,
    headers: Vec<Header>,
    header_variables: HeaderVariables,
    client: Arc<HttpClientProvider>,
    max_connections: usize,
    slots: Arc<DashMap<String, Arc<Semaphore>>>,
    telemetry: Arc<TelemetryContext>,
    circuit_breaker: Option<SubgraphCircuitBreaker>,
    endpoint: Uri,
}

#[derive(Debug, Clone, Copy)]
enum ConnectorFailure {
    Request,
    Response,
    Transport,
    Timeout,
    CircuitOpen,
    Status,
}

static DEFAULT_ACCEPT_ENCODING: LazyLock<Option<HttpHeaderValue>> =
    LazyLock::new(|| accept_encoding_header(&AcceptEncodingConfig::default()));

type InputObjects = HashMap<String, Vec<schema::InputValue>>;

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

fn connector_error(message: &str) -> SubgraphExecutorError {
    SubgraphExecutorError::ConnectorExecutionError(message.to_owned())
}

#[async_trait]
impl SubgraphExecutor for ConnectorExecutor {
    fn executor_name(&self) -> &str {
        "connector"
    }

    fn endpoint(&self) -> &Uri {
        &self.endpoint
    }

    async fn execute<'a>(
        &self,
        request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
        _plugin_req_state: Option<&'a PluginRequestState<'a>>,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        let operation = operation::Operation::parse(&request)
            .map_err(|_| connector_error("Invalid connector operation"))?;
        let (mutation, selections, _) = operation
            .root()
            .map_err(|_| connector_error("Invalid connector operation"))?;
        let root_type = (if mutation {
            &self.schema.mutation_type_name
        } else {
            &self.schema.query_type_name
        })
        .as_deref()
        .ok_or_else(|| connector_error("Missing connector root type"))?;
        let fields = operation.fields([selections], &self.schema, root_type);
        if fields.iter().any(|(_, group)| group[0].name == "_entities") {
            return Err(connector_error(
                "Connector entity execution is not implemented",
            ));
        }
        let request_var = header_variable(&request.headers, &self.header_variables.request);
        let mut calls = fields.into_iter().map(|(key, group)| {
            let operation = &operation;
            let incoming = &request.headers;
            let request_var = &request_var;
            async move {
                let field = group[0];
                if field.name == "__typename" {
                    return (key, Ok(Value::from(root_type)));
                }
                let args = || {
                    self.arguments
                        .iter()
                        .filter_map(|arg| {
                            let value = field
                                .arguments
                                .iter()
                                .find(|(name, _)| *name == arg.name)
                                .and_then(|(_, value)| operation.value(value))
                                .or_else(|| operation.value(arg.default_value.as_ref()?))?;
                            Some((
                                arg.name.clone(),
                                operation::coerce(
                                    operation,
                                    &self.input_objects,
                                    value,
                                    &arg.value_type,
                                    0,
                                ),
                            ))
                        })
                        .collect::<Map<_, _>>()
                };
                let vars = Variables::from([
                    ("args".into(), Value::Object(args())),
                    ("request".into(), request_var.clone()),
                    // apollo treats these namespaces as empty when no values are supplied.
                    ("config".into(), json!({})),
                    ("context".into(), json!({})),
                    ("env".into(), json!({})),
                    ("this".into(), json!({})),
                    ("batch".into(), json!([])),
                ]);
                let result = self.invoke(key, incoming, vars, timeout).await;
                let result = result.map(|mapped| {
                    let ty = self
                        .schema
                        .get_type_fields(root_type)
                        .and_then(|fields| fields.get(&field.name))
                        .map_or("", |field| &field.output_type_name);
                    operation.project(&mapped, &group, &self.schema, ty)
                });
                (key, result)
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
        let mut data = Map::new();
        let mut errors = Vec::new();
        for (key, result) in results {
            let value = match result {
                Ok(value) => value,
                Err(err) => {
                    errors.push(*err);
                    Value::Null
                }
            };
            data.insert(key.to_owned(), value);
        }
        let bytes = serde_json::to_vec(&json!({"data": data})).expect("connector data is JSON");
        let mut result =
            SubgraphResponse::deserialize_from_bytes(bytes.into(), request.custom_scalar_paths)?;
        result.errors = (!errors.is_empty()).then_some(errors);
        Ok(result)
    }

    async fn subscribe<'a>(
        &self,
        _request: SubgraphExecutionRequest<'a>,
        _timeout: Option<Duration>,
    ) -> Result<
        BoxStream<'static, Result<SubgraphResponse<'static>, SubgraphExecutorError>>,
        SubgraphExecutorError,
    > {
        Err(connector_error("Connector subscriptions are not supported"))
    }
}

impl ConnectorExecutor {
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
    ) -> Self {
        let connector = graph.connectors[synthetic.connector_index].clone();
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
        let header_variables = HeaderVariables::new(&connector, source.as_deref(), &headers);
        Self {
            name,
            connector,
            source,
            service: synthetic.origin_name.clone(),
            coordinate: synthetic.coordinate.clone(),
            schema,
            arguments,
            input_objects,
            headers,
            header_variables,
            client,
            max_connections,
            slots,
            telemetry,
            circuit_breaker,
            endpoint: Uri::default(),
        }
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
        key: &str,
        incoming: &HeaderMap,
        mut vars: Variables,
        timeout: Option<Duration>,
    ) -> Result<Value, Box<GraphQLError>> {
        let connector = &self.connector;
        let source = self.source.as_deref();
        let Some(http) = connector.http.as_ref() else {
            return Ok(evaluate(&connector.selection, &json!({}), &vars).unwrap_or(Value::Null));
        };
        let failure = |kind, context: Option<(u16, &Value, &Variables)>| {
            Box::new(response::failure(self, key, kind, context))
        };
        let request = request::build(
            source.map(|source| &source.http),
            http,
            &self.headers,
            incoming,
            &vars,
        )
        .map_err(|err| {
            self.log_failure(ConnectorFailure::Request, &err);
            failure(ConnectorFailure::Request, None)
        })?;
        let (parts, body) = self.send(request, timeout).await.map_err(|(err, status)| {
            failure(err, status.map(|status| (status, &Value::Null, &vars)))
        })?;
        let status = parts.status.as_u16();
        vars.insert("status".into(), Value::from(status));
        vars.insert(
            "response".into(),
            header_variable(&parts.headers, &self.header_variables.response),
        );
        let data = response::decode(&parts.headers, &body).map_err(|err| {
            self.log_failure(ConnectorFailure::Response, &err);
            failure(
                ConnectorFailure::Response,
                Some((status, &Value::Null, &vars)),
            )
        })?;
        let success = connector
            .is_success
            .as_ref()
            .or_else(|| source.and_then(|source| source.is_success.as_ref()));
        let success = success.map_or_else(
            || parts.status.is_success(),
            |selection| match evaluate(selection, &data, &vars) {
                Some(Value::Bool(success)) => success,
                _ => {
                    tracing::debug!(coordinate = %self.coordinate, "connector isSuccess did not evaluate to a boolean");
                    false
                }
            },
        );
        if success {
            Ok(evaluate(&connector.selection, &data, &vars).unwrap_or(Value::Null))
        } else {
            Err(failure(
                ConnectorFailure::Status,
                Some((status, &data, &vars)),
            ))
        }
    }

    fn log_failure(&self, failure: ConnectorFailure, reason: &dyn Debug) {
        tracing::error!(target: targets::GRAPHQL_EXECUTION, subgraph = %self.service, coordinate = %self.coordinate, ?failure, ?reason, "connector request failed");
    }

    async fn send(
        &self,
        mut request: Request<Full<Bytes>>,
        timeout: Option<Duration>,
    ) -> Result<(Parts, Bytes), (ConnectorFailure, Option<u16>)> {
        let fail = |kind, status, reason: &dyn Debug| {
            self.log_failure(kind, reason);
            (kind, status)
        };
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let slot = (self.max_connections > 0).then(|| {
            self.slots
                .entry(http_origin(request.uri()))
                .or_insert_with(|| Arc::new(Semaphore::new(self.max_connections)))
                .clone()
        });
        let remaining =
            || deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let (host, port) = endpoint_host_port(request.uri());
        let wait = self
            .telemetry
            .metrics
            .connection_limit
            .slot_wait(&self.name, host, port);
        let (_permit, _) = acquire_slot(slot.as_deref(), remaining(), &wait)
            .await
            .map_err(|err| fail(ConnectorFailure::Timeout, None, &err))?;
        if remaining().is_some_and(|time| time.is_zero()) {
            return Err(fail(
                ConnectorFailure::Timeout,
                None,
                &"deadline elapsed before send",
            ));
        }
        let send = async {
            if let Some(value) = DEFAULT_ACCEPT_ENCODING.as_ref() {
                request
                    .headers_mut()
                    .entry(header::ACCEPT_ENCODING)
                    .or_insert_with(|| value.clone());
            }
            let response = self
                .client
                .request(request, remaining())
                .await
                .map_err(|err| fail(ConnectorFailure::Timeout, None, &err))?
                .map_err(|err| fail(ConnectorFailure::Transport, None, &err))?;
            let (parts, body) = response.into_parts();
            let status = Some(parts.status.as_u16());
            let bytes = until(deadline, read_body(body))
                .await
                .map_err(|err| fail(ConnectorFailure::Timeout, status, &err))?
                .map_err(|err| fail(ConnectorFailure::Response, status, &err))?;
            let bytes = decode_content_encoding(&parts.headers, bytes)
                .map_err(|err| fail(ConnectorFailure::Response, status, &err))?;
            Ok((parts, bytes))
        };
        if let Some(breaker) = &self.circuit_breaker {
            let mut result = None;
            let status = breaker
                .recloser
                .call(async {
                    let fetched = send.await;
                    let failed = fetched.as_ref().map_or(true, |(parts, _)| {
                        breaker
                            .error_status_codes
                            .iter()
                            .any(|code| code.matches(parts.status))
                    });
                    result = Some(fetched);
                    if failed {
                        Err(())
                    } else {
                        Ok(())
                    }
                })
                .await;
            match status {
                Err(recloser::Error::Rejected) => Err(fail(
                    ConnectorFailure::CircuitOpen,
                    None,
                    &"circuit breaker rejected",
                )),
                _ => result.expect("breaker ran the request"),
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
}

impl HeaderVariables {
    fn new(connector: &Connector, source: Option<&Source>, headers: &[Header]) -> Self {
        let mut variables = Self::default();
        let mut record = |selection: &Selection| {
            for reference in selection.variable_paths() {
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
                source
                    .http
                    .base_url
                    .expressions()
                    .chain(&source.http.path)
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

fn evaluate(selection: &Selection, input: &Value, vars: &Variables) -> Option<Value> {
    let (value, problems) = selection.apply(input, vars);
    record_problems(&problems);
    value
}

fn record_problems(problems: &[Problem]) {
    if !problems.is_empty() {
        // messages and paths can contain values from the upstream response.
        tracing::debug!(
            count = problems.len(),
            "connector mapping reported problems"
        );
    }
}
