use ahash::HashMap;

use crate::query_planner::{
    ast::{selection_item::SelectionItem, selection_set::SelectionSet},
    federation_spec::FederationRules,
    state::supergraph_state::SupergraphState,
};

/// The top-level fields of one resolvable `@key`, without `__typename`: `id` and `org` for
/// `@key(fields: "id org { id }")`. The subgraph can't find an entity by this key without all of
/// them. Empty for a key of `__typename` alone.
pub type KeyFields = Vec<String>;

/// One type's keys in one subgraph.
pub type TypeKeys = Vec<KeyFields>;

/// One subgraph's keys, by entity type.
pub type KeysByType = HashMap<String, TypeKeys>;

/// One field of a `@key`. `fields` are the key fields under an object, `None` for a leaf, or
/// for a selection with fragments, where the value is taken whole. Fields are sorted by name at
/// every depth, the order an entity tag writes them in.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyField {
    pub name: String,
    pub fields: Option<Vec<KeyField>>,
}

/// One subgraph's keys with their nested fields, by entity type. The top-level names are the
/// same as in `KeysByType`.
pub type KeyShapesByType = HashMap<String, Vec<Vec<KeyField>>>;

/// Each subgraph's resolvable `@key`s, by entity type.
#[derive(Debug, Default)]
pub struct EntityKeys {
    keys: HashMap<String, KeysByType>,
    shapes: HashMap<String, KeyShapesByType>,
}

/// The fields of a key selection, without `__typename`. `None` when it holds a fragment.
fn key_fields(selection_set: &SelectionSet) -> Option<Vec<KeyField>> {
    selection_set
        .items
        .iter()
        .filter(|item| !matches!(item, SelectionItem::Field(field) if field.name == "__typename"))
        .map(|item| match item {
            SelectionItem::Field(field) => Some(KeyField {
                name: field.name.clone(),
                fields: if field.selections.items.is_empty() {
                    None
                } else {
                    key_fields(&field.selections)
                },
            }),
            _ => None,
        })
        .collect()
}

impl EntityKeys {
    pub fn new(supergraph: &SupergraphState) -> Self {
        let mut subgraphs: HashMap<String, KeysByType> = HashMap::default();
        let mut shapes: HashMap<String, KeyShapesByType> = HashMap::default();
        for (type_name, definition) in &supergraph.definitions {
            for join_type in definition.join_types() {
                let (true, Some(key)) = (join_type.resolvable, &join_type.key) else {
                    continue;
                };
                let Some(subgraph) = supergraph.known_subgraphs.get(&join_type.graph_id) else {
                    continue;
                };
                let selection =
                    FederationRules::parse_key(supergraph, &join_type.graph_id, type_name, key);
                let fields: KeyFields = selection
                    .selection_set
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        SelectionItem::Field(field) if !field.is_typename() => {
                            Some(field.name.clone())
                        }
                        _ => None,
                    })
                    .collect();

                // a top-level fragment can't be a key field, so only the nested ones can be
                // taken whole
                let mut shape = key_fields(&selection.selection_set)
                    .unwrap_or_else(|| fields_without_shape(&fields));
                sort_shape(&mut shape);

                subgraphs
                    .entry(subgraph.clone())
                    .or_default()
                    .entry(type_name.clone())
                    .or_default()
                    .push(fields);
                shapes
                    .entry(subgraph.clone())
                    .or_default()
                    .entry(type_name.clone())
                    .or_default()
                    .push(shape);
            }
        }

        Self {
            keys: subgraphs,
            shapes,
        }
    }

    /// The keys of each entity type in `subgraph`.
    pub fn of_subgraph(&self, subgraph: &str) -> Option<&KeysByType> {
        self.keys.get(subgraph)
    }

    /// The keys of each entity type in `subgraph`, with their nested fields.
    pub fn shapes_of_subgraph(&self, subgraph: &str) -> Option<&KeyShapesByType> {
        self.shapes.get(subgraph)
    }

    /// Every subgraph's [`Self::shapes_of_subgraph`].
    pub fn all_shapes(&self) -> impl Iterator<Item = &KeyShapesByType> {
        self.shapes.values()
    }
}

