use std::{borrow::Cow, collections::HashMap};

use futures::future::join_all;
use graphql_tools::static_graphql::query as gql;
use indexmap::IndexSet;
use serde_json::{Map, Value};

use super::{
    operation::{output_id, Operation, Untyped},
    ConnectorExecutor, ConnectorFailure, GraphQLErrorPath, Invocation,
};
use crate::{
    executor::{
        executors::error::SubgraphExecutorError, introspection::schema::SchemaMetadata,
        response::graphql_error::GraphQLError,
    },
    query_planner::connectors::mapping::Variables,
    telemetry::logging::targets,
};

struct Slot<'a> {
    typename: &'a str,
    object: Map<String, Value>,
    calls: Vec<(Option<usize>, usize)>,
}

struct FieldCall<'a> {
    key: &'a str,
    fields: Vec<&'a gql::Field>,
    args: usize,
}

impl ConnectorExecutor {
    pub(super) async fn entities<'a>(
        &self,
        operation: &'a Operation<'_>,
        groups: Vec<(&'a str, Vec<&'a gql::Field>)>,
        base_vars: &Variables<'_>,
        invocation: &Invocation<'_>,
    ) -> Result<(Map<String, Value>, Vec<GraphQLError>), SubgraphExecutorError> {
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
        let mut calls = IndexSet::new();
        let mut field_args = IndexSet::new();
        let mut field_calls = Vec::new();
        let mut aliases = Vec::new();
        for (alias, group) in groups {
            let Some(Value::Array(representations)) = group[0]
                .arguments
                .iter()
                .find(|(name, _)| name == "representations")
                .and_then(|(_, value)| match value {
                    gql::Value::Variable(name) => operation.variable(name),
                    _ => None,
                })
            else {
                return Err(SubgraphExecutorError::ConnectorInvalidOperation(
                    "the entity fetch has no representations",
                ));
            };
            let mut slots = Vec::with_capacity(representations.len());
            let mut fields_by_type = HashMap::new();
            for representation in representations {
                let Some(typename) = representation.get("__typename").and_then(Value::as_str)
                else {
                    slots.push(None);
                    continue;
                };
                let representation =
                    normalize_representation_ids(representation, typename, &self.schema);
                let mut slot = Slot {
                    typename,
                    object: Map::new(),
                    calls: Vec::new(),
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
                                    let (args, _) = field_args.insert_full(args);
                                    field_calls.push(FieldCall { key, fields, args });
                                } else if fields[0].name == "__typename" {
                                    typename_keys.push(key);
                                }
                            }
                            (start..field_calls.len(), typename_keys)
                        });
                    for selection in selected.clone() {
                        let (call, _) = calls.insert_full((
                            representation.clone(),
                            Some(field_calls[selection].args),
                        ));
                        slot.calls.push((Some(selection), call));
                    }
                    for &key in typename_keys.iter() {
                        slot.object.insert(key.to_owned(), Value::from(typename));
                    }
                } else {
                    let (call, _) = calls.insert_full((representation, None));
                    slot.calls.push((None, call));
                }
                slots.push(Some(slot));
            }
            aliases.push((alias, group, slots));
        }
        let mut errors = Vec::new();
        let null = Value::Null;
        let entity_responses;
        let batch_responses;
        let results: Vec<_> = if self.batch_key.is_empty() {
            entity_responses = join_all(calls.into_iter().map(|(representation, args)| {
                let mut vars = base_vars.clone();
                if uses_args {
                    vars.insert("args".into(), representation.into_owned());
                } else {
                    vars.insert("this".into(), representation.into_owned());
                    vars.insert(
                        "args".into(),
                        args.map_or(Value::Null, |args| field_args[args].clone()),
                    );
                }
                self.invoke(invocation, vars)
            }))
            .await;
            entity_responses
                .iter()
                .map(|result| result.as_ref().map_err(Box::as_ref))
                .collect()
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
            batch_responses = join_all(chunks.clone().map(|chunk| async move {
                let mut vars = base_vars.clone();
                vars.insert(
                    "batch".into(),
                    Value::Array(chunk.iter().map(|item| item.as_ref().clone()).collect()),
                );
                match self.invoke(invocation, vars).await? {
                    Value::Array(items) => Ok(items),
                    _ => {
                        tracing::debug!(target: targets::EXECUTOR, subgraph = %self.subgraph, connector_source = self.source.as_ref().map(|source| source.name.as_str()), coordinate = %self.coordinate, failure = ?ConnectorFailure::Response, reason = "batch_not_a_list", "connector request failed");
                        invocation.count_failure(ConnectorFailure::Response, None);
                        Err(Box::new(self.failure(
                            ConnectorFailure::Response,
                            None,
                            &mut 0,
                        )))
                    }
                }
            }))
            .await;
            let mut results = Vec::with_capacity(representations.len());
            let mut missing_count = 0;
            for (chunk, response) in chunks.zip(&batch_responses) {
                let items = match response {
                    Ok(items) => items,
                    Err(error) => {
                        results.resize(results.len() + chunk.len(), Err(error.as_ref()));
                        continue;
                    }
                };
                let by_key: HashMap<_, _> = items
                    .iter()
                    .filter_map(|item| Some((batch_key(item, &self.batch_key)?, item)))
                    .collect();
                results.extend(chunk.iter().map(|representation| {
                    let mapped = batch_key(representation, &self.batch_key)
                        .and_then(|key| by_key.get(&key).copied());
                    missing_count += usize::from(mapped.is_none());
                    Ok(mapped.unwrap_or(&null))
                }));
            }
            if missing_count > 0 {
                tracing::debug!(target: targets::EXECUTOR, subgraph = %self.subgraph, connector_source = self.source.as_ref().map(|source| source.name.as_str()), coordinate = %self.coordinate, missing_count, "connector batch response is missing items");
            }
            results
        };
        let mut data = Map::new();
        for (alias, group, slots) in aliases {
            let mut entities = Vec::with_capacity(slots.len());
            for (index, slot) in slots.into_iter().enumerate() {
                let Some(mut slot) = slot else {
                    entities.push(Value::Null);
                    continue;
                };
                let mut entity = Value::Null;
                for (selection, call) in slot.calls {
                    let field = selection.map(|selection| &field_calls[selection]);
                    let mapped = match results[call] {
                        Ok(mapped) => mapped,
                        Err(error) => {
                            let mut error = error.clone();
                            let mut path =
                                GraphQLErrorPath::with_capacity(2 + usize::from(field.is_some()));
                            path.push_field(alias);
                            path.push_index(index);
                            if let Some(field) = field {
                                path.push_field(field.key);
                                slot.object.insert(field.key.to_owned(), Value::Null);
                            }
                            error.path = Some(path);
                            errors.push(error);
                            continue;
                        }
                    };
                    let mut untyped = Untyped::new(&self.interface_objects);
                    if let Some(field) = field {
                        slot.object.insert(
                            field.key.to_owned(),
                            operation.project(
                                mapped,
                                &field.fields,
                                &self.schema,
                                field_type,
                                &mut untyped,
                            ),
                        );
                    } else if let Some(mapped) = mapped.as_object() {
                        entity = operation.project_object(
                            mapped,
                            group.iter().map(|field| &field.selection_set),
                            &self.schema,
                            entity_type,
                            Some(slot.typename),
                            &mut untyped,
                        );
                    }
                    if !untyped.found.is_empty() {
                        let mut path = GraphQLErrorPath::with_capacity(3);
                        path.push_field(alias);
                        path.push_index(index);
                        if let Some(field) = field {
                            path.push_field(field.key);
                        }
                        self.push_untyped_errors(&mut errors, &path, untyped, invocation);
                    }
                }
                entities.push(if entity_field.is_some() {
                    Value::Object(slot.object)
                } else {
                    entity
                });
            }
            data.insert(alias.to_owned(), Value::Array(entities));
        }
        Ok((data, errors))
    }
}

