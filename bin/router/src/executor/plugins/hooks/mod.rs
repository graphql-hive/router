pub mod on_execute;
pub mod on_graphql_analysis;
pub mod on_graphql_error;
pub mod on_graphql_params;
pub mod on_graphql_parse;
pub mod on_graphql_validation;
pub mod on_http_request;
pub mod on_plugin_init;
pub mod on_query_plan;
pub mod on_subgraph_execute;
pub mod on_subgraph_http_request;
pub mod on_supergraph_load;
pub mod on_websocket_connection_init;

mod sealed {
    pub trait Sealed {}
}

pub trait HookMarker: sealed::Sealed {}

pub struct OnGraphqlAnalysis;
pub struct OnHttpRequest;
pub struct OnGraphqlParams;
pub struct OnGraphqlParse;
pub struct OnGraphqlValidation;
pub struct OnQueryPlan;
pub struct OnExecute;
pub struct OnSubgraphExecute;
pub struct OnSubgraphHttp;
pub struct OnGraphqlError;
pub struct OnWebSocketConnectionInit;

impl sealed::Sealed for OnGraphqlAnalysis {}
impl sealed::Sealed for OnHttpRequest {}
impl sealed::Sealed for OnGraphqlParams {}
impl sealed::Sealed for OnGraphqlParse {}
impl sealed::Sealed for OnGraphqlValidation {}
impl sealed::Sealed for OnQueryPlan {}
impl sealed::Sealed for OnExecute {}
impl sealed::Sealed for OnSubgraphExecute {}
impl sealed::Sealed for OnSubgraphHttp {}
impl sealed::Sealed for OnGraphqlError {}
impl sealed::Sealed for OnWebSocketConnectionInit {}

impl HookMarker for OnGraphqlAnalysis {}
impl HookMarker for OnHttpRequest {}
impl HookMarker for OnGraphqlParams {}
impl HookMarker for OnGraphqlParse {}
impl HookMarker for OnGraphqlValidation {}
impl HookMarker for OnQueryPlan {}
impl HookMarker for OnExecute {}
impl HookMarker for OnSubgraphExecute {}
impl HookMarker for OnSubgraphHttp {}
impl HookMarker for OnGraphqlError {}
impl HookMarker for OnWebSocketConnectionInit {}

#[cfg(test)]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    fn unwind_safe<T: UnwindSafe + RefUnwindSafe>() {}

    /// Plugins can hold these across `catch_unwind`, so losing either trait breaks them (and
    /// `cargo-semver-checks` reports it). A field that isn't unwind safe can't be added here.
    #[test]
    fn plugin_payloads_stay_unwind_safe() {
        unwind_safe::<crate::executor::introspection::schema::SchemaMetadata>();
        unwind_safe::<super::on_supergraph_load::SupergraphData>();
        unwind_safe::<super::on_supergraph_load::SupergraphSnapshot>();
        unwind_safe::<super::on_supergraph_load::OnSupergraphLoadStartHookPayload>();
        unwind_safe::<super::on_supergraph_load::OnSupergraphLoadEndHookPayload>();
        unwind_safe::<super::on_query_plan::OnQueryPlanEndHookPayload>();
    }
}
