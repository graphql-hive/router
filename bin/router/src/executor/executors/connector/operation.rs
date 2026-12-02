use std::collections::{HashMap, HashSet};

use graphql_tools::{
    parser::parse_query,
    static_graphql::{query as gql, schema::InputValue},
};
use serde_json::{Map, Value};

use crate::executor::{
    executors::common::SubgraphExecutionRequest, introspection::schema::SchemaMetadata,
};

use super::{ConnectorFailure, InputObjects};

pub(super) struct Operation {
    document: gql::Document,
    variables: Map<String, Value>,
}

impl Operation {
    pub(super) fn parse(request: &SubgraphExecutionRequest<'_>) -> Result<Self, ConnectorFailure> {
        let document = parse_query::<String>(request.query)
            .map_err(|_| ConnectorFailure::Request)?
            .into_static();
        let mut variables = Map::new();
        if let Some(values) = &request.variables {
            for (&name, value) in values {
                let value = serde_json::to_value(value).map_err(|_| ConnectorFailure::Request)?;
                variables.insert(name.to_owned(), value);
            }
        }
        if let Some(values) = &request.raw_variable_values {
            for (name, value) in values {
                variables.insert(
                    (*name).to_owned(),
                    serde_json::from_slice(value).map_err(|_| ConnectorFailure::Request)?,
                );
            }
        }
        let mut operation = Self {
            document,
            variables,
        };
        let (_, _, definitions) = operation.root()?;
        let defaults = definitions
            .iter()
            .filter_map(|def| {
                Some((
                    def.name.clone(),
                    operation.value(def.default_value.as_ref()?)?,
                ))
            })
            .collect::<Vec<_>>();
        for (key, value) in defaults {
            operation.variables.entry(key).or_insert(value);
        }
        Ok(operation)
    }

    pub(super) fn root(
        &self,
    ) -> Result<(bool, &gql::SelectionSet, &[gql::VariableDefinition]), ConnectorFailure> {
        let operation = self
            .document
            .definitions
            .iter()
            .find_map(|def| match def {
                gql::Definition::Operation(op) => Some(op),
                _ => None,
            })
            .ok_or(ConnectorFailure::Request)?;
        match operation {
            gql::OperationDefinition::SelectionSet(selection) => Ok((false, selection, &[])),
            gql::OperationDefinition::Query(query) => {
                Ok((false, &query.selection_set, &query.variable_definitions))
            }
            gql::OperationDefinition::Mutation(mutation) => Ok((
                true,
                &mutation.selection_set,
                &mutation.variable_definitions,
            )),
            gql::OperationDefinition::Subscription(_) => Err(ConnectorFailure::Request),
        }
    }

    pub(super) fn variable(&self, name: &str) -> Option<&Value> {
        self.variables.get(name)
    }

    pub(super) fn value(&self, value: &gql::Value) -> Option<Value> {
        use gql::Value as G;
        Some(match value {
            G::Variable(name) => return self.variable(name).cloned(),
            G::Null => Value::Null,
            G::Boolean(value) => Value::Bool(*value),
            G::Int(value) => Value::from(value.as_i64()?),
            G::Float(value) => Value::from(*value),
            G::String(value) | G::Enum(value) => Value::String(value.clone()),
            G::List(values) => Value::Array(
                values
                    .iter()
                    .map(|value| self.value(value).unwrap_or(Value::Null))
                    .collect(),
            ),
            G::Object(entries) => Value::Object(
                entries
                    .iter()
                    .filter_map(|(name, value)| Some((name.clone(), self.value(value)?)))
                    .collect(),
            ),
        })
    }

    fn included(&self, directives: &[gql::Directive]) -> bool {
        directives.iter().all(|dir| match dir.name.as_str() {
            "skip" | "include" => {
                dir.arguments
                    .iter()
                    .find(|(name, _)| name == "if")
                    .and_then(|(_, value)| self.value(value))
                    .and_then(|value| value.as_bool())
                    != Some(dir.name == "skip")
            }
            _ => true,
        })
    }

