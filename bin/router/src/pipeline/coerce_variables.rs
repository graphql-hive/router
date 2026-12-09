use std::collections::HashMap;

use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::executor::variables::collect_variables_with_options;
use crate::telemetry::logging::targets;
use crate::telemetry::traces::spans::graphql::GraphQLVariableCoercionSpan;
use sonic_rs::Value;
use tracing::{debug, warn};

use crate::pipeline::error::{ClientPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use graphql_tools::validation::rules::ValidationOptions;

#[inline]
pub fn coerce_request_variables(
    supergraph: &SupergraphSnapshot,
    variables: &mut HashMap<String, Value>,
    normalized_operation: &GraphQLNormalizationPayload,
    validation_options: ValidationOptions,
) -> Result<CoerceVariablesPayload, PipelineError> {
    let span = GraphQLVariableCoercionSpan::new();
    let _guard = span.span.enter();
    match collect_variables_with_options(
        &normalized_operation.variable_definitions,
        variables,
        &supergraph.metadata,
        validation_options,
    ) {
        Ok(values) => {
            debug!(
                target: targets::COERCE_VARIABLES,
                variables = ?values,
                "successfully collected variables from incoming request",
            );

            Ok(CoerceVariablesPayload {
                variables_map: values,
            })
        }
        Err(err) => {
            warn!(
                target: targets::COERCE_VARIABLES,
                error = %err,
                "failed to collect variables from incoming request",
            );
            Err(ClientPipelineError::VariablesCoercionError(err).into())
        }
    }
}
