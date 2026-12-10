//! Selections are stored in one flat array. Child selections are stored next to each other and
//! referenced by a range.
//!
//! Field names, aliases, and type names are stored separately and referenced by small IDs.
//!
//! `RequiresSelection` provides a view over this stored data and is shared by execution,
//! serialization, and printing.
//!
//! The serialized JSON is part of the query-plan format the node addon exposes.

use std::{fmt, num::NonZeroU32};

use serde::{
    de::{Deserialize, Deserializer},
    ser::{SerializeSeq, Serializer},
    Serialize,
};

use crate::query_planner::planner::doc::{Doc, Range, Sel};
use crate::query_planner::utils::pretty_display::{get_indent, PrettyDisplay};

#[derive(Clone, Debug, Default)]
pub struct RequiresSelectionSet {
    names: Box<[Box<str>]>,
    nodes: Box<[StoredSelection]>,
    root_len: u32,
}

#[derive(Clone, Copy)]
pub struct RequiresSelectionSetRef<'a> {
    owner: &'a RequiresSelectionSet,
    range: SelectionRange,
}

#[derive(Serialize)]
#[serde(tag = "kind")]
pub enum RequiresSelection<'a> {
    #[serde(rename_all = "camelCase")]
    Field {
        name: &'a str,
        #[serde(skip_serializing_if = "RequiresSelectionSetRef::is_empty")]
        selections: RequiresSelectionSetRef<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        alias: Option<&'a str>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        omit_from_response: bool,
    },
    #[serde(rename_all = "camelCase")]
    InlineFragment {
        type_condition: &'a str,
        selections: RequiresSelectionSetRef<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        skip_if: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        include_if: Option<&'a str>,
    },
}

impl<'a> RequiresSelectionSetRef<'a> {
    pub fn is_empty(&self) -> bool {
        self.range.len == 0
    }

    pub fn len(&self) -> usize {
        self.range.len as usize
    }

    pub fn iter(&self) -> impl Iterator<Item = RequiresSelection<'a>> + 'a {
        let owner = self.owner;
        self.range.indices().map(move |i| owner.selection(i))
    }
}

impl RequiresSelectionSet {
    pub fn root_selections(&self) -> RequiresSelectionSetRef<'_> {
        self.selections(SelectionRange {
            start: 0,
            len: self.root_len,
        })
    }

    fn selections(&self, range: SelectionRange) -> RequiresSelectionSetRef<'_> {
        RequiresSelectionSetRef { owner: self, range }
    }

    fn opt_name(&self, id: Option<NameId>) -> Option<&str> {
        id.map(|id| self.name(id))
    }

    fn name(&self, id: NameId) -> &str {
        &self.names[id.index()]
    }

    fn selection(&self, i: usize) -> RequiresSelection<'_> {
        match &self.nodes[i] {
            StoredSelection::Field {
                name,
                alias,
                children,
                omit_from_response,
            } => RequiresSelection::Field {
                name: self.name(*name),
                selections: self.selections(*children),
                alias: self.opt_name(*alias),
                omit_from_response: *omit_from_response,
            },
            StoredSelection::InlineFragment {
                type_condition,
                skip_if,
                include_if,
                children,
            } => RequiresSelection::InlineFragment {
                type_condition: self.name(*type_condition),
                selections: self.selections(*children),
                skip_if: self.opt_name(*skip_if),
                include_if: self.opt_name(*include_if),
            },
        }
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NameId(NonZeroU32);

impl NameId {
    fn new(index: usize) -> Self {
        let raw = u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_add(1))
            .and_then(NonZeroU32::new)
            .expect("name table outgrew u32");
        Self(raw)
    }

    fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
struct SelectionRange {
    start: u32,
    len: u32,
}

