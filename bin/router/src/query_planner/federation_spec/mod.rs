use std::borrow::Cow;

use crate::query_planner::planner::doc::{self, Sel};
use crate::sdl::{unquote, Value};

pub(crate) mod definitions;
pub(crate) mod directives;

pub mod authorization;
pub(crate) mod context;
pub mod demand_control;
pub(crate) mod directive_trait;
pub(crate) mod inacessible;
pub(crate) mod join_directive;
pub(crate) mod join_enum_value;
pub mod join_field;
pub(crate) mod join_graph;
pub(crate) mod join_implements;
pub(crate) mod join_owner;
pub(crate) mod join_type;
pub(crate) mod join_union;

/// A name passed as an enum (`graph: A`) or a string (`interface: "Node"`). A string with
/// escapes in it isn't a name, so it's `None`.
pub(crate) fn name_arg<'s>(value: &Value<'s>) -> Option<&'s str> {
    match value {
        Value::Enum(name) => Some(name),
        Value::Str(raw) => match unquote(raw) {
            Cow::Borrowed(name) => Some(name),
            Cow::Owned(_) => None,
        },
        _ => None,
    }
}

/// A string argument's text: quotes off, escapes worked out
pub(crate) fn string_arg<'s>(value: &Value<'s>) -> Option<Cow<'s, str>> {
    match value {
        Value::Str(raw) => Some(unquote(raw)),
        _ => None,
    }
}

pub struct FederationRules;

impl FederationRules {
    /// The top-level field names of a field set like `"id org { id }"`, as written, without
    /// `__typename` and without repeats. `None` when it doesn't parse or has anything but
    /// fields at the top.
    pub fn field_set_names(fields: &str) -> Option<Vec<String>> {
        let text = format!("{{{fields}}}");
        let document = doc::parse(&text).ok()?;
        let op = document.ops.first()?;
        let mut names: Vec<String> = Vec::new();
        for sel in document.set(op.set) {
            let Sel::Field(i) = sel else {
                continue;
            };
            let name = document.fields[*i as usize].name;
            if name != "__typename" && !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
        Some(names)
    }

    /// A `sizedFields` entry like `"edges { node }"`: one field per level, top-down
    pub fn parse_list_size_sized_fields(
        sized_fields_selection: &str,
    ) -> Result<Vec<String>, String> {
        let text = format!("{{{sized_fields_selection}}}");
        let document = doc::parse(&text).map_err(|err| {
            format!("invalid 'sizedFields' entry '{sized_fields_selection}': {err:?}")
        })?;
        let Some(op) = document.ops.first() else {
            return Err(format!(
                "'sizedFields' entry '{sized_fields_selection}' is not a valid field selection"
            ));
        };
        let mut path = Vec::new();
        let mut set = document.set(op.set);
        while !set.is_empty() {
            if set.len() != 1 {
                return Err(format!(
                    "'sizedFields' entry '{sized_fields_selection}' must select exactly one field per level, found {}",
                    set.len()
                ));
            }
            let Sel::Field(i) = set[0] else {
                return Err(format!(
                    "'sizedFields' entry '{sized_fields_selection}' must only contain fields, not fragments"
                ));
            };
            let field = &document.fields[i as usize];
            path.push(field.name.to_string());
            set = document.set(field.set);
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use crate::query_planner::state::supergraph_state::SupergraphState;

    fn context_supergraph() -> SupergraphState<'static> {
        SupergraphState::new(
            &crate::sdl::parse(
                r#"
            type Query @join__type(graph: SUBGRAPH) {
                a: A
            }
            interface Node @join__type(graph: SUBGRAPH) @context(name: "subgraph__shared") {
                id: ID!
            }
            type A implements Node
                @join__type(graph: SUBGRAPH)
                @join__implements(graph: SUBGRAPH, interface: "Node")
                @context(name: "subgraph__shared")
                @context(name: "subgraph__shared")
                @context(name: "subgraph__a") {
                id: ID!
                child: Child
            }
            type Child @join__type(graph: SUBGRAPH) {
                code: String
            }
            type B implements Node
                @join__type(graph: SUBGRAPH)
                @join__implements(graph: SUBGRAPH, interface: "Node") {
                id: ID!
                other: String
            }
            type C @join__type(graph: SUBGRAPH) {
                third: String
            }
            union Pair
                @join__type(graph: SUBGRAPH)
                @join__unionMember(graph: SUBGRAPH, member: "A")
                @join__unionMember(graph: SUBGRAPH, member: "B")
                @context(name: "subgraph__shared") = A | B
            "#,
            )
            .unwrap(),
        )
    }

    #[test]
    fn collects_contexts_on_objects_interfaces_and_unions() {
        let supergraph = context_supergraph();
        assert_eq!(
            supergraph.contexts["subgraph__shared"],
            ["Node", "A", "Pair"]
        );
        assert_eq!(supergraph.contexts["subgraph__a"], ["A"]);
        assert_eq!(supergraph.contexts.len(), 2);
    }
}
