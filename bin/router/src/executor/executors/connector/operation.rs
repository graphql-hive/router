use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet},
    sync::atomic::Ordering,
};

use graphql_tools::static_graphql::{query as gql, schema::InputValue};
use sonic_rs::{JsonNumberTrait, Number};

use crate::executor::{
    executors::{common::SubgraphExecutionRequest, map::ConnectorOperationState},
    introspection::schema::{FieldNullability, FieldTypeInfo, SchemaMetadata},
    response::{
        graphql_error::{GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment},
        value::Value as ResponseValue,
    },
};
use crate::query_planner::{
    connectors::mapping::{
        keep, At, Documents, FieldSet, FieldSetExt, Fields, Json, Selection, SelectionExt, View,
    },
    planner::plan_nodes::CustomScalarPaths,
    state::supergraph_state::OperationKind,
};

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

/// The objects of an abstract type in a connector result that the operation needs the concrete
/// type of (it selects `__typename`), but whose `__typename` the connector selection did not map
/// to a possible type. Those objects are projected as `null`. Each has a path, relative to the
/// projected value, and what is wrong with it.
pub(in crate::executor::executors) type Untyped = Vec<(GraphQLErrorPath, String)>;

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

    pub(super) fn projection<'a, 'exec>(
        &'a self,
        operation: &'a Operation<'a>,
        state: &'exec ConnectorOperationState<'exec>,
    ) -> Projection<'a, 'exec> {
        Projection::new(
            operation,
            &self.schema,
            &self.interface_objects,
            &state.keys,
        )
    }

    pub(super) fn push_untyped_errors(
        &self,
        errors: &mut Vec<GraphQLError>,
        prefix: &GraphQLErrorPath,
        untyped: Untyped,
        invocation: &Invocation<'_, '_>,
    ) {
        invocation
            .unresolved
            .fetch_add(untyped.len(), Ordering::Relaxed);
        errors.extend(untyped.into_iter().map(|(path, problem)| {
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
    document: &'a gql::Document,
    variables: HashMap<&'a str, Json<'a>>,
}

impl<'doc> Operation<'doc> {
    pub(super) fn new<'exec: 'doc>(
        document: &'doc gql::Document,
        request: &mut SubgraphExecutionRequest<'exec>,
        documents: &'doc Documents,
    ) -> Result<Self, ConnectorFailure> {
        let mut variables = HashMap::new();
        for (name, value) in request.variables.take().into_iter().flatten() {
            variables.insert(name, Json::Doc(value));
        }
        for (name, json) in request.raw_variable_values.take().into_iter().flatten() {
            // fails when a raw custom scalar isn't valid
            let value = sonic_rs::from_slice(&json).map_err(|_| ConnectorFailure::Request)?;
            variables.insert(name, Json::Doc(keep(documents, value)));
        }
        Self::with_variables(document, variables)
    }

    pub(in crate::executor::executors) fn with_variables(
        document: &'doc gql::Document,
        variables: HashMap<&'doc str, Json<'doc>>,
    ) -> Result<Self, ConnectorFailure> {
        let mut operation = Self {
            document,
            variables,
        };
        let (_, _, definitions) = operation.root()?;
        for def in definitions {
            let name = def.name.as_str();
            if operation.variables.contains_key(name) {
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

    pub(super) fn variable(&self, name: &str) -> Option<&Json<'doc>> {
        self.variables.get(name)
    }

    fn value(&self, value: &gql::Value) -> Option<Json<'doc>> {
        use gql::Value as G;
        Some(match value {
            G::Variable(name) => return self.variable(name).cloned(),
            G::Null => Json::Null,
            G::Boolean(value) => Json::Bool(*value),
            G::Int(value) => Json::Number(value.as_i64()?.into()),
            G::Float(value) => Number::from_f64(*value).map_or(Json::Null, Json::Number),
            G::String(value) | G::Enum(value) => Json::String(value.clone().into()),
            G::List(values) => Json::Array(
                values
                    .iter()
                    .map(|value| self.value(value).unwrap_or(Json::Null))
                    .collect(),
            ),
            G::Object(entries) => Json::Object(
                entries
                    .iter()
                    .filter_map(|(name, value)| Some((name.clone().into(), self.value(value)?)))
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
                    .and_then(|value| value.at().as_bool())
                    != Some(dir.name == "skip")
            }
            _ => true,
        })
    }

    pub(in crate::executor::executors) fn fields(
        &self,
        selections: impl IntoIterator<Item = &'doc gql::SelectionSet>,
        schema: &SchemaMetadata,
        ty: &str,
    ) -> Vec<(&'doc str, Vec<&'doc gql::Field>)> {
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
    ) -> Json<'doc> {
        Json::Object(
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
                        arg.name.clone().into(),
                        coerce(self, input_objects, value, &arg.value_type, 0),
                    ))
                })
                .collect(),
        )
    }
}

