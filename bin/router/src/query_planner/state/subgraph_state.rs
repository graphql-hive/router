use ahash::{HashMap, HashMapExt};

use tracing::instrument;

use crate::query_planner::{
    federation_spec::directives::JoinFieldDirective, state::supergraph_state::TypeNode,
};

use super::supergraph_state::{
    SupergraphDefinition, SupergraphInterfaceType, SupergraphObjectType,
};

pub type SubgraphId = String;

/// A supergraph definition that has a @join__type for the subgraph, with its name.
pub type SubgraphDefinitionSource<'a> = (&'a String, &'a SupergraphDefinition);

#[derive(Debug)]
pub struct SubgraphState {
    pub graph_id: SubgraphId,
    pub definitions: HashMap<String, SubgraphDefinition>,
}

impl SubgraphState {
    #[instrument(level = "trace", skip(sources))]
    pub fn decompose_from_supergraph(
        graph_id: &SubgraphId,
        sources: Vec<SubgraphDefinitionSource>,
    ) -> Self {
        let mut instance = Self {
            graph_id: graph_id.clone(),
            definitions: HashMap::new(),
        };

        for (def_name, supergraph_def) in sources {
            let subgraph_def = match supergraph_def {
                SupergraphDefinition::Object(supergraph_object_type) => {
                    Self::process_object_type(graph_id, supergraph_object_type)
                }
                SupergraphDefinition::Interface(supergraph_interface_type) => {
                    Self::process_interface_type(graph_id, supergraph_interface_type)
                }
                SupergraphDefinition::Enum(enum_type) => {
                    Self::process_enum_type(graph_id, enum_type)
                }
                SupergraphDefinition::Union(union_type) => {
                    Self::process_union_type(graph_id, union_type)
                }
                SupergraphDefinition::Scalar(scalar_type) => Self::process_scalar_type(scalar_type),
                SupergraphDefinition::InputObject(scalar_type) => {
                    Self::process_input_object_type(graph_id, scalar_type)
                }
            };

            if let Some(subgraph_def) = subgraph_def {
                instance.definitions.insert(def_name.clone(), subgraph_def);
            }
        }

        instance
    }

    fn process_object_type(
        graph_id: &str,
        supergraph_object_type: &SupergraphObjectType,
    ) -> Option<SubgraphDefinition> {
        let relevant_fields: Vec<SubgraphField> = supergraph_object_type
            .fields_of_subgraph(graph_id)
            .iter()
            .map(
                |(field_name, (field_def, maybe_join_field))| SubgraphField {
                    name: field_name.to_string(),
                    join_field: maybe_join_field.clone(),
                    field_type: field_def.field_type.clone(),
                },
            )
            .collect();

        if relevant_fields.is_empty() {
            return None;
        }

        let subgraph_obj_type = SubgraphDefinition::Object(SubgraphObjectType {
            name: supergraph_object_type.name.to_string(),
            fields: relevant_fields,
        });

        Some(subgraph_obj_type)
    }

    #[cfg(test)]
    pub fn known_subgraph_definitions(&self) -> HashMap<&String, &SubgraphDefinition> {
        self.definitions.iter().collect()
    }

    fn process_interface_type(
        graph_id: &str,
        supergraph_interface_type: &SupergraphInterfaceType,
    ) -> Option<SubgraphDefinition> {
        let relevant_fields: Vec<SubgraphField> = supergraph_interface_type
            .fields_of_subgraph(graph_id)
            .iter()
            .map(
                |(field_name, (field_def, maybe_join_field))| SubgraphField {
                    name: field_name.to_string(),
                    join_field: maybe_join_field.clone(),
                    field_type: field_def.field_type.clone(),
                },
            )
            .collect();

        if relevant_fields.is_empty() {
            return None;
        }

        let subgraph_interface_type = SubgraphDefinition::Interface(SubgraphInterfaceType {
            name: supergraph_interface_type.name.to_string(),
            fields: relevant_fields,
        });

        Some(subgraph_interface_type)
    }

