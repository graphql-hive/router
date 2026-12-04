//! Runs fast-qp plans: subgraph bodies to client bytes without value trees.
//! See `docs/design/new-pipeline.md`.

pub mod errors;
pub mod parse;
pub mod program;
pub mod run;
pub mod store;
pub mod write;

pub use program::{build, Program};
pub use run::{Outgoing, Run};
