//! Apollo Connectors declarations and JSONSelection mappings for GraphQL federation.

#![warn(missing_docs)]

mod expand;
pub mod mapping;
mod models;
pub mod schema;
pub mod validation;

pub use expand::{Expansion, ExpansionError, SyntheticSubgraph};
pub use models::*;
pub use schema::SubgraphSchema;
pub use validation::{validate, ValidationResult};

/// The Connect specification version linked by a subgraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectVersion {
    /// Connect v0.1.
    V0_1,
    /// Connect v0.2.
    V0_2,
    /// Connect v0.3.
    V0_3,
    /// Connect v0.4.
    V0_4,
}