fn batch_key<'a>(value: &'a Value, paths: &[(Vec<String>, bool)]) -> Option<Vec<Cow<'a, Value>>> {
    paths
        .iter()
        .map(|(path, is_id)| {
            let value = path
                .iter()
                .try_fold(value, |value, field| value.get(field))?;
            if *is_id && value.is_number() {
                output_id(value)
            } else {
                Some(Cow::Borrowed(value))
            }
        })
        .collect()
}

fn normalize_representation_ids<'a>(
    value: &'a Value,
    ty: &str,
    schema: &SchemaMetadata,
) -> Cow<'a, Value> {
    let mut normalized = Cow::Borrowed(value);
    match value {
        Value::Array(items) if ty == "ID" || schema.get_type_fields(ty).is_some() => {
            for (i, item) in items.iter().enumerate() {
                if let Cow::Owned(item) = normalize_representation_ids(item, ty, schema) {
                    normalized.to_mut()[i] = item;
                }
            }
        }
        _ if ty == "ID" => return output_id(value).unwrap_or(normalized),
        Value::Object(object) => {
            if let Some(fields) = schema.get_type_fields(ty) {
                for (name, child) in object {
                    if let Some(field) = fields.get(name) {
                        if let Cow::Owned(child) =
                            normalize_representation_ids(child, &field.output_type_name, schema)
                        {
                            normalized.to_mut()[name.as_str()] = child;
                        }
                    }
                }
            }
        }
        _ => {}
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        executor::introspection::schema::SchemaWithMetadata,
        query_planner::{consumer_schema::ConsumerSchema, utils::parsing::parse_schema},
    };
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn matches_integral_float_batch_ids_to_strings() {
        let key = [(vec!["code".into()], true)];
        assert_eq!(
            batch_key(&json!({"code": 42.0}), &key).unwrap(),
            batch_key(&json!({"code": "42"}), &key).unwrap()
        );
        assert!(batch_key(&json!({"code": 42.5}), &key).is_none());
        assert!(batch_key(&json!({"code": 9_007_199_254_740_992.0}), &key).is_none());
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
        let string = normalize_representation_ids(&canonical, "Parcel", &schema);
        assert!(matches!(string, Cow::Borrowed(_)));
        let unique = IndexSet::from([
            normalize_representation_ids(&numeric, "Parcel", &schema),
            string,
        ]);
        assert_eq!(unique.len(), 1);
        assert_eq!(unique[0].as_ref(), &canonical);
    }
}
