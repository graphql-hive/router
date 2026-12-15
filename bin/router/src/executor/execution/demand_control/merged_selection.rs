//! A selection read the way a response holds it, for costing. An object has one concrete type,
//! so the fragments of an abstract selection are costed per type, not added up, and a field
//! selected twice, like `type` and `... on Point { type }`, is one field in the response.

use smallvec::SmallVec;

use crate::query_planner::{
    ast::{
        fragment::FragmentDefinition,
        selection_item::SelectionItem,
        selection_set::{FieldSelection, InlineFragmentSelection, SelectionSet},
    },
    state::supergraph_state::{SupergraphDefinition, SupergraphState},
};

/// `@include(if:)` and `@skip(if:)` variables, the field counts when both say so
pub(crate) type Condition<'a> = (Option<&'a str>, Option<&'a str>);

/// Every one has to hold
pub(crate) type Conditions<'a> = SmallVec<[Condition<'a>; 1]>;

/// A selection set, and the conditions it was selected under, which its fields inherit. Like
/// `f1` in `a @include(if: $x) { f1 } a { f2 }`, it counts only when `$x` is true.
#[derive(Clone)]
pub(crate) struct Scoped<'a> {
    pub set: &'a SelectionSet,
    pub conditions: Conditions<'a>,
}

impl<'a> Scoped<'a> {
    pub fn new(set: &'a SelectionSet) -> Self {
        Self {
            set,
            conditions: SmallVec::new(),
        }
    }
}

/// One response key, with every selection of it merged
pub(crate) struct MergedField<'a> {
    /// Its response key, the alias or the name
    key: &'a str,
    /// The type it's selected on, to find its definition. An object type over an interface,
    /// its definition can have its own `@cost` and `@listSize`.
    pub parent_type: &'a str,
    on_object: bool,
    pub field: &'a FieldSelection,
    /// The conditions of each selection of it, the field counts when one of them holds. Empty
    /// when one of them has none, it always counts then.
    pub alternatives: SmallVec<[Conditions<'a>; 1]>,
    /// The sub-selections of every merged occurrence
    pub selections: SmallVec<[Scoped<'a>; 1]>,
}

impl<'a> MergedField<'a> {
    /// The same selections of the same field, so it costs the same
    fn same(&self, other: &Self) -> bool {
        self.key == other.key
            && self.parent_type == other.parent_type
            && std::ptr::eq(self.field, other.field)
            && self.alternatives == other.alternatives
            && self.selections.len() == other.selections.len()
            && self
                .selections
                .iter()
                .zip(&other.selections)
                .all(|(a, b)| std::ptr::eq(a.set, b.set) && a.conditions == b.conditions)
    }

    pub fn as_ref(&self) -> FieldRef<'_, 'a> {
        FieldRef {
            parent_type: self.parent_type,
            field: self.field,
            alternatives: &self.alternatives,
            selections: &self.selections,
        }
    }
}

/// A field to cost: a single selection of it, or every selection of its response key merged
#[derive(Clone, Copy)]
pub(crate) struct FieldRef<'s, 'a> {
    /// The type it's selected on, to find its definition
    pub parent_type: &'a str,
    pub field: &'a FieldSelection,
    /// See `MergedField::alternatives`
    pub alternatives: &'s [Conditions<'a>],
    pub selections: &'s [Scoped<'a>],
}

/// A selection costed without grouping it by type, as most are
pub(crate) enum FastShape<'a> {
    /// Fields with distinct response keys, see `PlainSelection`
    Plain(PlainSelection<'a>),
    /// On an abstract type: fields every type gets, and the fields of each object type's one
    /// fragment, no response key in a fragment repeating one of the shared ones. An object costs
    /// the shared fields and those of its type's fragment.
    PerType {
        shared: PlainSelection<'a>,
        fragments: Vec<(&'a str, PlainSelection<'a>)>,
    },
}

/// Fields with distinct response keys, on `parent_type`, and those of the unconditional
/// fragments on `parent_type` itself. Fragments on other object types are left out, they apply
/// to an object of another type, or are in `FastShape::PerType::fragments`.
#[derive(Clone, Copy)]
pub(crate) struct PlainSelection<'a> {
    selection_set: Option<&'a SelectionSet>,
    pub parent_type: &'a str,
    fragments: &'a [FragmentDefinition],
}

