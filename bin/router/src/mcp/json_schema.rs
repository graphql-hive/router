//! JSON Schema for tool inputs (from variables) and outputs (from the selection set).
//!
//! Output schemas are types only. Hosts use them to check `structuredContent`, the model
//! mostly never sees them, so no descriptions there.

use std::collections::{HashMap, HashSet};

use graphql_tools::static_graphql::{query, schema};
use serde_json::{json, Map, Value};

pub type TypeMap<'a> = HashMap<&'a str, &'a schema::TypeDefinition>;

pub fn type_map(schema: &schema::Document) -> TypeMap<'_> {
    schema.type_map()
}

/// One input property, what the tool builder knows about a variable.
pub struct InputProperty<'a> {
    pub name: &'a str,
    pub var_type: &'a query::Type,
    pub default_value: Option<&'a query::Value>,
    pub description: Option<String>,
    pub examples: Option<Vec<Value>>,
}

pub fn input_schema(types: &TypeMap, properties: &[InputProperty]) -> Value {
    let mut defs = Map::new();
    let mut props = Map::new();
    let mut required = Vec::new();

    for p in properties {
        let mut schema = input_type(types, &query_type_to_schema_type(p.var_type), &mut defs);
        let object = schema.as_object_mut().expect("always an object");
        if let Some(description) = &p.description {
            object.insert("description".into(), description.clone().into());
        }
        if let Some(default) = p.default_value {
            object.insert("default".into(), graphql_value_to_json(default));
        }
        if let Some(examples) = &p.examples {
            object.insert("examples".into(), examples.clone().into());
        }
        let is_non_null = matches!(p.var_type, query::Type::NonNullType(_));
        if is_non_null && p.default_value.is_none() {
            required.push(Value::from(p.name));
        }
        props.insert(p.name.to_string(), schema);
    }

    let mut root = json!({
        "type": "object",
        "properties": props,
        "additionalProperties": false,
    });
    if !required.is_empty() {
        root["required"] = required.into();
    }
    if !defs.is_empty() {
        root["$defs"] = defs.into();
    }
    root
}

fn query_type_to_schema_type(t: &query::Type) -> schema::Type {
    match t {
        query::Type::NamedType(n) => schema::Type::NamedType(n.clone()),
        query::Type::ListType(inner) => {
            schema::Type::ListType(Box::new(query_type_to_schema_type(inner)))
        }
        query::Type::NonNullType(inner) => {
            schema::Type::NonNullType(Box::new(query_type_to_schema_type(inner)))
        }
    }
}

fn input_type(types: &TypeMap, t: &schema::Type, defs: &mut Map<String, Value>) -> Value {
    match t {
        schema::Type::NonNullType(inner) => non_null_input(types, inner, defs),
        other => nullable(non_null_input(types, other, defs)),
    }
}

fn non_null_input(types: &TypeMap, t: &schema::Type, defs: &mut Map<String, Value>) -> Value {
    match t {
        schema::Type::NonNullType(inner) => non_null_input(types, inner, defs),
        schema::Type::ListType(inner) => json!({
            "type": "array",
            "items": input_type(types, inner, defs),
        }),
        schema::Type::NamedType(name) => named_input(types, name, defs),
    }
}

fn named_input(types: &TypeMap, name: &str, defs: &mut Map<String, Value>) -> Value {
    if let Some(builtin) = builtin_scalar(name) {
        return builtin;
    }
    match types.get(name) {
        Some(schema::TypeDefinition::Enum(e)) => enum_schema(e),
        Some(schema::TypeDefinition::InputObject(input)) => {
            // put it in `$defs` once, input objects can be recursive
            if !defs.contains_key(name) {
                defs.insert(name.to_string(), Value::Null);
                let def = input_object_schema(types, input, defs);
                defs.insert(name.to_string(), def);
            }
            json!({ "$ref": format!("#/$defs/{name}") })
        }
        Some(schema::TypeDefinition::Scalar(s)) => custom_scalar(s.description.as_deref()),
        _ => json!({}),
    }
}