/// Selects the fields of an operation from connector results, straight into the response.
pub(in crate::executor::executors) struct Projection<'a, 'exec> {
    operation: &'a Operation<'a>,
    schema: &'a SchemaMetadata,
    /// `@interfaceObject` types never get a concrete `__typename` from the connector, so they
    /// are never untyped.
    interface_objects: &'a BTreeSet<String>,
    /// Holds the keys of the output.
    keys: &'exec boxcar::Vec<String>,
    names: HashSet<&'exec str>,
    pub(in crate::executor::executors) untyped: Untyped,
}

impl<'a, 'exec> Projection<'a, 'exec> {
    pub(in crate::executor::executors) fn new(
        operation: &'a Operation<'a>,
        schema: &'a SchemaMetadata,
        interface_objects: &'a BTreeSet<String>,
        keys: &'exec boxcar::Vec<String>,
    ) -> Self {
        Self {
            operation,
            schema,
            interface_objects,
            keys,
            names: HashSet::new(),
            untyped: Vec::new(),
        }
    }

    pub(in crate::executor::executors) fn name(&mut self, name: &str) -> &'exec str {
        if let Some(name) = self.names.get(name) {
            return name;
        }
        let name = self.keys[self.keys.push(name.to_owned())].as_str();
        self.names.insert(name);
        name
    }

    /// Projects the value of a field.
    pub(in crate::executor::executors) fn field(
        &mut self,
        data: At<'_, '_>,
        group: &mut FieldGroup<'a, 'exec>,
    ) -> ResponseValue<'exec> {
        match self.value(data, group, group.shape) {
            value @ ResponseValue::RawJson(_) => value,
            // lists of custom scalars
            value if group.is_raw() => raw_json(&value),
            value => value,
        }
    }

    fn value(
        &mut self,
        data: At<'_, '_>,
        group: &mut FieldGroup<'a, 'exec>,
        shape: Option<&'a FieldNullability>,
    ) -> ResponseValue<'exec> {
        let item_shape = shape.and_then(FieldNullability::list_item);
        match (data.view(), group.leaf) {
            // without a known shape, objects are projected through any lists around them
            (View::Array(items), leaf)
                if item_shape.is_some() || (shape.is_none() && leaf.is_none()) =>
            {
                ResponseValue::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            let before = self.untyped.len();
                            let value = self.value(item, group, item_shape);
                            for (path, _) in &mut self.untyped[before..] {
                                path.segments
                                    .insert(0, GraphQLErrorPathSegment::Index(index));
                            }
                            value
                        })
                        .collect(),
                )
            }
            _ if item_shape.is_some() => ResponseValue::Null,
            // without going through `whole`, which would keep every key of the scalar
            (_, Some(Leaf::Any)) if group.is_raw() => raw_json(&data),
            (view, Some(leaf)) => {
                let valid = match (leaf, &view) {
                    (Leaf::Id, _) => {
                        return output_id(data).map_or(ResponseValue::Null, |id| {
                            ResponseValue::String(id.into_owned().into())
                        });
                    }
                    (Leaf::String, View::String(_))
                    | (Leaf::Float, View::Number(_))
                    | (Leaf::Boolean, View::Bool(_))
                    | (Leaf::Any, _) => true,
                    (Leaf::Int, View::Number(number)) => {
                        number.as_i64().is_some_and(|n| i32::try_from(n).is_ok())
                    }
                    (Leaf::Enum(values), View::String(text)) => values.contains(*text),
                    _ => false,
                };
                if valid {
                    self.whole(data)
                } else {
                    ResponseValue::Null
                }
            }
            (View::Object(object), None) => self.object(object, group, None),
            _ => ResponseValue::Null,
        }
    }

    /// Takes a value as it is.
    fn whole(&mut self, data: At<'_, '_>) -> ResponseValue<'exec> {
        match data.view() {
            View::Null => ResponseValue::Null,
            View::Bool(value) => ResponseValue::Bool(value),
            View::Number(number) => {
                if let Some(number) = number.as_u64() {
                    ResponseValue::U64(number)
                } else if let Some(number) = number.as_i64() {
                    ResponseValue::I64(number)
                } else {
                    ResponseValue::F64(number.as_f64().expect("json number"))
                }
            }
            View::String(text) => ResponseValue::String(text.to_owned().into()),
            View::Array(items) => {
                ResponseValue::Array(items.iter().map(|item| self.whole(item)).collect())
            }
            View::Object(fields) => {
                let fields = fields.iter();
                ResponseValue::Object(fields.map(|(k, v)| (self.name(k), self.whole(v))).collect())
            }
        }
    }

    pub(super) fn object(
        &mut self,
        object: Fields<'_, '_>,
        group: &mut FieldGroup<'a, 'exec>,
        representation_type: Option<&str>,
    ) -> ResponseValue<'exec> {
        let declared_type = group.declared_type;
        let runtime_type = if group.is_object {
            Some(declared_type)
        } else {
            object
                .get("__typename")
                .and_then(At::as_str)
                .filter(|ty| {
                    self.schema.is_object_type(ty)
                        && self
                            .schema
                            .possible_types
                            .entity_satisfies_type_condition(ty, declared_type)
                })
                .or(representation_type)
        };
        let (typename, selected) = group.selected(self, runtime_type.unwrap_or(declared_type));
        // the subgraph operation only selects __typename on an abstract type when the client
        // operation needs the concrete type, so this object can't be resolved without it
        if runtime_type.is_none()
            && !self.interface_objects.contains(declared_type)
            && selected
                .iter()
                .flat_map(|(_, group)| &group.fields)
                .any(|field| field.name == "__typename")
        {
            let mut possible = self
                .schema
                .get_possible_types(declared_type)
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>();
            possible.sort_unstable();
            let problem = if object.get("__typename").is_none_or(At::is_null) {
                format!("an object of type {declared_type} without __typename")
            } else {
                // the value comes from upstream, don't echo it
                format!("a __typename that is not a possible type of {declared_type}")
            };
            self.untyped.push((
                GraphQLErrorPath::default(),
                format!(
                    "{problem}. Map __typename in the connector selection to one of: {}",
                    possible.join(", ")
                ),
            ));
            return ResponseValue::Null;
        }
        let mut output = Vec::with_capacity(selected.len());
        for (key, group) in selected {
            let name = &group.fields[0].name;
            let value = if name == "__typename" {
                match runtime_type {
                    Some(_) => ResponseValue::String(Cow::Borrowed(*typename)),
                    None => ResponseValue::Null,
                }
            } else {
                let before = self.untyped.len();
                let data = object.get(name).unwrap_or(At::Built(&Json::Null));
                let value = self.field(data, group);
                for (path, _) in &mut self.untyped[before..] {
                    path.segments
                        .insert(0, GraphQLErrorPathSegment::String((*key).to_owned()));
                }
                value
            };
            output.push((*key, value));
        }
        ResponseValue::Object(output)
    }
}

