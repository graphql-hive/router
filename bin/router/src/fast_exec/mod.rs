//! Runs fast-qp plans: subgraph bodies to client bytes without value trees.
//! See `docs/design/new-pipeline.md`.

pub mod parse;
pub mod program;
pub mod run;
pub mod store;
pub mod write;

pub use program::{build, build_with_reuse, Program};
pub use run::{Completion, Outgoing, PathSeg, Run};
