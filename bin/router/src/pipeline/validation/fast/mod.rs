//! GraphQL operation validation on the planner's lexer. Gives the same errors as
//! `graphql_tools::validation::validate` with the router's plan: same messages, locations and
//! order. The schema is built once from a graphql-tools schema document, operations never touch
//! graphql-tools types. `to_graphql_tools` gives the graphql-tools document for code that
//! still wants one.

mod convert;
pub use crate::query_planner::planner::doc;
pub(crate) mod fmt;
mod overlap;
pub mod schema;
mod validate;

pub use convert::{to_graphql_tools, value as to_graphql_tools_value};
pub use doc::{parse, Doc};
pub use schema::Schema;
pub use validate::{validate, Error, MaxDepth, Options};
