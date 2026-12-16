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
        .diagnostics
        .into_iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn composition_models_expand_without_runtime_compilation() {
    use std::sync::Arc;

    let mut schema = schema();
    let mut input = directives(json!({
        "source":"api", "http":{"GET":"/a/../item"}, "batch":{"maxSize":0}, "selection":"$"
    }));
    input
        .sources
        .push(json!({"name":"api", "http":{"baseURL":"https://a"}}));
    let result = validate(&schema, input);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    assert_eq!(result.sources[0].name, "api");
    assert_eq!(
        result.connectors[0].batch.as_ref().unwrap().max_size,
        Some(0)
    );
    for source in result.sources {
        schema.sources.insert(source.name.clone(), Arc::new(source));
    }
    schema.connectors = result.connectors.into_iter().map(Arc::new).collect();
    let mut expansion = crate::Expansion::new(
        HashSet::from([schema.graph.clone()]),
        HashSet::from([schema.name.clone()]),
    );
    let expanded = expansion.expand(&schema).unwrap();
    assert_eq!(expanded[0].0.coordinate, "store:Query.item[0]");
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
    let errors = validate(&schema(), input).diagnostics;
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
    input
        .sources
        .push(json!({"name":"api", "http":{"baseURL":"https://a"}}));
    let result = validate(&schema(), input);
    assert!(result.sources.is_empty() && result.connectors.is_empty());
    let errors = result.diagnostics;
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
fn mappings_have_phase_specific_inputs_and_results() {
    for (key, value, expected) in [
        ("body", "id", "INVALID_BODY"),
        ("body", "$args.other", "INVALID_BODY"),
        ("body", "$response.headers.x", "INVALID_BODY"),
        ("body", "$args.id->unknown", "INVALID_BODY"),
        ("body", "$args.id->first()", "INVALID_BODY"),
        ("path", "[{}]", "INVALID_URL_PROPERTY"),
        ("queryParams", "[1]", "INVALID_URL_PROPERTY"),
        ("GET", "https://a/{$request.headers.x}", "INVALID_URL"),
        ("GET", "https://a/{$this.id}", "INVALID_URL"),
        ("GET", "https://a/{$status}", "INVALID_URL"),
    ] {
        let mut http = json!({"GET":"https://a"});
        http[key] = json!(value);
        assert_eq!(
            codes(&schema(), directives(json!({"selection":"$","http":http}))),
            [expected],
            "{value}"
        );
    }
    let input = directives(
        json!({"http":{"GET":"https://a","headers":{"name":"x","value":"{$args}"}},"selection":"$", "errors":{"message":"$status", "extensions":"true"}, "isSuccess":"$status"}),
    );
    assert_eq!(
        codes(&schema(), input),
        [
            "INVALID_HEADER",
            "INVALID_ERRORS_MESSAGE",
            "INVALID_ERRORS_MESSAGE",
            "INVALID_IS_SUCCESS"
        ]
    );
    let input = directives(
        json!({"http":{"GET":"https://a/{$args.id}","body":"$args { id }","path":"[1, 'x']", "queryParams":"q: $context.q", "headers":{"name":"x","value":"{$request.headers.x->first}"}},"selection":"$", "errors":{"message":"$.error", "extensions":"code: $status"}, "isSuccess":"$status->eq(200)"}),
    );
    assert!(codes(&schema(), input).is_empty());
}

#[test]
fn method_results_depend_on_the_spec_version() {
    let mut schema = schema();
    let input = || {
        directives(
            json!({"http":{"GET":"https://a/{$args.id->split(',')}", "body":"$args.id->first()"}, "selection":"$", "isSuccess":"$status->toString"}),
        )
    };
    for version in [V0_1, V0_2] {
        schema.version = version;
        assert!(codes(&schema, input()).is_empty());
    }
    for version in [V0_3, V0_4] {
        schema.version = version;
        assert_eq!(
            codes(&schema, input()),
            ["INVALID_BODY", "INVALID_URL", "INVALID_IS_SUCCESS"]
        );
    }
    let input =
        directives(json!({"http":{"GET":"https://a/{$args.missing->toString}"}, "selection":"$"}));
    assert!(codes(&schema, input).is_empty());
}

#[test]
fn requestless_and_selection_variables() {
    for (selection, code) in [
        ("$args.missing", "UNDEFINED_ARGUMENT"),
        ("$args.id.x", "UNDEFINED_FIELD"),
        ("$this.other", "UNDEFINED_FIELD"),
        ("$batch.id", "INVALID_SELECTION"),
        ("$unknown", "INVALID_SELECTION"),
        ("", "INVALID_SELECTION"),
        ("$", "REQUESTLESS_SELECTION_USES_REQUEST_DATA"),
        ("result: foo", "REQUESTLESS_SELECTION_USES_REQUEST_DATA"),
        ("$status", "REQUESTLESS_SELECTION_USES_REQUEST_DATA"),
        (
            "$response.headers.x",
            "REQUESTLESS_SELECTION_USES_REQUEST_DATA",
        ),
    ] {
        assert_eq!(
            codes(&schema(), directives(json!({"selection":selection}))),
            [code],
            "{selection}"
        );
    }
    for selection in [
        "$args.id",
        "$args { id }",
        "$args.id->as($v)->echo($v)",
        "$request.headers.x->first",
        "{x: 1}",
    ] {
        assert!(
            codes(&schema(), directives(json!({"selection":selection}))).is_empty(),
            "{selection}"
        );
    }
    let input =
        directives(json!({"http":{"GET":"https://a/{$batch.id}"}, "selection":"$this.item"}));
    assert_eq!(
        codes(&schema(), input),
        ["CONNECT_BATCH_AND_THIS", "INVALID_URL"]
    );
}

fn items() -> SubgraphSchema {
    let mut schema = schema();
    schema
        .types
        .get_mut("Query")
        .unwrap()
        .fields
        .get_mut("item")
        .unwrap()
        .ty = "Item".into();
    schema
        .types
        .insert("Item".into(), object(&[("id", "ID"), ("name", "String")]));
    schema
}

#[test]
fn request_mappings_cannot_mix_batch_and_this() {
    for http in [
        json!({"GET":"https://a/{$this.id}", "queryParams":"id: $batch.id"}),
        json!({"GET":"https://a/{$this.id}", "path":"$batch.id"}),
        json!({"GET":"https://a", "headers":{"name":"x", "value":"{$this.id}"}, "body":"$batch.id"}),
    ] {
        let mut input = directives(json!({"http":{"GET":"https://a"},"selection":"id"}));
        input.connectors.push(connect(
            "Item",
            None,
            json!({"http":http, "selection":"id name"}),
        ));
        assert!(codes(&items(), input).contains(&"CONNECT_BATCH_AND_THIS"));
    }
}

#[test]
fn path_rejects_unknown_and_nullable_segments() {
    let mut schema = schema();
    schema
        .types
        .get_mut("Query")
        .unwrap()
        .fields
        .get_mut("item")
        .unwrap()
        .arguments
        .get_mut("id")
        .unwrap()
        .ty = "[ID]!".into();
    let input =
        |path| directives(json!({"http":{"GET":"https://a", "path":path}, "selection":"$"}));
    assert!(codes(&schema, input("$config.a")).is_empty());
    for path in ["[$config.a]", "$([$config.a])", "$args.id", "$([null])"] {
        assert_eq!(codes(&schema, input(path)), ["INVALID_URL_PROPERTY"]);
    }
    let mut source = directives(json!({"source":"s", "http":{"GET":"/x"}, "selection":"$"}));
    source.sources.push(json!({"name":"s", "http":{"baseURL":"https://e.com", "path":"[$config.x]", "queryParams":"a: $request.headers.x->first"}}));
    assert_eq!(codes(&schema, source), ["INVALID_URL_PROPERTY"]);
}

#[test]
fn codec_methods_are_available_in_all_connect_versions() {
    let mut schema = schema();
    for version in [V0_1, V0_2, V0_3, V0_4] {
        schema.version = version;
        let input = directives(json!({
            "http": {
                "POST": "https://a/{$args.id->encode('base64url')}",
                "body": "$args.id->encode('json')->decode('json')"
            },
            "selection": "$->decode('base64')"
        }));
        assert!(codes(&schema, input).is_empty(), "{version:?}");
    }
}

#[test]
fn method_inputs_and_selection_references() {
    let mut schema = schema();
    let args = &mut schema
        .types
        .get_mut("Query")
        .unwrap()
        .fields
        .get_mut("item")
        .unwrap()
        .arguments;
    for (name, ty) in [("ids", "[String]"), ("count", "Int!")] {
        args.insert(
            name.into(),
            Argument {
                ty: ty.into(),
                default_value: None,
            },
        );
    }
    let input =
        |body| directives(json!({"http":{"POST":"https://a", "body":body},"selection":"$"}));
    for version in [V0_3, V0_4] {
        schema.version = version;
        let nullable = directives(
            json!({"http":{"GET":"https://a/{$args.ids->first}"},"selection":"$args.id->get('x')"}),
        );
        assert!(codes(&schema, nullable).is_empty());
        for body in [
            "$args.id->jsonStringify()",
            "$args.id->jsonParse()",
            "$args.id->echo(1, 2)",
            "$args.ids->map(@, 2)",
            "$args.id->slice(0, 1, 2)",
        ] {
            assert!(codes(&schema, input(body)).is_empty());
        }
        for body in [
            "$args.count->first",
            "$args.count->eq(3, 4)",
            "$args.count->gt(3, 4)",
            "$args.id->split(1)",
            "$args.id->encode('hex')",
            "$args.id->decode()",
        ] {
            assert_eq!(codes(&schema, input(body)), ["INVALID_BODY"]);
        }
        let first = directives(json!({"http":{"GET":"https://a"}, "selection":"$args.ids->first"}));
        assert_eq!(codes(&schema, first), ["UNDEFINED_FIELD"]);
    }
    schema.version = V0_2;
    assert!(codes(&schema, input("$args.id->as($v)->echo($v)")).is_empty());
}

#[test]
fn subscription_type_connector_is_a_schema_error() {
    let mut schema = schema();
    schema.subscription = Some("Events".into());
    schema
        .types
        .insert("Events".into(), object(&[("event", "ID")]));
    let mut input = directives(json!({"selection":"1"}));
    input.connectors.push(connect(
        "Events",
        None,
        json!({"http":{"GET":"https://a"},"selection":"event"}),
    ));
    assert_eq!(codes(&schema, input), ["SUBSCRIPTION_IN_CONNECTORS"]);
}

#[test]
fn selection_against_declared_fields() {
    let mut schema = items();
    let mut item = object(&[
        ("id", "ID"),
        ("sub", "Sub"),
        ("parent", "Item"),
        ("search", "String"),
        ("result", "Result"),
    ]);
    item.fields.get_mut("search").unwrap().arguments =
        schema.types["Query"].fields["item"].arguments.clone();
    schema.types.insert("Item".into(), item);
    schema.types.insert("Sub".into(), object(&[("id", "ID")]));
    schema
        .types
        .insert("Result".into(), TypeDefinition::new(TypeKind::Union));
    let input = |selection| directives(json!({"http":{"GET":"https://a"},"selection":selection}));
    for (selection, code) in [
        ("sub { unknown }", "SELECTED_FIELD_NOT_FOUND"),
        ("id: $.id->eq(1, 2)", "INVALID_SELECTION"),
        ("id { id }", "GROUP_SELECTION_IS_NOT_OBJECT"),
        ("search", "CONNECTORS_FIELD_WITH_ARGUMENTS"),
        ("parent { id }", "CIRCULAR_REFERENCE"),
        ("search parent { id }", "CONNECTORS_FIELD_WITH_ARGUMENTS"),
        (
            "$->match([1, {id: 1, nope: 1}], [@, null])",
            "GRAPHQL_ERROR",
        ),
    ] {
        assert_eq!(codes(&schema, input(selection)), [code]);
    }
    let mut field = Directives::default();
    field.connectors.push(connect(
        "Item",
        Some("search"),
        json!({"selection":"$this.result.id"}),
    ));
    assert_eq!(codes(&schema, field), ["UNSUPPORTED_VARIABLE_TYPE"]);
    let item = schema.types.get_mut("Item").unwrap();
    item.fields.get_mut("search").unwrap().ty = "Item".into();
    for version in [V0_1, V0_2, V0_3] {
        schema.version = version;
        assert_eq!(
            codes(&schema, input("search { id }")),
            ["CONNECTORS_FIELD_WITH_ARGUMENTS"]
        );
        for selection in ["sub", "sub: $({id: $.id})", "id sub parent { id } search"] {
            assert_eq!(
                codes(&schema, input(selection)),
                ["GROUP_SELECTION_REQUIRED_FOR_OBJECT"]
            );
        }
    }
}

#[test]
fn entity_resolver_positions_and_argument_types() {
    let mut schema = items();
    let resolver = || directives(json!({"entity":true,"selection":"id: $args.id name: 'name'"}));
    assert!(codes(&schema, resolver()).is_empty());
    for (parent, field, entity, expected) in [
        ("Query", None, true, "CONNECT_ON_ROOT"),
        ("Item", None, false, "CONNECT_ON_TYPE_MUST_BE_ENTITY"),
        ("Item", Some("id"), true, "ENTITY_NOT_ON_ROOT_QUERY"),
    ] {
        let input = Directives {
            connectors: vec![connect(
                parent,
                field,
                json!({"selection":"1","entity":entity}),
            )],
            ..Directives::default()
        };
        assert_eq!(codes(&schema, input), [expected]);
    }
    for ty in ["ID", "Item!", "[Item]"] {
        schema
            .types
            .get_mut("Query")
            .unwrap()
            .fields
            .get_mut("item")
            .unwrap()
            .ty = ty.into();
        assert_eq!(codes(&schema, resolver()), ["ENTITY_TYPE_INVALID"]);
    }
    let mut schema = items();
    schema
        .types
        .get_mut("Item")
        .unwrap()
        .fields
        .get_mut("id")
        .unwrap()
        .ty = "String".into();
    assert_eq!(
        codes(&schema, resolver()),
        ["ENTITY_RESOLVER_ARGUMENT_MISMATCH"]
    );
    let mut input = object(&[("nested", "Missing")]);
    input.kind = TypeKind::InputObject;
    schema.types.insert("Input".into(), input);
    schema
        .types
        .insert("Nested".into(), object(&[("nested", "ID")]));
    schema
        .types
        .get_mut("Item")
        .unwrap()
        .fields
        .get_mut("id")
        .unwrap()
        .ty = "Nested".into();
    schema
        .types
        .get_mut("Query")
        .unwrap()
        .fields
        .get_mut("item")
        .unwrap()
        .arguments
        .get_mut("id")
        .unwrap()
        .ty = "Input!".into();
    assert_eq!(codes(&schema, resolver()), ["MISSING_SCHEMA_TYPE"]);
}

#[test]
fn schema_rules_run_only_after_connector_checks() {
    let mut schema = items();
    schema.subscription = Some("Events".into());
    schema
        .types
        .insert("Events".into(), object(&[("event", "ID")]));
    schema
        .types
        .insert("Result".into(), TypeDefinition::new(TypeKind::Union));
    schema.version = V0_3;
    let mut input = directives(json!({"http":{"GET":"https://a"}, "selection":"id"}));
    input.federation_imports = vec!["@context".into(), "fromContext".into()];
    assert_eq!(
        codes(&schema, input),
        [
            "SUBSCRIPTION_IN_CONNECTORS",
            "CONNECTORS_UNSUPPORTED_ABSTRACT_TYPE",
            "CONNECTORS_UNSUPPORTED_FEDERATION_DIRECTIVE",
            "CONNECTORS_UNSUPPORTED_FEDERATION_DIRECTIVE"
        ]
    );
    assert_eq!(
        codes(&schema, directives(json!({"http":{}, "selection":"id"}))),
        ["MISSING_HTTP_METHOD"]
    );
    schema.version = V0_4;
    schema.subscription = None;
    schema.types.remove("Events");
    let input = || directives(json!({"http":{"GET":"https://a"}, "selection":"id"}));
    assert_eq!(codes(&schema, input()), ["CONNECTORS_UNRESOLVED_FIELD"]);
    schema
        .types
        .get_mut("Item")
        .unwrap()
        .fields
        .get_mut("name")
        .unwrap()
        .external = true;
    assert!(codes(&schema, input()).is_empty());
}

#[test]
fn resolvable_keys_require_a_covering_connector() {
    let mut schema = items();
    schema
        .types
        .get_mut("Item")
        .unwrap()
        .keys
        .push(crate::schema::Key {
            fields: "id".into(),
            resolvable: true,
        });
    let input = || directives(json!({"http":{"GET":"https://a"},"selection":"name"}));
    assert_eq!(codes(&schema, input()), ["MISSING_ENTITY_CONNECTOR"]);
    let mut resolved = input();
    resolved.connectors.push(connect(
        "Item",
        None,
        json!({"http":{"GET":"https://a/{$this.id}/{$this.name}"},"selection":"name"}),
    ));
    assert!(codes(&schema, resolved).is_empty());
    let mut invalid = input();
    invalid.connectors.push(connect(
        "Item",
        None,
        json!({"http":{"POST":"https://a","body":"$this"},"selection":"name"}),
    ));
    assert_eq!(codes(&schema, invalid), ["CONNECTORS_CANNOT_RESOLVE_KEY"]);
    schema.types.get_mut("Item").unwrap().keys[0].resolvable = false;
    assert_eq!(codes(&schema, input()), ["CONNECTORS_UNRESOLVED_FIELD"]);
}

#[test]
fn key_spelling_and_field_set_syntax() {
    let mut schema = items();
    let all = || directives(json!({"http":{"GET":"https://a"},"selection":"id name"}));
    schema
        .types
        .get_mut("Item")
        .unwrap()
        .keys
        .push(crate::schema::Key {
            fields: "id".into(),
            resolvable: true,
        });
    let mut wrapped = all();
    wrapped.connectors.push(connect(
        "Item",
        None,
        json!({"http":{"GET":"https://a/{$this.id}"},"selection":"$({id: $.id, nope: 1})"}),
    ));
    assert!(codes(&schema, wrapped).is_empty());
    for spelling in ["@k", "federation__key"] {
        let mut input = all();
        input.key_names.insert("Item".into(), vec![spelling.into()]);
        assert!(codes(&schema, input).is_empty());
    }
    for fields in ["{ id }", "... on Item { id }"] {
        schema.types.get_mut("Item").unwrap().keys[0].fields = fields.into();
        assert_eq!(codes(&schema, all()), ["MISSING_ENTITY_CONNECTOR"]);
        let mut input = all();
        input.connectors.push(connect(
            "Item",
            None,
            json!({"entity":true,"http":{"GET":"https://a/{$this.id}"},"selection":"id name"}),
        ));
        let expected = if fields.starts_with('{') {
            vec![]
        } else {
            vec!["MISSING_ENTITY_CONNECTOR"]
        };
        assert_eq!(codes(&schema, input), expected);
    }
}

#[test]
fn derived_keys_require_fields_without_required_arguments() {
    let mut schema = items();
    let input = |url| {
        let mut input = directives(json!({"http":{"GET":"https://a"},"selection":"name"}));
        input.connectors.push(connect(
            "Item",
            Some("id"),
            json!({"http":{"GET":"https://a"},"selection":"$"}),
        ));
        input.connectors.push(connect(
            "Item",
            None,
            json!({"http":{"GET":url},"selection":"name"}),
        ));
        input
    };
    for version in [V0_2, V0_4] {
        schema.version = version;
        assert_eq!(
            codes(&schema, input("https://a/{$this.id->first}")),
            ["CONNECTORS_CANNOT_RESOLVE_KEY"]
        );
    }
    schema
        .types
        .get_mut("Item")
        .unwrap()
        .fields
        .get_mut("id")
        .unwrap()
        .arguments
        .insert(
            "a".into(),
            Argument {
                ty: "Int!".into(),
                default_value: None,
            },
        );
    assert_eq!(
        codes(&schema, input("https://a/{$this.id}")),
        ["CONNECTORS_CANNOT_RESOLVE_KEY"]
    );
}

#[test]
fn typename_alternatives_cover_concrete_keys() {
    let mut schema = items();
    schema.types.get_mut("Item").unwrap().kind = TypeKind::Interface;
    for member in ["Book", "Film"] {
        let mut ty = object(&[("id", "ID"), ("name", "String")]);
        ty.implements.push("Item".into());
        ty.keys.push(crate::schema::Key {
            fields: "id".into(),
            resolvable: true,
        });
        schema.types.insert(member.into(), ty);
    }
    let input = directives(
        json!({"http":{"GET":"https://a/{$args.id}"}, "entity":true, "selection":"__typename: $.kind->match(['book', 'Book'], [@, 'Film']) id name"}),
    );
    let result = validate(&schema, input);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    schema.connectors = result
        .connectors
        .into_iter()
        .map(std::sync::Arc::new)
        .collect();
    let expanded = crate::Expansion::new(HashSet::new(), HashSet::new())
        .expand(&schema)
        .unwrap();
    for member in ["Book", "Film"] {
        assert!(expanded[0].1.types[member].fields.contains_key("name"));
    }
}

#[test]
fn arrays_and_nested_alternatives_cover_object_fields() {
    let mut schema = items();
    schema
        .types
        .get_mut("Query")
        .unwrap()
        .fields
        .get_mut("item")
        .unwrap()
        .ty = "[Item]".into();
    schema.types.get_mut("Item").unwrap().fields.insert(
        "children".into(),
        Field {
            ty: "[Child]".into(),
            ..Field::default()
        },
    );
    schema.types.insert("Child".into(), object(&[("id", "ID")]));
    schema.types.get_mut("Item").unwrap().fields.insert(
        "ids".into(),
        Field {
            ty: "[ID]".into(),
            ..Field::default()
        },
    );
    let input = directives(
        json!({"selection":"[{id: 1, name: 'a', ids: [1, 2], children: $config.x->match([1, [{id: 2}]], [@, null])}]"}),
    );
    assert!(codes(&schema, input).is_empty());
}

#[test]
fn batch_keys_are_read_from_each_response() {
    let mut schema = items();
    schema
        .types
        .get_mut("Item")
        .unwrap()
        .keys
        .push(crate::schema::Key {
            fields: "id".into(),
            resolvable: true,
        });
    let batch = |selection| {
        let mut input = directives(json!({"http":{"GET":"https://a"},"selection":"id"}));
        input.connectors.push(connect(
            "Item",
            None,
            json!({"http":{"POST":"https://a","body":"$batch { id }"},"selection":selection}),
        ));
        input
    };
    assert_eq!(
        codes(&schema, batch("name")),
        ["CONNECTORS_BATCH_KEY_NOT_IN_SELECTION"]
    );
    for mapping in [
        "name id: $context.id",
        "name id: $context.id->first",
        "name id: $context.id->as($v)->echo($v)",
    ] {
        assert_eq!(
            codes(&schema, batch(mapping)),
            ["CONNECTORS_NON_ROOT_BATCH_KEY"]
        );
    }
    assert!(codes(&schema, batch("name id: $.key")).is_empty());
    assert!(codes(&schema, batch("name id: $.key->as($v)->echo($v)")).is_empty());
}

#[test]
fn independent_argument_errors_do_not_mask_each_other() {
    let input =
        directives(json!({"selection":"{", "http":{}, "errors":{"message":"{"}, "isSuccess":"{"}));
    assert_eq!(
        codes(&schema(), input),
        [
            "INVALID_SELECTION",
            "MISSING_HTTP_METHOD",
            "INVALID_ERRORS_MESSAGE",
            "INVALID_IS_SUCCESS"
        ]
    );
    let mut input = directives(json!({"selection":"{", "http":{}, "source":"api"}));
    input.source_imported = true;
    assert_eq!(
        codes(&schema(), input),
        ["INVALID_SELECTION", "NO_SOURCES_DEFINED"]
    );
    assert_eq!(
        codes(&schema(), directives(json!({"http":null,"selection":"$"}))),
        ["GRAPHQL_ERROR"]
    );
    let mut input = directives(json!({"selection":"1"}));
    input
        .sources
        .push(json!({"name":"api", "http":{"baseURL":"api/v1"}}));
    assert_eq!(codes(&schema(), input), ["INVALID_URL_SCHEME"]);
}

#[test]
fn runtime_checks_connector_names_and_abstract_results() {
    let mut schema = schema();
    for id in [json!(""), json!("1item"), json!("a-b"), json!(null)] {
        let input = directives(json!({"id": id, "selection":"1"}));
        assert_eq!(
            check_runtime(&schema, &input)[0].code,
            "INVALID_CONNECTOR_ID_NAME"
        );
    }

    schema
        .types
        .insert("Query".into(), object(&[("item", "[Result!]!")]));
    let input = directives(json!({"id":"_item2", "http":{"GET":"https://a"}, "selection":"id"}));
    for kind in [TypeKind::Interface, TypeKind::Union] {
        schema
            .types
            .insert("Result".into(), TypeDefinition::new(kind));
        schema.version = V0_3;
        assert_eq!(
            check_runtime(&schema, &input)[0].code,
            "CONNECTORS_UNSUPPORTED_ABSTRACT_TYPE"
        );
        schema.version = V0_4;
        assert!(check_runtime(&schema, &input).is_empty());
    }
}

#[test]
fn runtime_checks_the_same_declarations_as_the_router() {
    let schema = schema();
    for (args, code) in [
        (
            json!({"source":"unknown", "selection":"1"}),
            "SOURCE_NAME_MISMATCH",
        ),
        (
            json!({"http":{"GET":"https://a/../b"}, "selection":"$"}),
            "INVALID_URL",
        ),
        (
            json!({"http":{"GET":"https://a", "headers":{"name":"proxy-connection", "value":"close"}}, "selection":"$"}),
            "INVALID_HEADER",
        ),
        (
            json!({"selection":"1", "batch":{"maxSize":0}}),
            "INVALID_BATCH",
        ),
        (
            json!({"selection":"1", "batch":{"maxSize":-1}}),
            "INVALID_BATCH",
        ),
    ] {
        let input = directives(args);
        assert!(codes(&schema, input.clone()).is_empty());
        let errors = check_runtime(&schema, &input);
        assert_eq!(errors[0].code, code);
        assert!(matches!(
            errors[0].location.as_deref(),
            Some(Location::Connector(0, _))
        ));
    }
    for url in ["users:batch", "HTTP://a", "ftp://a"] {
        let mut input = directives(json!({"source":"s", "http":{"GET":url}, "selection":"$"}));
        input
            .sources
            .push(json!({"name":"s", "http":{"baseURL":"api/{$config.version}"}}));
        assert!(codes(&schema, input.clone()).is_empty());
        let errors = check_runtime(&schema, &input);
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].location.as_deref(), Some(&Location::Source(0)));
        assert_eq!(errors[0].argument.as_deref(), Some("http.baseURL"));
        assert_eq!(errors[1].code, "ABSOLUTE_CONNECT_URL_WITH_SOURCE");
    }
    let mut input = directives(json!({"source":"s", "http":{"GET":"/x"}, "selection":"$"}));
    input
        .sources
        .push(json!({"name":"s", "http":{"baseURL":"https://a"}}));
    assert!(check_runtime(&schema, &input).is_empty());
    for name in ["proxy-connection", "accept-encoding"] {
        input.sources[0]["http"]["headers"] = json!({"name":name,"value":"x"});
        assert_eq!(check_runtime(&schema, &input)[0].code, "INVALID_HEADER");
    }
}