impl SelectionRange {
    fn indices(self) -> std::ops::Range<usize> {
        let start = self.start as usize;
        start..start + self.len as usize
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StoredSelection {
    Field {
        name: NameId,
        alias: Option<NameId>,
        children: SelectionRange,
        omit_from_response: bool,
    },
    InlineFragment {
        type_condition: NameId,
        skip_if: Option<NameId>,
        include_if: Option<NameId>,
        children: SelectionRange,
    },
}

impl StoredSelection {
    fn set_children(&mut self, range: SelectionRange) {
        let (Self::Field { children, .. } | Self::InlineFragment { children, .. }) = self;
        *children = range;
    }
}

impl RequiresSelectionSet {
    /// The selections of `set` in `doc`: fields (aliased or not) and typed inline fragments.
    /// `None` for what requires don't have: a fragment spread, an untyped inline fragment or a
    /// directive.
    pub fn from_doc(doc: &Doc, set: Range) -> Option<Self> {
        let mut names: Vec<Box<str>> = Vec::new();
        let mut nodes: Vec<StoredSelection> = Vec::new();
        let mut pending: Vec<(usize, Range)> = Vec::new();
        let mut intern = |value: &str| match names.iter().position(|n| &**n == value) {
            Some(i) => NameId::new(i),
            None => {
                names.push(value.into());
                NameId::new(names.len() - 1)
            }
        };
        let mut append = |nodes: &mut Vec<StoredSelection>,
                          pending: &mut Vec<(usize, Range)>,
                          set: Range|
         -> Option<SelectionRange> {
            let start = u32::try_from(nodes.len()).expect("node array outgrew u32");
            for &sel in doc.set(set) {
                if !doc.sel_dirs(sel).is_empty() {
                    return None;
                }
                let at = nodes.len();
                let (node, children) = match sel {
                    Sel::Field(i) => {
                        let field = &doc.fields[i as usize];
                        let node = StoredSelection::Field {
                            name: intern(field.name),
                            alias: field.alias.map(&mut intern),
                            children: SelectionRange::default(),
                            omit_from_response: false,
                        };
                        (node, (field.set.0 < field.set.1).then_some(field.set))
                    }
                    Sel::Inline(i) => {
                        let inline = &doc.inlines[i as usize];
                        let node = StoredSelection::InlineFragment {
                            type_condition: intern(inline.cond?),
                            skip_if: None,
                            include_if: None,
                            children: SelectionRange::default(),
                        };
                        (node, Some(inline.set))
                    }
                    Sel::Spread(_) => return None,
                };
                nodes.push(node);
                if let Some(children) = children {
                    pending.push((at, children));
                }
            }
            let end = u32::try_from(nodes.len()).expect("node array outgrew u32");
            Some(SelectionRange {
                start,
                len: end - start,
            })
        };
        let roots = append(&mut nodes, &mut pending, set)?;
        let mut cursor = 0;
        while let Some(&(at, set)) = pending.get(cursor) {
            cursor += 1;
            let children = append(&mut nodes, &mut pending, set)?;
            nodes[at].set_children(children);
        }
        Some(Self {
            names: names.into_boxed_slice(),
            nodes: nodes.into_boxed_slice(),
            root_len: roots.len,
        })
    }
}

impl Serialize for RequiresSelectionSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.root_selections().serialize(serializer)
    }
}

impl Serialize for RequiresSelectionSetRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        for i in self.range.indices() {
            seq.serialize_element(&self.owner.selection(i))?;
        }
        seq.end()
    }
}

/// The JSON a [`RequiresSelection`] is written as, read back
#[derive(serde::Deserialize)]
#[serde(tag = "kind")]
enum Written {
    #[serde(rename_all = "camelCase")]
    Field {
        name: String,
        #[serde(default)]
        selections: Vec<Written>,
        alias: Option<String>,
        #[serde(default)]
        omit_from_response: bool,
    },
    #[serde(rename_all = "camelCase")]
    InlineFragment {
        type_condition: String,
        #[serde(default)]
        selections: Vec<Written>,
        skip_if: Option<String>,
        include_if: Option<String>,
    },
}