impl<'a> PlainSelection<'a> {
    pub fn for_each(&self, mut visit: impl FnMut(&'a FieldSelection)) {
        if let Some(selection_set) = self.selection_set {
            walk_plain(
                selection_set,
                self.parent_type,
                self.fragments,
                &mut |field| {
                    visit(field);
                    true
                },
                &mut |_| true,
            );
        }
    }
}

/// How `selections`, selected on `parent_type`, can be costed without grouping, if it can
pub(crate) fn fast_shape<'a>(
    selections: &[Scoped<'a>],
    parent_type: &'a str,
    fragments: &'a [FragmentDefinition],
    supergraph: &'a SupergraphState,
) -> Option<FastShape<'a>> {
    let selection_set = match selections {
        [] => {
            return Some(FastShape::Plain(PlainSelection {
                selection_set: None,
                parent_type,
                fragments,
            }))
        }
        [selection_set] if selection_set.conditions.is_empty() => selection_set.set,
        _ => return None,
    };
    let is_object = |type_name: &str| {
        matches!(
            supergraph.definitions.get(type_name),
            Some(SupergraphDefinition::Object(_))
        )
    };

    // `Some(true)` abstract
    let parent_is_abstract = match supergraph.definitions.get(parent_type) {
        Some(SupergraphDefinition::Object(_)) => Some(false),
        Some(SupergraphDefinition::Interface(_) | SupergraphDefinition::Union(_)) => Some(true),
        _ => None,
    };
    let mut keys: Keys = SmallVec::new();
    let mut narrowing: SmallVec<[&'a InlineFragmentSelection; 4]> = SmallVec::new();
    let walked = walk_plain(
        selection_set,
        parent_type,
        fragments,
        &mut |field| insert_key(&mut keys, field.selection_identifier()),
        &mut |fragment| {
            match parent_is_abstract {
                // an object of one type, a fragment on another never applies to it
                Some(false) => is_object(&fragment.type_condition),
                Some(true) => {
                    let distinct = !narrowing
                        .iter()
                        .any(|other| other.type_condition == fragment.type_condition);
                    if distinct && is_object(&fragment.type_condition) {
                        narrowing.push(fragment);
                        true
                    } else {
                        false
                    }
                }
                None => false,
            }
        },
    );
    if !walked {
        return None;
    }

    let shared = PlainSelection {
        selection_set: Some(selection_set),
        parent_type,
        fragments,
    };
    if narrowing.is_empty() {
        return Some(FastShape::Plain(shared));
    }

    let mut per_type = Vec::with_capacity(narrowing.len());
    for fragment in narrowing {
        let type_condition = fragment.type_condition.as_str();
        let mut fragment_keys = keys.clone();
        let walked = walk_plain(
            &fragment.selections,
            type_condition,
            fragments,
            &mut |field| insert_key(&mut fragment_keys, field.selection_identifier()),
            // on an object type, a fragment on another one never applies
            &mut |nested| is_object(&nested.type_condition),
        );
        if !walked {
            return None;
        }
        per_type.push((
            type_condition,
            PlainSelection {
                selection_set: Some(&fragment.selections),
                parent_type: type_condition,
                fragments,
            },
        ));
    }
    Some(FastShape::PerType {
        shared,
        fragments: per_type,
    })
}

/// Walks the fields of `selection_set`, into its unconditional fragments and spreads on
/// `parent_type`.
/// `narrowing` gets the unconditional fragments on other types, true to leave them out and go
/// on. Gives up, false, when `visit` or `narrowing` says so, or on anything else, like a
/// conditional fragment or a spread.
fn walk_plain<'a>(
    selection_set: &'a SelectionSet,
    parent_type: &str,
    fragments: &'a [FragmentDefinition],
    visit: &mut dyn FnMut(&'a FieldSelection) -> bool,
    narrowing: &mut dyn FnMut(&'a InlineFragmentSelection) -> bool,
) -> bool {
    for item in &selection_set.items {
        let walked = match item {
            SelectionItem::Field(field) => visit(field),
            SelectionItem::InlineFragment(fragment)
                if fragment.include_if.is_none() && fragment.skip_if.is_none() =>
            {
                if fragment.type_condition == parent_type {
                    walk_plain(
                        &fragment.selections,
                        parent_type,
                        fragments,
                        visit,
                        narrowing,
                    )
                } else {
                    narrowing(fragment)
                }
            }
            // operations are validated, spreads don't cycle
            SelectionItem::FragmentSpread(name) => fragments
                .iter()
                .find(|fragment| fragment.name == *name)
                .filter(|fragment| fragment.type_condition == parent_type)
                .is_some_and(|fragment| {
                    walk_plain(
                        &fragment.selection_set,
                        parent_type,
                        fragments,
                        visit,
                        narrowing,
                    )
                }),
            _ => false,
        };
        if !walked {
            return false;
        }
    }
    true
}

/// Response keys seen so far
type Keys<'a> = SmallVec<[&'a str; 16]>;

/// False when `key` has been seen
fn insert_key<'a>(keys: &mut Keys<'a>, key: &'a str) -> bool {
    if keys.contains(&key) {
        return false;
    }
    keys.push(key);
    true
}

