use std::sync::Arc;

use ntex::http::Response;

use crate::executor::{
    execution::plan::VariablesMap,
    hooks::on_graphql_params::GraphQLParams,
    hooks::on_supergraph_load::SupergraphSnapshot,
    operation_view::{OperationView, Variables},
    plugin_context::{PluginContext, RouterHttpRequest},
    plugin_trait::{CacheHint, EndHookPayload, EndHookResult, StartHookPayload, StartHookResult},
    request_context::RequestContextPluginApi,
};
use crate::query_planner::planner::doc::Parsed;

type RequestContextApi = RequestContextPluginApi<super::OnGraphqlParse>;

pub struct OnGraphQLParseStartHookPayload<'exec> {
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
    /// The GraphQL parameters parsed from the HTTP request body by the router.
    /// This includes the `query`, `operationName`, `variables`, and `extensions`
    /// [Learn more about GraphQL-over-HTTP params](https://graphql.org/learn/serving-over-http/#request-format)
    pub graphql_params: &'exec GraphQLParams,
}

impl<'exec> StartHookPayload<OnGraphQLParseEndHookPayload, Response>
    for OnGraphQLParseStartHookPayload<'exec>
{
}

pub type OnGraphQLParseHookResult<'exec> = StartHookResult<
    'exec,
    OnGraphQLParseStartHookPayload<'exec>,
    OnGraphQLParseEndHookPayload,
    Response,
>;

pub struct OnGraphQLParseEndHookPayload {
    /// The client's document, read through [`operation`](OnGraphQLParseEndHookPayload::operation)
    pub(crate) parsed: Arc<Parsed>,
    /// The cache hint for the parsed GraphQL document.
    /// - If this is `CacheHint::Hit`, it means the parsing process didn't happen because the result was retrieved from the cache.
    /// - If this is `CacheHint::Miss`, it means the parsing process happened and the result was not retrieved from the cache.
    pub cache_hint: CacheHint,
    pub request_context: RequestContextApi,
    /// the schema the operation view reads types from
    pub(crate) supergraph: SupergraphSnapshot,
    pub(crate) operation_name: Option<String>,
    pub(crate) variables: VariablesMap,
}

impl OnGraphQLParseEndHookPayload {
    /// The operation the request's `operationName` picks, as the client wrote it: its fragments
    /// followed, introspection fields included, variables as the request sends them. `None`
    /// when the document has no such operation, or when walking it would never end (fragments
    /// that spread themselves) or go too deep; validation rejects those. See [`OperationView`].
    pub fn operation(&self) -> Option<OperationView<'_>> {
        OperationView::unvalidated(
            self.parsed.doc(),
            self.operation_name.as_deref(),
            &self.supergraph.schemas().metadata,
            Variables::Sent(&self.variables),
        )
    }
}

impl EndHookPayload<Response> for OnGraphQLParseEndHookPayload {}

pub type OnGraphQLParseEndHookResult = EndHookResult<OnGraphQLParseEndHookPayload, Response>;
