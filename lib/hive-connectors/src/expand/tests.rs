use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::ConnectorPosition;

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

fn schema(parent: &str, field: Option<&str>, args: serde_json::Value) -> SubgraphSchema {
    let mut schema = SubgraphSchema::new("STORE".into(), "store".into(), ConnectVersion::V0_4);
    schema.query = Some("Query".into());
    schema.types.insert(
        "Query".into(),
        object(&[("items", "[Item!]!"), ("item", "Item")]),
    );
    schema.types.insert(
        "Item".into(),
        object(&[("id", "ID!"), ("name", "String"), ("price", "Int")]),
    );
    schema.connectors.push(Arc::new(
        Connector::compile(
            schema.version,
            ConnectorPosition {
                type_name: parent.into(),
                field_name: field.map(str::to_owned),
            },
            args,
        )
        .unwrap(),
    ));
    schema
}

fn expand_one(source: &SubgraphSchema) -> (SyntheticSubgraph, SubgraphSchema) {
    let mut expansion = Expansion::new(
        HashSet::from([source.graph.clone()]),
        HashSet::from([source.name.clone()]),
    );
    expansion.expand(source).unwrap().pop().unwrap()
}

#[test]
fn input_object_chains_do_not_recurse() {
    let mut source = schema("Query", Some("item"), json!({"selection": "id"}));
    source
        .types
        .get_mut("Query")
        .unwrap()
        .fields
        .get_mut("item")
        .unwrap()
        .arguments
        .insert(
            "input".into(),
            crate::schema::Argument {
                ty: "Input0".into(),
                default_value: None,
            },
        );
    for i in 0..5000 {
        let mut ty = object(&[("next", &format!("Input{}", (i + 1) % 5000))]);
        ty.kind = TypeKind::InputObject;
        source.types.insert(format!("Input{i}"), ty);
    }
    assert!(expand_one(&source).1.types.contains_key("Input4999"));
}

#[test]
fn derived_key_paths_have_a_depth_limit() {
    let selection = format!("$this{}->echo(@{})", ".x".repeat(40), ".x".repeat(40));
    let source = schema("Item", None, json!({"selection": selection}));
    let error = Expansion::new(HashSet::new(), HashSet::new())
        .expand(&source)
        .unwrap_err();
    assert!(error.reason.contains("depth limit"));
}

#[test]
fn field_connectors_only_contribute_selected_fields() {
    let mut source = schema("Query", Some("items"), json!({"selection": "id name"}));
    source.connectors.push(source.connectors[0].clone());
    let mut expansion = Expansion::new(HashSet::from(["CONNECTOR_0".into()]), HashSet::new());
    let services = expansion.expand(&source).unwrap();
    let (metadata, schema) = &services[0];
    assert_eq!(schema.graph, "CONNECTOR_1");
    assert_eq!(schema.name, "store_Query_items_0");
    assert_eq!(services[1].0.coordinate, "store:Query.items[1]");
    assert_eq!(metadata.key, None);
    assert_eq!(schema.query.as_deref(), Some("Query"));
    assert_eq!(schema.types["Query"].fields.len(), 1);
    assert_eq!(schema.types["Query"].fields["items"].ty, "[Item!]!");
    let item = &schema.types["Item"];
    assert!(!item.fields["name"].external);
    assert!(!item.fields.contains_key("price"));
}

#[test]
fn repeated_outputs_only_provide_extra_fields_on_their_own_path() {
    let mut source = schema(
        "Query",
        Some("item"),
        json!({"selection": "id name price related { id }"}),
    );
    let item = source.types.get_mut("Item").unwrap();
    item.fields.get_mut("price").unwrap().overridden = true;
    item.fields.insert(
        "related".into(),
        Field {
            ty: "Item".into(),
            ..Field::default()
        },
    );
    let (_, schema) = expand_one(&source);
    let item = &schema.types["Item"];
    assert!(!item.fields["id"].external);
    assert!(item.fields["price"].external);
    assert!(item.fields["name"].external);
    assert!(item.fields["related"].external);
    assert_eq!(
        schema.types["Query"].fields["item"].provides.as_deref(),
        Some("name related { __typename }")
    );
}

#[test]
fn self_returning_field_is_an_entry_even_when_its_mapping_omits_it() {
    let mut source = schema("Item", Some("related"), json!({"selection": "id name"}));
    let mut item = object(&[("id", "ID!"), ("name", "String"), ("related", "Item")]);
    item.fields.get_mut("related").unwrap().requires = Some("id".into());
    source.types.insert("Item".into(), item);
    let (metadata, schema) = expand_one(&source);
    assert_eq!(metadata.key.as_deref(), Some("id"));
    let item = &schema.types["Item"];
    assert!(item.fields["id"].external);
    assert!(item.fields["name"].external);
    let related = &item.fields["related"];
    assert!(!related.external);
    assert_eq!(related.requires, None);
    assert_eq!(related.provides.as_deref(), Some("id name"));
}

#[test]
fn entity_connector_derives_key_from_arguments() {
    let source = schema(
        "Query",
        Some("item"),
        json!({
            "http": {"GET": "https://example.com/{$args.id}"}, "selection": "name", "entity": true
        }),
    );
    let (metadata, schema) = expand_one(&source);
    assert_eq!(metadata.key.as_deref(), Some("id"));
    let item = &schema.types["Item"];
    assert_eq!(
        item.keys,
        [Key {
            fields: "id".into(),
            resolvable: true
        }]
    );
    assert!(item.fields["id"].external);
    assert!(!item.fields["name"].external);
}