fn input_object_schema(
    types: &TypeMap,
    input: &schema::InputObjectType,
    defs: &mut Map<String, Value>,
) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for field in &input.fields {
        let mut schema = input_type(types, &field.value_type, defs);
        if let Some(description) = &field.description {
            schema["description"] = description.clone().into();
        }
        let is_non_null = matches!(field.value_type, schema::Type::NonNullType(_));
        if is_non_null && field.default_value.is_none() {
            required.push(Value::from(field.name.as_str()));
        }
        props.insert(field.name.clone(), schema);
    }

    let mut schema = json!({
        "type": "object",
        "properties": props,
        "additionalProperties": false,
    });
    if !required.is_empty() {
        schema["required"] = required.into();
    }
    if let Some(description) = &input.description {
        schema["description"] = description.clone().into();
    }
    schema
}

fn enum_schema(e: &schema::EnumType) -> Value {
    let values: Vec<Value> = e.values.iter().map(|v| v.name.clone().into()).collect();
    let mut schema = json!({ "type": "string", "enum": values });
    if let Some(description) = &e.description {
        schema["description"] = description.clone().into();
    }
    schema
}

fn custom_scalar(description: Option<&str>) -> Value {
    match description {
        Some(d) => json!({ "description": d }),
        None => json!({}),
    }
}

fn builtin_scalar(name: &str) -> Option<Value> {
    Some(match name {
        "Int" => json!({ "type": "integer" }),
        "Float" => json!({ "type": "number" }),
        "String" => json!({ "type": "string" }),
        // GraphQL takes ids as strings or ints
        "ID" => json!({ "type": ["string", "integer"] }),
        "Boolean" => json!({ "type": "boolean" }),
        _ => return None,
    })
}

/// Lets `null` through. A `"type": "x"` becomes `["x", "null"]`, an enum gets `null` too,
/// anything else (a `$ref`, an empty custom scalar) goes into an `anyOf`.
fn nullable(mut schema: Value) -> Value {
    let Some(object) = schema.as_object_mut() else {
        return schema;
    };
    // an empty schema already takes anything
    if object.is_empty() || (object.len() == 1 && object.contains_key("description")) {
        return schema;
    }
    if object.contains_key("$ref") {
        return json!({ "anyOf": [schema, { "type": "null" }] });
    }
    match object.get("type").cloned() {
        Some(Value::String(t)) => {
            object.insert("type".into(), json!([t, "null"]));
        }
        Some(Value::Array(mut ts)) => {
            ts.push("null".into());
            object.insert("type".into(), ts.into());
        }
        _ => return json!({ "anyOf": [schema, { "type": "null" }] }),
    }
    if let Some(Value::Array(values)) = object.get_mut("enum") {
        values.push(Value::Null);
    }
    schema
}

pub fn graphql_value_to_json(value: &query::Value) -> Value {
    match value {
        query::Value::Variable(name) => format!("${name}").into(),
        query::Value::Int(n) => n.as_i64().map(Value::from).unwrap_or(Value::Null),
        query::Value::Float(f) => json!(f),
        query::Value::String(s) => s.clone().into(),
        query::Value::Boolean(b) => (*b).into(),
        query::Value::Null => Value::Null,
        query::Value::Enum(e) => e.clone().into(),
        query::Value::List(items) => items.iter().map(graphql_value_to_json).collect(),
        query::Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| (k.clone(), graphql_value_to_json(v)))
            .collect::<Map<_, _>>()
            .into(),
    }
}

/// The schema of `data` for an operation, types only.
pub fn output_schema(
    types: &TypeMap,
    root_type: &str,
    selection_set: &query::SelectionSet,
    fragments: &HashMap<&str, &query::FragmentDefinition>,
) -> Value {
    let mut out = Output {
        types,
        fragments,
        visiting: HashSet::new(),
    };
    out.object(root_type, selection_set)
}

struct Output<'a, 'b> {
    types: &'b TypeMap<'a>,
    fragments: &'b HashMap<&'b str, &'b query::FragmentDefinition>,
    // fragment spreads in a cycle are invalid anyway, this just stops us from looping on them
    visiting: HashSet<String>,
}

impl Output<'_, '_> {
    fn object(&mut self, type_name: &str, selection_set: &query::SelectionSet) -> Value {
        let mut props = Map::new();
        let mut required = Vec::new();
        self.collect(type_name, selection_set, true, &mut props, &mut required);
        let mut schema = json!({ "type": "object", "properties": props });
        if !required.is_empty() {
            schema["required"] = required.into();
        }
        schema
    }

