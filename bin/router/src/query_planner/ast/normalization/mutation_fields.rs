//! A mutation's root fields run once each, in order. The planner plans a mutation field per root
//! selection, so the root selections get rearranged here first: a fragment around a few fields
//! is split per field, and the selections of one response key are put together where GraphQL
//! would run the field. `layout` decides where each key runs, `build` writes the fragments.

use super::error::NormalizationError;
use crate::query_planner::ast::{
    selection_item::SelectionItem,
    selection_set::{InlineFragmentSelection, SelectionSet},
};
use std::collections::{HashMap, HashSet};

/// How many conditions the conditional copies of mutation fields in one operation may hold, see
/// `layout`. Saying "every selection before this one is off" splits a copy per condition of each
/// of them that it doesn't settle already, and with independent variables those multiply, so an
/// operation that would need more is turned down before it gets built.
const MAX_CONDITIONS: usize = 1024;

/// How many selections the conditional copies of mutation fields in one operation may hold,
/// counting everything under each copied field, so a big selection can't be copied over and over.
const MAX_COPIED_SELECTIONS: usize = 10_000;

/// The root selections of a mutation, a fragment per field and a response key's selections put
/// together, see the module docs.
pub(super) fn order_root_fields(
    items: Vec<SelectionItem>,
    root_type: &str,
) -> Result<Vec<SelectionItem>, NormalizationError> {
    let mut split = Vec::with_capacity(items.len());
    for item in items {
        split_root_fragment_per_field(item, &mut split);
    }
    // a selection whose conditions contradict each other, like `@include(if: $x) @skip(if: $x)`,
    // never runs, and it has no spot to take
    let items: Vec<SelectionItem> = split
        .into_iter()
        .filter(|item| {
            let literals = conditions(item);
            !contradicts(&literals, &literals)
        })
        .collect();
    match layout(&items)? {
        Some(layout) => Ok(build(items, layout, root_type)),
        None => Ok(items),
    }
}

/// The planner picks one subgraph per root selection, and each mutation field needs its own,
/// as it runs once and in order. A root fragment that kept its @skip/@include can hold a few
/// mutation fields, so it's split into a fragment per field, each with the same condition.
/// `... on Mutation @include(if: $a) { x y }` becomes
/// `... on Mutation @include(if: $a) { x } ... on Mutation @include(if: $a) { y }`.
fn split_root_fragment_per_field(item: SelectionItem, out: &mut Vec<SelectionItem>) {
    let SelectionItem::InlineFragment(fragment) = item else {
        out.push(item);
        return;
    };
    if fragment.selections.items.len() == 1
        && !matches!(
            fragment.selections.items[0],
            SelectionItem::InlineFragment(_)
        )
    {
        out.push(SelectionItem::InlineFragment(fragment));
        return;
    }
    for child in fragment.selections.items {
        let mut pieces = Vec::new();
        split_root_fragment_per_field(child, &mut pieces);
        out.extend(pieces.into_iter().map(|piece| {
            SelectionItem::InlineFragment(InlineFragmentSelection {
                type_condition: fragment.type_condition.clone(),
                selections: SelectionSet { items: vec![piece] },
                skip_if: fragment.skip_if.clone(),
                include_if: fragment.include_if.clone(),
                defer: fragment.defer.clone(),
            })
        }));
    }
}

/// A variable and the value a `@skip`/`@include` needs it to have for a selection to be on.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Literal<'a> {
    variable: &'a str,
    on: bool,
}

impl Literal<'_> {
    fn negated(self) -> Self {
        Literal {
            on: !self.on,
            ..self
        }
    }
}

/// The response key of a root selection, through the fragments around its field.
fn response_key(item: &SelectionItem) -> Option<&str> {
    match item {
        SelectionItem::Field(field) => Some(field.selection_identifier()),
        SelectionItem::InlineFragment(fragment) => match fragment.selections.items.as_slice() {
            [only] => response_key(only),
            _ => None,
        },
        SelectionItem::FragmentSpread(_) => None,
    }
}