/// Calls `cost` with `field`, a field of a `PlainSelection`, as a `FieldRef`
#[inline]
pub(crate) fn with_plain_field<'a, R>(
    parent_type: &'a str,
    field: &'a FieldSelection,
    cost: impl FnOnce(FieldRef<'_, 'a>) -> R,
) -> R {
    let alternative: [Conditions; 1] = [smallvec::smallvec![(
        field.include_if.as_deref(),
        field.skip_if.as_deref(),
    )]];
    let selections = [Scoped::new(&field.selections)];
    cost(FieldRef {
        parent_type,
        field,
        alternatives: if field.include_if.is_some() || field.skip_if.is_some() {
            &alternative
        } else {
            &[]
        },
        selections: if field.selections.is_empty() {
            &[]
        } else {
            &selections
        },
    })
}

/// The fields an object of some concrete types gets
pub(crate) struct TypeGroup<'a> {
    /// Empty when it's the same for every type
    pub types: Vec<&'a str>,
    pub fields: Vec<MergedField<'a>>,
}

pub(crate) struct SelectionGroups<'a> {
    /// When `groups` is per type: the fields every group and the fallback have alike, left out
    /// of them, so they're costed once
    pub shared: Vec<MergedField<'a>>,
    /// One per distinct set of fields, a single one when no fragment narrows the type
    pub groups: SmallVec<[TypeGroup<'a>; 1]>,
    /// When `groups` is per type: the fields of an object whose type none of them lists
    pub fallback: Option<Vec<MergedField<'a>>>,
}