impl<'de> Deserialize<'de> for RequiresSelectionSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let roots = Vec::<Written>::deserialize(deserializer)?;
        let mut names: Vec<Box<str>> = Vec::new();
        let mut nodes: Vec<StoredSelection> = Vec::new();
        let mut intern = |value: String| match names.iter().position(|n| **n == *value) {
            Some(i) => NameId::new(i),
            None => {
                names.push(value.into());
                NameId::new(names.len() - 1)
            }
        };
        // siblings next to each other, children after them, like `from_doc`
        let mut pending: Vec<(Option<usize>, Vec<Written>)> = vec![(None, roots)];
        let mut root_len = 0;
        let mut cursor = 0;
        while cursor < pending.len() {
            let (parent, items) = std::mem::take(&mut pending[cursor]);
            cursor += 1;
            let start = u32::try_from(nodes.len()).expect("node array outgrew u32");
            for item in items {
                let at = nodes.len();
                let children = match item {
                    Written::Field {
                        name,
                        selections,
                        alias,
                        omit_from_response,
                    } => {
                        nodes.push(StoredSelection::Field {
                            name: intern(name),
                            alias: alias.map(&mut intern),
                            children: SelectionRange::default(),
                            omit_from_response,
                        });
                        selections
                    }
                    Written::InlineFragment {
                        type_condition,
                        selections,
                        skip_if,
                        include_if,
                    } => {
                        nodes.push(StoredSelection::InlineFragment {
                            type_condition: intern(type_condition),
                            skip_if: skip_if.map(&mut intern),
                            include_if: include_if.map(&mut intern),
                            children: SelectionRange::default(),
                        });
                        selections
                    }
                };
                if !children.is_empty() {
                    pending.push((Some(at), children));
                }
            }
            let range = SelectionRange {
                start,
                len: u32::try_from(nodes.len()).expect("node array outgrew u32") - start,
            };
            match parent {
                Some(at) => nodes[at].set_children(range),
                None => root_len = range.len,
            }
        }
        Ok(Self {
            names: names.into_boxed_slice(),
            nodes: nodes.into_boxed_slice(),
            root_len,
        })
    }
}

impl PrettyDisplay for RequiresSelectionSet {
    fn pretty_fmt(&self, f: &mut fmt::Formatter<'_>, depth: usize) -> fmt::Result {
        self.pretty_slice(f, self.root_selections(), depth)
    }
}

