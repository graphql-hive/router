//! GraphQL operation validation on the planner's lexer. The schema is built once from the SDL
//! document, operations are read straight off the parsed document.

pub use crate::query_planner::planner::doc;
pub(crate) mod fmt;
mod overlap;
pub mod schema;
mod validate;

pub use doc::{parse, Doc};
pub use schema::Schema;
pub use validate::{validate, Error, MaxDepth, Options};

#[cfg(test)]
mod tests;
