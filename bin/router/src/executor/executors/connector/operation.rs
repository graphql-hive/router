use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet},
    sync::atomic::Ordering,
};

use graphql_tools::static_graphql::{query as gql, schema::InputValue};
use serde_json::{Map, Value};

use crate::executor::{
    executors::common::{FetchVariable, SubgraphExecutionRequest},
    introspection::schema::{FieldNullability, FieldTypeInfo, SchemaMetadata},
    response::graphql_error::{GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment},
};
use crate::query_planner::connectors::mapping::{FieldSet, Selection};
use crate::query_planner::state::supergraph_state::OperationKind;

use super::{ConnectorExecutor, ConnectorFailure, InputObjects, Invocation};

// aliases can share an entity call. collect their union by schema name, including
// every type condition and directive branch that could be active at execution.
fn response_fields(document: &gql::Document, entity_field: bool) -> Option<FieldSet> {
    let mut fragments = HashMap::new();
    let mut root = None;
    for definition in &document.definitions {
        match definition {
            gql::Definition::Fragment(fragment) => {
                fragments.insert(&fragment.name, &fragment.selection_set);
            }
            gql::Definition::Operation(operation) => root = Some(operation.selection_set()),
        }
    }
    let mut fields = FieldSet::default();
    let mut path = Vec::new();
    let mut pending = vec![(0, root?.items.iter())];
    // a small document can expand to a huge tree through repeated fragment spreads
    let mut remaining = 10_000usize;
    while let Some((depth, items)) = pending.last_mut() {
        let Some(item) = items.next() else {
            pending.pop();
            continue;
        };
        remaining = remaining.checked_sub(1)?;
        path.truncate(*depth);
        let children = match item {
            gql::Selection::Field(field) => {
                path.push(field.name.as_str());
                if field.selection_set.items.is_empty() || path.len() == 128 {
                    // a field connector on an entity maps the value under _entities.field,
                    // whereas type and entity: true connectors map the entity itself.
                    let skip = if path[0] == "_entities" && entity_field {
                        2
                    } else {
                        1
                    };
                    fields.select(path.get(skip..)?);
                    continue;
                }
                &field.selection_set
            }
            gql::Selection::InlineFragment(fragment) => &fragment.selection_set,
            gql::Selection::FragmentSpread(spread) => *fragments.get(&spread.fragment_name)?,
        };
        pending.push((path.len(), children.items.iter()));
    }
    Some(fields)
}

/// Collects the objects of an abstract type in a connector result that the operation needs
/// the concrete type of (it selects `__typename`), but whose `__typename` the connector
/// selection did not map to a possible type. Those objects are projected as `null`.
pub(in crate::executor::executors) struct Untyped<'a> {
    /// `@interfaceObject` types never get a concrete `__typename` from the connector, so they
    /// are not collected.
    interface_objects: &'a BTreeSet<String>,
    /// Each object's path, relative to the projected value, and what is wrong with it.
    pub(in crate::executor::executors) found: Vec<(GraphQLErrorPath, String)>,
}

impl<'a> Untyped<'a> {
    pub(in crate::executor::executors) fn new(interface_objects: &'a BTreeSet<String>) -> Self {
        Self {
            interface_objects,
            found: Vec::new(),
        }
    }
}

impl ConnectorExecutor {
    pub(in crate::executor::executors) fn response_selection(
        &self,
        document: &gql::Document,
    ) -> Selection {
        let connector = &self.connector;
        let entity_field = connector.position.field_name.is_some() && !connector.entity;
        let Some(mut fields) = response_fields(document, entity_field) else {
            return connector.selection.clone();
        };
        for (path, _) in &self.batch_key {
            fields.select(path);
        }
        connector.selection.prune(&fields)
    }

