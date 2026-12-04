use ahash::{HashMap, HashSet};
use graphql_tools::parser::{
    query::{Field, Selection, SelectionSet},
    Pos,
};

use crate::query_planner::{
    ast::{
        self,
        normalization::error::NormalizationError,
        selection_item::SelectionItem,
        selection_set::{FieldSelection, InlineFragmentSelection},
    },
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
/// result is kept once by that place and the type, and every copy of the field only points at it
/// (see `kept`): a fragment spread in 900 places is normalized once and never copied out.
pub struct Fused<'s> {
    pub state: &'s SupergraphState,
    pub subgraph_name: Option<&'s str>,
    done: HashMap<(Pos, *const SupergraphDefinition), usize>,
    entries: Vec<Entry>,
    /// Places with more than one field, the only ones worth keeping.
    repeated: HashSet<Pos>,
    /// The selections as written of fields that an object implementing their interface gives
    /// a narrower type, by place: that object's copy is normalized again from them.
    raw: HashMap<Pos, Vec<Selection<'static, String>>>,
}

/// What `type_expand` needs to know of `Fused`.
#[derive(Clone, Copy, Default)]
pub(super) struct Lookup<'a> {
    pub entries: &'a [Entry],
    pub raw: Option<&'a HashMap<Pos, Vec<Selection<'static, String>>>>,
}

/// The normalized selections of a field, kept for every copy of it.
pub struct Entry {
    items: Vec<Selection<'static, String>>,
    /// What the selections are normalized for.
    type_name: String,
    /// The same in our AST, once something asked for it.
    converted: Option<ast::selection_set::SelectionSet>,
}

/// A field's selection set that points at a kept entry has no items, and this line in its span.
const KEPT: usize = usize::MAX;

fn kept(index: usize) -> SelectionSet<'static, String> {
    SelectionSet {
        span: (
            Pos {
                line: KEPT,
                column: index,
            },
            Pos::default(),
        ),
        items: Vec::new(),
    }
}

fn kept_index(selection_set: &SelectionSet<'_, String>) -> Option<usize> {
    (selection_set.span.0.line == KEPT).then_some(selection_set.span.0.column)
}

pub(super) fn is_kept(selection_set: &SelectionSet<'_, String>) -> bool {
    kept_index(selection_set).is_some()
}

/// Spells out a selection set that points at a kept entry, one level: what's below stays kept.
pub(super) fn expand(selection_set: &mut SelectionSet<'static, String>, entries: &[Entry]) {
    let Some(index) = kept_index(selection_set) else {
        return;
    };
    selection_set.span = Default::default();
    selection_set.items = entries[index].items.clone();
}

/// Spells out every kept field of `selection_set`, all the way down.
pub(super) fn expand_deep(selection_set: &mut SelectionSet<'static, String>, entries: &[Entry]) {
    expand(selection_set, entries);
    for selection in &mut selection_set.items {
        match selection {
            Selection::Field(field) => expand_deep(&mut field.selection_set, entries),
            Selection::InlineFragment(fragment) => {
                expand_deep(&mut fragment.selection_set, entries)
            }
            Selection::FragmentSpread(_) => {}
        }
    }
}

impl<'s> Fused<'s> {
    pub fn new(state: &'s SupergraphState, subgraph_name: Option<&'s str>) -> Self {
        Self {
            state,
            subgraph_name,
            done: HashMap::default(),
            entries: Vec::new(),
            repeated: HashSet::default(),
            raw: HashMap::default(),
        }
    }

    fn lookup(&self) -> Lookup<'_> {
        Lookup {
            entries: &self.entries,
            raw: Some(&self.raw),
        }
    }

    /// Keeps the selections of `field` as written when an object implementing `parent` gives
    /// it a narrower type than `type_def`, see `raw`.
    pub fn keep_raw_if_narrowed(
        &mut self,
        parent: &SupergraphDefinition,
        field: &Field<'static, String>,
        type_def: &SupergraphDefinition,
    ) {
        if !matches!(parent, SupergraphDefinition::Interface(_))
            || self.raw.contains_key(&field.position)
        {
            return;
        }
        let Some(objects) = self.state.all_possible_types(parent.name()) else {
            return;
        };
        let narrowed = objects.iter().any(|object| {
            self.state
                .definitions
                .get(object)
                .and_then(|object| object.fields().get(&field.name))
                .is_some_and(|object_field| object_field.field_type.inner_type() != type_def.name())
        });
        if narrowed {
            self.raw
                .insert(field.position, field.selection_set.items.clone());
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
        if let Some(&index) = key.and_then(|key| self.done.get(&key)) {
            field.selection_set = kept(index);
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
        type_expand::handle_selection_set(
            state,
            subgraph_name,
            type_def,
            selection_set,
            false,
            self.lookup(),
        )?;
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
        merge_fields::merge(selection_set, merge_fields::Done::Fields, &self.entries)?;

        if let Some(key) = key {
            let index = self.entries.len();
            self.entries.push(Entry {
                items: std::mem::take(&mut selection_set.items),
                type_name: type_def.name().to_string(),
                converted: None,
            });
            self.done.insert(key, index);
            *selection_set = kept(index);
        }
        Ok(())
    }
}

/// What normalization kept once for many fields, see `Fused`. The document points into it until
/// it's spelled out (`expand_all`) or converted (`convert`).
pub struct Kept {
    entries: Vec<Entry>,
    /// The entries met below the one being converted to be kept: its copy holds them, so they
    /// don't keep their own. A chain of entries would otherwise keep a copy of the rest of the
    /// chain at every level of it.
    below: Option<Vec<usize>>,
}

/// `flatten_fragments` to `merge_fields` on the operation, see `Fused`.
pub fn normalize_selections(
    ctx: &mut crate::query_planner::ast::normalization::context::NormalizationContext,
) -> Result<Kept, NormalizationError> {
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
        type_expand::handle_selection_set(
            state,
            subgraph_name,
            root,
            selection_set,
            false,
            fused.lookup(),
        )?;
        merge_inline_fragments::handle_selection_set(
            state,
            selection_set,
            root,
            merge,
            false,
            false,
        )?;
        merge_fields::merge(selection_set, merge_fields::Done::Fields, &fused.entries)?;
    }
    Ok(Kept {
        entries: fused.entries,
        below: None,
    })
}

