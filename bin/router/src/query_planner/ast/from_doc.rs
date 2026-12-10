//! The router's AST read off a parsed operation document

use std::collections::BTreeMap;

use crate::pipeline::validation::fast::fmt::positions;
use crate::query_planner::ast::arguments::ArgumentsMap;
use crate::query_planner::ast::document::Document;
use crate::query_planner::ast::fragment::FragmentDefinition;
use crate::query_planner::ast::operation::{OperationDefinition, VariableDefinition};
use crate::query_planner::ast::selection_item::SelectionItem;
use crate::query_planner::ast::selection_set::{
    DeferMarker, FieldSelection, InlineFragmentSelection, SelectionSet,
};
use crate::query_planner::ast::value::Value;
use crate::query_planner::planner::doc::{self, Doc, OpKind, Sel};
use crate::query_planner::state::supergraph_state::OperationKind;

/// The document's one operation with its fragments. `None` when there's more than one
/// operation, or an inline fragment without a type condition (the AST needs one). With
/// `client`, also `None` for a root field that starts with `__` (introspection is answered apart
/// from the plan).
///
/// `...F @include(if: $x)` becomes `... on T @include(if: $x) { ...F }`, T being F's type: the
/// same selection, in a shape the AST keeps the directives of.
pub fn document(doc: &Doc<'_>, client: bool) -> Option<Document> {
    let mut ops = doc.defs.iter().filter_map(|d| match d {
        doc::Def::Op(i) => Some(&doc.ops[*i as usize]),
        doc::Def::Frag(_) => None,
    });
    let op = ops.next()?;
    if ops.next().is_some() {
        return None;
    }
    if client && asks_introspection(doc, op.set, &mut Vec::new()) {
        return None;
    }
    let vars = doc.vars(op.vars);
    let operation = OperationDefinition {
        name: op.name.map(str::to_string),
        operation_kind: Some(match op.kind {
            OpKind::Shorthand | OpKind::Query => OperationKind::Query,
            OpKind::Mutation => OperationKind::Mutation,
            OpKind::Subscription => OperationKind::Subscription,
        }),
        variable_definitions: (!vars.is_empty()).then(|| {
            vars.iter()
                .map(|v| VariableDefinition {
                    name: v.name.to_string(),
                    variable_type: (&v.ty).into(),
                    default_value: v.default.as_ref().map(|d| value(doc, d)),
                })
                .collect()
        }),
        selection_set: selection_set(doc, op.set)?,
    };
    let mut fragments = Vec::with_capacity(doc.frags.len());
    for f in &doc.frags {
        fragments.push(FragmentDefinition {
            name: f.name.to_string(),
            type_condition: f.cond.to_string(),
            selection_set: selection_set(doc, f.set)?,
        });
    }
    Some(Document {
        operation,
        fragments,
    })
}

/// A selection set in the AST, `None` for an inline fragment without a type condition
pub fn selection_set(doc: &Doc<'_>, set: doc::Range) -> Option<SelectionSet> {
    let sels = doc.set(set);
    let mut items = Vec::with_capacity(sels.len());
    for &sel in sels {
        items.push(selection(doc, sel)?);
    }
    Some(SelectionSet { items })
}

fn selection(doc: &Doc<'_>, sel: Sel) -> Option<SelectionItem> {
    Some(match sel {
        Sel::Field(i) => {
            let f = &doc.fields[i as usize];
            let dirs = Directives::read(doc, f.dirs);
            let args = doc.args(f.args);
            SelectionItem::Field(FieldSelection {
                name: f.name.to_string(),
                alias: f.alias.map(str::to_string),
                arguments: (!args.is_empty()).then(|| {
                    ArgumentsMap::from(
                        args.iter()
                            .map(|a| (a.name.to_string(), value(doc, &a.value)))
                            .collect::<Vec<_>>(),
                    )
                }),
                selections: selection_set(doc, f.set)?,
                skip_if: dirs.skip_if,
                include_if: dirs.include_if,
                omit_from_response: false,
            })
        }
        Sel::Inline(i) => {
            let f = &doc.inlines[i as usize];
            let dirs = Directives::read(doc, f.dirs);
            SelectionItem::InlineFragment(InlineFragmentSelection {
                type_condition: f.cond?.to_string(),
                selections: selection_set(doc, f.set)?,
                skip_if: dirs.skip_if,
                include_if: dirs.include_if,
                defer: dirs.defer.map(Box::new),
            })
        }
        Sel::Spread(i) => {
            let s = &doc.spreads[i as usize];
            let spread = SelectionItem::FragmentSpread(s.name.to_string());
            if s.dirs.0 == s.dirs.1 {
                return Some(spread);
            }
            // an unknown fragment fails validation before this
            let Some(fragment) = doc.frags.iter().find(|f| f.name == s.name) else {
                return Some(spread);
            };
            let dirs = Directives::read(doc, s.dirs);
            SelectionItem::InlineFragment(InlineFragmentSelection {
                type_condition: fragment.cond.to_string(),
                selections: SelectionSet {
                    items: vec![spread],
                },
                skip_if: dirs.skip_if,
                include_if: dirs.include_if,
                defer: dirs.defer.map(Box::new),
            })
        }
    })
}