/// What has to hold for a root selection to be on: every `@include` variable true and every
/// `@skip` variable false, on the fragments around its field and on the field.
fn conditions(item: &SelectionItem) -> Vec<Literal<'_>> {
    fn collect<'a>(item: &'a SelectionItem, out: &mut Vec<Literal<'a>>) {
        let (include_if, skip_if) = match item {
            SelectionItem::Field(field) => (&field.include_if, &field.skip_if),
            SelectionItem::InlineFragment(fragment) => {
                if let [only] = fragment.selections.items.as_slice() {
                    collect(only, out);
                }
                (&fragment.include_if, &fragment.skip_if)
            }
            SelectionItem::FragmentSpread(_) => return,
        };
        let literals = include_if
            .as_deref()
            .map(|variable| Literal { variable, on: true })
            .into_iter()
            .chain(skip_if.as_deref().map(|variable| Literal {
                variable,
                on: false,
            }));
        for literal in literals {
            if !out.contains(&literal) {
                out.push(literal);
            }
        }
    }
    let mut out = Vec::new();
    collect(item, &mut out);
    out
}

/// What goes at a spot: selections moved there, they go nowhere else, or copies under
/// conditions, as one selection can be in several.
enum Placed {
    Together(Vec<usize>),
    Branch {
        conditions: Vec<(String, bool)>,
        selections: Vec<usize>,
    },
}

/// For each spot, what goes there, and which selections go only in those, not at their own spot.
struct Layout {
    at_spot: Vec<Vec<Placed>>,
    placed: Vec<bool>,
}

/// A mutation field runs once per response key, however many times it's selected: GraphQL drops
/// the selections a `@skip`/`@include` turns off, then collects the rest of `create` into one
/// field, run at the spot of the first one that's left. This works out where each key's
/// selections go. `None` when every key is there once, nothing moves.
///
/// With nothing but other selections of the same key between them, the spot is the same
/// whichever is on, so they go in one fragment without a condition at the first one's spot,
/// each keeping its own `@skip`/`@include`. The same when the first one is always on.
///
/// Otherwise the spot depends on the variables: in `create @include(if: $b) count create`,
/// `create` runs before `count` with `$b`, after it without. So the field goes at each spot
/// where it can be first, under the condition that a selection there is on and every one
/// before it is off, with the selections from there on. The conditions don't overlap, so it
/// still runs once.
fn layout(items: &[SelectionItem]) -> Result<Option<Layout>, NormalizationError> {
    // nearly always every key is there once
    let mut seen = HashSet::with_capacity(items.len());
    if items
        .iter()
        .filter_map(response_key)
        .all(|key| seen.insert(key))
    {
        return Ok(None);
    }
    // the spots of each key, in order
    let mut spots_of: HashMap<&str, Vec<usize>> = HashMap::with_capacity(seen.len());
    for (index, item) in items.iter().enumerate() {
        if let Some(key) = response_key(item) {
            spots_of.entry(key).or_default().push(index);
        }
    }
    let mut conditions_left = MAX_CONDITIONS;
    let mut selections_left = MAX_COPIED_SELECTIONS;
    let too_many = |key: &str| NormalizationError::TooManyConditionalSelections {
        response_key: key.to_string(),
    };

    let mut at_spot: Vec<Vec<Placed>> = (0..items.len()).map(|_| Vec::new()).collect();
    let mut placed = vec![false; items.len()];
    for (first, item) in items.iter().enumerate() {
        // its key's first one, when the key is there more than once
        let Some(key) = response_key(item) else {
            continue;
        };
        let Some(occurrences) = spots_of.remove(key).filter(|spots| spots.len() > 1) else {
            continue;
        };
        for &index in &occurrences {
            placed[index] = true;
        }
        let selection_conditions: Vec<Vec<Literal>> = occurrences
            .iter()
            .map(|&index| conditions(&items[index]))
            .collect();
        // where each one would run when first: its own spot, or the first one's when only
        // the same key sits in between
        let mut spot = first;
        let spots: Vec<usize> = occurrences
            .iter()
            .enumerate()
            .map(|(position, &index)| {
                if position > 0 && occurrences[position - 1] != index - 1 {
                    spot = index;
                }
                spot
            })
            .collect();
        let one_spot = spots.iter().all(|&spot| spot == first)
            || spots
                .iter()
                .zip(&selection_conditions)
                .any(|(&spot, conditions)| spot == first && conditions.is_empty());
        if one_spot {
            at_spot[first].push(Placed::Together(occurrences));
            continue;
        }
        for (position, conditions) in selection_conditions.iter().enumerate() {
            let branches = first_on_branches(
                &selection_conditions[..position],
                conditions,
                conditions_left,
            )
            .ok_or_else(|| too_many(key))?;
            for branch in &branches {
                // the ones after it that this branch doesn't turn off, they merge into it
                let merged: Vec<usize> = (position..occurrences.len())
                    .filter(|&later| !contradicts(branch, &selection_conditions[later]))
                    .collect();
                if merged.is_empty() {
                    continue;
                }
                // what the copies hold, every selection under them, not only the root ones
                let copied: usize = merged
                    .iter()
                    .map(|&later| selection_count(&items[occurrences[later]]))
                    .sum();
                conditions_left = conditions_left
                    .checked_sub(branch.len())
                    .ok_or_else(|| too_many(key))?;
                selections_left = selections_left
                    .checked_sub(copied)
                    .ok_or_else(|| too_many(key))?;
                // a condition every copied selection needs anyway doesn't have to be said again
                let wrapper = branch
                    .iter()
                    .filter(|condition| {
                        !merged
                            .iter()
                            .all(|&later| selection_conditions[later].contains(condition))
                    })
                    .map(|literal| (literal.variable.to_string(), literal.on))
                    .collect();
                at_spot[spots[position]].push(Placed::Branch {
                    conditions: wrapper,
                    selections: merged.iter().map(|&later| occurrences[later]).collect(),
                });
            }
            // a selection that's always on is first whenever the ones before are off
            if conditions.is_empty() {
                break;
            }
        }
    }
    Ok(Some(Layout { at_spot, placed }))
}