    pub(super) fn push_untyped_errors(
        &self,
        errors: &mut Vec<GraphQLError>,
        prefix: &GraphQLErrorPath,
        untyped: Untyped,
        invocation: &Invocation<'_>,
    ) {
        invocation
            .unresolved
            .fetch_add(untyped.found.len(), Ordering::Relaxed);
        errors.extend(untyped.found.into_iter().map(|(path, problem)| {
            let mut error = self.failure(ConnectorFailure::Response, None, &mut 0);
            error.message = format!("Connector {} returned {problem}", self.coordinate);
            let mut full_path = prefix.clone();
            full_path.extend_from_slice(&path.segments);
            error.path = Some(full_path);
            error
        }));
    }
}

pub(in crate::executor::executors) struct Operation<'a> {
    pub(in crate::executor::executors) document: &'a gql::Document,
    pub(in crate::executor::executors) inputs: Option<HashMap<&'a str, &'a sonic_rs::Value>>,
    pub(in crate::executor::executors) variables: HashMap<&'a str, Value>,
}

impl<'doc> Operation<'doc> {
    pub(in crate::executor::executors) fn request_variables(
        request: &mut SubgraphExecutionRequest<'doc>,
    ) -> Result<HashMap<&'doc str, Value>, ConnectorFailure> {
        let mut variables = HashMap::new();
        for (name, variable) in request.raw_variable_values.take().into_iter().flatten() {
            let FetchVariable::Value(value) = variable else {
                return Err(ConnectorFailure::Request);
            };
            variables.insert(name, *value);
        }
        Ok(variables)
    }

    pub(in crate::executor::executors) fn new(
        document: &'doc gql::Document,
        inputs: Option<HashMap<&'doc str, &'doc sonic_rs::Value>>,
        variables: HashMap<&'doc str, Value>,
    ) -> Result<Self, ConnectorFailure> {
        let mut operation = Self {
            document,
            inputs,
            variables,
        };
        let (_, _, definitions) = operation.root()?;
        for def in definitions {
            let name = def.name.as_str();
            if operation.variables.contains_key(name)
                || operation
                    .inputs
                    .as_ref()
                    .is_some_and(|inputs| inputs.contains_key(name))
            {
                continue;
            }
            if let Some(value) = def
                .default_value
                .as_ref()
                .and_then(|value| operation.value(value))
            {
                operation.variables.insert(name, value);
            }
        }
        Ok(operation)
    }

    pub(in crate::executor::executors) fn root(
        &self,
    ) -> Result<
        (
            OperationKind,
            &'doc gql::SelectionSet,
            &'doc [gql::VariableDefinition],
        ),
        ConnectorFailure,
    > {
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
            gql::OperationDefinition::SelectionSet(selection) => {
                Ok((OperationKind::Query, selection, &[]))
            }
            gql::OperationDefinition::Query(query) => Ok((
                OperationKind::Query,
                &query.selection_set,
                &query.variable_definitions,
            )),
            gql::OperationDefinition::Mutation(mutation) => Ok((
                OperationKind::Mutation,
                &mutation.selection_set,
                &mutation.variable_definitions,
            )),
            gql::OperationDefinition::Subscription(sub) => Ok((
                OperationKind::Subscription,
                &sub.selection_set,
                &sub.variable_definitions,
            )),
        }
    }

    pub(super) fn variable(&self, name: &str) -> Option<&Value> {
        self.variables.get(name)
    }

    fn value(&self, value: &gql::Value) -> Option<Value> {
        use gql::Value as G;
        Some(match value {
            G::Variable(name) => {
                return self.variable(name).cloned().or_else(|| {
                    let value = self.inputs.as_ref()?.get(name.as_str())?;
                    sonic_rs::from_value(value).ok()
                })
            }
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

    pub(in crate::executor::executors) fn fields<'a>(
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

    pub(in crate::executor::executors) fn arguments(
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

    pub(in crate::executor::executors) fn project(
        &self,
        data: &Value,
        fields: &[&gql::Field],
        schema: &SchemaMetadata,
        field_type: Option<&FieldTypeInfo>,
        untyped: &mut Untyped<'_>,
    ) -> Value {
        self.project_value(
            data,
            fields,
            schema,
            field_type.map_or("", |info| &info.output_type_name),
            field_type.map(|info| &info.nullability),
            untyped,
        )
    }

    fn project_value(
        &self,
        data: &Value,
        fields: &[&gql::Field],
        schema: &SchemaMetadata,
        declared_type: &str,
        shape: Option<&FieldNullability>,
        untyped: &mut Untyped<'_>,
    ) -> Value {
        if let Some(item_shape) = shape.and_then(FieldNullability::list_item) {
            return match data {
                Value::Array(items) => Value::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            let before = untyped.found.len();
                            let value = self.project_value(
                                item,
                                fields,
                                schema,
                                declared_type,
                                Some(item_shape),
                                untyped,
                            );
                            for (path, _) in &mut untyped.found[before..] {
                                path.segments
                                    .insert(0, GraphQLErrorPathSegment::Index(index));
                            }
                            value
                        })
                        .collect(),
                ),
                _ => Value::Null,
            };
        }
        if fields
            .iter()
            .all(|field| field.selection_set.items.is_empty())
        {
            return match (declared_type, data) {
                ("ID", _) => output_id(data).map_or(Value::Null, Cow::into_owned),
                ("String", Value::String(_))
                | ("Float", Value::Number(_))
                | ("Boolean", Value::Bool(_)) => data.clone(),
                ("Int", _) if data.as_i64().is_some_and(|n| i32::try_from(n).is_ok()) => {
                    data.clone()
                }
                ("String" | "Int" | "Float" | "Boolean", _) => Value::Null,
                (name, _) => match schema.enum_values.get(name) {
                    Some(values) if !data.as_str().is_some_and(|s| values.contains(s)) => {
                        Value::Null
                    }
                    _ => data.clone(),
                },
            };
        }
        match data {
            Value::Array(items) if shape.is_none() => Value::Array(
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let before = untyped.found.len();
                        let value =
                            self.project_value(item, fields, schema, declared_type, None, untyped);
                        for (path, _) in &mut untyped.found[before..] {
                            path.segments
                                .insert(0, GraphQLErrorPathSegment::Index(index));
                        }
                        value
                    })
                    .collect(),
            ),
            Value::Object(object) => self.project_object(
                object,
                fields.iter().map(|field| &field.selection_set),
                schema,
                declared_type,
                None,
                untyped,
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
        untyped: &mut Untyped<'_>,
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
        let selected = self.fields(selections, schema, active_type);
        // the subgraph operation only selects __typename on an abstract type when the client
        // operation needs the concrete type, so this object can't be resolved without it
        if runtime_type.is_none()
            && !untyped.interface_objects.contains(declared_type)
            && selected
                .iter()
                .flat_map(|(_, fields)| fields)
                .any(|field| field.name == "__typename")
        {
            let mut possible = schema
                .get_possible_types(declared_type)
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>();
            possible.sort_unstable();
            let problem = match object.get("__typename") {
                None | Some(Value::Null) => {
                    format!("an object of type {declared_type} without __typename")
                }
                // the value comes from upstream, don't echo it
                Some(_) => format!("a __typename that is not a possible type of {declared_type}"),
            };
            untyped.found.push((
                GraphQLErrorPath::default(),
                format!(
                    "{problem}. Map __typename in the connector selection to one of: {}",
                    possible.join(", ")
                ),
            ));
            return Value::Null;
        }
        Value::Object(
            selected
                .into_iter()
                .map(|(key, fields)| {
                    let name = &fields[0].name;
                    let value = if name == "__typename" {
                        runtime_type.map_or(Value::Null, Value::from)
                    } else {
                        let child_type = field_types.and_then(|types| types.get(name));
                        let before = untyped.found.len();
                        let value = self.project(
                            object.get(name).unwrap_or(&Value::Null),
                            &fields,
                            schema,
                            child_type,
                            untyped,
                        );
                        for (path, _) in &mut untyped.found[before..] {
                            path.segments
                                .insert(0, GraphQLErrorPathSegment::String(key.to_owned()));
                        }
                        value
                    };
                    (key.to_owned(), value)
                })
                .collect(),
        )
    }
}

