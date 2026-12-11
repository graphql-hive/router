use std::future::Future;
use std::sync::atomic::{AtomicU8, Ordering};

use tokio::task::futures::TaskLocalFuture;
use tracing::{Level, Span};

tokio::task_local! {
    static IN_PROCESS_TRACING: InProcessTracing;
}

/// The tracing of one operation run in-process, with `Router::execute`.
///
/// [`MAX_LEVEL`] is one switch for the whole process, and it belongs to the HTTP server. A
/// router embedded in an application shares the process with whatever else runs there, other
/// routers included, so its setting travels with each of its operations instead.
pub(crate) struct InProcessTracing {
    /// Whether the router creates its spans for this operation.
    pub spans: bool,
    /// The trace the headers passed with the operation name. Requests to subgraphs and
    /// coprocessors continue it when the current span carries no trace the router can read.
    pub parent: opentelemetry::Context,
}

impl InProcessTracing {
    /// Runs `f` with the trace the operation's headers name, when called from an operation
    /// that runs in-process.
    #[inline]
    pub fn with_parent<R>(f: impl FnOnce(&opentelemetry::Context) -> R) -> Option<R> {
        IN_PROCESS_TRACING
            .try_with(|tracing| f(&tracing.parent))
            .ok()
    }
}

pub(crate) trait WithInProcessTracing: Future + Sized {
    fn with_in_process_tracing(
        self,
        tracing: InProcessTracing,
    ) -> TaskLocalFuture<InProcessTracing, Self> {
        IN_PROCESS_TRACING.scope(tracing, self)
    }
}

impl<F: Future> WithInProcessTracing for F {}

// Atomic representation of the max enabled tracing level.
// 0: Off, 1: Error, 2: Warn, 3: Info, 4: Debug, 5: Trace
static MAX_LEVEL: AtomicU8 = AtomicU8::new(3); // Default to Info

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub enum TelemetryLevel {
    Off = 0,
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

#[inline]
pub fn set_tracing_level(level: TelemetryLevel) {
    MAX_LEVEL.store(level as u8, Ordering::Relaxed);
}

#[inline]
pub fn set_tracing_enabled(enabled: bool) {
    if enabled {
        set_tracing_level(TelemetryLevel::Info);
    } else {
        set_tracing_level(TelemetryLevel::Off);
    }
}

#[inline]
fn level_to_u8(level: Level) -> u8 {
    match level {
        Level::ERROR => 1,
        Level::WARN => 2,
        Level::INFO => 3,
        Level::DEBUG => 4,
        Level::TRACE => 5,
    }
}

/// Whether the router creates spans of `level`: what the operation says when it runs
/// in-process, and the process-wide level otherwise.
#[inline]
pub fn is_level_enabled(level: Level) -> bool {
    let max_level = IN_PROCESS_TRACING
        .try_with(|tracing| {
            // as `set_tracing_enabled` does for the process
            if tracing.spans {
                TelemetryLevel::Info as u8
            } else {
                TelemetryLevel::Off as u8
            }
        })
        .unwrap_or_else(|_| MAX_LEVEL.load(Ordering::Relaxed));

    max_level >= level_to_u8(level)
}

#[inline]
pub fn disabled_span() -> Span {
    Span::none()
}