#[test]
fn explicit_entity_on_type_uses_the_parent_key() {
    let source = schema(
        "Item",
        None,
        json!({"entity":true,"http":{"GET":"https://example.com/{$this.id}"},"selection":"id name"}),
    );
    let (metadata, _) = expand_one(&source);
    assert_eq!(metadata.key.as_deref(), Some("id"));
}

#[test]
fn batch_connector_preserves_nested_match_paths() {
    let mut source = schema(
        "Item",
        None,
        json!({
            "http": {"POST": "https://example.com/", "body": "keys: $batch { id depot { region } }"},
            "selection": "id depot { region } price", "batch": {"maxSize": 25}
        }),
    );
    source.types.insert(
        "Item".into(),
        object(&[("id", "ID!"), ("depot", "Depot"), ("price", "Int")]),
    );
    source
        .types
        .insert("Depot".into(), object(&[("region", "String!")]));
    let (metadata, schema) = expand_one(&source);
    assert_eq!(metadata.batch_key, [vec!["depot", "region"], vec!["id"]]);
    assert_eq!(metadata.key.as_deref(), Some("depot { region } id"));
    assert!(!schema.types["Item"].fields["id"].external);
    assert_eq!(schema.query, None);
}

#[test]
fn abstract_output_carries_interface_keys_to_implementers() {
    let mut source = schema(
        "Query",
        Some("item"),
        json!({
            "http": {"GET": "https://example.com/{$args.id}"}, "selection": "id name", "entity": true
        }),
    );
    source.types.get_mut("Item").unwrap().kind = TypeKind::Interface;
    let mut book = object(&[("id", "ID!"), ("name", "String"), ("author", "String")]);
    book.implements.push("Item".into());
    source.types.insert("Book".into(), book);
    let (_, schema) = expand_one(&source);
    let book = &schema.types["Book"];
    assert_eq!(book.implements, ["Item"]);
    assert_eq!(book.keys, schema.types["Item"].keys);
    assert!(!book.fields["name"].external);
    assert!(!book.fields.contains_key("author"));
}

#[test]
fn interface_object_outputs_keep_non_resolvable_keys() {
    let mut source = schema("Query", Some("item"), json!({"selection": "id name"}));
    let item = source.types.get_mut("Item").unwrap();
    item.interface_object = true;
    item.keys.push(Key {
        fields: "id".into(),
        resolvable: true,
    });
    let (metadata, schema) = expand_one(&source);
    assert!(metadata.interface_objects.contains("Item"));
    let item = &schema.types["Item"];
    assert_eq!(item.kind, TypeKind::Object);
    assert!(item.interface_object);
    assert_eq!(
        item.keys,
        [Key {
            fields: "id".into(),
            resolvable: false
        }]
    );
}

#[test]
fn union_outputs_select_local_members_and_report_the_failing_connector() {
    let mut source = schema(
        "Query",
        Some("item"),
        json!({"selection": "__typename: \"Book\" title"}),
    );
    let mut union = TypeDefinition::new(TypeKind::Union);
    union.members.extend(["Book".into(), "Film".into()]);
    source.types.insert("Item".into(), union);
    source
        .types
        .insert("Book".into(), object(&[("title", "String")]));
    source
        .types
        .insert("Film".into(), object(&[("title", "String")]));
    let (_, result) = expand_one(&source);
    assert_eq!(
        result.types["Item"].members,
        BTreeSet::from(["Book".into()])
    );
    assert!(result.types["Book"].fields.contains_key("title"));
    assert!(!result.types.contains_key("Film"));

    source.connectors.extend(
        schema(
            "Query",
            Some("item"),
            json!({"selection": "__typename: $.kind->match(['book', 'Book'], [@, 'Game']) title"}),
        )
        .connectors,
    );
    let error = Expansion::new(HashSet::new(), HashSet::new())
        .expand(&source)
        .unwrap_err();
    assert_eq!(error.connector_index, 1);
    assert!(error.reason.contains("Game is not a member of Item"));
}

#[test]
fn v04_field_without_input_paths_uses_typename_as_key() {
    let source = schema("Item", Some("price"), json!({"selection": "$(42)"}));
    let (metadata, schema) = expand_one(&source);
    assert_eq!(metadata.key.as_deref(), Some("__typename"));
    assert_eq!(schema.types["Item"].keys[0].fields, "__typename");
    assert!(!schema.types["Item"].fields.contains_key("__typename"));
}

#[test]
fn requirements_merge_nested_fields() {
    let mut fields = FieldSet::default();
    fields
        .extend_selection(&mut "id, depot { region } # more\n depot { code }", 0)
        .unwrap();
    assert_eq!(fields.render(), "depot { code region } id");
}

#[test]
fn requirement_errors_identify_the_field_not_its_alias() {
    let unsupported = "unsupported connector requirement on id";
    for (mut input, expected) in [
        ("name: id", unsupported),
        ("depot { key: # comment\n id }", unsupported),
        ("id @skip", unsupported),
        ("id(arg: 1)", unsupported),
        ("...Other", "connector requirements must select fields"),
        ("", "invalid requires: expected field name"),
        ("depot {}", "invalid requires: empty selection"),
        ("depot { region", "invalid requires: expected field name"),
        ("id } { name", "invalid connector requirements"),
    ] {
        assert_eq!(
            FieldSet::default()
                .extend_selection(&mut input, 0)
                .unwrap_err(),
            expected
        );
    }
}
