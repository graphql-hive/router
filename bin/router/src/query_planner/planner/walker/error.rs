use petgraph::graph::NodeIndex;

use crate::query_planner::{
    graph::error::GraphError, state::supergraph_state::OperationKind,
    utils::cancellation::CancellationError,
};

#[derive(Debug, Clone, thiserror::Error)]
pub enum WalkOperationError {
    #[error("Root type of {0} not found")]
    MissingRootType(OperationKind),
    #[error("Graph error: {0}")]
    GraphFailure(Box<GraphError>),
    #[error("Tail node missing info")]
    TailMissingInfo(NodeIndex),
    #[error("Type Definition of '{0}' not found in Supergraph")]
    TypeNotFound(String),
    #[error("Field '{0}' not found in type '{1}'")]
    FieldNotFound(String, String),
    #[error("No paths found for selection item: {0}")]
    NoPathsFound(Unreachable),
    #[error(transparent)]
    CancellationError(#[from] CancellationError),
}

/// What the walker found no path to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreachable {
    /// A field, and the type the paths to it were at.
    Field {
        type_name: String,
        field_name: String,
    },
    /// Anything else, like a type condition, as written.
    Selection(String),
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unreachable::Field { field_name, .. } => f.write_str(field_name),
            Unreachable::Selection(selection) => f.write_str(selection),
        }
    }
}

impl From<GraphError> for WalkOperationError {
    fn from(error: GraphError) -> Self {
        WalkOperationError::GraphFailure(Box::new(error))
    }
}