#[test]
fn composition_urls_are_not_runtime_urls() {
    for url in ["https://e.com/a/../b", "https://e.com/a/%2e%2e/b"] {
        assert!(codes(
            &schema(),
            directives(json!({"http":{"GET":url},"selection":"$"}))
        )
        .is_empty());
        assert!(crate::mapping::StringTemplate::parse(url, V0_4)
            .unwrap()
            .validate_url(crate::mapping::UrlKind::SourcelessConnect)
            .is_err());
    }
    for (base, relative) in [
        ("https://e.com/..", "/a/./b"),
        ("{$config.scheme}://e.com", "users:batch"),
        ("api/{$config.version}", "HTTP://e.com"),
        ("http{$config.s}://", "ftp://e.com/x"),
    ] {
        let mut input = directives(json!({"source":"s", "http":{"GET":relative}, "selection":"$"}));
        input
            .sources
            .push(json!({"name":"s", "http":{"baseURL":base}}));
        assert!(codes(&schema(), input).is_empty(), "{base} {relative}");
    }
}

#[test]
fn explicit_null_is_not_omission() {
    for (key, code) in [
        ("body", "GRAPHQL_ERROR"),
        ("queryParams", "GRAPHQL_ERROR"),
        ("path", "GRAPHQL_ERROR"),
        ("headers", "INVALID_HEADER"),
        ("POST", "MULTIPLE_HTTP_METHODS"),
    ] {
        let mut args = json!({"http":{"GET":"https://e.com"},"selection":"$"});
        args["http"][key] = Value::Null;
        assert_eq!(codes(&schema(), directives(args)), [code]);
    }
    for header in [
        json!({"name":"x", "from":null, "value":"a"}),
        json!({"name":"x", "from":"x", "value":null}),
    ] {
        assert_eq!(
            codes(
                &schema(),
                directives(
                    json!({"http":{"GET":"https://e.com","headers":header}, "selection":"$"})
                )
            ),
            ["INVALID_HEADER"]
        );
    }
    for key in ["errors", "isSuccess"] {
        let mut input = directives(json!({"selection":"1"}));
        let mut source = json!({"name":"s", "http":{"baseURL":"https://e.com"}});
        source[key] = Value::Null;
        input.sources.push(source);
        assert_eq!(codes(&schema(), input), ["GRAPHQL_ERROR"]);
    }
    assert_eq!(
        codes(
            &schema(),
            directives(json!({"selection":"1", "errors":{"message":null}}))
        ),
        ["GRAPHQL_ERROR"]
    );
    assert!(codes(
        &schema(),
        directives(json!({"source":null,"http":{"GET":"https://e.com"},"selection":"$"}))
    )
    .is_empty());
}

