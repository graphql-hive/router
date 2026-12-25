use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures::future::join_all;
use graphql_tools::static_graphql::query as gql;
use indexmap::IndexSet;

use super::{
    operation::{output_id, FieldGroup, Operation, Untyped},
    ConnectorExecutor, ConnectorFailure, GraphQLErrorPath, Invocation,
};
use crate::{
    executor::{
        executors::error::SubgraphExecutorError,
        introspection::schema::SchemaMetadata,
        response::{graphql_error::GraphQLError, value::Value as ResponseValue},
    },
    query_planner::{
        connectors::mapping::{At, Documents, Json, Val, Variables, View},
        planner::plan_nodes::CustomScalarPaths,
    },
    telemetry::logging::targets,
};

type ResponseFields<'v> = Vec<(&'v str, ResponseValue<'v>)>;

struct Slot<'exec> {
    object: ResponseFields<'exec>,
    calls: Vec<(Option<usize>, usize)>,
}

struct FieldCall<'exec> {
    key: &'exec str,
    args: usize,
}

/// Where the result of a call goes: a field, or the whole entity.
struct Target<'a> {
    typename: &'a str,
    alias: usize,
    field: Option<usize>,
}

/// The values of a call's targets, in the same order.
type Projected<'exec> = std::vec::IntoIter<(ResponseValue<'exec>, Untyped)>;