/// Groups `selections`, selected on `parent_type`, by the concrete types their fragments
/// narrow to. `with_fallback` fills `SelectionGroups::fallback`.
pub(crate) fn group_selections<'a>(
    selections: &[Scoped<'a>],
    parent_type: &'a str,
    with_fallback: bool,
    fragments: &'a [FragmentDefinition],
    supergraph: &'a SupergraphState,
) -> SelectionGroups<'a> {
    if selections.is_empty() {
        return SelectionGroups {
            shared: Vec::new(),
            groups: SmallVec::new(),
            fallback: None,
        };
    }
    let walker = Walker {
        fragments,
        supergraph,
    };
    let parent_definition = supergraph.definitions.get(parent_type);
    let is_abstract = matches!(
        parent_definition,
        Some(SupergraphDefinition::Interface(_) | SupergraphDefinition::Union(_))
    );

    let mut narrowing: Vec<&'a str> = Vec::new();
    if is_abstract {
        for selection_set in selections {
            walker.type_conditions(selection_set.set, &mut |type_condition| {
                if type_condition != parent_type && !narrowing.contains(&type_condition) {
                    narrowing.push(type_condition);
                }
            });
        }
    }

    if narrowing.is_empty() {
        // every fragment applies, or for an object, those on its type, its interfaces and unions
        let parent_is_known = parent_definition.is_some();
        let applies = |type_condition: &str| {
            !parent_is_known
                || type_condition == parent_type
                || walker.is_possible(type_condition, parent_type)
        };
        return SelectionGroups {
            shared: Vec::new(),
            groups: smallvec::smallvec![TypeGroup {
                types: Vec::new(),
                fields: walker.fields(selections, parent_type, &applies),
            }],
            fallback: None,
        };
    }

    // The concrete types the fragments name, and the abstract ones too: a subgraph that has an
    // interface as an `@interfaceObject` answers with the interface's name as `__typename`.
    // Types the parent can't be, like the other implementations of `... on Node`, are left out,
    // they'd only make groups that never match.
    let parent_possible_types = supergraph.all_possible_types(parent_type);
    let mut candidates: Vec<&'a str> = narrowing.clone();
    for type_condition in &narrowing {
        let possible_types = supergraph.all_possible_types(type_condition);
        candidates.extend(
            possible_types
                .into_iter()
                .flatten()
                .map(String::as_str)
                .filter(|possible_type| {
                    parent_possible_types.is_none_or(|types| types.contains(*possible_type))
                }),
        );
    }
    candidates.sort_unstable();
    candidates.dedup();

    // which narrowing fragments apply to each candidate, a group per distinct answer
    let mut signatures: Vec<(SmallVec<[bool; 8]>, Vec<&'a str>)> = Vec::new();
    for candidate in candidates {
        let signature: SmallVec<[bool; 8]> = narrowing
            .iter()
            .map(|type_condition| {
                *type_condition == candidate || walker.is_possible(type_condition, candidate)
            })
            .collect();
        match signatures
            .iter_mut()
            .find(|(existing, _)| *existing == signature)
        {
            Some((_, types)) => types.push(candidate),
            None => signatures.push((signature, vec![candidate])),
        }
    }

    let mut groups: SmallVec<[TypeGroup<'a>; 1]> = signatures
        .into_iter()
        .map(|(signature, types)| {
            let applies = |type_condition: &str| {
                type_condition == parent_type
                    || narrowing
                        .iter()
                        .position(|narrowed| *narrowed == type_condition)
                        .is_some_and(|index| signature[index])
            };
            TypeGroup {
                types,
                fields: walker.fields(selections, parent_type, &applies),
            }
        })
        .collect();

    let mut fallback = with_fallback.then(|| {
        walker.fields(selections, parent_type, &|type_condition| {
            type_condition == parent_type
        })
    });

    // A field no fragment touches is the same in every group, compiling it once per group would
    // compile its sub-selections over and over, as many times as there are groups at each level
    let first = groups
        .first()
        .map(|group| group.fields.as_slice())
        .unwrap_or_default();
    let shared_keys: Vec<&'a str> = first
        .iter()
        .filter(|field| {
            let same = |fields: &Vec<MergedField<'a>>| fields.iter().any(|other| other.same(field));
            groups[1..].iter().all(|group| same(&group.fields))
                && fallback.as_ref().is_none_or(same)
        })
        .map(|field| field.key)
        .collect();
    let mut shared = Vec::with_capacity(shared_keys.len());
    if !shared_keys.is_empty() {
        let is_shared = |field: &MergedField<'a>| shared_keys.contains(&field.key);
        for group in &mut groups[1..] {
            group.fields.retain(|field| !is_shared(field));
        }
        if let Some(fallback) = &mut fallback {
            fallback.retain(|field| !is_shared(field));
        }
        let (moved, kept) = std::mem::take(&mut groups[0].fields)
            .into_iter()
            .partition(|field| is_shared(field));
        shared = moved;
        groups[0].fields = kept;
    }

    SelectionGroups {
        shared,
        groups,
        fallback,
    }
}

struct Walker<'a> {
    fragments: &'a [FragmentDefinition],
    supergraph: &'a SupergraphState,
}

impl<'a> Walker<'a> {
    fn is_possible(&self, abstract_type: &str, concrete_type: &str) -> bool {
        self.supergraph
            .all_possible_types(abstract_type)
            .is_some_and(|possible_types| possible_types.contains(concrete_type))
    }

