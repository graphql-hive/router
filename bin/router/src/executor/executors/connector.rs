mod operation;
mod request;
mod response;

use std::{collections::HashSet, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use futures::{future::join_all, stream::BoxStream};
use graphql_tools::static_graphql::schema;
use http::{response::Parts, HeaderMap, Request, Uri};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use serde_json::{json, Map, Value};
use tokio::{sync::Semaphore, time::Instant};

use crate::{
    executor::{
        introspection::schema::SchemaMetadata,
        plugin_context::PluginRequestState,
        response::{graphql_error::GraphQLError, subgraph_response::SubgraphResponse},
    },
    query_planner::connectors::{
        expand::SyntheticSubgraph,
        mapping::{Problem, Selection, Variables},
        Connector, ConnectorDefinitions, HeaderValue, Source,
    },
    telemetry::TelemetryContext,
};

use super::{
    common::{SubgraphExecutionRequest, SubgraphExecutor},
    error::SubgraphExecutorError,
    http::{acquire_slot, endpoint_host_port, until, HttpClientProvider},
    map::{http_origin, SubgraphCircuitBreaker},
};

const MAX_CONNECTOR_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct ConnectorExecutor {
    pub name: String,
    pub definitions: Arc<ConnectorDefinitions>,
    pub schema: Arc<SchemaMetadata>,
    pub arguments: Vec<schema::InputValue>,
    pub document: Arc<schema::Document>,
    pub header_variables: HeaderVariables,
    pub client: Arc<HttpClientProvider>,
    pub max_connections: usize,
    pub slots: Arc<DashMap<String, Arc<Semaphore>>>,
    pub telemetry: Arc<TelemetryContext>,
    pub circuit_breaker: Option<SubgraphCircuitBreaker>,
    pub endpoint: Uri,
}

#[derive(Debug, Clone, Copy)]
enum ConnectorFailure {
    Request,
    Response,
    Transport,
    Timeout,
    Limit,
    CircuitOpen,
    Status,
    Unsupported,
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
        let SyntheticSubgraph {
            origin_graph,
            connector_index,
            ..
        } = &self.definitions.synthetic[&self.name];
        let graph = &self.definitions.graphs[origin_graph];
        let connector = &graph.connectors[*connector_index];
        let source = connector
            .source
            .as_ref()
            .and_then(|name| graph.sources.get(name));
        let occurrence = graph.connectors[..*connector_index]
            .iter()
            .filter(|other| other.position == connector.position)
            .count();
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
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let request_var = header_variable(&request.headers, &self.header_variables.request);
        let mut calls = fields.into_iter().map(|(key, group)| {
            let operation = &operation;
            let incoming = &request.headers;
            let request_var = &request_var;
            let service = graph.subgraph.as_str();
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
                                    &self.document,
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
                let result = if connector.position.field_name.as_deref() != Some(&field.name) {
                    Err(Box::new(response::failure(
                        connector,
                        source,
                        service,
                        occurrence,
                        key,
                        ConnectorFailure::Unsupported,
                        None,
                    )))
                } else {
                    self.invoke(
                        connector, source, service, occurrence, key, incoming, vars, deadline,
                    )
                    .await
                };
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
    async fn invoke(
        &self,
        connector: &Connector,
        source: Option<&Source>,
        service: &str,
        occurrence: usize,
        key: &str,
        incoming: &HeaderMap,
        mut vars: Variables,
        deadline: Option<Instant>,
    ) -> Result<Value, Box<GraphQLError>> {
        let Some(http) = connector.http.as_ref() else {
            return Ok(evaluate(&connector.selection, &json!({}), &vars).unwrap_or(Value::Null));
        };
        let failure = |kind, context: Option<(u16, &Value, &Variables)>| {
            Box::new(response::failure(
                connector, source, service, occurrence, key, kind, context,
            ))
        };
        let request = request::build(source.map(|source| &source.http), http, incoming, &vars)
            .map_err(|err| failure(err, None))?;
        let (parts, body) = self
            .send(request, deadline)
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
        let data = response::decode(&parts.headers, &body)
            .map_err(|err| failure(err, Some((status, &Value::Null, &vars))))?;
        let success = connector
            .is_success
            .as_ref()
            .or_else(|| source.and_then(|source| source.is_success.as_ref()));
        let success = success.map_or_else(
            || parts.status.is_success(),
            |selection| match evaluate(selection, &data, &vars) {
                Some(Value::Bool(success)) => success,
                _ => {
                    tracing::debug!("connector isSuccess did not evaluate to a boolean");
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

    async fn send(
        &self,
        request: Request<Full<Bytes>>,
        deadline: Option<Instant>,
    ) -> Result<(Parts, Bytes), (ConnectorFailure, Option<u16>)> {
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
            .map_err(|_| (ConnectorFailure::Timeout, None))?;
        if remaining().is_some_and(|time| time.is_zero()) {
            return Err((ConnectorFailure::Timeout, None));
        }
        let send = async {
            let response = self
                .client
                .request(request, remaining())
                .await
                .map_err(|_| (ConnectorFailure::Timeout, None))?
                .map_err(|_| (ConnectorFailure::Transport, None))?;
            let (parts, body) = response.into_parts();
            let status = Some(parts.status.as_u16());
            let body = Limited::new(body, MAX_CONNECTOR_RESPONSE_BYTES);
            let bytes = until(deadline, body.collect())
                .await
                .map_err(|_| (ConnectorFailure::Timeout, status))?
                .map_err(|err| {
                    let failure = if err.is::<LengthLimitError>() {
                        ConnectorFailure::Limit
                    } else {
                        ConnectorFailure::Response
                    };
                    (failure, status)
                })?
                .to_bytes();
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
                Err(recloser::Error::Rejected) => Err((ConnectorFailure::CircuitOpen, None)),
                _ => result.expect("breaker ran the request"),
            }
        } else {
            send.await
        }
    }
}

#[derive(Default)]
pub(super) struct HeaderVariables {
    request: HashSet<String>,
    response: HashSet<String>,
}

impl HeaderVariables {
    pub(super) fn new(connector: &Connector, source: Option<&Source>) -> Self {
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
            for header in source
                .into_iter()
                .flat_map(|source| &source.http.headers)
                .chain(&http.headers)
            {
                if let HeaderValue::Value(template) = &header.value {
                    template.expressions().for_each(&mut record);
                }
            }
        }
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
