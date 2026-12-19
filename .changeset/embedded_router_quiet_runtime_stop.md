---
hive-router: patch
---

# An embedded router stops quietly when its Tokio runtime stops

A router embedded in an application (`RouterBuilder`) runs its background work on one thread of its own, on top of the application's Tokio runtime. When that runtime stopped while the router was still running, as when `main` returns without a call to `Router::shutdown`, that thread panicked with `A Tokio 1.x context was found, but it is being shutdown`: it polled a timer of a runtime that was gone. The panic changed nothing, as the process was on its way out, but it could print at every exit.

The router thread now stops when the runtime does. The runtime's shutdown waits for it to get there: a millisecond or two when the thread is idle, longer when it's in the middle of something (loading a supergraph, say), and `http.shutdown_timeout` at most, for each router on the runtime.

A router thread that's busy for longer than that is left behind, and the panic is still possible there: the runtime stops, and what the thread polls next that uses a timer panics with the same message. The router logs a warning when it gives up waiting.

A router that stops this way doesn't shut down gracefully: its telemetry and usage reports aren't flushed, and the plugins' `on_shutdown` doesn't run. It logs a warning that says so. Call `Router::shutdown` before the runtime stops to get those.

A `Router` that outlives its runtime is shut down, as after `Router::shutdown`: `is_ready()` returns `false` and `execute()` fails with `ExecuteError::ShutDown`, also when it's called from another runtime.
