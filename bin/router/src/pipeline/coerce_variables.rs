use std::collections::HashMap;

use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::executor::variables::{
    collect_variables_with_options, validate_runtime_value, VariableCoercionError,
};
use crate::telemetry::logging::targets;
use crate::telemetry::traces::spans::graphql::GraphQLVariableCoercionSpan;
use sonic_rs::Value;
use tracing::{debug, warn};

use crate::executor::variables::ValidationOptions;
use crate::pipeline::error::{ClientPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;

#[inline]
pub fn coerce_request_variables(
    supergraph: &SupergraphSnapshot,
    variables: &mut HashMap<String, Value>,
    normalized_operation: &GraphQLNormalizationPayload,
    validation_options: ValidationOptions,
) -> Result<CoerceVariablesPayload, PipelineError> {
    let span = GraphQLVariableCoercionSpan::new();
    let _guard = span.span.enter();
    // the hard-coded arguments the planner reads as variables come last in the definitions,
    // in the same order. They go straight into the coerced values, not through the client's map.
    let extracted = &normalized_operation.extracted_arguments;
    let definitions = &normalized_operation.variable_definitions;
    let (client_definitions, extracted_definitions) =
        definitions.split_at(definitions.len() - extracted.len());
    let metadata = &supergraph.schemas().metadata;
    let mut values =
        collect_variables_with_options(client_definitions, variables, metadata, validation_options)
            .map_err(|err| {
                warn!(
                    target: targets::COERCE_VARIABLES,
                    error = %err,
                    "failed to collect variables from incoming request",
                );
                ClientPipelineError::VariablesCoercionError(err)
            })?;
    if !extracted.is_empty() {
        let values = values.get_or_insert_with(|| HashMap::with_capacity(extracted.len()));
        for (definition, extracted) in extracted_definitions.iter().zip(extracted.iter()) {
            debug_assert_eq!(definition.name, extracted.name);
            // inline values are validated before they're turned into variables, so this
            // shouldn't fail. If it does, the error names the argument the client wrote, not
            // `$_v0`.
            if let Err(invalid) = validate_runtime_value(
                extracted.value.as_ref(),
                &definition.ty,
                metadata,
                validation_options,
            ) {
                let (path, reason) = invalid.path();
                let err = VariableCoercionError::InvalidArgumentValue {
                    argument: extracted.argument.clone(),
                    path,
                    reason,
                };
                warn!(
                    target: targets::COERCE_VARIABLES,
                    error = %err,
                    "failed to collect variables from incoming request",
                );
                return Err(ClientPipelineError::VariablesCoercionError(err).into());
            }
            values.insert(extracted.name.clone(), extracted.value.clone());
        }
    }
    debug!(
        target: targets::COERCE_VARIABLES,
        variables = ?values,
        "successfully collected variables from incoming request",
    );
    Ok(CoerceVariablesPayload {
        variables_map: values,
    })
}
