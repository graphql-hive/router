use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use futures::stream::BoxStream;
use http::StatusCode;
use serde::Serialize;
use sonic_rs::JsonValueTrait;
use tracing::error;

use crate::executor::response::graphql_error::GraphQLError;
use crate::telemetry::logging::targets;

pub type VariablesMap = HashMap<String, sonic_rs::Value>;

#[derive(Clone, Debug, Default)]
pub struct CoerceVariablesPayload {
    pub variables_map: Option<VariablesMap>,
}

impl CoerceVariablesPayload {
    /// All coerced variables, including any defaults applied during coercion.
    pub fn variables(&self) -> Option<&VariablesMap> {
        self.variables_map.as_ref()
    }

    /// The coerced value of `name`, including any default applied during coercion.
    pub fn variable(&self, name: &str) -> Option<&sonic_rs::Value> {
        self.variables().and_then(|vars| vars.get(name))
    }

    pub fn variable_equals_true(&self, name: &str) -> bool {
        self.variable(name)
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }
}

pub struct PlanSubscriptionOutput {
    pub body: BoxStream<'static, Vec<u8>>,
    pub error_count: usize,
}

pub enum QueryPlanExecutionResult {
    Single(PlanExecutionOutput),
    Stream(PlanSubscriptionOutput),
    /// An incremental (`@defer`) response, the primary part first.
    Parts(PlanPartsOutput),
}

/// An incremental response: its first part, already run, and the parts after it. `error_count`
/// adds up the errors of the parts as they go out.
pub struct PlanPartsOutput {
    pub head: PartsHead,
    pub rest: BoxStream<'static, Vec<u8>>,
    pub error_count: Arc<AtomicUsize>,
}

/// The first item of an incremental response: the primary part, a plugin's response or a
/// failure.
#[derive(Default)]
pub struct PartsHead {
    pub body: Vec<u8>,
    /// The status of the response head. `on_graphql_error` can change it for the primary part,
    /// like for a regular response. Later parts can't, the head is out by then.
    pub status: StatusCode,
    /// The body is a plugin's answer from `on_execute`, not a part. It goes out as a regular
    /// response, the way it would without `@defer`.
    pub plugin_response: bool,
}

#[derive(Default)]
pub struct PlanExecutionOutput {
    pub body: Vec<u8>,
    pub error_count: usize,
    pub status_code: StatusCode,
}

#[derive(Serialize)]
pub struct FailedExecutionResult {
    pub errors: Vec<GraphQLError>,
}

impl FailedExecutionResult {
    pub fn serialize(&self) -> Vec<u8> {
        sonic_rs::to_vec(&self).unwrap_or_else(|err| {
            // should never happen. result should always serialize - but hey, no unwraps
            error!(target: targets::CORE, error = ?err, "Failed to serialize pipeline error to response");

            sonic_rs::to_vec(&FailedExecutionResult {
                errors: vec![GraphQLError::from_message_and_code(
                    "Failed to serialize error response",
                    "INTERNAL_SERVER_ERROR",
                )],
            })
            .unwrap()
        })
    }
}
