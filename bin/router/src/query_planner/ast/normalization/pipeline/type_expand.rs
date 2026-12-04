use std::vec;

use graphql_tools::parser::query::{
    Definition, Field, InlineFragment, Mutation, OperationDefinition, Query, Selection,
    SelectionSet, Subscription, TypeCondition,
};

use super::flatten_fragments;
use super::fused::{expand, expand_deep, Lookup};
use super::{flatten_matching_object_fragments, merge_fields, merge_inline_fragments};
use crate::query_planner::{
    ast::normalization::{context::NormalizationContext, error::NormalizationError},
    state::supergraph_state::{SupergraphDefinition, SupergraphObjectType, SupergraphState},
};

/// A selection set may target an interface type.
/// However, not all implementing object types may resolve all interface fields
/// (some fields may be marked as external).
/// Type expansion is the process of rewriting a selection on an
/// interface type into multiple inline fragments, each targeting a concrete object type that
/// implements the interface type.
/// With type expansion, the Query Planner will have to find at least
/// one resolvable query path to each field.
/// Instead of looking for Interface.Field edge,
/// the Query Planner will look for Object.Field.
#[inline]
pub fn type_expand(ctx: &mut NormalizationContext) -> Result<(), NormalizationError> {
    let supergraph = ctx.supergraph;
    let subgraph_name = ctx.subgraph_name;
    let definitions = &mut ctx.document.definitions;

    for definition in definitions {
        let selection_set_and_root_name = match definition {
            Definition::Operation(OperationDefinition::SelectionSet(selection_set)) => {
                Some((selection_set, ctx.root_types.query_type_name()?))
            }
            Definition::Operation(OperationDefinition::Query(Query { selection_set, .. })) => {
                Some((selection_set, ctx.root_types.query_type_name()?))
            }

            Definition::Operation(OperationDefinition::Mutation(Mutation {
                selection_set,
                ..
            })) => Some((
                selection_set,
                ctx.root_types.mutation_type_name().ok_or_else(|| {
                    NormalizationError::TypeForOperationNotFound {
                        kind: "mutation".to_string(),
                    }
                })?,
            )),

            Definition::Operation(OperationDefinition::Subscription(Subscription {
                selection_set,
                ..
            })) => Some((
                selection_set,
                ctx.root_types.subscription_type_name().ok_or_else(|| {
                    NormalizationError::TypeForOperationNotFound {
                        kind: "subscription".to_string(),
                    }
                })?,
            )),

            Definition::Fragment(_) => None,
        };

        let Some((selection_set, root_type_name)) = selection_set_and_root_name else {
            continue;
        };

        let root = supergraph.definitions.get(root_type_name).ok_or_else(|| {
            NormalizationError::SchemaTypeNotFound {
                type_name: root_type_name.to_owned(),
            }
        })?;

        handle_selection_set(
            supergraph,
            subgraph_name,
            root,
            selection_set,
            true,
            Lookup::default(),
        )?;
    }

    Ok(())
}