/// How the value of a field without a selection set is checked.
#[derive(Clone, Copy)]
enum Leaf<'a> {
    Id,
    String,
    Int,
    Float,
    Boolean,
    Enum(&'a ahash::HashSet<String>),
    /// A custom scalar, or a type that isn't known.
    Any,
}

/// Fields that share a response key, with what projecting their values needs from the schema.
/// Reused for every object of a response, so that fields are only collected once per type.
pub(in crate::executor::executors) struct FieldGroup<'a, 'exec> {
    fields: Vec<&'a gql::Field>,
    declared_type: &'a str,
    shape: Option<&'a FieldNullability>,
    leaf: Option<Leaf<'a>>,
    is_object: bool,
    /// The paths under the response key whose values the response has as raw JSON.
    raw_paths: Option<&'a CustomScalarPaths>,
    /// The collected subfields by response key, for each object type seen so far.
    selected: Vec<SelectedFields<'a, 'exec>>,
}

type SelectedFields<'a, 'exec> = (&'exec str, Vec<(&'exec str, FieldGroup<'a, 'exec>)>);

impl<'a, 'exec> FieldGroup<'a, 'exec> {
    pub(in crate::executor::executors) fn new(
        fields: Vec<&'a gql::Field>,
        schema: &'a SchemaMetadata,
        field_type: Option<&'a FieldTypeInfo>,
        raw_paths: Option<&'a CustomScalarPaths>,
    ) -> Self {
        let declared_type = field_type.map_or("", |info| info.output_type_name.as_str());
        Self {
            shape: field_type.map(|info| &info.nullability),
            ..Self::of_type(fields, schema, declared_type, raw_paths)
        }
    }

