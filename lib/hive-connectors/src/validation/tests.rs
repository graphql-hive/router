use super::*;
use crate::{
    schema::{Argument, Field, TypeDefinition, TypeKind},
    ConnectVersion::*,
};
use serde_json::json;

fn object(fields: &[(&str, &str)]) -> TypeDefinition {
    let mut ty = TypeDefinition::new(TypeKind::Object);
    for &(name, reference) in fields {
        ty.fields.insert(
            name.into(),
            Field {
                ty: reference.into(),
                ..Field::default()
            },
        );
    }
    ty
}

fn schema() -> SubgraphSchema {
    let mut schema = SubgraphSchema::new("STORE".into(), "store".into(), V0_4);
    schema.query = Some("Query".into());
    let mut query = object(&[("item", "String")]);
    query.fields.get_mut("item").unwrap().arguments.insert(
        "id".into(),
        Argument {
            ty: "ID!".into(),
            default_value: None,
        },
    );
    schema.types.insert("Query".into(), query);
    schema
}

fn connect(parent: &str, field: Option<&str>, args: Value) -> (ConnectorPosition, Value) {
    (
        ConnectorPosition {
            type_name: parent.into(),
            field_name: field.map(str::to_owned),
        },
        args,
    )
}

fn directives(args: Value) -> Directives {
    Directives {
        connectors: vec![connect("Query", Some("item"), args)],
        ..Directives::default()
    }
}

fn codes(schema: &SubgraphSchema, directives: Directives) -> Vec<&'static str> {
    validate(schema, directives)
        .into_iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn source_names_and_references() {
    for (name, expected) in [
        ("", "EMPTY_SOURCE_NAME"),
        ("_a", "INVALID_SOURCE_NAME"),
        ("a b", "INVALID_SOURCE_NAME"),
        ("é", "INVALID_SOURCE_NAME"),
        (&"a".repeat(65), "INVALID_SOURCE_NAME"),
    ] {
        let mut input = directives(json!({"selection":"1"}));
        input
            .sources
            .push(json!({"name":name,"http":{"baseURL":"https://a"}}));
        assert_eq!(codes(&schema(), input), [expected]);
    }
    let mut input = directives(json!({"source":"other","http":{"GET":"/"},"selection":"$"}));
    input.sources = vec![json!({"name":"a-b_2","http":{"baseURL":"https://a"}}); 2];
    assert_eq!(
        codes(&schema(), input),
        ["DUPLICATE_SOURCE_NAME", "SOURCE_NAME_MISMATCH"]
    );
    let input = directives(json!({"source":"other","http":{},"selection":"$"}));
    let errors = validate(&schema(), input);
    assert_eq!(errors[0].code, "NO_SOURCES_DEFINED");
    assert_eq!(errors[0].severity(), Severity::Error);
    assert_eq!(errors[1].code, "NO_SOURCE_IMPORT");
    assert_eq!(errors[1].severity(), Severity::Warning);
}

#[test]
fn declarations_are_located_in_original_order() {
    let mut input = directives(json!({"selection":"1", "id":"_ok"}));
    input.connectors.push(input.connectors[0].clone());
    input.connectors.push(connect(
        "Query",
        Some("item"),
        json!({"selection":"1", "id":"1x"}),
    ));
    input
        .connectors
        .push(connect("Query", Some("item"), json!({"selection":"{"})));
    let location = Location::Connector(3, input.connectors[3].0.clone());
    let errors = validate(&schema(), input);
    assert_eq!(errors[0].code, "DUPLICATE_ID_NAME");
    assert_eq!(errors[1].code, "INVALID_CONNECTOR_ID_NAME");
    assert_eq!(errors[2].code, "INVALID_SELECTION");
    assert_eq!(errors[2].location.as_deref(), Some(&location));
    assert_eq!(errors[2].argument.as_deref(), Some("selection"));
    assert!(errors[2].offset.is_some());
    assert!(errors[2]
        .message
        .contains("Query.item @connect(selection:)"));
}

#[test]
fn transport_structure() {
    for (http, code) in [
        (json!({}), "MISSING_HTTP_METHOD"),
        (json!({"GET":"/", "POST":"/"}), "MULTIPLE_HTTP_METHODS"),
        (json!({"GET":"/"}), "RELATIVE_CONNECT_URL_WITHOUT_SOURCE"),
        (json!({"GET":"ftp://a"}), "INVALID_URL_SCHEME"),
        (json!({"GET":"https://{$args.id}"}), "INVALID_URL"),
        (
            json!({"GET":"https://a", "headers":{"name":"Host", "from":"x"}}),
            "INVALID_HEADER",
        ),
        (
            json!({"GET":"https://a", "headers":[{"name":"X", "value":"a"},{"name":"x", "from":"y"}]}),
            "HTTP_HEADER_NAME_COLLISION",
        ),
    ] {
        assert_eq!(
            codes(&schema(), directives(json!({"http":http,"selection":"$"}))),
            [code]
        );
    }
    let mut input = directives(json!({"http":{"GET":"https://a"},"source":"api","selection":"$"}));
    input
        .sources
        .push(json!({"name":"api","http":{"baseURL":"https://{$args.id}"}}));
    assert_eq!(
        codes(&schema(), input),
        ["INVALID_URL", "ABSOLUTE_CONNECT_URL_WITH_SOURCE"]
    );
    let mut schema = schema();
    schema.version = V0_3;
    assert_eq!(
        codes(&schema, directives(json!({"selection":"$"}))),
        ["HTTP_OMITTED_REQUIRES_V0_4"]
    );
}
