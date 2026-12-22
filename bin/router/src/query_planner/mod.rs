// TODO: enable this cross-lib to avoid panics
// #![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod ast;
pub mod consumer_schema;
pub mod federation_spec;
pub mod utils;

pub mod planner;
mod planning;
pub mod state;

pub use planning::{PlannerSchemas, PlanningInput, ProgramError};

#[cfg(test)]
pub(crate) mod tests;
