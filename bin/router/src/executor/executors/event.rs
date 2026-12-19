use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, LazyLock},
    time::Duration,
};

use futures::{stream::BoxStream, StreamExt};
use graphql_tools::static_graphql::query::Field;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    config::subscriptions::SubgraphBufferConfig,
    executor::{
        executors::error::SubgraphExecutorError as Error, introspection::schema::SchemaMetadata,
        plugin_context::PluginRequestState, request_context::SharedRequestContext,
        response::subgraph_response::SubgraphResponse,
    },
    query_planner::{
        connectors::mapping::{ChannelError, SelectionExt, TemplateExt, Variables},
        events::{EventField, EventFormat},
        state::supergraph_state::OperationKind,
    },
    telemetry::{logging::targets, TelemetryContext},
};

use super::{
    common::{SubgraphExecutionRequest, SubgraphExecutor},
    connector::{
        context_variables,
        operation::{Operation, Untyped},
        parse_operation, InputObjects,
    },
    event_provider::{EventProvider, EventSubscription},
    subscription_buffer,
};

pub(super) struct EventGraph {
    pub name: String,
    pub fields: HashMap<String, (Arc<EventField>, Arc<dyn EventProvider>)>,
    pub schema: Arc<SchemaMetadata>,
    pub input_objects: Arc<InputObjects>,
    pub telemetry_context: Arc<TelemetryContext>,
    pub buffer: SubgraphBufferConfig,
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

impl Operation<'_> {
    fn subscription_field(
        &self,
        schema: &SchemaMetadata,
        root: &str,
    ) -> Result<(&str, Vec<&Field>), Error> {
        let (kind, selections, _) = self.root().map_err(|_| Error::EventInvalidOperation)?;
        let mut fields = self.fields([selections], schema, root);
        if kind != OperationKind::Subscription || fields.len() != 1 {
            return Err(Error::EventInvalidOperation);
        }
        Ok(fields.remove(0))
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
        timeout: Option<Duration>,
    ) -> Result<BoxStream<'static, Result<SubgraphResponse<'static>, Error>>, Error> {
        let document = parse_operation(request.query).ok_or(Error::EventInvalidOperation)?;
        let paths = request.custom_scalar_paths.cloned();
        let graph = self.graph.clone();
        let operation =
            Operation::new(&document, &mut request).map_err(|_| Error::EventInvalidOperation)?;
        let root = graph
            .schema
            .subscription_type_name
            .clone()
            .ok_or(Error::EventInvalidOperation)?;
        let (_, group) = operation.subscription_field(&graph.schema, &root)?;
        let field = group[0];
        let (event, provider) = graph
            .fields
            .get(&field.name)
            .ok_or(Error::EventInvalidOperation)?;
        let event = event.clone();
        let vars = Variables::from([
            (
                "args".into(),
                operation.arguments(field, &event.arguments, &graph.input_objects),
            ),
            (
                "context".into(),
                context_variables(&self.context, &event.context_keys)
                    .map_err(Error::EventContextUnavailable)?,
            ),
        ]);
        let mut channels = BTreeSet::new();
        for template in &event.channels {
            template
                .render_channels(&vars, &mut channels)
                .map_err(|err| match err {
                    ChannelError::MultipleLists => Error::EventMultipleLists,
                    ChannelError::TooMany => Error::EventTooManyChannels,
                })?;
        }
        let channels = Vec::from_iter(channels);
        if channels.is_empty() {
            return Err(Error::EventNoChannels);
        }
        let mut variables = Vec::new();
        for (name, value) in operation.inputs.into_iter().flatten() {
            variables.push((
                name.to_owned(),
                sonic_rs::from_value(value).map_err(|_| Error::EventInvalidOperation)?,
            ));
        }
        variables.extend(
            operation
                .variables
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value)),
        );
        let subscription = EventSubscription {
            channels: &channels,
            subgraph_name: &graph.name,
        };
        let subscribe = provider.subscribe(&subscription);
        let messages = match timeout {
            Some(timeout) => tokio::time::timeout(timeout, subscribe)
                .await
                .map_err(super::error::SubgraphExecutorError::from)??,
            None => subscribe.await?,
        };
        let mut messages = subscription_buffer::buffered_results(
            messages.then(|message| async {
                tokio::task::consume_budget().await;
                message
            }),
            graph.buffer,
            graph.telemetry_context.clone(),
            subscription_buffer::EVENTS,
            graph.name.clone(),
            String::new(),
        );
        Ok(Box::pin(async_stream::try_stream! {
            // reborrow the owned document inside the stream rather than cloning the selection tree
            let variables = variables
                .iter_mut()
                .map(|(name, value)| (name.as_str(), value.take()))
                .collect();
            let operation = Operation { document: &document, inputs: None, variables };
            let schema = &graph.schema;
            let (key, group) = operation.subscription_field(schema, &root)?;
            let field = group[0];
            let field_type = schema.get_type_fields(&root).and_then(|fields| fields.get(&field.name));
            let subscriptions = &graph.telemetry_context.metrics.subscriptions;
            let _active = subscriptions.active_subgraph_operation(&graph.name);
            let interface_objects = BTreeSet::new();
            while let Some(message) = messages.next().await {
                let bytes = message?.payload;
                let response = event.format.decode(&bytes).and_then(|input| {
                    let mapped = event.selection.apply_event(&input, &vars)?;
                    let mut untyped = Untyped::new(&interface_objects);
                    let value = operation.project(&mapped, &group, schema, field_type, &mut untyped);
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
                    subscriptions.record_event_dropped(&graph.name);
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
            execution::error::{IntoPlanExecutionError, LazyPlanContext},
            executors::event_provider::{EventMessage, EventProviderError},
            introspection::schema::SchemaWithMetadata,
            response::graphql_error::GraphQLError,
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
    use async_trait::async_trait;
    use bytes::Bytes;
    use serde_json::json;

    enum TestProvider {
        Online,
        Offline,
        Disconnect,
        Flood(tokio::sync::watch::Sender<usize>),
        Snapshots,
        InvalidThenValid,
    }

    #[async_trait]
    impl EventProvider for TestProvider {
        async fn subscribe(
            &self,
            subscription: &EventSubscription<'_>,
        ) -> Result<BoxStream<'static, Result<EventMessage, EventProviderError>>, EventProviderError>
        {
            assert_eq!(subscription.subgraph_name, "events");
            let event = Bytes::from_static(br#"{"__typename":"Stock","id":7}"#);
            match self {
                Self::Flood(sent) => {
                    let sent = sent.clone();
                    Ok(futures::stream::iter((1..=4096).map(move |n| {
                        sent.send_replace(n);
                        Ok(EventMessage::new(Bytes::new()))
                    }))
                    .boxed())
                }
                Self::Snapshots => Ok(futures::stream::iter((1..=3).map(|id| {
                    Ok(EventMessage::new(format!(
                        r#"{{"__typename":"Stock","id":{id}}}"#
                    )))
                }))
                .boxed()),
                Self::InvalidThenValid => Ok(futures::stream::iter([
                    Ok(EventMessage::new(Bytes::new())),
                    Ok(EventMessage::new(event)),
                ])
                .boxed()),
                Self::Offline => Err(EventProviderError::new("unavailable")),
                Self::Online => Ok(futures::stream::iter([Ok(EventMessage::new(event))]).boxed()),
                Self::Disconnect => Ok(futures::stream::iter([
                    Ok(EventMessage::new(event.clone())),
                    Ok(EventMessage::new(event)),
                    Err(EventProviderError::new("disconnected")),
                ])
                .boxed()),
            }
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
                telemetry_context: Arc::new(TelemetryContext::from_propagation_config(
                    &Default::default(),
                    &Default::default(),
                )),
                buffer: SubgraphBufferConfig {
                    capacity: 1,
                    overflow: Default::default(),
                },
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
    async fn reports_provider_setup_failure_before_returning_a_stream() {
        let (executor, request) = subscription(TestProvider::Offline);
        let error = executor.subscribe(request, None).await.err().unwrap();
        assert_eq!(<&str>::from(&error), "EVENT_PROVIDER_ERROR");
        insta::assert_snapshot!(error, @"Event provider failed: unavailable");
    }

    #[ntex::test]
    async fn disconnect_interrupts_an_always_ready_stream_of_invalid_messages() {
        let (sent, mut progress) = tokio::sync::watch::channel(0);
        let (executor, request) = subscription(TestProvider::Flood(sent));
        let stream = executor.subscribe(request, None).await.unwrap();
        drop(executor);
        progress.changed().await.unwrap();
        drop(stream);
        while progress.changed().await.is_ok() {}
        assert!(*progress.borrow() < 4096);
    }

    #[ntex::test]
    async fn delivers_the_latest_snapshot_after_a_burst() {
        let (mut executor, request) = subscription(TestProvider::Snapshots);
        Arc::get_mut(&mut executor.graph).unwrap().buffer.overflow =
            crate::config::subscriptions::SubgraphBufferOverflow::DropOldest;
        let mut stream = executor.subscribe(request, None).await.unwrap();
        let response = stream.next().await.unwrap().unwrap();
        let payload: Value = serde_json::from_slice(response.bytes.as_deref().unwrap()).unwrap();
        assert_eq!(payload["data"]["asset"]["id"], "3");
        assert!(stream.next().await.is_none());
    }

    #[ntex::test]
    async fn buffers_raw_messages_before_decoding() {
        let (executor, request) = subscription(TestProvider::InvalidThenValid);
        let mut stream = executor.subscribe(request, None).await.unwrap();
        // the invalid first message fills the only slot, so the valid one is dropped
        assert!(stream.next().await.is_none());
    }

    #[ntex::test]
    async fn drops_excess_messages_but_delivers_one_terminal_provider_error() {
        let (executor, request) = subscription(TestProvider::Disconnect);
        let mut stream = executor.subscribe(request, None).await.unwrap();
        stream.next().await.unwrap().unwrap();
        let error = stream
            .next()
            .await
            .unwrap()
            .with_plan_context(LazyPlanContext {
                subgraph_name: || Some(executor.graph.name.clone()),
                affected_path: || None,
            })
            .unwrap_err();
        insta::assert_json_snapshot!(GraphQLError::from(&error), @r#"
        {
          "message": "Event provider failed: disconnected",
          "extensions": {
            "code": "EVENT_PROVIDER_ERROR",
            "service": "events"
          }
        }
        "#);
        assert!(stream.next().await.is_none());
    }

    #[ntex::test]
    async fn captures_context_when_subscribing() {
        use crate::executor::response::value::Value as ResponseValue;

        let (mut executor, request) = subscription(TestProvider::Online);
        let graph = Arc::get_mut(&mut executor.graph).unwrap();
        let field = Arc::get_mut(&mut graph.fields.get_mut("asset").unwrap().0).unwrap();
        field.selection = Selection::parse("__typename id: $context.userId", V0_4).unwrap();
        field.context_keys.insert("userId".into());
        let set_user = |user: &str| {
            executor
                .context
                .update(|ctx| {
                    ctx.custom
                        .apply("userId", ResponseValue::String(user.into()));
                })
                .unwrap();
        };

        set_user("alice");
        let mut stream = executor.subscribe(request, None).await.unwrap();
        set_user("bob");
        let response = stream.next().await.unwrap().unwrap();
        let payload: Value = serde_json::from_slice(response.bytes.as_deref().unwrap()).unwrap();
        assert_eq!(payload["data"]["asset"]["id"], "alice");
    }

    #[ntex::test]
    async fn keeps_supplied_and_default_variables_for_event_projection() {
        let (executor, mut request) = subscription(TestProvider::Online);
        request.query = "subscription($hide: Boolean!, $show: Boolean = false) {
            asset { __typename ... on Stock { id @skip(if: $hide) other: id @include(if: $show) } }
        }";
        let hide = sonic_rs::json!(true);
        request.variables = Some(HashMap::from([("hide", &hide)]));
        let mut stream = executor.subscribe(request, None).await.unwrap();
        let response = stream.next().await.unwrap().unwrap();
        let payload: Value = serde_json::from_slice(response.bytes.as_deref().unwrap()).unwrap();
        assert_eq!(payload["data"]["asset"], json!({"__typename": "Stock"}));
    }

    #[ntex::test]
    async fn projects_abstract_events_using_the_passthrough_typename() {
        let (executor, request) = subscription(TestProvider::Online);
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
