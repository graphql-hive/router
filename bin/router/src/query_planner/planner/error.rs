use super::plan_nodes::FetchId;

#[derive(Debug, Clone, thiserror::Error)]
pub enum QueryPlanError {
    #[error("Root fetch is missing")]
    NoRoot,
    #[error("Failed to build a plan")]
    EmptyPlan,
    #[error("Internal Error: {0}")]
    Internal(String),
    #[error("Fetch {fetch} depends on fetch {dependency}, which doesn't come before it")]
    DependsOnLaterFetch { fetch: FetchId, dependency: FetchId },
    #[error("Fetch {fetch} depends on fetch {dependency}, of a deferred part it can't wait for")]
    DependsOnFetchOfOtherPart { fetch: FetchId, dependency: FetchId },
    #[error("Two fetches have id {id}")]
    DuplicateFetchId { id: FetchId },
}
