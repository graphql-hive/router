// mirrors the recursion_limit bump in bin/router/src/lib.rs: the test harness builds
// the same nested ntex middleware stack, which needs the same higher layout-recursion budget.
#![recursion_limit = "256"]

#[cfg(test)]
mod authorization_directives_filter;
#[cfg(test)]
mod authorization_directives_reject;
#[cfg(test)]
mod authorization_interface_implementations;
#[cfg(test)]
mod authorization_plugin_authentication;
#[cfg(test)]
mod authorization_rejected_paths;
#[cfg(test)]
mod body_limit;
#[cfg(test)]
mod cache;
#[cfg(test)]
mod cache_control;
#[cfg(test)]
mod circuit_breaker;
#[cfg(test)]
mod compression;
#[cfg(test)]
mod conditional_directives;
#[cfg(test)]
mod context;
#[cfg(test)]
mod coprocessor;
#[cfg(test)]
mod defer;
#[cfg(test)]
mod demand_control;
#[cfg(test)]
mod demand_control_parity;
#[cfg(test)]
mod disable_introspection;
#[cfg(test)]
mod entity_batching;
#[cfg(test)]
mod entity_reuse;
#[cfg(test)]
mod env_vars;
#[cfg(test)]
mod error_handling;
#[cfg(test)]
mod error_masking;
#[cfg(test)]
mod extensions_propagation;
#[cfg(test)]
mod fetch_scheduling;
#[cfg(test)]
mod file_supergraph;
#[cfg(test)]
mod graceful_shutdown;
#[cfg(test)]
mod header_limit;
#[cfg(test)]
mod header_propagation;
#[cfg(test)]
mod hive_cdn_supergraph;
#[cfg(test)]
mod http;
#[cfg(test)]
mod http2;
#[cfg(test)]
mod http_callback;
#[cfg(test)]
mod introspection;
#[cfg(test)]
mod issues;
#[cfg(test)]
mod jwt;
#[cfg(test)]
mod keep_alive;
#[cfg(test)]
mod laboratory;
#[cfg(test)]
mod max_aliases;
#[cfg(test)]
mod max_connections_per_host;
#[cfg(test)]
mod max_depth;
#[cfg(test)]
mod max_directives;
#[cfg(test)]
mod max_tokens;
#[cfg(test)]
mod mutation_stops_on_null;
#[cfg(test)]
mod operation_name;
#[cfg(test)]
mod override_subgraph_urls;
#[cfg(test)]
mod persisted_documents;
#[cfg(test)]
mod plugin_operation_filter;
mod plugin_subgraph_hooks;
#[cfg(test)]
mod probes;
#[cfg(test)]
mod query_plan_cache;
#[cfg(test)]
mod read_deadline;
mod requires_inputs;
#[cfg(test)]
mod router_timeout;
#[cfg(test)]
mod skip_entity_fetch;
#[cfg(test)]
mod storage;
#[cfg(test)]
mod subgraph_apq;
#[cfg(test)]
mod subgraph_compression;
#[cfg(test)]
mod subscription_dedupe_teardown;
#[cfg(test)]
mod subscriptions;
#[cfg(test)]
mod supergraph;
#[cfg(test)]
mod telemetry;
#[cfg(test)]
mod timeout_per_subgraph;
#[cfg(test)]
mod tls;
#[cfg(test)]
mod traffic_shaping;
#[cfg(test)]
mod unplannable;
#[cfg(test)]
mod variables_coercion;
#[cfg(test)]
mod websocket;
#[cfg(test)]
mod websocket_pool;
#[cfg(test)]
mod websocket_timers;

pub use insta;
pub use mockito;
#[cfg(test)]
mod embedded_router;
pub mod testkit;