/// With `into_fields` false, what's below the fields is expanded already, only this level and
/// its fragments are left.
#[inline]
pub(super) fn handle_selection_set(
    state: &SupergraphState,
    subgraph_name: Option<&str>,
    type_def: &SupergraphDefinition,
    selection_set: &mut SelectionSet<'static, String>,
    into_fields: bool,
    lookup: Lookup<'_>,
) -> Result<(), NormalizationError> {
    let old_items = std::mem::take(&mut selection_set.items);
    let mut new_items = Vec::with_capacity(old_items.len());

    // Only perform type expansion if the current type is an interface.
    // The subgraph has to know the interface, but we expand to every object implementing it,
    // not only the ones that subgraph declares.
    let possible_object_types = match type_def {
        SupergraphDefinition::Interface(interface_type) => {
            let interface_name = interface_type.name.as_str();
            let is_known = subgraph_name.is_none_or(|graph_id| {
                state
                    .possible_types_in_subgraph(interface_name, graph_id)
                    .is_some()
            });
            let object_names = state
                .all_possible_types(interface_name)
                .filter(|_| is_known)
                .ok_or_else(|| NormalizationError::PossibleTypesNotFound {
                    type_name: interface_type.name.clone(),
                })?;
            let mut objects = Vec::with_capacity(object_names.len());
            for object_name in object_names {
                let Some(SupergraphDefinition::Object(object)) = state.definitions.get(object_name)
                else {
                    return Err(NormalizationError::SchemaTypeNotFound {
                        type_name: object_name.clone(),
                    });
                };
                objects.push(object);
            }
            // Sorted by name for deterministic fragment order.
            objects.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            Some(objects)
        }
        _ => None,
    };

    for selection in old_items {
        match selection {
            Selection::Field(mut field) => {
                // Don't try to look up introspection fields in the schema
                // Just keep the selection set as-is
                if field.name.starts_with("__") {
                    new_items.push(Selection::Field(field));
                    continue;
                }

                let field_def = type_def.fields().get(&field.name).ok_or_else(|| {
                    NormalizationError::FieldNotFoundInType {
                        field_name: field.name.clone(),
                        type_name: type_def.name().to_string(),
                    }
                })?;

                if let Some(possible_object_types) = &possible_object_types {
                    if should_expand_to_objects(state, possible_object_types, type_def, &field) {
                        expand_to_objects(
                            state,
                            subgraph_name,
                            possible_object_types,
                            field,
                            &mut new_items,
                            lookup,
                            match into_fields {
                                true => None,
                                false => Some(field_def.field_type.inner_type()),
                            },
                        )?;
                        continue;
                    }
                }

                if into_fields && !field.selection_set.items.is_empty() {
                    let inner_type_name = field_def.field_type.inner_type();
                    let inner_type_def =
                        state.definitions.get(inner_type_name).ok_or_else(|| {
                            NormalizationError::SchemaTypeNotFound {
                                type_name: inner_type_name.to_string(),
                            }
                        })?;
                    handle_selection_set(
                        state,
                        subgraph_name,
                        inner_type_def,
                        &mut field.selection_set,
                        into_fields,
                        lookup,
                    )?;
                }
                new_items.push(Selection::Field(field));
            }
            Selection::InlineFragment(mut frag) => {
                if let Some(type_cond) = &frag.type_condition {
                    let TypeCondition::On(type_name) = type_cond;
                    if let Some(type_def) = state.definitions.get(type_name) {
                        handle_selection_set(
                            state,
                            subgraph_name,
                            type_def,
                            &mut frag.selection_set,
                            into_fields,
                            lookup,
                        )?;
                    }
                } else {
                    handle_selection_set(
                        state,
                        subgraph_name,
                        type_def,
                        &mut frag.selection_set,
                        into_fields,
                        lookup,
                    )?;
                }
                new_items.push(Selection::InlineFragment(frag));
            }
            other => {
                new_items.push(other);
            }
        }
    }

    selection_set.items = new_items;
    Ok(())
}

#[inline]
fn should_expand_to_objects(
    state: &SupergraphState,
    possible_object_types: &[&SupergraphObjectType],
    type_def: &SupergraphDefinition,
    field: &Field<'_, String>,
) -> bool {
    let interface_type = match type_def {
        SupergraphDefinition::Interface(interface_type) => Some(interface_type),
        _ => None,
    };

    if interface_type.is_none() {
        return false;
    }
    let interface_type = interface_type.unwrap(); // safe due to previous check

    let should_expand = possible_object_types.iter().any(|obj| {
        // Expand if any object type implementing the interface:
        // 1. Does not have the field.
        // 2. Has the field, but it's marked as external or is overridden.
        match obj.fields.get(&field.name) {
            None => true,
            Some(obj_field) => obj_field.join_field.iter().any(|jf| {
                jf.external
                    || jf.used_overridden
                    || jf
                        .override_value
                        .as_ref()
                        .is_some_and(|name| state.subgraph_exists_by_name(name))
            }),
        }
    });

    if !should_expand {
        // An interface may be defined in multiple subgraphs.
        // If a field on that interface is not resolvable in all of those subgraphs,
        // we must expand to concrete types to ensure we can find a resolvable query path.
        let subgraphs_with_interface = interface_type
            .join_type
            .iter()
            // if one of the interfaces is @interfaceObject,
            // ignore it
            .filter(|jt| !jt.is_interface_object)
            .count();

        if subgraphs_with_interface <= 1 {
            // No need to expand if interface is in at most one subgraph.
            return false;
        }

        let field_def = interface_type.fields.get(&field.name);
        if field_def.is_none() {
            return false;
        }

        let field_def = field_def.unwrap(); // safe due to previous check
        if field_def.join_field.is_empty() {
            // The field is available everywhere the interface is defined if there's no join info
            return false;
        }

        // Check if the field is contributed by the interface object,
        // which means it's available in all subgraphs that define the interface.
        let interface_object_in_graphs: Vec<_> = interface_type
            .join_type
            .iter()
            .filter_map(|jt| {
                if jt.is_interface_object {
                    Some(&jt.graph_id)
                } else {
                    None
                }
            })
            .collect();

        let is_interface_object_field = field_def.join_field.iter().all(|j| j.graph_id.is_none())
            || field_def.join_field.iter().any(|jf| {
                !jf.external
                    && jf
                        .graph_id
                        .as_ref()
                        .is_some_and(|g| interface_object_in_graphs.contains(&g))
            });

        if is_interface_object_field {
            return false;
        }

        // All subgraphs where this field is resolvable
        let subgraphs_resolving_field = field_def
            .join_field
            .iter()
            .filter(|jf| !jf.external && jf.graph_id.is_some())
            .count();

        if subgraphs_resolving_field >= subgraphs_with_interface {
            // All subgraphs are resolving the field
            return false;
        }
    }

    true
}

