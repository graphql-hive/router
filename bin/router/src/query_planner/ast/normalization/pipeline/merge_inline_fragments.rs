use graphql_tools::parser::query::{
    Definition, InlineFragment, Mutation, OperationDefinition, Query, Selection, SelectionSet,
    Subscription,
};

use crate::query_planner::ast::normalization::context::NormalizationContext;
use crate::query_planner::ast::normalization::error::NormalizationError;
use crate::query_planner::state::supergraph_state::{SupergraphDefinition, SupergraphState};
use crate::query_planner::utils::ast::equal_directives_arr;

#[inline]
pub fn merge_inline_fragments(ctx: &mut NormalizationContext) -> Result<(), NormalizationError> {
    let supergraph = ctx.supergraph;
    let query_type_name = ctx.root_types.query_type_name()?;

    for definition in &mut ctx.document.definitions {
        match definition {
            Definition::Operation(op_def) => match op_def {
                OperationDefinition::SelectionSet(selection_set) => {
                    let root_def =
                        supergraph.definitions.get(query_type_name).ok_or_else(|| {
                            NormalizationError::SchemaTypeNotFound {
                                type_name: query_type_name.to_string(),
                            }
                        })?;
                    handle_selection_set(
                        supergraph,
                        selection_set,
                        root_def,
                        Merge::Anywhere,
                        false,
                        true,
                    )?;
                }
                OperationDefinition::Query(Query { selection_set, .. }) => {
                    let root_def =
                        supergraph.definitions.get(query_type_name).ok_or_else(|| {
                            NormalizationError::SchemaTypeNotFound {
                                type_name: query_type_name.to_string(),
                            }
                        })?;
                    handle_selection_set(
                        supergraph,
                        selection_set,
                        root_def,
                        Merge::Anywhere,
                        false,
                        true,
                    )?;
                }
                OperationDefinition::Mutation(Mutation { selection_set, .. }) => {
                    let mutation_type_name =
                        ctx.root_types.mutation_type_name().ok_or_else(|| {
                            NormalizationError::TypeForOperationNotFound {
                                kind: "mutation".to_string(),
                            }
                        })?;
                    let root_def =
                        supergraph
                            .definitions
                            .get(mutation_type_name)
                            .ok_or_else(|| NormalizationError::SchemaTypeNotFound {
                                type_name: mutation_type_name.to_string(),
                            })?;
                    // mutation fields run in order
                    handle_selection_set(
                        supergraph,
                        selection_set,
                        root_def,
                        Merge::IntoPrevious,
                        false,
                        true,
                    )?;
                }
                OperationDefinition::Subscription(Subscription { selection_set, .. }) => {
                    let subscription_type_name = ctx
                        .root_types
                        .subscription_type_name()
                        .ok_or_else(|| NormalizationError::TypeForOperationNotFound {
                            kind: "subscription".to_string(),
                        })?;
                    let root_def = supergraph
                        .definitions
                        .get(subscription_type_name)
                        .ok_or_else(|| NormalizationError::SchemaTypeNotFound {
                            type_name: subscription_type_name.to_string(),
                        })?;
                    handle_selection_set(
                        supergraph,
                        selection_set,
                        root_def,
                        Merge::Anywhere,
                        false,
                        true,
                    )?;
                }
            },
            Definition::Fragment(_) => {
                // no longer relevant at this point, every fragment spread was inlined and defs will be dropped
            }
        }
    }

    Ok(())
}

/// Which earlier item an inline fragment can merge into, when it's equal to it.
#[derive(Clone, Copy)]
pub(super) enum Merge {
    /// Any of them, the first one.
    Anywhere,
    /// Only the one right before, for the root of a mutation: its fields run in order, and
    /// merging `... @include(if: $a) { x } y ... @include(if: $a) { z }` into the first would run
    /// `z` before `y`. Fragments in there are still the root, so it carries into them, and only
    /// stops at a field's selections.
    IntoPrevious,
}

