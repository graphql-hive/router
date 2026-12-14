//! Runs the planner's plans: subgraph bodies to client bytes without value trees.
//! See `docs/design/new-pipeline.md`.

pub mod program;

pub use crate::executor::execution::plan::{Completion, OperationRun, PathSeg, PreparedRequest};
pub use program::{build, build_described, build_for, build_with_reuse, ExecutionProgram};
