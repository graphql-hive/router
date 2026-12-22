use std::collections::HashMap;
use std::sync::Arc;

use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::operation_view::{OperationView, Variables};
use crate::executor::schema_view::SchemaView;

use crate::pipeline::validation::ValidationError;
use crate::query_planner::consumer_schema::ConsumerSchema;
use crate::query_planner::planner::doc::Doc;
use ntex::http::Response;

use crate::executor::{
    plugin_context::{PluginContext, RouterHttpRequest},
    plugin_trait::{CacheHint, EndHookPayload, EndHookResult, StartHookPayload, StartHookResult},
    request_context::RequestContextPluginApi,
};

type RequestContextApi = RequestContextPluginApi<super::OnGraphqlValidation>;

pub struct OnGraphQLValidationStartHookPayload<'exec> {
    /// The incoming HTTP request to the router for which the GraphQL execution is happening.
    /// It includes all the details of the request such as headers, body, etc.
    ///
    /// Example:
    /// ```
    ///  let my_header = payload.router_http_request.headers.get("my-header");
    ///  // do something with the header...
    ///  payload.proceed()
    /// ```
    pub router_http_request: &'exec RouterHttpRequest<'exec>,
    /// The context object that can be used to share data across different plugin hooks for the same request.
    /// It is unique per request and is dropped after the response is sent.
    ///
    /// [Learn more about the context data sharing in the docs](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#context-data-sharing)
    pub context: &'exec PluginContext,
    pub request_context: RequestContextApi,
    /// Overriding the validation errors to be used in the execution instead of the ones generated from the validation process.
    /// This is useful for plugins that want to generate custom validation errors in a custom way,
    /// or want to override the validation errors for testing or other purposes.
    ///
    /// [Learn more about overriding the default behavior](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#overriding-default-behavior)
    pub errors: Option<Arc<Vec<ValidationError>>>,

    /// For [`operation`](OnGraphQLValidationStartHookPayload::operation) and
    /// [`schema`](OnGraphQLValidationStartHookPayload::schema)
    pub(crate) schema: &'exec ConsumerSchema<'exec>,
    pub(crate) doc: &'exec Doc<'exec>,
    pub(crate) metadata: &'exec SchemaMetadata<'exec>,
    pub(crate) operation_name: Option<&'exec str>,
    pub(crate) variables: &'exec HashMap<String, sonic_rs::Value>,
    pub(crate) rules: Vec<ValidationRuleFn>,
}

/// A plugin's validation rule, see [`OnGraphQLValidationStartHookPayload::with_rule`]
pub type ValidationRuleFn =
    Box<dyn Fn(&OperationView<'_>, &SchemaView<'_>, &mut Vec<ValidationError>) + Send + Sync>;

impl<'exec> OnGraphQLValidationStartHookPayload<'exec> {
    /// The operation the request runs, as the client sent it, before validation: introspection
    /// fields included, variables as the request sends them. `None` when the document has no
    /// operation the request's `operationName` picks, or when walking it would never end
    /// (fragments that spread themselves) or go too deep; validation rejects those. See
    /// [`OperationView`].
    pub fn operation(&self) -> Option<OperationView<'_>> {
        OperationView::unvalidated(
            self.doc,
            self.operation_name,
            self.metadata,
            Variables::Sent(self.variables),
        )
    }

    /// The schema the operation is validated against: the public schema, not the supergraph.
    /// See [`SchemaView`].
    pub fn schema(&self) -> SchemaView<'_> {
        SchemaView::new(self.schema.sdl())
    }

    /// Adds a rule that runs after the router's own, on the operation and the schema as views.
    /// Errors it pushes fail the request like the router's own validation errors. The rule owns
    /// its state: build it once (on supergraph load, say) and share it with an `Arc`.
    ///
    /// ```ignore
    /// payload
    ///     .with_rule(|operation, _schema, errors| {
    ///         if operation.fields().count() > 10 {
    ///             errors.push(ValidationError {
    ///                 locations: vec![],
    ///                 message: "too many root fields".into(),
    ///                 error_code: "TOO_MANY_ROOT_FIELDS",
    ///             });
    ///         }
    ///     })
    ///     .proceed()
    /// ```
    pub fn with_rule(
        mut self,
        rule: impl Fn(&OperationView<'_>, &SchemaView<'_>, &mut Vec<ValidationError>)
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.rules.push(Box::new(rule));
        self
    }
}

impl<'exec> StartHookPayload<OnGraphQLValidationEndHookPayload, Response>
    for OnGraphQLValidationStartHookPayload<'exec>
{
}

pub type OnGraphQLValidationStartHookResult<'exec> = StartHookResult<
    'exec,
    OnGraphQLValidationStartHookPayload<'exec>,
    OnGraphQLValidationEndHookPayload,
    Response,
>;

impl<'exec> OnGraphQLValidationStartHookPayload<'exec> {
    /// Adds an extra partition component to the router's inbound (query/subscription) dedupe
    /// fingerprint: requests with different partitions never share an in-flight response.
    pub fn add_inbound_dedupe_partition(&self, partition: u64) {
        self.context.add_inbound_dedupe_partition(partition);
    }
}

pub struct OnGraphQLValidationEndHookPayload {
    pub errors: Arc<Vec<ValidationError>>,
    pub cache_hint: CacheHint,
    pub request_context: RequestContextApi,
}

impl EndHookPayload<Response> for OnGraphQLValidationEndHookPayload {}

pub type OnGraphQLValidationHookEndResult =
    EndHookResult<OnGraphQLValidationEndHookPayload, Response>;
