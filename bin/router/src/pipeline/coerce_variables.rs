use std::collections::HashMap;

use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::executor::variables::{
    collect_variables_with_options, validate_runtime_value, VariableCoercionError,
    VariableDefinition,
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
            .map_err(rejected)?;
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
                return Err(rejected(VariableCoercionError::InvalidArgumentValue {
                    argument: extracted.argument.clone(),
                    path,
                    reason,
                })
                .into());
            }
            values.insert(extracted.name.clone(), extracted.value.clone());
        }
    }
    log_coerced(definitions, values.as_ref());
    Ok(CoerceVariablesPayload {
        variables_map: values,
    })
}

/// Logs which value is wrong, never the value: it's user data. The client's error has both.
fn rejected(err: VariableCoercionError) -> ClientPipelineError {
    warn!(
        target: targets::COERCE_VARIABLES,
        error = %err.place(),
        "failed to collect variables from incoming request",
    );
    ClientPipelineError::VariablesCoercionError(err)
}

/// Logs the names of the variables that have a value, never the values: they're user data.
fn log_coerced(definitions: &[VariableDefinition], values: Option<&HashMap<String, Value>>) {
    debug!(
        target: targets::COERCE_VARIABLES,
        variables = ?definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .filter(|&name| values.is_some_and(|values| values.contains_key(name)))
            .collect::<Vec<_>>(),
        "successfully collected variables from incoming request",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::introspection::schema::SchemaMetadata;
    use crate::pipeline::validation::fast;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Everything `run` logs, debug level included
    fn logs_of(run: impl FnOnce()) -> String {
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let bytes = logs.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// Coerces `variables` and logs what the pipeline logs
    fn coerce(query: &str, variables: &str) -> Result<(), ClientPipelineError> {
        let metadata = SchemaMetadata::default();
        let options = ValidationOptions::default();
        let doc = fast::parse(query).unwrap();
        let definitions = VariableDefinition::of_doc(&doc, None, &metadata, options);
        let mut variables = sonic_rs::from_str(variables).unwrap();
        let values =
            collect_variables_with_options(&definitions, &mut variables, &metadata, options)
                .map_err(rejected)?;
        log_coerced(&definitions, values.as_ref());
        Ok(())
    }

    #[test]
    fn logs_name_the_variables_without_their_values() {
        let logs = logs_of(|| {
            coerce(
                r#"query ($b: String, $a: Int = 987654, $absent: Int) { x }"#,
                r#"{"b":"secret-value"}"#,
            )
            .unwrap();
        });
        assert!(logs.contains(r#"variables=["b", "a"]"#), "{logs}");
        assert!(!logs.contains("secret-value"), "{logs}");
        assert!(!logs.contains("987654"), "{logs}");
    }

    #[test]
    fn a_rejected_value_is_logged_by_its_place_and_told_to_the_client() {
        let mut client = String::new();
        let logs = logs_of(|| {
            let err = coerce("query ($ids: [Int]) { x }", r#"{"ids":[1,"secret-value"]}"#);
            client = err.unwrap_err().to_string();
        });
        assert!(logs.contains(r#"error=variable "$ids" at [1]"#), "{logs}");
        assert!(!logs.contains("secret-value"), "{logs}");
        assert!(client.contains("secret-value"), "{client}");
    }

    #[test]
    fn a_rejected_default_is_logged_without_the_value() {
        let logs = logs_of(|| {
            coerce(r#"query ($n: Int = "secret-value") { x }"#, "{}").unwrap_err();
        });
        assert!(logs.contains(r#"error=default of variable "$n""#), "{logs}");
        assert!(!logs.contains("secret-value"), "{logs}");
    }
}