    fn fragment(&self, name: &str) -> Option<&'a FragmentDefinition> {
        self.fragments.iter().find(|fragment| fragment.name == name)
    }

    /// Calls `found` with the type condition of every fragment, nested ones too, not those
    /// under a field. Operations are validated, spreads don't cycle.
    fn type_conditions(&self, selection_set: &'a SelectionSet, found: &mut impl FnMut(&'a str)) {
        for item in &selection_set.items {
            match item {
                SelectionItem::Field(_) => {}
                SelectionItem::InlineFragment(fragment) => {
                    found(fragment.type_condition.as_str());
                    self.type_conditions(&fragment.selections, found);
                }
                SelectionItem::FragmentSpread(name) => {
                    let Some(fragment) = self.fragment(name) else {
                        continue;
                    };
                    found(fragment.type_condition.as_str());
                    self.type_conditions(&fragment.selection_set, found);
                }
            }
        }
    }

    fn fields(
        &self,
        selections: &[Scoped<'a>],
        parent_type: &'a str,
        applies: &dyn Fn(&str) -> bool,
    ) -> Vec<MergedField<'a>> {
        let mut merger = FieldMerger::default();
        for selection_set in selections {
            let mut conditions = selection_set.conditions.clone();
            self.collect(
                selection_set.set,
                parent_type,
                applies,
                &mut conditions,
                &mut merger,
            );
        }
        for merged in &mut merger.fields {
            // selected under the same conditions every time, the field's own check covers them
            let selections = &mut merged.selections;
            if selections
                .windows(2)
                .all(|pair| pair[0].conditions == pair[1].conditions)
            {
                selections
                    .iter_mut()
                    .for_each(|selection| selection.conditions.clear());
            }
        }
        merger.fields
    }

    fn collect(
        &self,
        selection_set: &'a SelectionSet,
        parent_type: &'a str,
        applies: &dyn Fn(&str) -> bool,
        conditions: &mut Conditions<'a>,
        merger: &mut FieldMerger<'a>,
    ) {
        for item in &selection_set.items {
            match item {
                SelectionItem::Field(field) => {
                    let pushed = push_condition(conditions, &field.include_if, &field.skip_if);
                    let on_object = matches!(
                        self.supergraph.definitions.get(parent_type),
                        Some(SupergraphDefinition::Object(_))
                    );
                    merger.add(parent_type, on_object, field, conditions);
                    if pushed {
                        conditions.pop();
                    }
                }
                SelectionItem::InlineFragment(fragment) => {
                    if !applies(&fragment.type_condition) {
                        continue;
                    }
                    let pushed =
                        push_condition(conditions, &fragment.include_if, &fragment.skip_if);
                    self.collect(
                        &fragment.selections,
                        &fragment.type_condition,
                        applies,
                        conditions,
                        merger,
                    );
                    if pushed {
                        conditions.pop();
                    }
                }
                SelectionItem::FragmentSpread(name) => {
                    let Some(fragment) = self.fragment(name) else {
                        continue;
                    };
                    if !applies(&fragment.type_condition) {
                        continue;
                    }
                    self.collect(
                        &fragment.selection_set,
                        &fragment.type_condition,
                        applies,
                        conditions,
                        merger,
                    );
                }
            }
        }
    }
}

fn push_condition<'a>(
    conditions: &mut Conditions<'a>,
    include_if: &'a Option<String>,
    skip_if: &'a Option<String>,
) -> bool {
    if include_if.is_none() && skip_if.is_none() {
        return false;
    }
    conditions.push((include_if.as_deref(), skip_if.as_deref()));
    true
}

#[derive(Default)]
struct FieldMerger<'a> {
    fields: Vec<MergedField<'a>>,
}

impl<'a> FieldMerger<'a> {
    /// Merges `field` into the field of its response key, whatever its conditions: a response
    /// holds a key once
    fn add(
        &mut self,
        parent_type: &'a str,
        on_object: bool,
        field: &'a FieldSelection,
        conditions: &Conditions<'a>,
    ) {
        let key = field.selection_identifier();
        // ponytail: linear scan, quadratic in fields per selection set; only `max` with
        // overlapping fragments gets here, once per query shape
        let merged = match self.fields.iter().position(|merged| merged.key == key) {
            Some(index) => {
                let merged = &mut self.fields[index];
                if on_object && !merged.on_object {
                    merged.parent_type = parent_type;
                    merged.on_object = true;
                    merged.field = field;
                }
                if conditions.is_empty() {
                    merged.alternatives.clear();
                } else if !merged.alternatives.is_empty()
                    && !merged.alternatives.contains(conditions)
                {
                    merged.alternatives.push(conditions.clone());
                }
                merged
            }
            None => {
                self.fields.push(MergedField {
                    key,
                    parent_type,
                    on_object,
                    field,
                    alternatives: if conditions.is_empty() {
                        SmallVec::new()
                    } else {
                        smallvec::smallvec![conditions.clone()]
                    },
                    selections: SmallVec::new(),
                });
                self.fields.last_mut().unwrap()
            }
        };
        if !field.selections.is_empty() {
            merged.selections.push(Scoped {
                set: &field.selections,
                conditions: conditions.clone(),
            });
        }
    }
}
