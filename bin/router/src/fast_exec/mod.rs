//! Builds the execution program, what the executor runs a plan from: subgraph bodies to client
//! bytes without value trees.
//! See `docs/design/new-pipeline.md`.

pub use crate::executor::program;

pub use crate::executor::execution::plan::{Completion, OperationRun, PathSeg, PreparedRequest};
pub use program::{build, build_described, build_for, build_with_reuse, ExecutionProgram};