/// A root field that starts with `__`, through fragments too
fn asks_introspection<'a>(doc: &Doc<'a>, set: doc::Range, seen: &mut Vec<&'a str>) -> bool {
    doc.set(set).iter().any(|&sel| match sel {
        Sel::Field(i) => doc.fields[i as usize].name.starts_with("__"),
        Sel::Inline(i) => asks_introspection(doc, doc.inlines[i as usize].set, seen),
        Sel::Spread(i) => {
            let name = doc.spreads[i as usize].name;
            if seen.contains(&name) {
                return false;
            }
            seen.push(name);
            doc.frags
                .iter()
                .filter(|f| f.name == name)
                .any(|f| asks_introspection(doc, f.set, seen))
        }
    })
}

/// The `@skip`, `@include` and `@defer` read off a selection
#[derive(Default)]
struct Directives {
    skip_if: Option<String>,
    include_if: Option<String>,
    defer: Option<DeferMarker>,
}

impl Directives {
    fn read(doc: &Doc<'_>, dirs: doc::Range) -> Self {
        let mut out = Self::default();
        for dir in doc.dirs(dirs) {
            let args = doc.args(dir.args);
            let if_var = || {
                args.iter().find_map(|a| match (a.name, &a.value) {
                    ("if", doc::Value::Var(name)) => Some(name.to_string()),
                    _ => None,
                })
            };
            match dir.name {
                "skip" => out.skip_if = if_var(),
                "include" => out.include_if = if_var(),
                "defer" => {
                    let mut marker = DeferMarker {
                        position: positions(doc.src, &[dir.pos])[0],
                        ..Default::default()
                    };
                    let mut active = true;
                    for a in args {
                        match (a.name, &a.value) {
                            ("if", doc::Value::Bool(b)) => active = *b,
                            ("if", doc::Value::Var(name)) => marker.if_var = Some(name.to_string()),
                            ("label", doc::Value::Str(raw)) => {
                                marker.label = Some(doc.string(raw).to_string())
                            }
                            _ => {}
                        }
                    }
                    // `if: false` means no defer at all
                    if active {
                        out.defer = Some(marker);
                    }
                }
                _ => {}
            }
        }
        out
    }
}

pub fn value(doc: &Doc<'_>, v: &doc::Value<'_>) -> Value {
    match v {
        doc::Value::Var(name) => Value::Variable(name.to_string()),
        doc::Value::Int(i) => Value::Int(*i),
        doc::Value::Float(f) => Value::Float(*f),
        doc::Value::Str(raw) => Value::String(doc.string(raw).to_string()),
        doc::Value::Bool(b) => Value::Boolean(*b),
        doc::Value::Null => Value::Null,
        doc::Value::Enum(e) => Value::Enum(e.to_string()),
        doc::Value::List(items) => Value::List(items.iter().map(|i| value(doc, i)).collect()),
        doc::Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), value(doc, v)))
                .collect::<BTreeMap<_, _>>(),
        ),
    }
}

/// The router's AST of `text`, panics on what doesn't parse or convert (tests)
#[cfg(test)]
pub fn parse_document(text: &str) -> Document {
    document(&doc::parse(text).expect("to parse"), false).expect("the router's AST to hold it")
}

/// The first operation's selection set of `text` (tests)
#[cfg(test)]
pub fn parse_selection_set(text: &str) -> SelectionSet {
    parse_document(text).operation.selection_set
}