impl RequiresSelectionSet {
    fn pretty_slice(
        &self,
        f: &mut fmt::Formatter<'_>,
        slice: RequiresSelectionSetRef<'_>,
        depth: usize,
    ) -> fmt::Result {
        let indent = get_indent(depth);
        for i in slice.range.indices() {
            match self.selection(i) {
                RequiresSelection::Field {
                    name,
                    selections,
                    alias,
                    ..
                } => {
                    if let Some(alias) = alias {
                        write!(f, "{indent}{alias}: ")?;
                    } else {
                        write!(f, "{indent}")?;
                    }
                    write!(f, "{name}")?;
                    if selections.is_empty() {
                        writeln!(f)?;
                        continue;
                    }
                    writeln!(f, " {{")?;
                    self.pretty_slice(f, selections, depth + 1)?;
                    writeln!(f, "{indent}}}")?;
                }
                RequiresSelection::InlineFragment {
                    type_condition,
                    selections,
                    skip_if,
                    include_if,
                } => {
                    write!(f, "{indent}... on {type_condition} ")?;
                    if let Some(skip_if) = skip_if {
                        write!(f, "@skip(if: ${skip_if}) ")?;
                    }
                    if let Some(include_if) = include_if {
                        write!(f, "@include(if: ${include_if}) ")?;
                    }
                    writeln!(f, "{{")?;
                    self.pretty_slice(f, selections, depth + 1)?;
                    writeln!(f, "{indent}}}")?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::planner::doc;

    fn requires(text: &str) -> RequiresSelectionSet {
        let text = format!("{{{text}}}");
        let parsed = doc::parse(&text).expect("parses");
        RequiresSelectionSet::from_doc(&parsed, parsed.ops[0].set).expect("a requires selection")
    }

    fn json<T: Serialize>(value: &T) -> String {
        serde_json::to_string(value).expect("serializes")
    }

    #[test]
    fn writes_the_plan_json() {
        insta::assert_snapshot!(
            json(&requires("__typename ... on Product { upc dims { size } } alias: id")),
            @r#"[{"kind":"Field","name":"__typename"},{"kind":"InlineFragment","typeCondition":"Product","selections":[{"kind":"Field","name":"upc"},{"kind":"Field","name":"dims","selections":[{"kind":"Field","name":"size"}]}]},{"kind":"Field","name":"id","alias":"alias"}]"#
        );
    }

    #[test]
    fn reads_back_what_it_writes() {
        let written = r#"[{"kind":"Field","name":"a","omitFromResponse":true},{"kind":"InlineFragment","typeCondition":"T","selections":[{"kind":"Field","name":"b","selections":[{"kind":"Field","name":"d"}],"alias":"c"}],"skipIf":"s","includeIf":"i"}]"#;
        let read: RequiresSelectionSet = serde_json::from_str(written).expect("reads");
        assert_eq!(json(&read), written);
        for text in [
            "id",
            "a { b { c } d } e { f } ... on T { g { h } }",
            "x: id ... on A { y }",
        ] {
            let set = requires(text);
            let read: RequiresSelectionSet = serde_json::from_str(&json(&set)).expect("reads");
            assert_eq!(json(&read), json(&set), "{text}");
        }
    }

    #[test]
    fn has_no_spreads_or_directives() {
        for text in [
            "...F",
            "... @skip(if: $s) { a }",
            "a @include(if: $i)",
            "... { a }",
        ] {
            let source = format!("{{{text}}}");
            let parsed = doc::parse(&source).expect("parses");
            assert!(
                RequiresSelectionSet::from_doc(&parsed, parsed.ops[0].set).is_none(),
                "{text}"
            );
        }
    }

    #[test]
    fn response_key_prefers_the_alias() {
        let compact = requires("alias: id plain");
        let keys: Vec<_> = compact
            .root_selections()
            .iter()
            .map(|item| match item {
                RequiresSelection::Field { name, alias, .. } => {
                    (name.to_string(), alias.unwrap_or(name).to_string())
                }
                _ => panic!("expected fields"),
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                ("id".to_string(), "alias".to_string()),
                ("plain".to_string(), "plain".to_string()),
            ]
        );
    }

    #[test]
    fn nesting_survives_the_flattening() {
        let compact = requires("a { b { c } d } e { f } ... on T { g { h } }");
        let mut shape = Vec::new();
        fn walk(slice: RequiresSelectionSetRef<'_>, depth: usize, out: &mut Vec<(usize, String)>) {
            for item in slice.iter() {
                match item {
                    RequiresSelection::Field {
                        name, selections, ..
                    } => {
                        out.push((depth, name.to_string()));
                        walk(selections, depth + 1, out);
                    }
                    RequiresSelection::InlineFragment {
                        type_condition,
                        selections,
                        ..
                    } => {
                        out.push((depth, format!("...on {type_condition}")));
                        walk(selections, depth + 1, out);
                    }
                }
            }
        }
        walk(compact.root_selections(), 0, &mut shape);
        assert_eq!(
            shape,
            vec![
                (0, "a".into()),
                (1, "b".into()),
                (2, "c".into()),
                (1, "d".into()),
                (0, "e".into()),
                (1, "f".into()),
                (0, "...on T".into()),
                (1, "g".into()),
                (2, "h".into()),
            ]
        );
    }

    #[test]
    fn name_ids_check_the_index_boundary() {
        for index in [0, u32::MAX as usize - 1] {
            assert_eq!(NameId::new(index).index(), index);
        }
        for index in [u32::MAX as usize, usize::MAX] {
            assert!(std::panic::catch_unwind(|| NameId::new(index)).is_err());
        }
    }

    #[test]
    fn stays_small() {
        assert_eq!(std::mem::size_of::<Option<NameId>>(), 4);
        assert!(
            std::mem::size_of::<StoredSelection>() <= 24,
            "stored selection grew to {} B; this type should stay small",
            std::mem::size_of::<StoredSelection>()
        );
    }
}