    pub(super) fn of_type(
        fields: Vec<&'a gql::Field>,
        schema: &'a SchemaMetadata,
        declared_type: &'a str,
        raw_paths: Option<&'a CustomScalarPaths>,
    ) -> Self {
        let is_leaf = fields
            .iter()
            .all(|field| field.selection_set.items.is_empty());
        Self {
            fields,
            declared_type,
            shape: None,
            leaf: is_leaf.then(|| match declared_type {
                "ID" => Leaf::Id,
                "String" => Leaf::String,
                "Int" => Leaf::Int,
                "Float" => Leaf::Float,
                "Boolean" => Leaf::Boolean,
                _ => {
                    let values = schema.enum_values.get(declared_type);
                    values.map_or(Leaf::Any, Leaf::Enum)
                }
            }),
            is_object: schema.is_object_type(declared_type),
            raw_paths,
            selected: Vec::new(),
        }
    }

    fn is_raw(&self) -> bool {
        self.raw_paths.is_some_and(|paths| paths.terminal)
    }

    /// The value of a field that failed.
    pub(super) fn null<'x>(&self) -> ResponseValue<'x> {
        if self.is_raw() {
            ResponseValue::RawJson("null".into())
        } else {
            ResponseValue::Null
        }
    }

    fn selected(
        &mut self,
        projection: &mut Projection<'a, 'exec>,
        ty: &str,
    ) -> &mut SelectedFields<'a, 'exec> {
        let index = self.selected.iter().position(|(seen, _)| *seen == ty);
        let index = index.unwrap_or_else(|| {
            let schema = projection.schema;
            let types = schema.get_type_fields(ty);
            let selections = self.fields.iter().map(|field| &field.selection_set);
            let groups = projection
                .operation
                .fields(selections, schema, ty)
                .into_iter()
                .map(|(key, fields)| {
                    let field_type = types.and_then(|types| types.get(&fields[0].name));
                    let raw_paths = self.raw_paths.and_then(|paths| paths.child(key));
                    let group = FieldGroup::new(fields, schema, field_type, raw_paths);
                    (projection.name(key), group)
                })
                .collect();
            self.selected.push((projection.name(ty), groups));
            self.selected.len() - 1
        });
        &mut self.selected[index]
    }
}

fn raw_json<'v>(value: &impl serde::Serialize) -> ResponseValue<'v> {
    let json = sonic_rs::to_string(value).expect("JSON value serializes");
    ResponseValue::RawJson(json.into())
}

pub(super) fn output_id<'v>(value: At<'_, 'v>) -> Option<Cow<'v, str>> {
    match value.view() {
        View::String(_) => value.substring(|text| text),
        View::Number(number) if number.is_i64() || number.is_u64() => {
            Some(Cow::Owned(number.to_string()))
        }
        View::Number(number) => {
            // beyond this range a rounded float could identify a different entity
            const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
            let id = number.as_f64()?;
            (id.abs() <= MAX_SAFE_INTEGER && id.fract() == 0.0)
                .then(|| Cow::Owned((id as i64).to_string()))
        }
        _ => None,
    }
}