    /// `sure` is false inside a fragment on another type: those fields may not be there.
    fn collect(
        &mut self,
        type_name: &str,
        selection_set: &query::SelectionSet,
        sure: bool,
        props: &mut Map<String, Value>,
        required: &mut Vec<Value>,
    ) {
        for selection in &selection_set.items {
            match selection {
                query::Selection::Field(field) => {
                    let key = field.alias.as_ref().unwrap_or(&field.name).clone();
                    let schema = self.field(type_name, field);
                    let sure = sure && !is_conditional(&field.directives);
                    if sure && !required.iter().any(|r| r == key.as_str()) {
                        required.push(key.clone().into());
                    }
                    props.entry(key).or_insert(schema);
                }
                query::Selection::InlineFragment(inline) => {
                    let condition = inline.type_condition.as_ref().map(|c| match c {
                        query::TypeCondition::On(name) => name.as_str(),
                    });
                    let same = condition.is_none_or(|c| c == type_name);
                    let target = condition.unwrap_or(type_name);
                    let sure = sure && same && !is_conditional(&inline.directives);
                    self.collect(target, &inline.selection_set, sure, props, required);
                }
                query::Selection::FragmentSpread(spread) => {
                    let name = spread.fragment_name.as_str();
                    let Some(fragment) = self.fragments.get(name) else {
                        continue;
                    };
                    if !self.visiting.insert(name.to_string()) {
                        continue;
                    }
                    let query::TypeCondition::On(target) = &fragment.type_condition;
                    let same = target == type_name;
                    let sure = sure && same && !is_conditional(&spread.directives);
                    let target = target.clone();
                    self.collect(&target, &fragment.selection_set, sure, props, required);
                    self.visiting.remove(name);
                }
            }
        }
    }

    fn field(&mut self, parent: &str, field: &query::Field) -> Value {
        if field.name == "__typename" {
            return json!({ "type": "string" });
        }
        let field_type = self
            .types
            .get(parent)
            .and_then(|t| t.field_by_name(&field.name))
            .map(|f| f.field_type.clone());
        let Some(field_type) = field_type else {
            // introspection fields and anything we can't see: accept whatever comes back
            return json!({});
        };
        self.output_type(&field_type, &field.selection_set)
    }

    fn output_type(&mut self, t: &schema::Type, selection_set: &query::SelectionSet) -> Value {
        match t {
            schema::Type::NonNullType(inner) => self.non_null_output(inner, selection_set),
            other => nullable(self.non_null_output(other, selection_set)),
        }
    }

    fn non_null_output(&mut self, t: &schema::Type, selection_set: &query::SelectionSet) -> Value {
        match t {
            schema::Type::NonNullType(inner) => self.non_null_output(inner, selection_set),
            schema::Type::ListType(inner) => json!({
                "type": "array",
                "items": self.output_type(inner, selection_set),
            }),
            schema::Type::NamedType(name) => {
                // ids always come back as strings
                if name == "ID" {
                    return json!({ "type": "string" });
                }
                if let Some(builtin) = builtin_scalar(name) {
                    return builtin;
                }
                match self.types.get(name.as_str()) {
                    Some(schema::TypeDefinition::Enum(e)) => {
                        let values: Vec<Value> =
                            e.values.iter().map(|v| v.name.clone().into()).collect();
                        json!({ "type": "string", "enum": values })
                    }
                    Some(schema::TypeDefinition::Scalar(_)) | None => json!({}),
                    Some(_) => {
                        let name = name.clone();
                        self.object(&name, selection_set)
                    }
                }
            }
        }
    }
}

/// `@skip` / `@include`: the selection may not be in the response, whatever the variable is.
fn is_conditional(directives: &[query::Directive]) -> bool {
    directives
        .iter()
        .any(|d| d.name == "skip" || d.name == "include")
}

#[cfg(test)]
mod tests {
    use super::*;
    use graphql_tools::parser::{parse_query, parse_schema};

    const SDL: &str = r#"
        type Query { user(id: ID!): User, users(filter: Filter): [User!]! }
        type User { id: ID!, name: String, role: Role!, friends: [User] }
        enum Role { ADMIN USER }
        "a filter" input Filter { role: Role, name: String!, next: Filter }
        scalar Date
    "#;