    fn process_enum_type(
        graph_id: &str,
        enum_type: &super::supergraph_state::SupergraphEnumType,
    ) -> Option<SubgraphDefinition> {
        let relevant_values = enum_type.values_of_subgraph(graph_id);

        if relevant_values.is_empty() {
            return None;
        }

        Some(SubgraphDefinition::Enum(SubgraphEnumType {
            name: enum_type.name.to_string(),
        }))
    }

    fn process_union_type(
        graph_id: &str,
        union_type: &super::supergraph_state::SupergraphUnionType,
    ) -> Option<SubgraphDefinition> {
        let relevant_types = union_type.relevant_types(graph_id);

        if relevant_types.is_empty() {
            return None;
        }

        Some(SubgraphDefinition::Union(SubgraphUnionType {
            name: union_type.name.to_string(),
        }))
    }

    fn process_scalar_type(
        scalar_type: &super::supergraph_state::SupergraphScalarType,
    ) -> Option<SubgraphDefinition> {
        Some(SubgraphDefinition::Scalar(SubgraphScalarType {
            name: scalar_type.name.to_string(),
        }))
    }

    // TODO: Implement this function when input object types are supported
    // https://github.com/graphql-hive/router/issues/80
    fn process_input_object_type(
        _graph_id: &str,
        _scalar_type: &super::supergraph_state::SupergraphInputObjectType,
    ) -> Option<SubgraphDefinition> {
        // TODO: unimplemented!("not there yet")
        None
    }
}

#[derive(Debug)]
pub enum SubgraphDefinition {
    Object(SubgraphObjectType),
    Interface(SubgraphInterfaceType),
    Enum(SubgraphEnumType),
    Union(SubgraphUnionType),
    Scalar(SubgraphScalarType),
    InputObject(SubgraphInputObjectType),
}

impl SubgraphDefinition {
    pub fn fields(&self) -> Option<&Vec<SubgraphField>> {
        match self {
            SubgraphDefinition::Object(obj) => Some(&obj.fields),
            SubgraphDefinition::Interface(iface) => Some(&iface.fields),
            _ => None,
        }
    }

    pub fn is_object_type(&self) -> bool {
        matches!(self, SubgraphDefinition::Object(_))
    }

    pub fn is_interface_type(&self) -> bool {
        matches!(self, SubgraphDefinition::Interface(_))
    }

    pub fn field(&self, field_name: &str) -> Option<&SubgraphField> {
        self.fields()?.iter().find(|field| field.name == field_name)
    }
}

#[derive(Debug)]
pub struct SubgraphEnumType {
    pub name: String,
}

#[derive(Debug)]
pub struct SubgraphScalarType {
    pub name: String,
}

#[derive(Debug)]
pub struct SubgraphInputObjectType {
    pub name: String,
}

#[derive(Debug)]
pub struct SubgraphUnionType {
    pub name: String,
}

impl SubgraphDefinition {
    pub fn name(&self) -> &str {
        match self {
            SubgraphDefinition::Object(obj) => &obj.name,
            SubgraphDefinition::Interface(iface) => &iface.name,
            SubgraphDefinition::Union(union) => &union.name,
            SubgraphDefinition::Enum(enum_type) => &enum_type.name,
            SubgraphDefinition::Scalar(scalar) => &scalar.name,
            SubgraphDefinition::InputObject(input_object) => &input_object.name,
        }
    }

    pub fn is_composite_type(&self) -> bool {
        matches!(
            self,
            SubgraphDefinition::Object(_)
                | SubgraphDefinition::Interface(_)
                | SubgraphDefinition::Union(_)
        )
    }
}

#[derive(Debug)]
pub struct SubgraphObjectType {
    pub name: String,
    pub fields: Vec<SubgraphField>,
}

#[derive(Debug)]
pub struct SubgraphInterfaceType {
    pub name: String,
    pub fields: Vec<SubgraphField>,
}

#[derive(Debug)]
pub struct SubgraphField {
    pub name: String,
    pub field_type: TypeNode,
    pub join_field: Option<JoinFieldDirective>,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::query_planner::{
        state::supergraph_state::{SubgraphName, SupergraphState},
        utils::parsing::parse_schema,
    };

