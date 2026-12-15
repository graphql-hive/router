//! Apollo Connectors declarations and JSONSelection mappings for GraphQL federation.

#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

mod expand;
pub mod mapping;
mod models;
pub mod schema;
pub mod validation;

pub use expand::{Expansion, ExpansionError, SyntheticSubgraph};
pub use models::{
    is_static_header, is_transport_header, Batch, ConnectHttp, Connector, ConnectorHttpMethod,
    ConnectorPosition, Diagnostic, Errors, Header, HeaderValue, Source, SourceHttp,
    HOP_BY_HOP_HEADERS,
};
pub use schema::SubgraphSchema;
pub use validation::{validate, ValidationResult};

/// The Connect specification version linked by a subgraph. Parse the version suffix,
/// such as `v0.4`, with [`str::parse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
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

impl std::str::FromStr for ConnectVersion {
    type Err = &'static str;

    fn from_str(version: &str) -> Result<Self, Self::Err> {
        match version {
            "v0.1" => Ok(Self::V0_1),
            "v0.2" => Ok(Self::V0_2),
            "v0.3" => Ok(Self::V0_3),
            "v0.4" => Ok(Self::V0_4),
            _ => Err("unsupported connect version"),
        }
    }
}