fn coerce<'v>(
    operation: &Operation<'v>,
    input_objects: &InputObjects,
    value: Json<'v>,
    ty: &gql::Type,
    depth: usize,
) -> Json<'v> {
    // cap recursion, cyclic SDL defaults never end otherwise
    if depth >= 128 {
        return value;
    }
    let coerce_child = |value, ty| coerce(operation, input_objects, value, ty, depth + 1);
    match (ty, value.at().view()) {
        (gql::Type::NonNullType(ty), _) => coerce_child(value, ty),
        (_, View::Null) => Json::Null,
        (gql::Type::ListType(ty), View::Array(_)) => Json::Array(
            value
                .into_items()
                .into_iter()
                .map(|value| coerce_child(value, ty))
                .collect(),
        ),
        (gql::Type::ListType(ty), _) => Json::Array(vec![coerce_child(value, ty)]),
        (gql::Type::NamedType(ty), View::Number(number)) if ty == "ID" => {
            Json::String(number.to_string().into())
        }
        (gql::Type::NamedType(ty), View::Object(_)) => {
            let Some(definitions) = input_objects.get(ty) else {
                return value;
            };
            let mut fields = value.into_fields();
            for definition in definitions {
                let name = &definition.name;
                let position = fields.iter().position(|(key, _)| key == name);
                if let Some(value) = position
                    .map(|position| fields.remove(position).1)
                    .or_else(|| operation.value(definition.default_value.as_ref()?))
                {
                    // json can repeat a key, but only its first value was validated
                    fields.retain(|(key, _)| key != name);
                    let value = coerce_child(value, &definition.value_type);
                    fields.push((name.clone().into(), value));
                }
            }
            Json::Object(fields)
        }
        _ => value,
    }
}

#[cfg(test)]
mod tests {
    use super::{super::connector_input_objects, *};
    use crate::{
        executor::introspection::schema::SchemaWithMetadata,
        query_planner::{
            connectors::{
                mapping::{
                    test_values::{input, to_test_value, variables},
                    Selection,
                },
                ConnectVersion,
            },
            consumer_schema::ConsumerSchema,
            utils::parsing::parse_schema,
        },
    };
    use graphql_tools::parser::parse_query;
    use serde_json::{json, Value};
    use std::sync::Arc;

    static NO_INTERFACE_OBJECTS: BTreeSet<String> = BTreeSet::new();

