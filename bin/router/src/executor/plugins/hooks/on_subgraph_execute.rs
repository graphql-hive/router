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

/// The request for a GraphQL subgraph fetch, including subscription setup. The hook runs for
/// query and mutation fetches and once when the router subscribes to the subgraph a subscription
/// starts with, never for each event. [`Self::is_subscription`] tells the two apart.
/// Apollo Connectors call REST APIs directly, so their fetches run neither `on_subgraph_execute`
/// nor `on_subgraph_http_request`.
///
/// For a subscription:
/// - request changes apply, and the router calls `subscribe` on the executor the plugins leave,
///   so replacing `executor` replaces where the events come from.
/// - `end_with_response`, `end_with_graphql_error` and `end_with_graphql_errors` answer
///   without contacting the subgraph. Earlier end callbacks run over the answer. Its errors
///   bypass `on_graphql_error`, but configured error masking still applies.
/// - the router sends the answer as the only event and completes. For WebSocket clients,
///   a final status of `401` or `403` closes the connection with `4403` instead, and `408`,
///   `429` or `5xx` closes it with `4503`, even if the answer includes data. Set
///   `websocket.close_on_retryable_error` to `false` to receive the event instead.
/// - when the executor handles the subscription, end callbacks don't run: not when the
///   stream is created, not for its events and not when it completes.
/// - the fetches to other subgraphs that resolve each event (or a plugin's response) don't run
///   this hook.
/// - with `reuse_connections` on (the default), operations to the same subgraph WebSocket target
///   (subgraph, resolved WebSocket URL, compression and `connection_ack` timeout) can share a
///   connection if their fingerprints match. Only the opener sends headers in `connection_init`.
///   The router computes the initial `execution_request.connection_fingerprint` before the hook
///   but looks up the connection afterwards. Use
///   [`ConnectionFingerprint::from_hash`](crate::executor::executors::common::ConnectionFingerprint::from_hash)
///   in the hook to combine the initial fingerprint with an identity and keep connections separate.
/// - with inbound deduplication on, only the leader runs the hook. Clients that join during
///   setup share the answer, but each receives its own event or close. Later requests run
///   the hook again.
/// - when the router can't resolve the subgraph's endpoint or build its subscription executor,
///   the subscription fails before the hook runs, so a plugin can't stand in for that executor.
///
/// Operations on one client WebSocket share both contexts. Use [`Self::is_subscription`] to
/// identify this executor call. Use one identity per connection when authorizing or partitioning
/// requests based on context. If a WebSocket client sends `complete`, the router can drop the
/// hook future at an `await` without running `on_end` callbacks.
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
    /// Plugin data shared across hooks for one request or all operations on one client WebSocket.
    ///
    /// [Learn more about the context data sharing in the docs](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#context-data-sharing)
    pub context: &'exec PluginContext,
    /// The request context, shared by all operations on a client WebSocket.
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
    fn end_with_graphql_error<'hook>(
        self,
        error: GraphQLError,
        status_code: http::StatusCode,
    ) -> StartHookResult<'hook, Self, OnSubgraphExecuteEndHookPayload<'exec>, SubgraphResponse<'exec>>
    {
        self.end_with_graphql_errors([error], status_code)
    }

    fn end_with_graphql_errors<'hook, TErrors: IntoIterator<Item = GraphQLError>>(
        self,
        errors: TErrors,
        status_code: http::StatusCode,
    ) -> StartHookResult<'hook, Self, OnSubgraphExecuteEndHookPayload<'exec>, SubgraphResponse<'exec>>
    {
        // only setup needs the status for retries. regular fetches turn it into another graphql error
        let status = self.is_subscription.then_some(status_code);
        self.end_with_response(SubgraphResponse {
            status,
            errors: Some(errors.into_iter().collect()),
            ..Default::default()
        })
    }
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
    /// Plugin data shared across hooks for one request or all operations on one client WebSocket.
    ///
    /// [Learn more about the context data sharing in the docs](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#context-data-sharing)
    pub context: &'exec PluginContext,
    /// The request context, shared by all operations on a client WebSocket.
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
