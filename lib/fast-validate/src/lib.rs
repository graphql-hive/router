//! GraphQL operation validation on fast-qp's lexer. Gives the same errors as
//! `graphql_tools::validation::validate` with the router's plan: same messages, locations and
//! order. The schema is built once from a graphql-tools schema document, operations never touch
//! graphql-tools types.

pub mod doc;
mod fmt;
mod overlap;
pub mod schema;
mod validate;

pub use doc::{parse, Doc};
pub use schema::Schema;
pub use validate::{validate, Error, MaxDepth, Options};
