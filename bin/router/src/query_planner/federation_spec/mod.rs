use graphql_tools::parser::{
    parse_query,
    query::{Definition, OperationDefinition, Selection, SelectionSet},
};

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

/// Walks a `sizedFields` selection set top-down, enforcing exactly one field per
/// level and rejecting fragments, appending each field name to `path`.
fn collect_sized_field_path(
    selection_set: &SelectionSet<'_, String>,
    original: &str,
    path: &mut Vec<String>,
) -> Result<(), String> {
    if selection_set.items.is_empty() {
        return Ok(());
    }

    if selection_set.items.len() != 1 {
        return Err(format!(
            "'sizedFields' entry '{original}' must select exactly one field per level, found {}",
            selection_set.items.len()
        ));
    }

    match &selection_set.items[0] {
        Selection::Field(field) => {
            path.push(field.name.clone());
            collect_sized_field_path(&field.selection_set, original, path)
        }
        Selection::FragmentSpread(_) | Selection::InlineFragment(_) => Err(format!(
            "'sizedFields' entry '{original}' must only contain fields, not fragments"
        )),
    }
}

pub struct FederationRules;

impl FederationRules {
    /// A field set like `"id"` or `"... on Book { title }"`, as written. `None` when it doesn't
    /// parse.
    pub fn parse_field_set(fields: &str) -> Option<SelectionSet<'static, String>> {
        let document = parse_query::<String>(&format!("{{{fields}}}"))
            .ok()?
            .into_static();
        match document.definitions.into_iter().next()? {
            Definition::Operation(OperationDefinition::SelectionSet(selection_set)) => {
                Some(selection_set)
            }
            _ => None,
        }
    }

    pub fn parse_list_size_sized_fields(
        sized_fields_selection: &str,
    ) -> Result<Vec<String>, String> {
        let selection_set_str = format!("{{{sized_fields_selection}}}");
        let parsed = parse_query::<String>(&selection_set_str).map_err(|err| {
            format!("invalid 'sizedFields' entry '{sized_fields_selection}': {err}")
        })?;

        let Some(Definition::Operation(OperationDefinition::SelectionSet(selection_set))) =
            parsed.definitions.into_iter().next()
        else {
            return Err(format!(
                "'sizedFields' entry '{sized_fields_selection}' is not a valid field selection"
            ));
        };

        let mut path = Vec::new();
        collect_sized_field_path(&selection_set, sized_fields_selection, &mut path)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use crate::query_planner::{
        state::supergraph_state::SupergraphState, utils::parsing::parse_schema,
    };

    fn context_supergraph() -> SupergraphState {
        SupergraphState::new(&parse_schema(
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
        ))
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