impl ConnectorExecutor {
    pub(super) async fn entities<'v, 'exec>(
        &self,
        operation: &Operation<'v>,
        groups: Vec<(&'v str, Vec<&'v gql::Field>)>,
        base_vars: &Variables<'_, 'v>,
        invocation: &Invocation<'v, 'exec>,
        raw_paths: Option<&'v CustomScalarPaths>,
    ) -> Result<(ResponseFields<'exec>, Vec<GraphQLError>), SubgraphExecutorError> {
        let connector = &self.connector;
        let parent = &connector.position.type_name;
        let field_name = connector.position.field_name.as_deref();
        let field_type = field_name.and_then(|name| self.schema.get_type_fields(parent)?.get(name));
        let uses_args = connector.entity && field_name.is_some();
        let entity_type = if uses_args {
            field_type.map_or("", |field| field.output_type_name.as_str())
        } else {
            parent
        };
        let entity_field = field_name.filter(|_| !uses_args);
        let mut projection = self.projection(operation, invocation.operation);
        let mut calls = IndexSet::new();
        let mut targets: Vec<Vec<Target>> = Vec::new();
        let mut field_args = IndexSet::new();
        let mut field_calls = Vec::new();
        let mut field_groups = Vec::new();
        let mut entity_groups = Vec::new();
        let mut aliases = Vec::new();
        for (alias, group) in groups {
            let raw_paths = raw_paths.and_then(|paths| paths.child(alias));
            let Some(representations) = group[0]
                .arguments
                .iter()
                .find(|(name, _)| name == "representations")
                .and_then(|(_, value)| match value {
                    gql::Value::Variable(name) => operation.variable(name)?.at().as_items(),
                    _ => None,
                })
            else {
                return Err(SubgraphExecutorError::ConnectorInvalidOperation(
                    "the entity fetch has no representations",
                ));
            };
            let mut slots = Vec::with_capacity(representations.len());
            let mut fields_by_type = HashMap::new();
            for representation in representations.iter() {
                let Some(typename) = representation
                    .as_fields()
                    .and_then(|fields| fields.get("__typename")?.as_str())
                else {
                    slots.push(None);
                    continue;
                };
                let representation =
                    normalize_representation_ids(representation, typename, &self.schema)
                        .map_or(representation.into(), Val::from);
                let mut slot = Slot {
                    object: Vec::new(),
                    calls: Vec::new(),
                };
                let mut add_call = |field: Option<usize>, args| {
                    let (call, new) = calls.insert_full((representation.clone(), args));
                    if new {
                        targets.push(Vec::new());
                    }
                    targets[call].push(Target {
                        typename,
                        alias: aliases.len(),
                        field,
                    });
                    slot.calls.push((field, call));
                };
                if let Some(entity_field) = entity_field {
                    let (selected, typename_keys) =
                        fields_by_type.entry(typename).or_insert_with(|| {
                            let start = field_calls.len();
                            let mut typename_keys = Vec::new();
                            let selections = group.iter().map(|field| &field.selection_set);
                            for (key, fields) in
                                operation.fields(selections, &self.schema, typename)
                            {
                                if fields[0].name == entity_field {
                                    let args = operation.arguments(
                                        fields[0],
                                        &self.arguments,
                                        &self.input_objects,
                                    );
                                    let (args, _) = field_args.insert_full(Val::from(args));
                                    let raw_paths = raw_paths.and_then(|paths| paths.child(key));
                                    field_groups.push(FieldGroup::new(
                                        fields,
                                        &self.schema,
                                        field_type,
                                        raw_paths,
                                    ));
                                    let key = projection.name(key);
                                    field_calls.push(FieldCall { key, args });
                                } else if fields[0].name == "__typename" {
                                    typename_keys.push(projection.name(key));
                                }
                            }
                            (start..field_calls.len(), typename_keys)
                        });
                    for selection in selected.clone() {
                        add_call(Some(selection), Some(field_calls[selection].args));
                    }
                    for &key in typename_keys.iter() {
                        let typename = ResponseValue::String(typename.to_owned().into());
                        slot.object.push((key, typename));
                    }
                } else {
                    add_call(None, None);
                }
                slots.push(Some(slot));
            }
            entity_groups.push(FieldGroup::of_type(
                group,
                &self.schema,
                entity_type,
                raw_paths,
            ));
            aliases.push((projection.name(alias), slots));
        }
        // Values are projected as soon as their call is done, so that its response can be freed
        // while other calls are still running.
        let projector = Mutex::new((projection, field_groups, entity_groups));
        let project = |call: usize, mapped: At<'_, '_>| -> Projected<'exec> {
            let mut projector = projector.lock().expect("projection doesn't panic");
            let (projection, field_groups, entity_groups) = &mut *projector;
            let values: Vec<_> = targets[call]
                .iter()
                .map(|target| {
                    let value = if let Some(field) = target.field {
                        projection.field(mapped, &mut field_groups[field])
                    } else if let Some(fields) = mapped.as_fields() {
                        let group = &mut entity_groups[target.alias];
                        projection.object(fields, group, Some(target.typename))
                    } else {
                        ResponseValue::Null
                    };
                    (value, std::mem::take(&mut projection.untyped))
                })
                .collect();
            values.into_iter()
        };
        let mut results: Vec<Result<Projected, Arc<GraphQLError>>> = if self.batch_key.is_empty() {
            let (project, field_args) = (&project, &field_args);
            join_all(
                calls
                    .iter()
                    .enumerate()
                    .map(|(call, (representation, args))| async move {
                        let documents = Documents::new();
                        let mut vars = base_vars.overlay(&documents);
                        if uses_args {
                            vars.insert("args", representation.at());
                        } else {
                            vars.insert("this", representation.at());
                            vars.insert(
                                "args",
                                args.map_or(At::Built(&Json::Null), |args| field_args[args].at()),
                            );
                        }
                        let mapped = self.invoke(invocation, vars).await?;
                        Ok(project(call, mapped.at()))
                    }),
            )
            .await
        } else {
            let representations: Vec<_> = calls
                .into_iter()
                .map(|(representation, _)| representation)
                .collect();
            let max_size = connector
                .batch
                .as_ref()
                .and_then(|batch| batch.max_size)
                .map_or(usize::MAX, |size| size as usize);
            let chunks = representations.chunks(max_size);
            let project = &project;
            let responses = join_all(chunks.clone().enumerate().map(|(index, chunk)| async move {
                let documents = Documents::new();
                let mut vars = base_vars.overlay(&documents);
                vars.insert(
                    "batch",
                    Json::Array(chunk.iter().map(|item| item.at().to_json()).collect()),
                );
                let mapped = self.invoke(invocation, vars).await?;
                let Some(items) = mapped.at().as_items() else {
                    tracing::debug!(target: targets::EXECUTOR, subgraph = %self.subgraph, connector_source = self.source.as_ref().map(|source| source.name.as_str()), coordinate = %self.coordinate, failure = ?ConnectorFailure::Response, reason = "batch_not_a_list", "connector request failed");
                    invocation.count_failure(ConnectorFailure::Response, None);
                    return Err(Box::new(self.failure(
                        ConnectorFailure::Response,
                        None,
                        &mut 0,
                    )));
                };
                let by_key: HashMap<_, _> = items
                    .iter()
                    .filter_map(|item| Some((batch_key(item, &self.batch_key)?, item)))
                    .collect();
                let mut missing_count = 0;
                let values: Vec<_> = chunk
                    .iter()
                    .enumerate()
                    .map(|(offset, representation)| {
                        let mapped = batch_key(representation.at(), &self.batch_key)
                            .and_then(|key| by_key.get(&key).copied());
                        missing_count += usize::from(mapped.is_none());
                        let call = index * max_size + offset;
                        project(call, mapped.unwrap_or(At::Built(&Json::Null)))
                    })
                    .collect();
                Ok((values, missing_count))
            }))
            .await;
            let mut results = Vec::with_capacity(representations.len());
            let mut missing_count = 0;
            for (chunk, response) in chunks.zip(responses) {
                match response {
                    Ok((values, missing)) => {
                        results.extend(values.into_iter().map(Ok));
                        missing_count += missing;
                    }
                    Err(error) => {
                        let error = Arc::from(error);
                        results.resize_with(results.len() + chunk.len(), || Err(Arc::clone(&error)))
                    }
                }
            }
            if missing_count > 0 {
                tracing::debug!(target: targets::EXECUTOR, subgraph = %self.subgraph, connector_source = self.source.as_ref().map(|source| source.name.as_str()), coordinate = %self.coordinate, missing_count, "connector batch response is missing items");
            }
            results
        };
        let (_, field_groups, _) = projector.into_inner().expect("projection doesn't panic");
        let mut errors = Vec::new();
        let mut data = Vec::new();
        for (alias, slots) in aliases {
            let mut entities = Vec::with_capacity(slots.len());
            for (index, slot) in slots.into_iter().enumerate() {
                let Some(mut slot) = slot else {
                    entities.push(ResponseValue::Null);
                    continue;
                };
                let mut entity = ResponseValue::Null;
                for (field, call) in slot.calls {
                    let key = field.map(|field| field_calls[field].key);
                    let path = || {
                        let mut path = GraphQLErrorPath::with_capacity(3);
                        path.push_field(alias);
                        path.push_index(index);
                        if let Some(key) = key {
                            path.push_field(key);
                        }
                        path
                    };
                    let value = match &mut results[call] {
                        Ok(values) => {
                            let (value, untyped) = values.next().expect("a value per target");
                            if !untyped.is_empty() {
                                self.push_untyped_errors(&mut errors, &path(), untyped, invocation);
                            }
                            value
                        }
                        Err(error) => {
                            let mut error = GraphQLError::clone(error);
                            error.path = Some(path());
                            errors.push(error);
                            field.map_or(ResponseValue::Null, |field| field_groups[field].null())
                        }
                    };
                    match key {
                        Some(key) => slot.object.push((key, value)),
                        None => entity = value,
                    }
                }
                entities.push(if entity_field.is_some() {
                    ResponseValue::Object(slot.object)
                } else {
                    entity
                });
            }
            data.push((alias, ResponseValue::Array(entities)));
        }
        Ok((data, errors))
    }
}

