use std::sync::Arc;

use ahash::{HashMap, HashSet};

use crate::query_planner::{
    consumer_schema::ConsumerSchema,
    state::{
        entity_keys::EntityKeys,
        supergraph_state::{OperationKind, TypeNode},
    },
};
use crate::sdl::{self, Kind, Ty};

/// An input object type.
#[derive(Debug)]
pub struct InputObjectInfo {
    /// The fields, in schema order.
    pub fields: Vec<InputFieldInfo>,
    /// Whether the type has `@oneOf`: exactly one field must be given, and not as `null`.
    pub is_one_of: bool,
}

/// A field of an input object type.
#[derive(Debug)]
pub struct InputFieldInfo {
    pub name: String,
    pub field_type: TypeNode,
    pub has_default: bool,
}

#[derive(Debug)]
pub struct FieldTypeInfo {
    pub output_type_name: String,
    pub nullability: FieldNullability,
}

/// The nullability shape of a field's type. Similar to the GraphQL type wrappers.
#[derive(Debug, Clone)]
pub enum FieldNullability {
    Leaf {
        non_null: bool,
    },
    List {
        non_null: bool,
        item: Box<FieldNullability>,
    },
}

impl FieldNullability {
    // __typename: String! (https://spec.graphql.org/September2025/#sec-Type-Name-Introspection)
    #[inline]
    pub fn type_name() -> Self {
        FieldNullability::Leaf { non_null: true }
    }

    fn leaf(non_null: bool) -> Self {
        FieldNullability::Leaf { non_null }
    }

    fn list(non_null: bool, item: FieldNullability) -> Self {
        FieldNullability::List {
            non_null,
            item: Box::new(item),
        }
    }

    /// Whether this position's value is Non-Null, so a `null` here must bubble to its parent.
    #[inline]
    pub fn is_non_null(&self) -> bool {
        match self {
            FieldNullability::Leaf { non_null } | FieldNullability::List { non_null, .. } => {
                *non_null
            }
        }
    }