    fn schema() -> schema::Document {
        parse_schema::<String>(SDL).unwrap().into_static()
    }

    fn op(text: &str) -> query::Document {
        parse_query::<String>(text).unwrap().into_static()
    }

    #[test]
    fn input_schema_from_variables() {
        let schema = schema();
        let types = type_map(&schema);
        let doc = op("query($id: ID!, $f: Filter, $n: Int = 3, $d: Date) { a }");
        let query::Definition::Operation(query::OperationDefinition::Query(q)) =
            &doc.definitions[0]
        else {
            panic!()
        };
        let props: Vec<_> = q
            .variable_definitions
            .iter()
            .map(|v| InputProperty {
                name: &v.name,
                var_type: &v.var_type,
                default_value: v.default_value.as_ref(),
                description: (v.name == "id").then(|| "the id".to_string()),
                examples: None,
            })
            .collect();
        let s = input_schema(&types, &props);
        assert_eq!(s["required"], json!(["id"]));
        assert_eq!(s["properties"]["id"]["description"], "the id");
        assert_eq!(s["properties"]["n"]["default"], 3);
        assert_eq!(s["properties"]["n"]["type"], json!(["integer", "null"]));
        assert_eq!(s["properties"]["f"]["anyOf"][0]["$ref"], "#/$defs/Filter");
        // recursive input stays a ref
        assert_eq!(
            s["$defs"]["Filter"]["properties"]["next"]["anyOf"][0]["$ref"],
            "#/$defs/Filter"
        );
        assert_eq!(s["$defs"]["Filter"]["required"], json!(["name"]));
        assert_eq!(
            s["$defs"]["Filter"]["properties"]["role"]["enum"],
            json!(["ADMIN", "USER", null])
        );
        assert_eq!(s["properties"]["d"], json!({}));
    }

    #[test]
    fn conditional_selections_are_optional() {
        let schema = schema();
        let types = type_map(&schema);
        let doc = op(r#"
            query($show: Boolean!) {
              users {
                id
                name @include(if: $show)
                ... on User @skip(if: $show) { role }
                ...F @include(if: $show)
              }
            }
            fragment F on User { friends { id } }
        "#);
        let query::Definition::Operation(query::OperationDefinition::Query(q)) =
            &doc.definitions[0]
        else {
            panic!()
        };
        let fragments = doc
            .definitions
            .iter()
            .filter_map(|d| match d {
                query::Definition::Fragment(f) => Some((f.name.as_str(), f)),
                _ => None,
            })
            .collect();
        let s = output_schema(&types, "Query", &q.selection_set, &fragments);
        let user = &s["properties"]["users"]["items"];
        // only `id` is always there
        assert_eq!(user["required"], json!(["id"]));
        for field in ["name", "role", "friends"] {
            assert!(
                user["properties"].get(field).is_some(),
                "{field} is still described"
            );
        }
    }

    #[test]
    fn output_schema_follows_selection_and_aliases() {
        let schema = schema();
        let types = type_map(&schema);
        let doc = op("query { me: user(id: 1) { id displayName: name ...F } users { __typename } } fragment F on User { role }");
        let mut fragments = HashMap::new();
        let mut selection = None;
        for d in &doc.definitions {
            match d {
                query::Definition::Fragment(f) => {
                    fragments.insert(f.name.as_str(), f);
                }
                query::Definition::Operation(query::OperationDefinition::Query(q)) => {
                    selection = Some(&q.selection_set)
                }
                _ => {}
            }
        }
        let s = output_schema(&types, "Query", selection.unwrap(), &fragments);
        let me = &s["properties"]["me"];
        assert_eq!(me["type"], json!(["object", "null"]));
        assert_eq!(me["properties"]["id"]["type"], "string");
        assert_eq!(
            me["properties"]["displayName"]["type"],
            json!(["string", "null"])
        );
        assert_eq!(me["properties"]["role"]["enum"], json!(["ADMIN", "USER"]));
        assert_eq!(s["properties"]["users"]["type"], "array");
        assert_eq!(s["required"], json!(["me", "users"]));
    }
}