pub(super) fn output_id(value: &Value) -> Option<Cow<'_, Value>> {
    match value {
        Value::String(_) => Some(Cow::Borrowed(value)),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            Some(Cow::Owned(Value::String(number.to_string())))
        }
        Value::Number(number) => {
            // beyond this range a rounded float could identify a different entity
            const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
            let id = number.as_f64()?;
            (id.abs() <= MAX_SAFE_INTEGER && id.fract() == 0.0)
                .then(|| Cow::Owned(Value::String((id as i64).to_string())))
        }
        _ => None,
    }
}

fn coerce(
    operation: &Operation<'_>,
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
    use graphql_tools::parser::parse_query;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn combines_entity_field_aliases_across_fragments_before_pruning() {
        let document = parse_query::<String>(
            r#"query($show: Boolean!) {
                batch: _entities {
                    ... on Product {
                        first: details { label: name }
                        second: details { ...More @include(if: $show) }
                    }
                }
            }
            fragment More on Details { ... on Book { pages } ... on Film { length } }
            "#,
        )
        .unwrap()
        .into_static();
        let parse = |source| Selection::parse(source, ConnectVersion::V0_4).unwrap();
        let fields = response_fields(&document, true).unwrap();
        assert_eq!(
            parse("name: title pages length extra").prune(&fields),
            parse("name: title pages length")
        );
        let fields = response_fields(&document, false).unwrap();
        assert_eq!(
            parse("details { name pages length extra } unused").prune(&fields),
            parse("details { name pages length }")
        );
    }

    #[test]
    fn skips_root_fields_and_nested_fragments() {
        let schema = ConsumerSchema::from(Arc::new(parse_schema(
            "type Query { result: Result } type Result { child: Child } type Child { name: String detail: String }",
        ))).schema_metadata();
        let operation = Operation {
            document: &parse_query::<String>(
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
            inputs: None,
            variables: HashMap::from([("hide", Value::Bool(true))]),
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
                schema.type_fields["Query"].get("result"),
                &mut Untyped::new(&BTreeSet::new()),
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
            document: &parse_query::<String>(
                r#"{
                entries { id kind: __typename ... on Book { name: title } }
                results { ... on Note { kind: __typename content: text } ...BookResult }
            }
            fragment BookResult on Book { title }
            "#,
            )
            .unwrap()
            .into_static(),
            inputs: None,
            variables: HashMap::new(),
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
        let mut problems = 0;
        let mapped = selection.apply(
            &json!([
                {"kind": "book", "id": "1", "title": "Seed catalog"},
                {"kind": "note", "id": "2", "text": "Water today"}
            ]),
            &Variables::default(),
            &mut problems,
        );
        assert_eq!(problems, 0);
        let mapped = mapped.unwrap().unwrap();
        let (_, root, _) = operation.root().unwrap();
        let fields = operation.fields([root], &schema, "Query");
        assert_eq!(
            operation.project(
                &mapped,
                &fields[0].1,
                &schema,
                schema.type_fields["Query"].get("entries"),
                &mut Untyped::new(&BTreeSet::new()),
            ),
            json!([
                {"id": "1", "kind": "Book", "name": "Seed catalog"}, {"id": "2", "kind": "Note"}
            ])
        );
        assert_eq!(
            operation.project(
                &mapped,
                &fields[1].1,
                &schema,
                schema.type_fields["Query"].get("results"),
                &mut Untyped::new(&BTreeSet::new()),
            ),
            json!([
                {"title": "Seed catalog"}, {"kind": "Note", "content": "Water today"}
            ])
        );
    }

    #[test]
    fn reports_abstract_objects_without_a_possible_typename() {
        let schema = ConsumerSchema::from(Arc::new(parse_schema(
            r#"
            type Query { page: Page }
            type Page { entries: [Entry] }
            interface Entry { id: ID }
            type Book implements Entry { id: ID }
            type Note implements Entry { id: ID }
        "#,
        )))
        .schema_metadata();
        let document = parse_query::<String>("{ page { entries { id __typename } } }")
            .unwrap()
            .into_static();
        let operation = Operation {
            document: &document,
            inputs: None,
            variables: HashMap::new(),
        };
        let (_, root, _) = operation.root().unwrap();
        let fields = operation.fields([root], &schema, "Query");
        let interface_objects = BTreeSet::new();
        let mut untyped = Untyped::new(&interface_objects);
        assert_eq!(
            operation.project(
                &json!({"entries": [
                    {"id": "1", "__typename": "Book"},
                    {"id": "2"},
                    {"id": "3", "__typename": "Entry"}
                ]}),
                &fields[0].1,
                &schema,
                schema.type_fields["Query"].get("page"),
                &mut untyped,
            ),
            json!({"entries": [{"id": "1", "__typename": "Book"}, null, null]})
        );
        let untyped = untyped
            .found
            .into_iter()
            .map(|(path, message)| (serde_json::to_value(path).unwrap(), message))
            .collect::<Vec<_>>();
        assert_eq!(
            untyped,
            [
                (
                    json!(["entries", 1]),
                    "an object of type Entry without __typename. Map __typename in the connector selection to one of: Book, Note".to_owned()
                ),
                (
                    json!(["entries", 2]),
                    "a __typename that is not a possible type of Entry. Map __typename in the connector selection to one of: Book, Note".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn coerces_output_leaves_and_checks_list_shape() {
        let schema = ConsumerSchema::from(Arc::new(parse_schema(
            r#"
            type Query {
                id: ID, ids: [[ID]], title: String, count: Int, ratio: Float, active: Boolean,
                state: State, states: [State], payload: JSON, payloads: [JSON]
            }
            enum State { READY }
            scalar JSON
            "#,
        )))
        .schema_metadata();
        let operation = Operation {
            document: &parse_query::<String>(
                "{ key: id ids title count ratio active state states payload payloads }",
            )
            .unwrap()
            .into_static(),
            inputs: None,
            variables: HashMap::new(),
        };
        let (_, root, _) = operation.root().unwrap();
        for (input, expected) in [
            (
                json!({
                    "id": u64::MAX, "ids": [
                        [1, -2, "03", 4.5, true, null], "not a list",
                        [-0.0, 42.0, -9_007_199_254_740_991.0, 9_007_199_254_740_992.0, -9_007_199_254_740_992.0]
                    ],
                    "title": 7, "count": "2", "ratio": "2.5", "active": {}, "state": "NEW",
                    "states": ["READY", "NEW", 1], "payload": {"a": [1, 2]}, "payloads": [[3], {}]
                }),
                json!({
                    "key": "18446744073709551615", "ids": [
                        ["1", "-2", "03", null, null, null], null,
                        ["0", "42", "-9007199254740991", null, null]
                    ],
                    "title": null, "count": null, "ratio": null, "active": null, "state": null,
                    "states": ["READY", null, null], "payload": {"a": [1, 2]}, "payloads": [[3], {}]
                }),
            ),
            (
                json!({
                    "id": "003", "ids": 1, "title": true, "count": 2147483648_i64, "ratio": 2,
                    "active": false, "state": "READY", "states": "READY", "payload": [1, 2],
                    "payloads": {"a": 1}
                }),
                json!({
                    "key": "003", "ids": null, "title": null, "count": null, "ratio": 2,
                    "active": false, "state": "READY", "states": null, "payload": [1, 2],
                    "payloads": null
                }),
            ),
            (
                json!({"title": ["name"], "count": i32::MIN, "ratio": 2.5}),
                json!({
                    "key": null, "ids": null, "title": null, "count": i32::MIN, "ratio": 2.5,
                    "active": null, "state": null, "states": null, "payload": null, "payloads": null
                }),
            ),
        ] {
            assert_eq!(
                operation.project_object(
                    input.as_object().unwrap(),
                    [root],
                    &schema,
                    "Query",
                    None,
                    &mut Untyped::new(&BTreeSet::new()),
                ),
                expected,
            );
        }
    }

    #[test]
    fn coerces_input_object_defaults_recursively_but_preserves_explicit_null() {
        let operation = Operation {
            document: &parse_query::<String>("{ search(filter: { name: null }) }")
                .unwrap()
                .into_static(),
            inputs: None,
            variables: HashMap::new(),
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
