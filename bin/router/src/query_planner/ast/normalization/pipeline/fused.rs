use ahash::{HashMap, HashSet};
use graphql_tools::parser::{
    query::{Field, Selection},
    Pos,
};

use crate::query_planner::{
    ast::normalization::error::NormalizationError,
    state::supergraph_state::{SupergraphDefinition, SupergraphState},
};

use super::{
    flatten_fragments, flatten_matching_object_fragments, merge_fields, merge_inline_fragments,
    type_expand,
};

/// Below a field, every step from `flatten_fragments` to `merge_fields` only looks at the field's
/// selections and their type. So they all run on them here, one field at a time, and the steps
/// above stop at fields.
///
/// A field's selections come from the text under it: every copy of a field from one place in the
/// document has the same ones, fragments in them get inlined the same way each time. So the
/// result is kept by that place and the type, and a fragment spread in 900 places is normalized
/// once and copied.
pub struct Fused<'s> {
    pub state: &'s SupergraphState,
    pub subgraph_name: Option<&'s str>,
    done: HashMap<(Pos, *const SupergraphDefinition), Vec<Selection<'static, String>>>,
    /// Places with more than one field, the only ones worth keeping a copy for.
    repeated: HashSet<Pos>,
}

impl<'s> Fused<'s> {
    pub fn new(state: &'s SupergraphState, subgraph_name: Option<&'s str>) -> Self {
        Self {
            state,
            subgraph_name,
            done: HashMap::default(),
            repeated: HashSet::default(),
        }
    }

    /// Normalizes what `field` selects, as a `type_def`.
    pub fn field_children(
        &mut self,
        field: &mut Field<'static, String>,
        type_def: &SupergraphDefinition,
    ) -> Result<(), NormalizationError> {
        // a field normalization made up has no place of its own
        let key = (field.position != Pos::default() && self.repeated.contains(&field.position))
            .then_some((field.position, type_def as *const SupergraphDefinition));
        if let Some(done) = key.and_then(|key| self.done.get(&key)) {
            field.selection_set.items = done.clone();
            return Ok(());
        }

        let state = self.state;
        let subgraph_name = self.subgraph_name;
        let selection_set = &mut field.selection_set;
        flatten_fragments::handle_selection_set(
            state,
            subgraph_name,
            &mut Some(&mut *self),
            type_def,
            selection_set,
        )?;
        type_expand::handle_selection_set(state, subgraph_name, type_def, selection_set, false)?;
        merge_inline_fragments::handle_selection_set(
            state,
            selection_set,
            type_def,
            merge_inline_fragments::Merge::Anywhere,
            false,
            false,
        )?;
        if matches!(type_def, SupergraphDefinition::Object(_)) {
            flatten_matching_object_fragments::flatten_field_selection_set(
                selection_set,
                type_def.name(),
            );
        }
        merge_fields::merge(selection_set, merge_fields::Done::Fields)?;

        if let Some(key) = key {
            self.done.insert(key, selection_set.items.clone());
        }
        Ok(())
    }
}

/// `flatten_fragments` to `merge_fields` on the operation, see `Fused`.
pub fn normalize_selections(
    ctx: &mut crate::query_planner::ast::normalization::context::NormalizationContext,
) -> Result<(), NormalizationError> {
    use graphql_tools::parser::query::{Definition, OperationDefinition};

    let state = ctx.supergraph;
    let subgraph_name = ctx.subgraph_name;
    let mut fused = Fused::new(state, subgraph_name);
    let mut seen = HashSet::default();
    for definition in &ctx.document.definitions {
        if let Definition::Operation(operation) = definition {
            count_places(
                operation_selections(operation),
                &mut seen,
                &mut fused.repeated,
            );
        }
    }
    for definition in &mut ctx.document.definitions {
        let Definition::Operation(operation) = definition else {
            continue;
        };
        let (root_type_name, selection_set, merge) = match operation {
            OperationDefinition::SelectionSet(selection_set) => (
                ctx.root_types.query_type_name()?,
                selection_set,
                merge_inline_fragments::Merge::Anywhere,
            ),
            OperationDefinition::Query(query) => (
                ctx.root_types.query_type_name()?,
                &mut query.selection_set,
                merge_inline_fragments::Merge::Anywhere,
            ),
            // mutation fields run in order, see `Merge`
            OperationDefinition::Mutation(mutation) => (
                ctx.root_types.mutation_type_name().ok_or_else(|| {
                    NormalizationError::TypeForOperationNotFound {
                        kind: "mutation".to_string(),
                    }
                })?,
                &mut mutation.selection_set,
                merge_inline_fragments::Merge::IntoPrevious,
            ),
            OperationDefinition::Subscription(subscription) => (
                ctx.root_types.subscription_type_name().ok_or_else(|| {
                    NormalizationError::TypeForOperationNotFound {
                        kind: "subscription".to_string(),
                    }
                })?,
                &mut subscription.selection_set,
                merge_inline_fragments::Merge::Anywhere,
            ),
        };
        let root = state.definitions.get(root_type_name).ok_or_else(|| {
            NormalizationError::SchemaTypeNotFound {
                type_name: root_type_name.to_string(),
            }
        })?;
        flatten_fragments::handle_selection_set(
            state,
            subgraph_name,
            &mut Some(&mut fused),
            root,
            selection_set,
        )?;
        type_expand::handle_selection_set(state, subgraph_name, root, selection_set, false)?;
        merge_inline_fragments::handle_selection_set(
            state,
            selection_set,
            root,
            merge,
            false,
            false,
        )?;
        merge_fields::merge(selection_set, merge_fields::Done::Fields)?;
    }
    Ok(())
}

fn operation_selections<'d>(
    operation: &'d graphql_tools::parser::query::OperationDefinition<'static, String>,
) -> &'d graphql_tools::parser::query::SelectionSet<'static, String> {
    use graphql_tools::parser::query::OperationDefinition;
    match operation {
        OperationDefinition::SelectionSet(selection_set) => selection_set,
        OperationDefinition::Query(query) => &query.selection_set,
        OperationDefinition::Mutation(mutation) => &mutation.selection_set,
        OperationDefinition::Subscription(subscription) => &subscription.selection_set,
    }
}

/// The places of fields with selections that are there more than once, into `repeated`.
fn count_places(
    selection_set: &graphql_tools::parser::query::SelectionSet<'static, String>,
    seen: &mut HashSet<Pos>,
    repeated: &mut HashSet<Pos>,
) {
    for selection in &selection_set.items {
        match selection {
            Selection::Field(field) if !field.selection_set.items.is_empty() => {
                if !seen.insert(field.position) {
                    repeated.insert(field.position);
                }
                count_places(&field.selection_set, seen, repeated);
            }
            Selection::InlineFragment(fragment) => {
                count_places(&fragment.selection_set, seen, repeated)
            }
            _ => {}
        }
    }
}
