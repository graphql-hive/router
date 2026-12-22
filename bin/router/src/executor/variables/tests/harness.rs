//! Runs an operation and its JSON variables through the same steps the router pipeline uses
//! before coercion (parse, normalize, partition), then calls the real `CoercedVariables::coerce`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock};

use sonic_rs::Value;

use crate::executor::introspection::schema::{SchemaMetadata, SchemaWithMetadata};
use crate::executor::variables::{
    CoercedVariables, ValidationOptions, VariableCoercionError, VariableDefinition,
};
use crate::query_planner::consumer_schema::ConsumerSchema;
use graphql_tools::validation;

struct TestSchema {
    metadata: SchemaMetadata<'static>,
    /// the consumer schema as the router's validator reads it
    validation_schema: validation::Schema<'static>,
}

static SCHEMA: LazyLock<TestSchema> = LazyLock::new(|| {
    let text = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixture/variables_coercion/supergraph.graphql"
    ));
    let consumer_schema = ConsumerSchema::new(text, false).unwrap();
    let metadata = consumer_schema.schema_metadata();
    // leaked once for the whole test run, the schema borrows its names from the text
    let sdl: &'static str = consumer_schema.sdl().to_string().leak();
    let validation_schema = validation::Schema::new(&crate::sdl::parse(sdl).unwrap());

    TestSchema {
        metadata,
        validation_schema,
    }
});

/// What coercion produced for a request.
#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    /// The coerced variables. A variable with no entry is absent (not `null`).
    Coerced(BTreeMap<String, Value>),
    /// The request error messages.
    Rejected(Vec<String>),
}

/// Coerces `variables` (a JSON object) for `operation`, without running validation first.
pub(super) fn coerce(operation: &str, variables: &str) -> Outcome {
    coerce_with_options(operation, variables, ValidationOptions::default())
}

pub(super) fn coerce_with_options(
    operation: &str,
    variables: &str,
    options: ValidationOptions,
) -> Outcome {
    let doc = validation::parse(operation)
        .unwrap_or_else(|err| panic!("failed to parse operation: {err:?}\n{operation}"));
    let definitions =
        Arc::new(VariableDefinition::of_doc(&doc, None, &SCHEMA.metadata, options).into());

    let mut variables: HashMap<String, Value> = sonic_rs::from_str(variables)
        .unwrap_or_else(|err| panic!("variables must be a JSON object: {err}\n{variables}"));

    match CoercedVariables::coerce(&definitions, &mut variables, &SCHEMA.metadata, options) {
        Ok(coerced) => Outcome::Coerced(
            coerced
                .iter()
                .map(|(name, value)| (name.to_string(), value.clone()))
                .collect(),
        ),
        Err(err) => Outcome::Rejected(messages(&err)),
    }
}

/// Like `coerce`, with `validation.disable_unknown_input_fields_validation` turned on.
pub(super) fn coerce_without_unknown_fields_validation(
    operation: &str,
    variables: &str,
) -> Outcome {
    coerce_with_options(
        operation,
        variables,
        ValidationOptions {
            disable_unknown_input_fields_validation: true,
            ..Default::default()
        },
    )
}

/// The coerced variables `expected` (a JSON object) parses to.
pub(super) fn coerced(expected: &str) -> Outcome {
    Outcome::Coerced(
        sonic_rs::from_str(expected)
            .unwrap_or_else(|err| panic!("expected must be a JSON object: {err}\n{expected}")),
    )
}

/// The request error messages for a coercion error. The only place that knows the error type.
fn messages(err: &VariableCoercionError) -> Vec<String> {
    vec![err.to_string()]
}

/// Asserts that coercion accepts `variables` and produces `expected` (a JSON object).
#[track_caller]
pub(super) fn assert_coerced(operation: &str, variables: &str, expected: &str) {
    let expected: BTreeMap<String, Value> = sonic_rs::from_str(expected)
        .unwrap_or_else(|err| panic!("expected must be a JSON object: {err}\n{expected}"));
    assert_eq!(
        coerce(operation, variables),
        Outcome::Coerced(expected),
        "\noperation: {operation}\nvariables: {variables}"
    );
}

/// Asserts that coercion accepts `variables` and that the coerced variables serialize to
/// exactly `expected`, the JSON text sent to subgraphs (keys sorted). Unlike `assert_coerced`,
/// this catches numbers whose digits change on the way through.
#[track_caller]
pub(super) fn assert_forwarded(operation: &str, variables: &str, expected: &str) {
    match coerce(operation, variables) {
        Outcome::Coerced(coerced) => assert_eq!(
            sonic_rs::to_string(&coerced).unwrap(),
            expected,
            "\noperation: {operation}\nvariables: {variables}"
        ),
        rejected => panic!(
            "expected the variables to be accepted, got {rejected:?}\noperation: {operation}\nvariables: {variables}"
        ),
    }
}

/// Asserts that the router's JSON parser rejects `variables`, so the request fails before
/// coercion runs.
#[track_caller]
pub(super) fn assert_invalid_json(variables: &str) {
    let parsed = sonic_rs::from_str::<HashMap<String, Value>>(variables);
    assert!(
        parsed.is_err(),
        "expected invalid JSON, parsed {parsed:?}\nvariables: {variables}"
    );
}

/// Asserts that coercion rejects `variables` with exactly one request error, `expected`.
#[track_caller]
pub(super) fn assert_rejected(operation: &str, variables: &str, expected: &str) {
    assert_eq!(
        coerce(operation, variables),
        Outcome::Rejected(vec![expected.to_string()]),
        "\noperation: {operation}\nvariables: {variables}"
    );
}

/// Asserts that the router's validation rejects `operation` with an error from `rule`
/// (an error code, e.g. `ValuesOfCorrectType`).
#[track_caller]
pub(super) fn assert_rejected_by_validation(operation: &str, rule: &str) {
    let doc = validation::parse(operation)
        .unwrap_or_else(|err| panic!("failed to parse operation: {err:?}\n{operation}"));
    let errors = validation::validate(
        &SCHEMA.validation_schema,
        &doc,
        &validation::Options::default(),
    );
    assert!(
        errors.iter().any(|error| error.code == rule),
        "expected a {rule} validation error\noperation: {operation}\nerrors: {errors:#?}"
    );
}
