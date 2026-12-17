use std::sync::Arc;

use crate::executor::operation_view::OperationView;
use crate::query_planner::planner::doc::Doc;

use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::plan::{CoerceVariablesPayload, PlanExecutionOutput, VariablesMap};
use crate::executor::hooks::on_graphql_params::GraphQLParams;
use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::operation_filter::{filter_doc, OperationFilterOutput};
use crate::executor::plugin_context::{PluginContext, RouterHttpRequest};
use crate::executor::request_context::RequestContextPluginApi;

type RequestContextApi = RequestContextPluginApi<super::OnGraphqlAnalysis>;

pub use crate::executor::operation_filter::{
    FieldInfo, FilterDecision, OperationFilterError, Selection, TypeConditionInfo,
};

type OperationFilterVisitor<'exec> =
    Box<dyn FnMut(&Selection<'exec>) -> FilterDecision + Send + 'exec>;

pub struct OnGraphqlAnalysisHookPayload<'exec> {
    pub router_http_request: &'exec RouterHttpRequest<'exec>,
    pub context: &'exec PluginContext,
    pub request_context: RequestContextApi,
    operation: OperationView<'exec>,
    pub client_request_details: Arc<ClientRequestDetails<'exec>>,
    pub graphql_params: &'exec GraphQLParams,
    schema_metadata: &'exec SchemaMetadata<'exec>,
    variable_payload: &'exec CoerceVariablesPayload,
    /// What `filter_operation` walks: the client's text as parsed, the operation in it and the
    /// type its root fields are on, and whether `@defer` defers
    filter_target: (&'exec Doc<'exec>, Option<&'exec str>, &'exec str, bool),
    operation_filter_visitors: Vec<OperationFilterVisitor<'exec>>,
}

impl<'exec> OnGraphqlAnalysisHookPayload<'exec> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        router_http_request: &'exec RouterHttpRequest<'exec>,
        context: &'exec PluginContext,
        request_context: RequestContextApi,
        operation: OperationView<'exec>,
        client_request_details: Arc<ClientRequestDetails<'exec>>,
        graphql_params: &'exec GraphQLParams,
        schema_metadata: &'exec SchemaMetadata<'exec>,
        variable_payload: &'exec CoerceVariablesPayload,
        filter_target: (&'exec Doc<'exec>, Option<&'exec str>, &'exec str, bool),
    ) -> Self {
        Self {
            router_http_request,
            context,
            request_context,
            operation,
            client_request_details,
            graphql_params,
            schema_metadata,
            variable_payload,
            filter_target,
            operation_filter_visitors: Vec::new(),
        }
    }

    /// The operation the router is about to plan: its variables and its fields, with their
    /// types and arguments. See [`OperationView`].
    pub fn operation(&self) -> OperationView<'exec> {
        self.operation
    }

    /// All variables of the operation, after defaults and input coercion.
    pub fn coerced_variables(&self) -> Option<&VariablesMap> {
        self.variable_payload.variables()
    }

    /// The value of the variable `name`, after defaults and input coercion.
    pub fn coerced_variable(&self, name: &str) -> Option<&sonic_rs::Value> {
        self.variable_payload.variable(name)
    }

    /// Register a visitor that decides per-field and per-inline-fragment
    /// whether to keep or reject it (with an error). A `Reject` on a
    /// non-null field bubbles up to the nearest nullable ancestor.
    ///
    /// The visitor is not run here - after every plugin has executed, the
    /// pipeline walks the original operation once.
    /// The first `Reject` wins.
    ///
    /// If the operation references a field that isn't declared in
    /// the schema metadata - which should never happen for an
    /// already-validated operation, but would otherwise be a bug - the
    /// pipeline aborts the request. Plugin authors never handle that error.
    pub fn filter_operation(
        &mut self,
        visitor: impl FnMut(&Selection<'exec>) -> FilterDecision + Send + 'exec,
    ) {
        self.operation_filter_visitors.push(Box::new(visitor));
    }

    pub fn run_operation_filters(
        self,
    ) -> Result<OperationFilterOutput<'exec>, OperationFilterError> {
        if self.operation_filter_visitors.is_empty() {
            return Ok(OperationFilterOutput::default());
        }

        let (doc, operation_name, root_type_name, defer) = self.filter_target;
        let mut visitors = self.operation_filter_visitors;
        filter_doc(
            self.schema_metadata,
            doc,
            operation_name,
            root_type_name,
            self.variable_payload,
            defer,
            // plugins' visitors see only what the request selects
            false,
            |selection| {
                for visitor in visitors.iter_mut() {
                    if let FilterDecision::Reject { error } = visitor(selection) {
                        return FilterDecision::Reject { error };
                    }
                }
                FilterDecision::Keep
            },
        )
    }
}

pub enum OnGraphqlAnalysisHookResult {
    Proceed,
    EndWithResponse(PlanExecutionOutput),
}
