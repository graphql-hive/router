//! Reading a fetch's operation: its query selection set, its fragments, and each selection with
//! a fragment spread looked up. The cache's walks over an operation (its hints, its tags, and
//! the explanation) all read it through here, each building what it needs.

use ahash::HashMap as AHashMap;
use graphql_tools::parser::query::{
    Definition, Document, Field, OperationDefinition, Selection, SelectionSet, TypeCondition,
};

pub type Set<'d> = SelectionSet<'d, &'d str>;

/// An operation's query selection set and its fragments.
pub struct Operation<'d> {
    /// `None` for a mutation, a subscription, or a document without an operation.
    pub root: Option<&'d Set<'d>>,
    pub fragments: Fragments<'d>,
}

impl<'d> Operation<'d> {
    pub fn of(document: &'d Document<'d, &'d str>) -> Self {
        let mut root = None;
        let mut fragments = AHashMap::default();
        for definition in &document.definitions {
            match definition {
                Definition::Fragment(fragment) => {
                    let TypeCondition::On(condition) = fragment.type_condition;
                    fragments.insert(fragment.name, (condition, &fragment.selection_set));
                }
                Definition::Operation(OperationDefinition::Query(query)) => {
                    root = Some(&query.selection_set);
                }
                Definition::Operation(OperationDefinition::SelectionSet(set)) => root = Some(set),
                _ => {}
            }
        }
        Self {
            root,
            fragments: Fragments(fragments),
        }
    }
}

/// Fragment definitions by name: their type condition and selections.
#[derive(Default)]
pub struct Fragments<'d>(AHashMap<&'d str, (&'d str, &'d Set<'d>)>);

/// One selection of a set.
pub enum Selected<'d> {
    Field(&'d Field<'d, &'d str>),
    /// An inline fragment, `condition` is `None` when it has none.
    Inline {
        condition: Option<&'d str>,
        set: &'d Set<'d>,
    },
    /// A fragment spread, with its definition.
    Spread {
        name: &'d str,
        condition: &'d str,
        set: &'d Set<'d>,
    },
    /// A spread of a fragment the document doesn't define.
    Unknown(&'d str),
}

impl<'d> Fragments<'d> {
    /// Each selection of `set`, in order, a spread looked up.
    pub fn selections<'s>(&'s self, set: &'d Set<'d>) -> impl Iterator<Item = Selected<'d>> + 's
    where
        'd: 's,
    {
        set.items.iter().map(move |selection| match selection {
            Selection::Field(field) => Selected::Field(field),
            Selection::InlineFragment(inline) => Selected::Inline {
                condition: inline
                    .type_condition
                    .as_ref()
                    .map(|TypeCondition::On(name)| *name),
                set: &inline.selection_set,
            },
            Selection::FragmentSpread(spread) => match self.0.get(spread.fragment_name) {
                Some(&(condition, set)) => Selected::Spread {
                    name: spread.fragment_name,
                    condition,
                    set,
                },
                None => Selected::Unknown(spread.fragment_name),
            },
        })
    }
}