    fn projection<'a>(
        operation: &'a Operation<'a>,
        schema: &'a SchemaMetadata,
    ) -> Projection<'a, 'static> {
        Projection::new(
            operation,
            schema,
            &NO_INTERFACE_OBJECTS,
            Box::leak(Box::default()),
        )
    }

    /// Projects a value of a root field, without any custom scalar paths.
    fn project(
        operation: &Operation<'_>,
        value: At<'_, '_>,
        fields: &[&gql::Field],
        schema: &SchemaMetadata,
    ) -> (Value, Untyped) {
        let field_type = schema.type_fields["Query"].get(&fields[0].name);
        let mut projection = projection(operation, schema);
        let mut group = FieldGroup::new(fields.to_vec(), schema, field_type, None);
        let value = to_test_value(&projection.field(value, &mut group));
        (value, projection.untyped)
    }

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
            variables: HashMap::from([("hide", Json::Bool(true))]),
        };
        let (_, root, _) = operation.root().unwrap();
        let fields = operation.fields([root], &schema, "Query");
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].0, "result");
        assert_eq!(
            project(
                &operation,
                input(&json!({"child": {"name": "seed", "detail": "hidden"}})),
                &fields[0].1,
                &schema,
            )
            .0,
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
        let no_variables = variables([]);
        let mapped = selection.apply(
            input(&json!([
                {"kind": "book", "id": "1", "title": "Seed catalog"},
                {"kind": "note", "id": "2", "text": "Water today"}
            ])),
            &no_variables,
            &mut problems,
        );
        assert_eq!(problems, 0);
        let mapped = mapped.unwrap().unwrap();
        let (_, root, _) = operation.root().unwrap();
        let fields = operation.fields([root], &schema, "Query");
        assert_eq!(
            project(&operation, mapped.at(), &fields[0].1, &schema).0,
            json!([
                {"id": "1", "kind": "Book", "name": "Seed catalog"}, {"id": "2", "kind": "Note"}
            ])
        );
        assert_eq!(
            project(&operation, mapped.at(), &fields[1].1, &schema).0,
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
            variables: HashMap::new(),
        };
        let (_, root, _) = operation.root().unwrap();
        let fields = operation.fields([root], &schema, "Query");
        let (value, untyped) = project(
            &operation,
            input(&json!({"entries": [
                {"id": "1", "__typename": "Book"},
                {"id": "2"},
                {"id": "3", "__typename": "Entry"}
            ]})),
            &fields[0].1,
            &schema,
        );
        assert_eq!(
            value,
            json!({"entries": [{"id": "1", "__typename": "Book"}, null, null]})
        );
        let untyped = untyped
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
            variables: HashMap::new(),
        };
        let (_, root, _) = operation.root().unwrap();
        let root = gql::Field {
            position: Default::default(),
            alias: None,
            name: "query".into(),
            arguments: Vec::new(),
            directives: Vec::new(),
            selection_set: root.clone(),
        };
        for (value, expected) in [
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
            let projected = projection(&operation, &schema).object(
                input(&value).as_fields().unwrap(),
                &mut FieldGroup::of_type(vec![&root], &schema, "Query", None),
                None,
            );
            assert_eq!(to_test_value(&projected), expected);
        }
    }

    #[test]
    fn coerces_input_object_defaults_recursively_but_preserves_explicit_null() {
        let operation = Operation {
            document: &parse_query::<String>("{ search(filter: { name: null }) }")
                .unwrap()
                .into_static(),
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
            to_test_value(&coerce(
                &operation,
                &connector_input_objects(&schema),
                value,
                &gql::Type::NamedType("Filter".into()),
                0
            )),
            json!({
                "items": [{"id": "6", "tags": ["initial"]}], "name": null,
            })
        );
    }

    #[test]
    fn repeated_input_keys_keep_only_the_validated_value() {
        let document = parse_query::<String>("{ a }").unwrap().into_static();
        let operation = Operation {
            document: &document,
            variables: HashMap::new(),
        };
        let schema = parse_schema("type Query { a: Int } input Item { id: ID!, name: String }");
        let value = sonic_rs::from_str(r#"{"id": 1, "name": "a", "id": false, "id": 2}"#).unwrap();
        let coerced = coerce(
            &operation,
            &connector_input_objects(&schema),
            Json::Doc(&value),
            &gql::Type::NamedType("Item".into()),
            0,
        );
        assert_eq!(
            sonic_rs::to_string(&coerced).unwrap(),
            r#"{"id":"1","name":"a"}"#
        );
    }

    #[test]
    fn keeps_custom_scalars_raw() {
        let schema = ConsumerSchema::from(Arc::new(parse_schema(
            r#"
            type Query { rows: [Row] }
            type Row { id: ID, payload: JSON, payloads: [JSON] }
            scalar JSON
            "#,
        )))
        .schema_metadata();
        let document = parse_query::<String>("{ rows { id payload many: payloads } }")
            .unwrap()
            .into_static();
        let operation = Operation {
            document: &document,
            variables: HashMap::new(),
        };
        let mut paths = CustomScalarPaths::default();
        paths.insert_path(["payload"]);
        paths.insert_path(["many"]);
        let (_, root, _) = operation.root().unwrap();
        let fields = operation.fields([root], &schema, "Query").remove(0).1;
        let field_type = schema.type_fields["Query"].get("rows");
        let mut group = FieldGroup::new(fields, &schema, field_type, Some(&paths));
        let mut projection = projection(&operation, &schema);
        let rows = input(&json!([
            {"id": "a", "payload": {"b\tb": 1, "a": 1.0}, "payloads": [{"z": 1, "a": 2}, null]},
            {"id": 7, "payload": [true, null, 2.5], "payloads": "not a list"},
            {}
        ]));
        let ResponseValue::Array(rows) = projection.field(rows, &mut group) else {
            unreachable!()
        };
        // the keys within custom scalars come from the data, so they aren't kept
        let mut names: Vec<_> = projection.names.iter().copied().collect();
        names.sort_unstable();
        assert_eq!(names, ["Row", "id", "many", "payload"]);
        let rows: Vec<_> = rows
            .iter()
            .map(|row| {
                let ResponseValue::Object(fields) = row else {
                    unreachable!()
                };
                let [("id", id), ("payload", ResponseValue::RawJson(payload)), ("many", ResponseValue::RawJson(many))] =
                    fields.as_slice()
                else {
                    panic!("{fields:?}")
                };
                (id, payload.as_ref(), many.as_ref())
            })
            .collect();
        assert!(matches!(
            rows.as_slice(),
            [
                (
                    ResponseValue::String(a),
                    r#"{"b\tb":1,"a":1.0}"#,
                    r#"[{"z":1,"a":2},null]"#
                ),
                (ResponseValue::String(id), "[true,null,2.5]", "null"),
                (ResponseValue::Null, "null", "null"),
            ] if a == "a" && id == "7"
        ));
    }
}