/// The field as one inline fragment per object type, its selections normalized for that type.
/// `done_for` is the type its selections are done for already, when they are: then only an
/// object that gives the field another type has its copy looked at, and only on its own level.
fn expand_to_objects(
    state: &SupergraphState,
    subgraph_name: Option<&str>,
    possible_object_types: &[&SupergraphObjectType],
    field: Field<'static, String>,
    new_items: &mut Vec<Selection<'static, String>>,
    lookup: Lookup<'_>,
    done_for: Option<&str>,
) -> Result<(), NormalizationError> {
    // a copy for each type, the last one takes the field itself
    let copies = std::iter::repeat_n(field, possible_object_types.len());
    for (mut new_field, obj) in copies.zip(possible_object_types) {
        let directives = new_field.directives.clone();
        if let Some(obj_field) = obj.fields.get(&new_field.name) {
            let inner_type_name = obj_field.field_type.inner_type();
            if done_for.is_some_and(|done_for| done_for != inner_type_name) {
                // done for the interface's type, and this object narrows it: the copy goes
                // through every step again for its own type, like it does in the passes one
                // after the other
                match lookup.raw.and_then(|raw| raw.get(&new_field.position)) {
                    // the text it was written with, flattened for the interface's type
                    Some(raw) => {
                        new_field.selection_set.span = Default::default();
                        new_field.selection_set.items = raw.clone();
                        flatten_fragments::handle_selection_set(
                            state,
                            subgraph_name,
                            &mut None,
                            type_def_of(state, done_for.unwrap_or_default())?,
                            &mut new_field.selection_set,
                        )?;
                    }
                    None => expand_deep(&mut new_field.selection_set, lookup.entries),
                }
                renormalize(
                    state,
                    subgraph_name,
                    inner_type_name,
                    &mut new_field.selection_set,
                )?;
            } else if done_for.is_none() {
                expand(&mut new_field.selection_set, lookup.entries);
                if !new_field.selection_set.items.is_empty() {
                    let inner_type_def = type_def_of(state, inner_type_name)?;
                    handle_selection_set(
                        state,
                        subgraph_name,
                        inner_type_def,
                        &mut new_field.selection_set,
                        true,
                        lookup,
                    )?;
                }
            }
        }
        new_items.push(Selection::InlineFragment(InlineFragment {
            type_condition: Some(TypeCondition::On(obj.name.clone())),
            directives,
            selection_set: SelectionSet {
                span: Default::default(),
                items: vec![Selection::Field(new_field)],
            },
            position: Default::default(),
        }));
    }

    Ok(())
}

fn type_def_of<'s>(
    state: &'s SupergraphState,
    type_name: &str,
) -> Result<&'s SupergraphDefinition, NormalizationError> {
    state
        .definitions
        .get(type_name)
        .ok_or_else(|| NormalizationError::SchemaTypeNotFound {
            type_name: type_name.to_string(),
        })
}

/// The steps after `flatten_fragments` on the selections of a field of `type_name`, all the
/// way down, on selections that were normalized for another type.
fn renormalize(
    state: &SupergraphState,
    subgraph_name: Option<&str>,
    type_name: &str,
    selection_set: &mut SelectionSet<'static, String>,
) -> Result<(), NormalizationError> {
    if selection_set.items.is_empty() {
        return Ok(());
    }
    let type_def = type_def_of(state, type_name)?;
    handle_selection_set(
        state,
        subgraph_name,
        type_def,
        selection_set,
        true,
        Lookup::default(),
    )?;
    merge_inline_fragments::handle_selection_set(
        state,
        selection_set,
        type_def,
        merge_inline_fragments::Merge::Anywhere,
        false,
        true,
    )?;
    flatten_matching_object_fragments::handle_selection_set(state, selection_set, type_def)?;
    if matches!(type_def, SupergraphDefinition::Object(_)) {
        flatten_matching_object_fragments::flatten_field_selection_set(selection_set, type_name);
    }
    merge_fields::handle_selection_set(selection_set)
}