    /// The element's nullability shape, when this position is a list.
    #[inline]
    pub fn list_item(&self) -> Option<&FieldNullability> {
        match self {
            FieldNullability::List { item, .. } => Some(item),
            FieldNullability::Leaf { .. } => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct SchemaMetadata {
    pub possible_types: PossibleTypes,
    pub enum_values: HashMap<String, HashSet<String>>,
    pub type_fields: HashMap<String, HashMap<String, FieldTypeInfo>>,
    pub object_types: HashSet<String>,
    pub scalar_types: HashSet<String>,
    pub union_types: HashSet<String>,
    pub interface_types: HashSet<String>,
    pub input_objects: HashMap<String, InputObjectInfo>,
    pub query_type_name: Option<String>,
    pub mutation_type_name: Option<String>,
    pub subscription_type_name: Option<String>,
    /// Each subgraph's keys, from the supergraph: the consumer schema doesn't have them.
    /// The same `Arc` as the planner's `SupergraphState::entity_keys`, empty if not given.
    pub entity_keys: Arc<EntityKeys>,
}

impl SchemaMetadata {
    pub fn is_object_type(&self, name: &str) -> bool {
        self.object_types.contains(name)
    }

    pub fn is_scalar_type(&self, name: &str) -> bool {
        self.scalar_types.contains(name)
    }

    pub fn is_union_type(&self, name: &str) -> bool {
        self.union_types.contains(name)
    }

    pub fn is_interface_type(&self, name: &str) -> bool {
        self.interface_types.contains(name)
    }

    pub fn get_type_fields(&self, type_name: &str) -> Option<&HashMap<String, FieldTypeInfo>> {
        self.type_fields.get(type_name)
    }

    /// Gets the list of types that implement an interface or are members of a union.
    /// Returns None if the type is not an interface or has no implementors.
    pub fn get_possible_types(&self, interface_name: &str) -> Option<&HashSet<String>> {
        self.possible_types.map.get(interface_name)
    }

    /// panics if the root type is not found for the given operation kind.
    /// Use only when you are sure the root type is present,
    /// like after the operation was validated to have matching root type.
    pub fn expect_root_type_name(&self, operation_kind: Option<&OperationKind>) -> &str {
        let root_type_name = match operation_kind {
            None | Some(OperationKind::Query) => &self.query_type_name,
            Some(OperationKind::Mutation) => &self.mutation_type_name,
            Some(OperationKind::Subscription) => &self.subscription_type_name,
        };

        root_type_name
            .as_deref()
            // SAFETY: The root type is guaranteed to exist for the given operation kind,
            // as the operation was validated.
            .unwrap_or_else(|| {
                panic!(
                    "Root type not found for operation kind: {:?}",
                    operation_kind
                )
            })
    }
}

#[derive(Debug, Default)]
pub struct PossibleTypes {
    map: HashMap<String, HashSet<String>>,
}

impl PossibleTypes {
    pub fn entity_satisfies_type_condition(&self, type_name: &str, type_condition: &str) -> bool {
        if type_name == type_condition {
            true
        } else if let Some(possible_types_of_type) = self.map.get(type_condition) {
            possible_types_of_type.contains(type_name)
        } else {
            false
        }
    }

    pub fn get_possible_types(&self, type_name: &str) -> HashSet<String> {
        let mut possible_types = self.map.get(type_name).cloned().unwrap_or_default();
        possible_types.insert(type_name.to_string());
        possible_types
    }
}

pub trait SchemaWithMetadata {
    fn schema_metadata(&self) -> SchemaMetadata;
}

impl SchemaWithMetadata for ConsumerSchema {
    fn schema_metadata(&self) -> SchemaMetadata {
        let mut first_possible_types: HashMap<String, Vec<String>> = HashMap::default();
        let mut type_fields: HashMap<String, HashMap<String, FieldTypeInfo>> = HashMap::default();
        let mut enum_values: HashMap<String, HashSet<String>> = HashMap::default();
        let mut scalar_types: HashSet<String> = HashSet::from_iter(vec![
            "Boolean".to_string(),
            "Float".to_string(),
            "Int".to_string(),
            "ID".to_string(),
            "String".to_string(),
        ]);
        let mut object_types: HashSet<String> = HashSet::default();
        let mut union_types: HashSet<String> = HashSet::default();
        let mut interface_types: HashSet<String> = HashSet::default();
        let mut input_objects: HashMap<String, InputObjectInfo> = HashMap::default();

        let doc = self.sdl();
        for t in doc.type_defs() {
            let name = t.name.to_string();
            match t.kind {
                Kind::Enum => {
                    let values = t.values.iter().map(|v| v.name.to_string()).collect();
                    enum_values.insert(name, values);
                }
                Kind::Object => {
                    object_types.insert(name.clone());
                    type_fields
                        .entry(name)
                        .or_default()
                        .extend(fields(&t.fields));
                    for interface in &t.interfaces {
                        let entry = first_possible_types
                            .entry(interface.to_string())
                            .or_default();
                        entry.push(t.name.to_string());
                    }
                }
                Kind::Interface => {
                    interface_types.insert(name.clone());
                    type_fields.insert(name, fields(&t.fields).collect());
                    for interface in &t.interfaces {
                        let entry = first_possible_types
                            .entry(interface.to_string())
                            .or_default();
                        entry.push(t.name.to_string());
                    }
                }
                Kind::Union => {
                    union_types.insert(name.clone());
                    let members = t.members.iter().map(|m| m.to_string()).collect();
                    first_possible_types.insert(name, members);
                }
                Kind::Scalar => {
                    scalar_types.insert(name);
                }
                Kind::InputObject => {
                    let fields = t
                        .inputs
                        .iter()
                        .map(|field| InputFieldInfo {
                            name: field.name.to_string(),
                            field_type: (&field.ty).into(),
                            has_default: field.default.is_some(),
                        })
                        .collect();
                    let is_one_of = t.dirs.iter().any(|d| d.name == "oneOf");
                    input_objects.insert(name, InputObjectInfo { fields, is_one_of });
                }
            }
        }

        let query_type_name = doc.root_type("query", "Query").map(str::to_string);
        let mutation_type_name = doc.root_type("mutation", "Mutation").map(str::to_string);
        let subscription_type_name = doc
            .root_type("subscription", "Subscription")
            .map(str::to_string);

        let mut final_possible_types: HashMap<String, HashSet<String>> = HashMap::default();
        // Re-iterate over the possible_types
        for (definition_name_of_x, first_possible_types_of_x) in &first_possible_types {
            let mut possible_types_of_x: HashSet<String> = HashSet::default();
            for definition_name_of_y in first_possible_types_of_x {
                possible_types_of_x.insert(definition_name_of_y.to_string());
                let possible_types_of_y = first_possible_types.get(definition_name_of_y);
                if let Some(possible_types_of_y) = possible_types_of_y {
                    for definition_name_of_z in possible_types_of_y {
                        possible_types_of_x.insert(definition_name_of_z.to_string());
                    }
                }
            }
            final_possible_types.insert(definition_name_of_x.to_string(), possible_types_of_x);
        }

        SchemaMetadata {
            possible_types: PossibleTypes {
                map: final_possible_types,
            },
            enum_values,
            type_fields,
            object_types,
            scalar_types,
            union_types,
            interface_types,
            input_objects,
            query_type_name,
            mutation_type_name,
            subscription_type_name,
            entity_keys: Arc::default(),
        }
    }
}

fn fields<'d>(list: &'d [sdl::Field<'_>]) -> impl Iterator<Item = (String, FieldTypeInfo)> + 'd {
    list.iter().map(|f| {
        (
            f.name.to_string(),
            FieldTypeInfo {
                output_type_name: f.ty.inner().to_string(),
                nullability: nullability(&f.ty),
            },
        )
    })
}

fn nullability(ty: &Ty) -> FieldNullability {
    match ty {
        Ty::NonNull(inner) => match inner.as_ref() {
            Ty::List(item) => FieldNullability::list(true, nullability(item)),
            _ => FieldNullability::leaf(true),
        },
        Ty::List(item) => FieldNullability::list(false, nullability(item)),
        Ty::Named(_) => FieldNullability::leaf(false),
    }
}
