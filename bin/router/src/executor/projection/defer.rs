//! `@defer` delivery. Not ported to the new pipeline yet (docs/design/fast-planner/port.md),
//! only the format a client asks for is read.

/// Which incremental delivery format the client asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IncrementalFormat {
    /// `multipart/mixed;incrementalSpec=v0.2`, also used for SSE and WebSocket.
    #[default]
    Spec,
    /// `multipart/mixed;deferSpec=20220824`
    Legacy,
}
