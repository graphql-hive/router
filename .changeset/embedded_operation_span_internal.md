---
hive-router: patch
---

# The `graphql.operation` span of an embedded router is an `internal` span

A router embedded in an application (`RouterBuilder`, with `spans(true)`) marked the `graphql.operation` span of each `Router::execute` call as a `server` span, as the router's HTTP server does. No request crosses a process boundary there: the application owns the server span of the request it serves, so a trace had two server spans for one request, or a server span with no request behind it.

The span's `otel.kind` is now `internal` for operations run with `Router::execute`. Its name, its attributes and its place in the trace are unchanged, and so are the spans of the router's HTTP and WebSocket servers.
