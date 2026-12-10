//! Operation validation: the schema is built once from an SDL document, operations are read
//! straight off the parsed document.

pub use crate::doc;
pub mod fmt;
mod overlap;
pub mod schema;
mod validate;

pub use doc::{parse, Doc};
pub use schema::Schema;
pub use validate::{validate, Error, MaxDepth, Options};

#[cfg(test)]
mod tests;