/// Merges equal inline fragments of `selection_set`, see `Merge`. With `below_done`, each item's
/// own selections are merged already: two merged fragments put one after the other, where only
/// the items themselves can still repeat a fragment.
/// With `into_fields` false, what's below the fields is merged already.
#[inline]
pub(super) fn handle_selection_set<'a>(
    state: &SupergraphState,
    selection_set: &mut SelectionSet<'a, String>,
    parent_type_def: &SupergraphDefinition,
    merge: Merge,
    below_done: bool,
    into_fields: bool,
) -> Result<(), NormalizationError> {
    let old_items = std::mem::take(&mut selection_set.items);
    let mut new_items: Vec<Selection<'a, String>> = Vec::new();
    // fragments that others were merged into, with their type
    let mut merged: Vec<(usize, &SupergraphDefinition)> = Vec::new();

    for selection in old_items {
        match selection {
            Selection::Field(mut field) => {
                if field.name.starts_with("__") {
                    new_items.push(Selection::Field(field));
                    continue;
                }

                if into_fields && !below_done && !field.selection_set.items.is_empty() {
                    let field_type_name = parent_type_def
                        .fields()
                        .get(&field.name)
                        .ok_or_else(|| NormalizationError::FieldNotFoundInType {
                            field_name: field.name.clone(),
                            type_name: parent_type_def.name().to_string(),
                        })?
                        .field_type
                        .inner_type();
                    let field_type_def =
                        state.definitions.get(field_type_name).ok_or_else(|| {
                            NormalizationError::SchemaTypeNotFound {
                                type_name: field_type_name.to_string(),
                            }
                        })?;

                    handle_selection_set(
                        state,
                        &mut field.selection_set,
                        field_type_def,
                        Merge::Anywhere,
                        false,
                        true,
                    )?;
                }
                new_items.push(Selection::Field(field));
            }
            Selection::InlineFragment(mut current_fragment) => {
                let child_parent_type = current_fragment
                    .type_condition
                    .as_ref()
                    .and_then(|type_condition| {
                        let graphql_tools::parser::query::TypeCondition::On(type_name) =
                            type_condition;
                        state.definitions.get(type_name)
                    })
                    .unwrap_or(parent_type_def);

                if !below_done {
                    // a fragment doesn't leave the object, its fields keep running in order
                    handle_selection_set(
                        state,
                        &mut current_fragment.selection_set,
                        child_parent_type,
                        merge,
                        false,
                        into_fields,
                    )?;
                    flatten_redundant_nested_inline_fragments(&mut current_fragment);
                }

                let mut merged_into_existing = false;
                let candidates = match merge {
                    Merge::Anywhere => 0,
                    Merge::IntoPrevious => new_items.len().saturating_sub(1),
                };
                for (index, new_item_selection) in new_items.iter_mut().enumerate().skip(candidates)
                {
                    if let Selection::InlineFragment(ref mut existing_fragment) = new_item_selection
                    {
                        if inline_fragments_equal(&current_fragment, existing_fragment) {
                            existing_fragment
                                .selection_set
                                .items
                                .append(&mut current_fragment.selection_set.items);
                            // handled once at the end, after everything that merges into it
                            if !merged
                                .iter()
                                .any(|(merged_index, _)| *merged_index == index)
                            {
                                merged.push((index, child_parent_type));
                            }

                            merged_into_existing = true;
                            break;
                        }
                    }
                }

                if !merged_into_existing {
                    new_items.push(Selection::InlineFragment(current_fragment));
                }
            }
            Selection::FragmentSpread(_) => {
                // gone at this point
            }
        }
    }
    for (index, parent_type) in merged {
        if let Selection::InlineFragment(fragment) = &mut new_items[index] {
            // what was merged in is merged already inside, only where it meets isn't
            handle_selection_set(
                state,
                &mut fragment.selection_set,
                parent_type,
                merge,
                true,
                into_fields,
            )?;
        }
    }
    selection_set.items = new_items;

    Ok(())
}

#[inline]
fn inline_fragments_equal<'a>(
    a: &InlineFragment<'a, String>,
    b: &InlineFragment<'a, String>,
) -> bool {
    if a.type_condition != b.type_condition {
        return false;
    }

    if !equal_directives_arr(&a.directives, &b.directives) {
        return false;
    }

    true
}

#[inline]
fn flatten_redundant_nested_inline_fragments<'a>(parent: &mut InlineFragment<'a, String>) {
    let old_items = std::mem::take(&mut parent.selection_set.items);
    let mut new_items = Vec::with_capacity(old_items.len());

    for selection in old_items {
        match selection {
            Selection::InlineFragment(mut child) if can_flatten_into_parent(parent, &child) => {
                new_items.append(&mut child.selection_set.items);
            }
            other => new_items.push(other),
        }
    }

    parent.selection_set.items = new_items;
}

#[inline]
fn can_flatten_into_parent<'a>(
    parent: &InlineFragment<'a, String>,
    child: &InlineFragment<'a, String>,
) -> bool {
    child.type_condition == parent.type_condition
        && (child.directives.is_empty()
            || equal_directives_arr(&child.directives, &parent.directives))
}