impl Kept {
    /// Spells out every kept field of `selection_set`, all the way down.
    pub fn expand_all(&self, selection_set: &mut SelectionSet<'static, String>) {
        expand_deep(selection_set, &self.entries);
    }

    /// `items` in our AST, with a skipped `__typename` in every composite field of a known type
    /// that's left with no selections. A kept entry is converted once and copied.
    pub fn convert(
        &mut self,
        items: Vec<Selection<'static, String>>,
        parent_type_name: Option<&str>,
        supergraph: &SupergraphState,
    ) -> ast::selection_set::SelectionSet {
        let parent = parent_type_name.and_then(|name| supergraph.definitions.get(name));
        self.convert_in(items, parent, supergraph)
    }

    fn convert_in(
        &mut self,
        items: Vec<Selection<'static, String>>,
        parent: Option<&SupergraphDefinition>,
        supergraph: &SupergraphState,
    ) -> ast::selection_set::SelectionSet {
        let mut converted = Vec::with_capacity(items.len());
        for selection in items {
            converted.push(self.convert_item(selection, parent, supergraph));
        }
        ast::selection_set::SelectionSet { items: converted }
    }

    fn convert_item(
        &mut self,
        selection: Selection<'static, String>,
        parent: Option<&SupergraphDefinition>,
        supergraph: &SupergraphState,
    ) -> SelectionItem {
        match selection {
            Selection::Field(mut field) => {
                let index = kept_index(&field.selection_set);
                let items = std::mem::take(&mut field.selection_set.items);
                let mut converted = FieldSelection::from(field);
                // only composite fields of a known type get the skipped `__typename`
                let type_def = parent
                    .and_then(|parent| parent.fields().get(&converted.name))
                    .and_then(|field_definition| {
                        supergraph
                            .definitions
                            .get(field_definition.field_type.inner_type())
                    })
                    .filter(|definition| definition.is_composite_type());
                converted.selections = match index {
                    Some(index) => self.convert_kept(index, type_def, supergraph),
                    None => self.convert_in(items, type_def, supergraph),
                };
                if type_def.is_some() && converted.selections.items.is_empty() {
                    converted
                        .selections
                        .items
                        .push(SelectionItem::Field(FieldSelection::new_skipped_typename()));
                }
                SelectionItem::Field(converted)
            }
            Selection::InlineFragment(mut fragment) => {
                let items = std::mem::take(&mut fragment.selection_set.items);
                let mut converted = InlineFragmentSelection::from(fragment);
                let type_def = supergraph.definitions.get(&converted.type_condition);
                converted.selections = self.convert_in(items, type_def, supergraph);
                SelectionItem::InlineFragment(converted)
            }
            other => other.into(),
        }
    }

    fn convert_kept(
        &mut self,
        index: usize,
        type_def: Option<&SupergraphDefinition>,
        supergraph: &SupergraphState,
    ) -> ast::selection_set::SelectionSet {
        // read as another type than it's normalized for, not worth keeping
        if type_def.map(|definition| definition.name())
            != Some(self.entries[index].type_name.as_str())
        {
            let items = self.entries[index].items.clone();
            return self.convert_in(items, type_def, supergraph);
        }
        if let Some(below) = &mut self.below {
            below.push(index);
        }
        if let Some(converted) = &self.entries[index].converted {
            return converted.clone();
        }
        let items = self.entries[index].items.clone();
        if self.below.is_some() {
            // the one being kept above holds this copy
            return self.convert_in(items, type_def, supergraph);
        }
        self.below = Some(Vec::new());
        let converted = self.convert_in(items, type_def, supergraph);
        for below in self.below.take().unwrap_or_default() {
            self.entries[below].converted = None;
        }
        self.entries[index].converted = Some(converted.clone());
        converted
    }

    /// How many items the converted copies kept hold, all the way down.
    #[cfg(test)]
    pub(crate) fn kept_items(&self) -> usize {
        fn count(selection_set: &ast::selection_set::SelectionSet) -> usize {
            selection_set
                .items
                .iter()
                .map(|item| match item {
                    SelectionItem::Field(field) => 1 + count(&field.selections),
                    SelectionItem::InlineFragment(fragment) => 1 + count(&fragment.selections),
                    SelectionItem::FragmentSpread(_) => 1,
                })
                .sum()
        }
        self.entries
            .iter()
            .filter_map(|entry| entry.converted.as_ref())
            .map(count)
            .sum()
    }
}

fn operation_selections<'d>(
    operation: &'d graphql_tools::parser::query::OperationDefinition<'static, String>,
) -> &'d SelectionSet<'static, String> {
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
    selection_set: &SelectionSet<'static, String>,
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
