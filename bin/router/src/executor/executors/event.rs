use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, LazyLock},
    time::Duration,
};

use futures::{stream::BoxStream, StreamExt};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    executor::{
        executors::error::SubgraphExecutorError as Error, introspection::schema::SchemaMetadata,
        plugin_context::PluginRequestState, request_context::SharedRequestContext,
        response::subgraph_response::SubgraphResponse,
    },
    query_planner::{
        connectors::mapping::{ChannelError, Variables},
        events::{EventField, EventFormat},
        state::supergraph_state::OperationKind,
    },
    telemetry::{logging::targets, metrics::Metrics},
};

use super::{
    common::{SubgraphExecutionRequest, SubgraphExecutor},
    connector::{
        context_variables,
        operation::{Operation, Untyped},
        parse_operation, InputObjects,
    },
    event_provider::EventProvider,
};

pub(super) struct EventGraph {
    pub name: String,
    pub fields: HashMap<String, (Arc<EventField>, Arc<dyn EventProvider>)>,
    pub schema: Arc<SchemaMetadata>,
    pub input_objects: Arc<InputObjects>,
    pub metrics: Arc<Metrics>,
}

pub(super) struct EventExecutor {
    pub graph: Arc<EventGraph>,
    pub context: SharedRequestContext,
}

impl EventFormat {
    fn decode(&self, bytes: &[u8]) -> Option<Value> {
        match self {
            Self::Json => sonic_rs::from_slice(bytes).ok(),
            Self::Msgpack => {
                let mut decoder = rmp_serde::Deserializer::new(std::io::Cursor::new(bytes));
                let value = Value::deserialize(&mut decoder).ok()?;
                (decoder.position() == bytes.len() as u64).then_some(value)
            }
        }
    }
}

#[async_trait::async_trait]
impl SubgraphExecutor for EventExecutor {
    fn executor_name(&self) -> &str {
        "events"
    }

    fn endpoint(&self) -> &http::Uri {
        static ENDPOINT: LazyLock<http::Uri> = LazyLock::new(http::Uri::default);
        &ENDPOINT
    }

