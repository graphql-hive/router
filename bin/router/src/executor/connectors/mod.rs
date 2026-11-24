//! Apollo GraphOS Connectors execution (composed supergraph `@join__directive` metadata).
//!
//! Transport templates are precompiled in the query planner (`ConnectorPlanBook`); each fetch
//! step carries an optional `ConnectorTransportPlan` so the executor avoids per-request supergraph
//! scans.

mod json_selection;
mod runtime;

pub use runtime::execute_connector_transport;