    pub(super) fn fields<'a>(
        &'a self,
        selections: impl IntoIterator<Item = &'a gql::SelectionSet>,
        schema: &SchemaMetadata,
        ty: &str,
    ) -> Vec<(&'a str, Vec<&'a gql::Field>)> {
        let mut pending = selections
            .into_iter()
            .flat_map(|set| &set.items)
            .collect::<Vec<_>>();
        pending.reverse();
        let mut visited = HashSet::new();
        let mut keys = HashMap::new();
        let mut fields: Vec<(&str, Vec<&gql::Field>)> = Vec::new();
        while let Some(selection) = pending.pop() {
            match selection {
                gql::Selection::Field(field) if self.included(&field.directives) => {
                    let key = field.alias.as_deref().unwrap_or(&field.name);
                    let index = *keys.entry(key).or_insert_with(|| {
                        fields.push((key, Vec::new()));
                        fields.len() - 1
                    });
                    fields[index].1.push(field);
                }
                gql::Selection::InlineFragment(fragment) if self.included(&fragment.directives) => {
                    if fragment.type_condition.as_ref().is_none_or(|cond| {
                        schema
                            .possible_types
                            .entity_satisfies_type_condition(ty, cond.as_ref())
                    }) {
                        pending.extend(fragment.selection_set.items.iter().rev());
                    }
                }
                gql::Selection::FragmentSpread(spread)
                    if self.included(&spread.directives)
                        && visited.insert(&spread.fragment_name) =>
                {
                    if let Some(fragment) =
                        self.document.definitions.iter().find_map(|def| match def {
                            gql::Definition::Fragment(fragment)
                                if fragment.name == spread.fragment_name =>
                            {
                                Some(fragment)
                            }
                            _ => None,
                        })
                    {
                        if schema
                            .possible_types
                            .entity_satisfies_type_condition(ty, fragment.type_condition.as_ref())
                        {
                            pending.extend(fragment.selection_set.items.iter().rev());
                        }
                    }
                }
                _ => {}
            }
        }
        fields
    }

    pub(super) fn arguments(
        &self,
        field: &gql::Field,
        definitions: &[InputValue],
        input_objects: &InputObjects,
    ) -> Value {
        Value::Object(
            definitions
                .iter()
                .filter_map(|arg| {
                    let value = field
                        .arguments
                        .iter()
                        .find(|(name, _)| *name == arg.name)
                        .and_then(|(_, value)| self.value(value))
                        .or_else(|| self.value(arg.default_value.as_ref()?))?;
                    Some((
                        arg.name.clone(),
                        coerce(self, input_objects, value, &arg.value_type, 0),
                    ))
                })
                .collect(),
        )
    }

    pub(super) fn project(
        &self,
        data: &Value,
        fields: &[&gql::Field],
        schema: &SchemaMetadata,
        declared_type: &str,
    ) -> Value {
        if fields
            .iter()
            .all(|field| field.selection_set.items.is_empty())
        {
            return data.clone();
        }
        match data {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| self.project(item, fields, schema, declared_type))
                    .collect(),
            ),
            Value::Object(object) => self.project_object(
                object,
                fields.iter().map(|field| &field.selection_set),
                schema,
                declared_type,
                None,
            ),
            _ => Value::Null,
        }
    }

    pub(super) fn project_object<'a>(
        &'a self,
        object: &Map<String, Value>,
        selections: impl IntoIterator<Item = &'a gql::SelectionSet>,
        schema: &SchemaMetadata,
        declared_type: &str,
        representation_type: Option<&str>,
    ) -> Value {
        let runtime_type = if schema.is_object_type(declared_type) {
            Some(declared_type)
        } else {
            object
                .get("__typename")
                .and_then(Value::as_str)
                .filter(|ty| {
                    schema.is_object_type(ty)
                        && schema
                            .possible_types
                            .entity_satisfies_type_condition(ty, declared_type)
                })
                .or(representation_type)
        };
        let active_type = runtime_type.unwrap_or(declared_type);
        let field_types = schema.get_type_fields(active_type);
        Value::Object(
            self.fields(selections, schema, active_type)
                .into_iter()
                .map(|(key, fields)| {
                    let name = &fields[0].name;
                    let value = if name == "__typename" {
                        runtime_type.map_or(Value::Null, Value::from)
                    } else {
                        let child_type = field_types
                            .and_then(|types| types.get(name))
                            .map_or("", |info| &info.output_type_name);
                        self.project(
                            object.get(name).unwrap_or(&Value::Null),
                            &fields,
                            schema,
                            child_type,
                        )
                    };
                    (key.to_owned(), value)
                })
                .collect(),
        )
    }
}

fn coerce(
    operation: &Operation,
    input_objects: &InputObjects,
    value: Value,
    ty: &gql::Type,
    depth: usize,
) -> Value {
    // shortcut: cap recursion for cyclic SDL defaults, replace when schema validation rejects them.
    if depth >= 128 {
        return value;
    }
    let coerce_child = |value, ty| coerce(operation, input_objects, value, ty, depth + 1);
    match (ty, value) {
        (gql::Type::NonNullType(ty), value) => coerce_child(value, ty),
        (_, Value::Null) => Value::Null,
        (gql::Type::ListType(ty), Value::Array(array)) => Value::Array(
            array
                .into_iter()
                .map(|value| coerce_child(value, ty))
                .collect(),
        ),
        (gql::Type::ListType(ty), value) => Value::Array(vec![coerce_child(value, ty)]),
        (gql::Type::NamedType(ty), Value::Number(number)) if ty == "ID" => {
            Value::String(number.to_string())
        }
        (gql::Type::NamedType(ty), Value::Object(mut object)) => {
            if let Some(fields) = input_objects.get(ty) {
                for field in fields {
                    if let Some(value) = object
                        .shift_remove(&field.name)
                        .or_else(|| operation.value(field.default_value.as_ref()?))
                    {
                        object.insert(field.name.clone(), coerce_child(value, &field.value_type));
                    }
                }
            }
            Value::Object(object)
        }
        (_, value) => value,
    }
}