#[test]
fn independent_http_and_source_diagnostics() {
    let input = directives(
        json!({"selection":"", "http":{"body":"{", "headers":{"name":"host","from":"host"}}}),
    );
    assert_eq!(
        codes(&schema(), input),
        [
            "INVALID_SELECTION",
            "INVALID_BODY",
            "INVALID_HEADER",
            "MISSING_HTTP_METHOD"
        ]
    );
    for (http, code) in [
        (json!({"baseURL":"ftp://e.com"}), "INVALID_URL_SCHEME"),
        (
            json!({"baseURL":"https://e.com", "headers":[{"name":"x","value":"a"},{"name":"x","value":"b"}]}),
            "HTTP_HEADER_NAME_COLLISION",
        ),
    ] {
        let mut input = directives(json!({"selection":"1"}));
        input
            .sources
            .push(json!({"name":"s", "http":http, "isSuccess":"$status"}));
        assert_eq!(codes(&schema(), input), [code, "INVALID_IS_SUCCESS"]);
    }
    let mut input = directives(json!({"selection":"1"}));
    input
        .sources
        .push(json!({"name":"s", "http":{"baseURL":"{"}}));
    let error = validate(&schema(), input).diagnostics.pop().unwrap();
    assert_eq!(error.message.matches("http.baseURL").count(), 1);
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
