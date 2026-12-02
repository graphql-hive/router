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
    typename: String,
    object: Map<String, Value>,
    calls: Vec<(Option<&'a str>, Vec<&'a gql::Field>, usize)>,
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
        let mut aliases = Vec::new();
        for (alias, group) in groups {
            let Some(Value::Array(representations)) = group[0]
                .arguments
                .iter()
                .find(|(name, _)| name == "representations")
                .and_then(|(_, value)| operation.value(value))
            else {
                return Err(connector_error("Missing connector entity representations"));
            };
            let mut slots = Vec::with_capacity(representations.len());
            for representation in representations {
                let Some(typename) = representation.get("__typename").and_then(Value::as_str)
                else {
                    slots.push(None);
                    continue;
                };
                let mut slot = Slot {
                    typename: typename.to_owned(),
                    object: Map::new(),
                    calls: Vec::new(),
                };
                let mut schedule = |alias, fields, args| {
                    let (index, _) = calls.insert_full((representation.clone(), alias, args));
                    slot.calls.push((alias, fields, index));
                };
                if let Some(entity_field) = entity_field {
                    let selections = group.iter().map(|field| &field.selection_set);
                    for (key, fields) in operation.fields(selections, &self.schema, typename) {
                        if fields[0].name == entity_field {
                            let args = operation.arguments(
                                fields[0],
                                &self.arguments,
                                &self.input_objects,
                            );
                            schedule(Some(key), fields, args);
                        } else if fields[0].name == "__typename" {
                            slot.object.insert(key.to_owned(), Value::from(typename));
                        }
                    }
                } else {
                    schedule(None, Vec::new(), Value::Null);
                }
                slots.push(Some(slot));
            }
            aliases.push((alias, group, slots));
        }
        let mut errors = Vec::new();
        let results = if self.batch_key.is_empty() {
            join_all(calls.into_iter().map(|(representation, _, args)| {
                let mut vars = base_vars.clone();
                if connector.entity {
                    vars.insert("args".into(), representation);
                } else {
                    vars.insert("this".into(), representation);
                    vars.insert("args".into(), args);
                }
                self.invoke(incoming, vars, timeout)
            }))
            .await
        } else {
            let representations: Vec<_> = calls
                .into_iter()
                .map(|(representation, _, _)| representation)
                .collect();
            let max_size = connector
                .batch
                .as_ref()
                .and_then(|batch| batch.max_size)
                .map_or(usize::MAX, |size| size as usize);
            let chunks = representations.chunks(max_size);
            let responses = join_all(chunks.clone().map(|chunk| async move {
                let mut vars = base_vars.clone();
                vars.insert("batch".into(), Value::Array(chunk.to_vec()));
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
            .await;
            let mut results = Vec::with_capacity(representations.len());
            for (chunk, response) in chunks.zip(responses) {
                let items = match response {
                    Ok(items) => items,
                    Err(error) => {
                        errors.push(*error);
                        results.resize(results.len() + chunk.len(), Ok(Value::Null));
                        continue;
                    }
                };
                let by_key: HashMap<_, _> = items
                    .iter()
                    .filter_map(|item| Some((batch_key(item, &self.batch_key)?, item)))
                    .collect();
                results.extend(chunk.iter().map(|representation| {
                    let mapped = batch_key(representation, &self.batch_key)
                        .and_then(|key| by_key.get(&key).copied())
                        .cloned()
                        .unwrap_or(Value::Null);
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
                for (key, fields, call) in slot.calls {
                    let mapped = match &results[call] {
                        Ok(mapped) => mapped,
                        Err(error) => {
                            let mut error = (**error).clone();
                            let mut path =
                                GraphQLErrorPath::with_capacity(2 + usize::from(key.is_some()));
                            path.push_field(alias);
                            path.push_index(index);
                            if let Some(key) = key {
                                path.push_field(key);
                                slot.object.insert(key.to_owned(), Value::Null);
                            }
                            error.path = Some(path);
                            errors.push(error);
                            continue;
                        }
                    };
                    if let Some(key) = key {
                        slot.object.insert(
                            key.to_owned(),
                            operation.project(mapped, &fields, &self.schema, field_type),
                        );
                    } else if let Some(mapped) = mapped.as_object() {
                        entity = operation.project_object(
                            mapped,
                            group.iter().map(|field| &field.selection_set),
                            &self.schema,
                            entity_type,
                            Some(&slot.typename),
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