/// The root selections laid out the way `layout` says.
fn build(items: Vec<SelectionItem>, layout: Layout, root_type: &str) -> Vec<SelectionItem> {
    // what goes at a spot once the copies are made: selections to move there, or a copy
    enum Ready {
        Move(Vec<usize>),
        Copy(SelectionItem),
    }
    let Layout { at_spot, placed } = layout;
    // the copies first, they read selections that get moved below
    let at_spot: Vec<Vec<Ready>> = at_spot
        .into_iter()
        .map(|placements| {
            placements
                .into_iter()
                .map(|placement| match placement {
                    Placed::Together(selections) => Ready::Move(selections),
                    Placed::Branch {
                        conditions,
                        selections,
                    } => Ready::Copy(wrap(
                        root_type,
                        &conditions,
                        selections
                            .iter()
                            .map(|&index| items[index].clone())
                            .collect(),
                    )),
                })
                .collect()
        })
        .collect();
    // an `Option` per selection, so the ones that go together can be moved out of order
    let mut items: Vec<Option<SelectionItem>> = items.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(items.len());
    for (index, placements) in at_spot.into_iter().enumerate() {
        if !placed[index] {
            out.extend(items[index].take());
        }
        for placement in placements {
            out.push(match placement {
                Ready::Move(selections) => wrap(
                    root_type,
                    &[],
                    selections
                        .iter()
                        .filter_map(|&index| items[index].take())
                        .collect(),
                ),
                Ready::Copy(copy) => copy,
            });
        }
    }
    out
}

/// `items` in a fragment on the root type under `conditions`, a fragment per condition.
fn wrap(
    root_type: &str,
    conditions: &[(String, bool)],
    items: Vec<SelectionItem>,
) -> SelectionItem {
    let mut item = SelectionItem::InlineFragment(InlineFragmentSelection {
        type_condition: root_type.to_string(),
        selections: SelectionSet { items },
        skip_if: None,
        include_if: None,
        defer: None,
    });
    for (variable, on) in conditions.iter().rev() {
        item = SelectionItem::InlineFragment(InlineFragmentSelection {
            type_condition: root_type.to_string(),
            selections: SelectionSet { items: vec![item] },
            skip_if: (!on).then(|| variable.clone()),
            include_if: on.then(|| variable.clone()),
            defer: None,
        });
    }
    item
}