#[cfg(test)]
mod tests {
    use super::{super::connector_input_objects, *};
    use crate::{
        executor::introspection::schema::SchemaWithMetadata,
        query_planner::{
            connectors::{
                mapping::{Selection, Variables},
                ConnectVersion,
            },
            consumer_schema::ConsumerSchema,
            utils::parsing::parse_schema,
        },
    };
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn skips_root_fields_and_nested_fragments() {
        let schema = ConsumerSchema::from(Arc::new(parse_schema(
            "type Query { result: Result } type Result { child: Child } type Child { name: String detail: String }",
        ))).schema_metadata();
        let operation = Operation {
            document: parse_query::<String>(
                r#"
                query ($hide: Boolean!) {
                    omitted: result @skip(if: $hide) { child { name } }
                    result { child { label: name ...Details @skip(if: $hide) kind: __typename } }
                }
                fragment Details on Child { detail }
            "#,
            )
            .unwrap()
            .into_static(),
            variables: Map::from_iter([("hide".into(), Value::Bool(true))]),
        };
        let (_, root, _) = operation.root().unwrap();
        let fields = operation.fields([root], &schema, "Query");
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].0, "result");
        assert_eq!(
            operation.project(
                &json!({"child": {"name": "seed", "detail": "hidden"}}),
                &fields[0].1,
                &schema,
                "Result",
            ),
            json!({"child": {"label": "seed", "kind": "Child"}})
        );
    }

    #[test]
    fn projects_interface_and_union_members_using_the_mapped_typename() {
        let schema = ConsumerSchema::from(Arc::new(parse_schema(
            r#"
            type Query { entries: [Entry] results: [SearchResult] }
            interface Entry { id: ID }
            type Book implements Entry { id: ID title: String }
            type Note implements Entry { id: ID text: String }
            union SearchResult = Book | Note
        "#,
        )))
        .schema_metadata();
        let operation = Operation {
            document: parse_query::<String>(
                r#"{
                entries { id kind: __typename ... on Book { name: title } }
                results { ... on Note { kind: __typename content: text } ...BookResult }
            }
            fragment BookResult on Book { title }
            "#,
            )
            .unwrap()
            .into_static(),
            variables: Map::new(),
        };
        let selection = Selection::parse(
            r#"
            id ... kind->match(
                ["book", {__typename: "Book", title}],
                ["note", {__typename: "Note", text}]
            )
        "#,
            ConnectVersion::V0_4,
        )
        .unwrap();
        let (mapped, problems) = selection.apply(
            &json!([
                {"kind": "book", "id": "1", "title": "Seed catalog"},
                {"kind": "note", "id": "2", "text": "Water today"}
            ]),
            &Variables::new(),
        );
        assert!(problems.is_empty(), "{problems:?}");
        let mapped = mapped.unwrap();
        let (_, root, _) = operation.root().unwrap();
        let fields = operation.fields([root], &schema, "Query");
        assert_eq!(
            operation.project(&mapped, &fields[0].1, &schema, "Entry"),
            json!([
                {"id": "1", "kind": "Book", "name": "Seed catalog"}, {"id": "2", "kind": "Note"}
            ])
        );
        assert_eq!(
            operation.project(&mapped, &fields[1].1, &schema, "SearchResult"),
            json!([
                {"title": "Seed catalog"}, {"kind": "Note", "content": "Water today"}
            ])
        );
    }

    #[test]
    fn coerces_input_object_defaults_recursively_but_preserves_explicit_null() {
        let operation = Operation {
            document: parse_query::<String>("{ search(filter: { name: null }) }")
                .unwrap()
                .into_static(),
            variables: Map::new(),
        };
        let schema = parse_schema(
            r#"
            type Query { search(filter: Filter): String }
            input Filter { items: [Item!]! = {}, name: String = "default" }
            input Item { id: ID = 6, tags: [String!]! = "initial" }
        "#,
        );
        let (_, root, _) = operation.root().unwrap();
        let gql::Selection::Field(field) = &root.items[0] else {
            unreachable!()
        };
        let value = operation.value(&field.arguments[0].1).unwrap();
        assert_eq!(
            coerce(
                &operation,
                &connector_input_objects(&schema),
                value,
                &gql::Type::NamedType("Filter".into()),
                0
            ),
            json!({
                "items": [{"id": "6", "tags": ["initial"]}], "name": null,
            })
        );
    }
}