    async fn execute<'a>(
        &self,
        _request: SubgraphExecutionRequest<'a>,
        _timeout: Option<Duration>,
        _plugin_req_state: Option<&'a PluginRequestState<'a>>,
    ) -> Result<SubgraphResponse<'static>, Error> {
        Err(Error::EventInvalidOperation)
    }

    async fn subscribe<'a>(
        &self,
        mut request: SubgraphExecutionRequest<'a>,
        _: Option<Duration>,
    ) -> Result<BoxStream<'static, Result<SubgraphResponse<'static>, Error>>, Error> {
        let document = parse_operation(request.query).ok_or(Error::EventInvalidOperation)?;
        let mut variables = Vec::new();
        for (name, value) in request.variables.take().into_iter().flatten() {
            variables.push((
                name.to_owned(),
                sonic_rs::from_value(value).map_err(|_| Error::EventInvalidOperation)?,
            ));
        }
        let raw =
            Operation::request_variables(&mut request).map_err(|_| Error::EventInvalidOperation)?;
        variables.extend(raw.into_iter().map(|(name, value)| (name.to_owned(), value)));
        let paths = request.custom_scalar_paths.cloned();
        let graph = self.graph.clone();
        let context = self.context.clone();
        Ok(Box::pin(async_stream::try_stream! {
            let variables = variables.iter_mut().map(|(name, value)| (name.as_str(), value.take())).collect();
            let operation = Operation::new(&document, None, variables).map_err(|_| Error::EventInvalidOperation)?;
            let (kind, selections, _) = operation.root().map_err(|_| Error::EventInvalidOperation)?;
            let schema = &graph.schema;
            let root = schema.subscription_type_name.as_deref().ok_or(Error::EventInvalidOperation)?;
            let fields = operation.fields([selections], schema, root);
            let (key, group) = match (kind, fields.as_slice()) {
                (OperationKind::Subscription, [(key, group)]) => (*key, group),
                _ => Err(Error::EventInvalidOperation)?,
            };
            let field = group[0];
            let (event, provider) = graph.fields.get(&field.name).ok_or(Error::EventInvalidOperation)?;
            let field_type = schema.get_type_fields(root).and_then(|fields| fields.get(&field.name));
            let vars = Variables::from([
                ("args".into(), operation.arguments(field, &event.arguments, &graph.input_objects)),
                ("context".into(), context_variables(&context, &event.context_keys).map_err(Error::EventContextUnavailable)?),
            ]);
            let mut channels = BTreeSet::new();
            for template in &event.channels {
                template.render_channels(&vars, &mut channels).map_err(|err| match err {
                    ChannelError::MultipleLists => Error::EventMultipleLists,
                    ChannelError::TooMany => Error::EventTooManyChannels,
                })?;
            }
            let channels = Vec::from_iter(channels);
            if channels.is_empty() {
                Err(Error::EventNoChannels)?;
            }
            let mut messages = provider.subscribe(&channels).await?;
            tracing::debug!(target: targets::EXECUTOR, subgraph = %graph.name, field = %field.name, "subscribed to event channels");
            let _active = graph.metrics.subscriptions.active_subgraph_operation(&graph.name);
            let interface_objects = BTreeSet::new();
            while let Some(message) = messages.next().await {
                let bytes = message?;
                let response = event.format.decode(&bytes).and_then(|input| {
                    let mapped = event.selection.apply_event(&input, &vars)?;
                    let mut untyped = Untyped::new(&interface_objects);
                    let value = operation.project(&mapped, group, schema, field_type, &mut untyped);
                    if !untyped.found.is_empty() || (value.is_null() && !mapped.is_null()) {
                        return None;
                    }
                    let data = Value::Object(Map::from_iter([(key.to_owned(), value)]));
                    let response = Value::Object(Map::from_iter([("data".into(), data)]));
                    let bytes = serde_json::to_vec(&response).ok()?;
                    SubgraphResponse::deserialize_from_bytes(bytes.into(), paths.as_ref()).ok()
                });
                if let Some(response) = response {
                    yield response;
                } else {
                    graph.metrics.subscriptions.record_event_dropped(&graph.name);
                    tracing::debug!(target: targets::EXECUTOR, subgraph = %graph.name, field = %field.name, "dropped undecodable or unmappable subscription event");
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        executor::{
            executors::event_provider::EventProviderError,
            introspection::schema::SchemaWithMetadata,
        },
        query_planner::{
            connectors::{
                mapping::{Selection, StringTemplate},
                ConnectVersion::V0_4,
            },
            consumer_schema::ConsumerSchema,
            utils::parsing::parse_schema,
        },
    };
    use bytes::Bytes;
    use serde_json::json;

    struct TestProvider;

    #[async_trait]
    impl EventProvider for TestProvider {
        async fn subscribe(
            &self,
            _: &[String],
        ) -> Result<BoxStream<'static, Result<Bytes, EventProviderError>>, EventProviderError>
        {
            Ok(futures::stream::iter([Ok(r#"{"__typename":"Stock","id":7}"#.into())]).boxed())
        }
    }

    fn subscription(
        provider: impl EventProvider + 'static,
    ) -> (EventExecutor, SubgraphExecutionRequest<'static>) {
        let schema = ConsumerSchema::from(Arc::new(parse_schema("schema { query: Query subscription: Subscription } type Query { ok: Boolean } type Subscription { asset: Asset } union Asset = Stock type Stock { id: ID! }"))).schema_metadata();
        let field = EventField {
            provider: "bus".into(),
            channels: vec![StringTemplate::parse("assets", V0_4).unwrap()],
            format: EventFormat::Json,
            selection: Selection::parse("$", V0_4).unwrap(),
            arguments: vec![],
            context_keys: Default::default(),
        };
        let provider: Arc<dyn EventProvider> = Arc::new(provider);
        let executor = EventExecutor {
            graph: Arc::new(EventGraph {
                name: "events".into(),
                fields: HashMap::from([("asset".into(), (Arc::new(field), provider))]),
                schema: Arc::new(schema),
                input_objects: Default::default(),
                metrics: Arc::new(Metrics::new(None)),
            }),
            context: Default::default(),
        };
        let request = SubgraphExecutionRequest {
            query: "subscription { asset { __typename ... on Stock { id } } }",
            document_name_write_pos: 0,
            dedupe: false,
            operation_name: None,
            variables: None,
            headers: Default::default(),
            raw_variable_values: None,
            extensions: None,
            custom_scalar_paths: None,
            response_shape: None,
            connection_fingerprint: None,
            query_hash: None,
            is_query: false,
        };
        (executor, request)
    }

    #[ntex::test]
    async fn projects_abstract_events_using_the_passthrough_typename() {
        let (executor, request) = subscription(TestProvider);
        let mut stream = executor.subscribe(request, None).await.unwrap();
        let response = stream.next().await.unwrap().unwrap();
        let payload: Value = serde_json::from_slice(response.bytes.as_deref().unwrap()).unwrap();
        insta::assert_json_snapshot!(payload, @r#"
        {
          "data": {
            "asset": {
              "__typename": "Stock",
              "id": "7"
            }
          }
        }
        "#);
    }

    #[test]
    fn accepts_missing_properties_but_drops_failed_mappings() {
        let selection = Selection::parse("id price: price->trim", V0_4).unwrap();
        let vars = Variables::default();
        assert_eq!(
            selection.apply_event(&json!({"id": 1}), &vars).as_deref(),
            Some(&json!({"id": 1}))
        );
        assert_eq!(
            selection.apply_event(&json!({"id": 1, "price": {}}), &vars),
            None
        );
    }

    #[test]
    fn decodes_one_json_or_msgpack_message() {
        let value = json!({"id": 12, "price": "3.50"});
        for (format, mut bytes) in [
            (EventFormat::Json, serde_json::to_vec(&value).unwrap()),
            (
                EventFormat::Msgpack,
                rmp_serde::to_vec_named(&value).unwrap(),
            ),
        ] {
            assert_eq!(format.decode(&bytes).as_ref(), Some(&value));
            bytes.push(0);
            assert_eq!(format.decode(&bytes), None);
            assert_eq!(format.decode(&[]), None);
        }
    }
}
