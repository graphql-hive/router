use std::{collections::HashMap, time::Duration};

use futures::future::join_all;
use graphql_tools::static_graphql::query as gql;
use http::HeaderMap;
use indexmap::IndexSet;
use serde_json::{Map, Value};

use super::{
    connector_error, operation::Operation, response, ConnectorExecutor, ConnectorFailure,
    GraphQLErrorPath,
};
use crate::{
    executor::{executors::error::SubgraphExecutorError, response::graphql_error::GraphQLError},
    query_planner::connectors::mapping::Variables,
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
        operation: &'a Operation,
        groups: Vec<(&'a str, Vec<&'a gql::Field>)>,
        incoming: &HeaderMap,
        base_vars: &Variables,
        timeout: Option<Duration>,
    ) -> Result<(Map<String, Value>, Vec<GraphQLError>), SubgraphExecutorError> {
        let connector = &self.connector;
        let parent = &connector.position.type_name;
        let field_name = connector.position.field_name.as_deref();
        let field_type = field_name
            .and_then(|name| self.schema.get_type_fields(parent)?.get(name))
            .map_or("", |field| field.output_type_name.as_str());
        let entity_type = if connector.entity { field_type } else { parent };
        let entity_field = field_name.filter(|_| !connector.entity);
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
                return Err(connector_error("Missing connector entity representations"));
            };
            let mut slots = Vec::with_capacity(representations.len());
            let mut fields_by_type = HashMap::new();
            for representation in representations {
                let Some(typename) = representation.get("__typename").and_then(Value::as_str)
                else {
                    slots.push(None);
                    continue;
                };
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
                                    let (args, _) = field_args.insert_full((key, args));
                                    field_calls.push(FieldCall { key, fields, args });
                                } else if fields[0].name == "__typename" {
                                    typename_keys.push(key);
                                }
                            }
                            (start..field_calls.len(), typename_keys)
                        });
                    for selection in selected.clone() {
                        let (call, _) =
                            calls.insert_full((representation, Some(field_calls[selection].args)));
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
                if connector.entity {
                    vars.insert("args".into(), representation.clone());
                } else {
                    vars.insert("this".into(), representation.clone());
                    vars.insert(
                        "args".into(),
                        args.map_or(Value::Null, |args| field_args[args].1.clone()),
                    );
                }
                self.invoke(incoming, vars, timeout)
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
                    Value::Array(chunk.iter().copied().cloned().collect()),
                );
                match self.invoke(incoming, vars, timeout).await? {
                    Value::Array(items) => Ok(items),
                    _ => {
                        self.log_failure(
                            ConnectorFailure::Response,
                            &"batch selection did not return an array",
                        );
                        Err(Box::new(response::failure(
                            self,
                            ConnectorFailure::Response,
                            None,
                        )))
                    }
                }
            }))
            .await
            .into_iter()
            .map(|result| match result {
                Ok(items) => Some(items),
                Err(error) => {
                    errors.push(*error);
                    None
                }
            })
            .collect::<Vec<_>>();
            let mut results = Vec::with_capacity(representations.len());
            for (chunk, response) in chunks.zip(&batch_responses) {
                let Some(items) = response else {
                    results.resize(results.len() + chunk.len(), Ok(&null));
                    continue;
                };
                let by_key: HashMap<_, _> = items
                    .iter()
                    .filter_map(|item| Some((batch_key(item, &self.batch_key)?, item)))
                    .collect();
                results.extend(chunk.iter().map(|representation| {
                    let mapped = batch_key(representation, &self.batch_key)
                        .and_then(|key| by_key.get(&key).copied())
                        .unwrap_or(&null);
                    Ok(mapped)
                }));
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
                    if let Some(field) = field {
                        slot.object.insert(
                            field.key.to_owned(),
                            operation.project(mapped, &field.fields, &self.schema, field_type),
                        );
                    } else if let Some(mapped) = mapped.as_object() {
                        entity = operation.project_object(
                            mapped,
                            group.iter().map(|field| &field.selection_set),
                            &self.schema,
                            entity_type,
                            Some(slot.typename),
                        );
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

fn batch_key<'a>(value: &'a Value, paths: &[Vec<String>]) -> Option<Vec<&'a Value>> {
    paths
        .iter()
        .map(|path| path.iter().try_fold(value, |value, field| value.get(field)))
        .collect()
}
