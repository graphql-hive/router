use graphql_tools::parser::query::{
    Definition, Field, Mutation, OperationDefinition, Query, Selection, SelectionSet, Subscription,
};

use crate::query_planner::ast::normalization::context::NormalizationContext;
use crate::query_planner::ast::normalization::error::NormalizationError;
use crate::query_planner::utils::ast::equal_directives_arr;

use super::fused::{expand, Entry};

#[inline]
pub fn merge_fields(ctx: &mut NormalizationContext) -> Result<(), NormalizationError> {
    for definition in &mut ctx.document.definitions {
        match definition {
            Definition::Operation(op_def) => match op_def {
                OperationDefinition::SelectionSet(selection_set) => {
                    handle_selection_set(selection_set)?;
                }
                OperationDefinition::Query(Query { selection_set, .. }) => {
                    handle_selection_set(selection_set)?;
                }
                OperationDefinition::Mutation(Mutation { selection_set, .. }) => {
                    handle_selection_set(selection_set)?;
                }
                OperationDefinition::Subscription(Subscription { selection_set, .. }) => {
                    handle_selection_set(selection_set)?;
                }
            },
            Definition::Fragment(_) => {
                // no longer relevant at this point, every fragment spread was inlined and defs will be dropped
            }
        }
    }

    Ok(())
}

#[inline]
fn fields_equal<'a>(a: &Field<'a, String>, b: &Field<'a, String>) -> bool {
    if a.alias != b.alias {
        return false;
    }

    if a.name != b.name {
        return false;
    }

    if a.arguments != b.arguments {
        return false;
    }

    if !equal_directives_arr(&a.directives, &b.directives) {
        return false;
    }

    true
}

/// Merges equal fields of `selection_set`, and so on all the way down. Below a field that
/// others merged into, the selections are merged already, except where the two met, so only
/// that is looked at again, see `Done`.
#[inline]
pub(super) fn handle_selection_set(
    selection_set: &mut SelectionSet<'static, String>,
) -> Result<(), NormalizationError> {
    merge(selection_set, Done::No, &[])
}

/// Whether the selections are merged already, everywhere below them.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Done {
    No,
    /// What's below the fields is, the fragments aren't.
    Fields,
    /// Each item's own selections are, but the items themselves may repeat a field: two
    /// merged selection sets put one after the other.
    BelowItems,
}

pub(super) fn merge(
    selection_set: &mut SelectionSet<'static, String>,
    done: Done,
    entries: &[Entry],
) -> Result<(), NormalizationError> {
    let old_items = std::mem::take(&mut selection_set.items);
    let mut new_items: Vec<Selection<'static, String>> = Vec::with_capacity(old_items.len());

    for selection in old_items {
        match selection {
            Selection::Field(mut current_field) => {
                if done == Done::No {
                    merge(&mut current_field.selection_set, Done::No, entries)?;
                }

                let mut merged_into_existing = false;
                for new_item_selection in new_items.iter_mut() {
                    if let Selection::Field(ref mut existing_field) = new_item_selection {
                        if fields_equal(&current_field, existing_field) {
                            // a field kept once for many places has to be spelled out to take more
                            expand(&mut existing_field.selection_set, entries);
                            expand(&mut current_field.selection_set, entries);
                            existing_field
                                .selection_set
                                .items
                                .append(&mut current_field.selection_set.items);

                            // both halves are merged already, only where they meet isn't
                            merge(&mut existing_field.selection_set, Done::BelowItems, entries)?;
                            merged_into_existing = true;
                            break;
                        }
                    }
                }

                if !merged_into_existing {
                    new_items.push(Selection::Field(current_field));
                }
            }
            Selection::InlineFragment(mut inline_fragment) => {
                if done != Done::BelowItems {
                    merge(&mut inline_fragment.selection_set, done, entries)?;
                }
                new_items.push(Selection::InlineFragment(inline_fragment));
            }
            Selection::FragmentSpread(_) => {
                // should be resolved and inlined by that point
            }
        }
    }
    selection_set.items = new_items;

    Ok(())
}