    #[test]
    fn decompose_supergraph_into_subgraphs() {
        let supergraph_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixture/supergraph.graphql");
        let supergraph_sdl =
            &std::fs::read_to_string(supergraph_path).expect("Unable to read input file");
        let schema = parse_schema(supergraph_sdl);
        let supergraph = SupergraphState::new(&schema);

        assert_eq!(supergraph.subgraphs_state.keys().count(), 5);
        assert!(supergraph
            .subgraphs_state
            .contains_key(&SubgraphName("pandas".to_string())));
        assert!(supergraph
            .subgraphs_state
            .contains_key(&SubgraphName("users".to_string())));
        assert!(supergraph
            .subgraphs_state
            .contains_key(&SubgraphName("reviews".to_string())));
        assert!(supergraph
            .subgraphs_state
            .contains_key(&SubgraphName("products".to_string())));
        assert!(supergraph
            .subgraphs_state
            .contains_key(&SubgraphName("inventory".to_string())));

        let types = supergraph
            .subgraph_state(&SubgraphName("pandas".to_string()))
            .expect("failed to find subgraph")
            .known_subgraph_definitions();

        assert_eq!(types.len(), 2); // Query, Panda
        let mut query_type_fields = types
            .get(&String::from("Query"))
            .expect("Query type not found")
            .fields()
            .unwrap()
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>();
        query_type_fields.sort();
        assert_eq!(query_type_fields.len(), 2);
        assert_eq!(query_type_fields, vec!["allPandas", "panda"]);

        let mut panda_type_fields = types
            .get(&String::from("Panda"))
            .expect("Panda type not found")
            .fields()
            .unwrap()
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>();
        panda_type_fields.sort();
        assert_eq!(panda_type_fields.len(), 2);
        assert_eq!(panda_type_fields, vec!["favoriteFood", "name"]);

        let types = supergraph
            .subgraph_state(&SubgraphName("users".to_string()))
            .expect("failed to find subgraph")
            .known_subgraph_definitions();

        assert_eq!(types.len(), 1);
        assert!(!types.contains_key(&String::from("Query")));
        let mut user_type_fields = types
            .get(&String::from("User"))
            .expect("User type not found")
            .fields()
            .unwrap()
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>();
        user_type_fields.sort();
        assert_eq!(user_type_fields.len(), 3);
        assert_eq!(
            user_type_fields,
            vec!["email", "name", "totalProductsCreated"]
        );

        let types = supergraph
            .subgraph_state(&SubgraphName("reviews".to_string()))
            .expect("failed to find subgraph")
            .known_subgraph_definitions();
        assert_eq!(types.len(), 4);
        let mut product_type_fields = types
            .get(&String::from("Product"))
            .expect("Product type not found")
            .fields()
            .unwrap()
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>();
        product_type_fields.sort();
        assert_eq!(product_type_fields.len(), 4);
        assert_eq!(
            product_type_fields,
            vec!["id", "reviews", "reviewsCount", "reviewsScore"]
        );

        let types = supergraph
            .subgraph_state(&SubgraphName("products".to_string()))
            .expect("failed to find subgraph")
            .known_subgraph_definitions();
        assert_eq!(types.len(), 8);
        let mut query_type_fields = types
            .get(&String::from("Query"))
            .expect("Query type not found")
            .fields()
            .unwrap()
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>();
        query_type_fields.sort();
        assert_eq!(query_type_fields.len(), 2);
        assert_eq!(query_type_fields, vec!["allProducts", "product"]);
        let mut product_type_fields = types
            .get(&String::from("Product"))
            .expect("Product type not found")
            .fields()
            .unwrap()
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>();
        product_type_fields.sort();
        assert_eq!(product_type_fields.len(), 9);

        assert_eq!(
            product_type_fields,
            vec![
                "createdBy",
                "dimensions",
                "hidden",
                "id",
                "name",
                "oldField",
                "package",
                "sku",
                "variation"
            ]
        );

        let types = supergraph
            .subgraph_state(&SubgraphName("inventory".to_string()))
            .expect("failed to find subgraph")
            .known_subgraph_definitions();

        assert_eq!(types.len(), 5); // Inventory
    }
}