fn sort_shape(fields: &mut Vec<KeyField>) {
    fields.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    fields.dedup_by(|a, b| a.name == b.name);
    for nested in fields.iter_mut().filter_map(|field| field.fields.as_mut()) {
        sort_shape(nested);
    }
}

/// Top-level fields taken whole.
fn fields_without_shape(fields: &[String]) -> Vec<KeyField> {
    fields
        .iter()
        .map(|name| KeyField {
            name: name.clone(),
            fields: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{EntityKeys, TypeKeys};
    use crate::query_planner::{
        state::supergraph_state::SupergraphState, utils::parsing::parse_schema,
    };

    /// The keys of `type_name` in `subgraph`, each with its fields sorted.
    fn keys_of<'a>(keys: &'a EntityKeys, subgraph: &str, type_name: &str) -> Vec<Vec<&'a str>> {
        let type_keys: &TypeKeys = keys
            .of_subgraph(subgraph)
            .and_then(|types| types.get(type_name))
            .unwrap_or_else(|| panic!("no keys of {type_name} in {subgraph}"));
        let mut keys: Vec<Vec<&str>> = type_keys
            .iter()
            .map(|fields| {
                let mut fields: Vec<&str> = fields.iter().map(String::as_str).collect();
                fields.sort_unstable();
                fields
            })
            .collect();
        keys.sort();
        keys
    }

    /// `A` has four keys in each subgraph, one of them resolvable. Only that one counts, and
    /// only its top-level fields.
    #[test]
    fn resolvable_keys_of_each_subgraph() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixture/tests/keys-mashup.supergraph.graphql");
        let sdl = std::fs::read_to_string(path).expect("fixture should be readable");
        let supergraph = SupergraphState::new(&parse_schema(&sdl));
        let keys = &supergraph.entity_keys;

        assert_eq!(keys_of(keys, "a", "A"), [["id"]]);
        // `id compositeId { two three }`
        assert_eq!(keys_of(keys, "b", "A"), [["compositeId", "id"]]);
        let shape = &keys.shapes_of_subgraph("b").unwrap()["A"][0];
        let composite = shape.iter().find(|f| f.name == "compositeId").unwrap();
        let nested: Vec<&str> = composite
            .fields
            .iter()
            .flatten()
            .map(|f| f.name.as_str())
            .collect();
        // sorted by name, the order entity tags write them in
        assert_eq!(nested, ["three", "two"]);

        // `B` is an entity in `b` only
        assert!(keys
            .of_subgraph("a")
            .is_some_and(|types| !types.contains_key("B")));
        assert_eq!(keys_of(keys, "b", "B"), [["id"]]);
    }

    /// A key of `__typename` alone has no fields: the subgraph finds the entity without any.
    #[test]
    fn typename_key_has_no_fields() {
        let schema = parse_schema(
            r#"
            enum join__Graph {
              CONTENT @join__graph(name: "content", url: "")
              PETSEARCH @join__graph(name: "petsearch", url: "")
            }
            type Query @join__type(graph: CONTENT) {
              favoritesPage: FavoritesPage @join__field(graph: CONTENT)
            }
            type FavoritesPage
              @join__type(graph: CONTENT, key: "__typename")
              @join__type(graph: PETSEARCH, key: "__typename") {
              title: String @join__field(graph: CONTENT)
              petCount: Int @join__field(graph: PETSEARCH)
            }
            "#,
        );
        let supergraph = SupergraphState::new(&schema);
        let keys = &supergraph.entity_keys;

        let no_fields: [[&str; 0]; 1] = [[]];
        assert_eq!(keys_of(keys, "petsearch", "FavoritesPage"), no_fields);
        assert_eq!(keys_of(keys, "content", "FavoritesPage"), no_fields);
    }
}