fn batch_key<'a, 'v>(value: At<'a, 'v>, paths: &[(Vec<String>, bool)]) -> Option<Vec<Val<'a, 'v>>> {
    paths
        .iter()
        .map(|(path, is_id)| {
            let value = path
                .iter()
                .try_fold(value, |value, field| value.as_fields()?.get(field))?;
            Some(if *is_id && matches!(value.view(), View::Number(_)) {
                Val::Owned(Json::String(output_id(value)?))
            } else {
                value.into()
            })
        })
        .collect()
}

/// Turns numeric IDs into strings. Returns `None` if there aren't any.
fn normalize_representation_ids<'v>(
    value: At<'_, 'v>,
    ty: &str,
    schema: &SchemaMetadata,
) -> Option<Json<'v>> {
    match value.view() {
        View::Array(items) if ty == "ID" || schema.get_type_fields(ty).is_some() => {
            let mut normalized = None;
            for (index, item) in items.iter().enumerate() {
                if let Some(item) = normalize_representation_ids(item, ty, schema) {
                    normalized.get_or_insert_with(|| value.to_json().into_items())[index] = item;
                }
            }
            normalized.map(Json::Array)
        }
        View::Number(_) if ty == "ID" => output_id(value).map(Json::String),
        View::Object(object) if ty != "ID" => {
            let fields = schema.get_type_fields(ty)?;
            let mut normalized = None;
            for (index, (name, child)) in object.iter().enumerate() {
                if let Some(child) = fields.get(name).and_then(|field| {
                    normalize_representation_ids(child, &field.output_type_name, schema)
                }) {
                    normalized.get_or_insert_with(|| value.to_json().into_fields())[index].1 =
                        child;
                }
            }
            normalized.map(Json::Object)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        executor::introspection::schema::SchemaWithMetadata,
        query_planner::{
            connectors::mapping::test_values::{input, to_test_value},
            consumer_schema::ConsumerSchema,
            utils::parsing::parse_schema,
        },
    };
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn matches_integral_float_batch_ids_to_strings() {
        let key = [(vec!["code".into()], true)];
        assert!(
            batch_key(input(&json!({"code": 42.0})), &key).unwrap()
                == batch_key(input(&json!({"code": "42"})), &key).unwrap()
        );
        assert!(batch_key(input(&json!({"code": 42.5})), &key).is_none());
        assert!(batch_key(input(&json!({"code": 9_007_199_254_740_992.0})), &key).is_none());
    }

    #[test]
    fn normalizes_representation_ids_before_deduplication() {
        let schema = ConsumerSchema::from(Arc::new(parse_schema(
            r#"
            type Query { parcel: Parcel }
            type Parcel { code: ID!, depot: Depot!, payload: JSON }
            type Depot { region: ID, count: Int, zones: [ID] }
            scalar JSON
            "#,
        )))
        .schema_metadata();
        let numeric = json!({
            "__typename": "Parcel", "code": 1,
            "depot": {"region": -2, "count": 3, "zones": [4.0, "5"]}, "payload": {"id": 6}
        });
        let canonical = json!({
            "__typename": "Parcel", "code": "1",
            "depot": {"region": "-2", "count": 3, "zones": ["4", "5"]}, "payload": {"id": 6}
        });
        // nothing to change, so nothing is copied
        assert!(normalize_representation_ids(input(&canonical), "Parcel", &schema).is_none());
        let normalized = normalize_representation_ids(input(&numeric), "Parcel", &schema).unwrap();
        let unique = IndexSet::from([Val::from(normalized.clone()), input(&canonical).into()]);
        assert_eq!(unique.len(), 1);
        assert_eq!(to_test_value(&normalized), canonical);
    }
}
