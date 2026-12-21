use crate::executor::{
    executors::common::{SubgraphExecutionRequest, SubgraphExecutorBoxedArc},
    plugin_context::{PluginContext, RouterHttpRequest},
    plugin_trait::{
        EndHookPayload, EndHookResult, FromGraphQLErrorToResponse, FromGraphQLErrorsToResponse,
        StartHookPayload, StartHookResult,
    },
    request_context::RequestContextPluginApi,
    response::{graphql_error::GraphQLError, subgraph_response::SubgraphResponse},
};

type RequestContextApi = RequestContextPluginApi<super::OnSubgraphExecute>;

/// The request for a subgraph fetch, including subscription setup. The hook runs for every
/// query and mutation fetch, and once when the router subscribes to the subgraph a subscription
/// starts with, never for each event. [`Self::is_subscription`] tells the two apart.
///
/// For a subscription:
/// - request changes apply, and the router calls `subscribe` on the executor the plugins leave,
///   so replacing `executor` replaces where the events come from.
/// - a response from `end_with_response` is the subscription's only event, then it completes,
///   without contacting the subgraph. Earlier end callbacks run over it.
/// - otherwise end callbacks don't run: not when the stream is created, not for its events and
///   not when it completes.
/// - the fetches to other subgraphs that resolve each event (or a plugin's response) don't run
///   this hook.
/// - over a pooled subgraph WebSocket (`reuse_connections`, the default), only the operation
///   that opens a connection sends its headers in `connection_init`. For a given subgraph
///   endpoint, the pool shares connections by `execution_request.connection_fingerprint`, which
///   the router computes from the client request before this hook runs. A plugin can set it with
///   [`ConnectionFingerprint::from_hash`](crate::executor::executors::common::ConnectionFingerprint::from_hash)
///   to give each identity its own connections.
/// - with inbound request deduplication on, identical subscriptions share one leader, and the
///   hook only runs for it. Every client that joins shares what the hook decided, including a
///   response, which each of them receives as its only event.
/// - when the router can't resolve the subgraph's endpoint or build its subscription executor,
///   the subscription fails before the hook runs, so a plugin can't stand in for that executor.
pub struct OnSubgraphExecuteStartHookPayload<'exec> {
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

    /// The name of the subgraph for which the execution is happening.
    pub subgraph_name: &'exec str,
    /// The executor instance that will be used to execute the query plan for the incoming GraphQL request.
    /// For a subscription, it's the subgraph's subscription executor and its `subscribe` is called.
    pub executor: SubgraphExecutorBoxedArc,

    /// The execution request object that contains all the details about the execution such as the query plan, variables, etc.
    pub execution_request: SubgraphExecutionRequest<'exec>,

    /// `true` when the router sets up a subscription with this request, and calls the executor's
    /// `subscribe`. `false` for a fetch the router calls `execute` for: a query or mutation, or
    /// an entity fetch.
    pub is_subscription: bool,
}

impl<'exec> StartHookPayload<OnSubgraphExecuteEndHookPayload<'exec>, SubgraphResponse<'exec>>
    for OnSubgraphExecuteStartHookPayload<'exec>
{
}

pub type OnSubgraphExecuteStartHookResult<'exec> = StartHookResult<
    'exec,
    OnSubgraphExecuteStartHookPayload<'exec>,
    OnSubgraphExecuteEndHookPayload<'exec>,
    SubgraphResponse<'exec>,
>;

pub struct OnSubgraphExecuteEndHookPayload<'exec> {
    /// The execution result from the subgraph execution for the incoming GraphQL request.
    /// Plugins can modify the execution result before it is sent back to the client.
    pub execution_result: SubgraphResponse<'exec>,
    /// The context object that can be used to share data across different plugin hooks for the same request.
    /// It is unique per request and is dropped after the response is sent.
    ///
    /// [Learn more about the context data sharing in the docs](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#context-data-sharing)
    pub context: &'exec PluginContext,
    pub request_context: RequestContextApi,
}

impl<'exec> EndHookPayload<SubgraphResponse<'exec>> for OnSubgraphExecuteEndHookPayload<'exec> {}

pub type OnSubgraphExecuteEndHookResult<'exec> =
    EndHookResult<OnSubgraphExecuteEndHookPayload<'exec>, SubgraphResponse<'exec>>;

impl FromGraphQLErrorToResponse for SubgraphResponse<'_> {
    fn from_graphql_error_to_response(error: GraphQLError, status_code: http::StatusCode) -> Self {
        Self::from_graphql_errors_to_response(vec![error], status_code)
    }
}

impl FromGraphQLErrorsToResponse for SubgraphResponse<'_> {
    fn from_graphql_errors_to_response(
        errors: Vec<GraphQLError>,
        _status_code: http::StatusCode,
    ) -> Self {
        SubgraphResponse {
            errors: Some(errors),
            ..Default::default()
        }
    }
}
