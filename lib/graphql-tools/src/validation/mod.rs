//! Operation validation: the schema is built once from an SDL document, operations are read
//! straight off the parsed document.

pub use crate::doc;
pub mod fmt;
mod overlap;
#[cfg(test)]
mod overlap_tests;
pub mod schema;
mod validate;

pub use doc::{parse, Doc};
pub use schema::Schema;
pub use validate::{validate, walkable, Error, MaxDepth, Options, Unwalkable};

#[cfg(test)]
mod tests;