/// How many selections `item` is, with everything under it.
fn selection_count(item: &SelectionItem) -> usize {
    1 + match item {
        SelectionItem::Field(field) => field.selections.items.iter().map(selection_count).sum(),
        SelectionItem::InlineFragment(fragment) => {
            fragment.selections.items.iter().map(selection_count).sum()
        }
        SelectionItem::FragmentSpread(_) => 0,
    }
}

/// Whether `branch` turns off a selection that needs `conditions`.
fn contradicts(branch: &[Literal], conditions: &[Literal]) -> bool {
    conditions
        .iter()
        .any(|literal| branch.contains(&literal.negated()))
}

/// The ways a selection that needs `own` is the first one on: it's on and every selection in
/// `before` is off. Each way is a list of variables and the value they need, and no two can hold
/// at once, so the field runs once. `None` when they'd hold more than `budget` conditions.
///
/// Settled cases cost nothing: a selection before that a way already turns off adds nothing, and
/// a way that already turns it on is dropped. Otherwise it's off when one of its other conditions
/// fails, so the way splits: the first of them off, or it on and the second off, and so on.
fn first_on_branches<'a>(
    before: &[Vec<Literal<'a>>],
    own: &[Literal<'a>],
    budget: usize,
) -> Option<Vec<Vec<Literal<'a>>>> {
    let mut branches = vec![own.to_vec()];
    for earlier in before {
        let mut next = Vec::with_capacity(branches.len());
        let mut size = 0usize;
        for branch in branches {
            if contradicts(&branch, earlier) {
                size += branch.len();
                next.push(branch);
                continue;
            }
            let mut prefix = branch;
            let rest: Vec<Literal> = earlier
                .iter()
                .copied()
                .filter(|condition| !prefix.contains(condition))
                .collect();
            for literal in rest {
                // checked before each one gets made, so nothing past the cap gets built
                size += prefix.len() + 1;
                if size > budget {
                    return None;
                }
                let mut split = prefix.clone();
                split.push(literal.negated());
                next.push(split);
                prefix.push(literal);
            }
            // with nothing left, `earlier` is on whenever this way holds, it never gets here
        }
        if size > budget {
            return None;
        }
        branches = next;
        if branches.is_empty() {
            break;
        }
    }
    Some(branches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::ast::selection_set::FieldSelection;

    /// GraphQL's field collection on the root selections under `on` (the variables that are
    /// true): each response key in the order it first runs, with the names of the leaves merged
    /// into it, in order.
    fn collect(items: &[SelectionItem], on: &dyn Fn(&str) -> bool) -> Vec<(String, Vec<String>)> {
        fn walk(
            items: &[SelectionItem],
            on: &dyn Fn(&str) -> bool,
            out: &mut Vec<(String, Vec<String>)>,
        ) {
            for item in items {
                let (skip_if, include_if) = match item {
                    SelectionItem::Field(field) => (&field.skip_if, &field.include_if),
                    SelectionItem::InlineFragment(fragment) => {
                        (&fragment.skip_if, &fragment.include_if)
                    }
                    SelectionItem::FragmentSpread(_) => unreachable!("not generated"),
                };
                if skip_if.as_deref().is_some_and(on)
                    || include_if.as_deref().is_some_and(|v| !on(v))
                {
                    continue;
                }
                match item {
                    SelectionItem::Field(field) => {
                        let leaves = field.selections.items.iter().map(|leaf| match leaf {
                            SelectionItem::Field(leaf) => leaf.name.clone(),
                            _ => unreachable!("not generated"),
                        });
                        let key = field.selection_identifier();
                        match out.iter_mut().find(|(seen, _)| seen == key) {
                            Some((_, merged)) => merged.extend(leaves),
                            None => out.push((key.to_string(), leaves.collect())),
                        }
                    }
                    SelectionItem::InlineFragment(fragment) => {
                        walk(&fragment.selections.items, on, out)
                    }
                    SelectionItem::FragmentSpread(_) => unreachable!("not generated"),
                }
            }
        }
        let mut out = Vec::new();
        walk(items, on, &mut out);
        out
    }

    fn field(name: &str, leaf: String, condition: Option<(&str, bool)>) -> SelectionItem {
        let leaf = SelectionItem::Field(FieldSelection {
            name: leaf,
            selections: SelectionSet::default(),
            alias: None,
            arguments: None,
            skip_if: None,
            include_if: None,
            omit_from_response: false,
        });
        SelectionItem::Field(FieldSelection {
            name: name.to_string(),
            selections: SelectionSet { items: vec![leaf] },
            alias: None,
            arguments: None,
            skip_if: condition.filter(|(_, on)| !on).map(|(v, _)| v.to_string()),
            include_if: condition.filter(|(_, on)| *on).map(|(v, _)| v.to_string()),
            omit_from_response: false,
        })
    }

    fn fragment(items: Vec<SelectionItem>, condition: Option<(&str, bool)>) -> SelectionItem {
        SelectionItem::InlineFragment(InlineFragmentSelection {
            type_condition: "Mutation".to_string(),
            selections: SelectionSet { items },
            skip_if: condition.filter(|(_, on)| !on).map(|(v, _)| v.to_string()),
            include_if: condition.filter(|(_, on)| *on).map(|(v, _)| v.to_string()),
            defer: None,
        })
    }

    /// Every list of up to `length` root selections built from `shapes`, checked under every
    /// value of `variables`: the fields run in the same order, with the same selections merged
    /// into each, as GraphQL runs the operation as written.
    fn check_all(variables: &[&str], length: usize, wrapped: bool) {
        let mut conditions: Vec<Option<(&str, bool)>> = vec![None];
        for variable in variables {
            conditions.push(Some((variable, true)));
            conditions.push(Some((variable, false)));
        }
        let wraps: Vec<Option<Option<(&str, bool)>>> = if wrapped {
            [None, Some(None)]
                .into_iter()
                .chain(conditions[1..].iter().map(|c| Some(*c)))
                .collect()
        } else {
            vec![None]
        };
        // one selection: its key, its own condition, and the fragment around it, if any
        let mut shapes = vec![];
        for key in ["a", "b"] {
            for condition in &conditions {
                for wrap in &wraps {
                    shapes.push((key, *condition, *wrap));
                }
            }
        }
        let mut checked = 0;
        for size in 1..=length {
            let mut picks = vec![0usize; size];
            loop {
                let items: Vec<SelectionItem> = picks
                    .iter()
                    .enumerate()
                    .map(|(index, &pick)| {
                        let (key, condition, wrap) = shapes[pick];
                        let item = field(key, format!("s{index}"), condition);
                        match wrap {
                            Some(condition) => fragment(vec![item], condition),
                            None => item,
                        }
                    })
                    .collect();
                let ordered = order_root_fields(items.clone(), "Mutation")
                    .unwrap_or_else(|err| panic!("{err} for {items:?}"));
                for values in 0..1usize << variables.len() {
                    let on = |variable: &str| {
                        let at = variables.iter().position(|v| *v == variable).unwrap();
                        values & (1 << at) != 0
                    };
                    assert_eq!(
                        collect(&ordered, &on),
                        collect(&items, &on),
                        "{items:?}\nbecame\n{ordered:?}\nwith {values:b}"
                    );
                }
                checked += 1;
                // the next list, like counting in base `shapes.len()`
                let Some(at) = picks.iter().rposition(|&pick| pick + 1 < shapes.len()) else {
                    break;
                };
                picks[at] += 1;
                picks[at + 1..].iter_mut().for_each(|pick| *pick = 0);
            }
        }
        assert_eq!(
            checked,
            (1..=length)
                .map(|size| shapes.len().pow(size as u32))
                .sum::<usize>()
        );
    }

    #[test]
    fn every_order_of_two_variables_runs_as_written() {
        check_all(&["x", "y"], 4, false);
    }

    #[test]
    fn every_order_of_three_variables_runs_as_written() {
        check_all(&["x", "y", "z"], 3, false);
    }

    #[test]
    fn every_order_in_conditional_fragments_runs_as_written() {
        check_all(&["x", "y"], 3, true);
    }
}
