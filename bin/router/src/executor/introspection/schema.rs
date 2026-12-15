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
pub struct InputObjectInfo<'s> {
    /// The fields, in schema order.
    pub fields: Vec<InputFieldInfo<'s>>,
    /// Whether the type has `@oneOf`: exactly one field must be given, and not as `null`.
    pub is_one_of: bool,
}

/// A field of an input object type.
#[derive(Debug)]
pub struct InputFieldInfo<'s> {
    pub name: &'s str,
    pub field_type: TypeNode,
    pub has_default: bool,
}

#[derive(Debug)]
pub struct FieldTypeInfo<'s> {
    pub output_type_name: &'s str,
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

/// Names borrow from the consumer schema's text
#[derive(Debug, Default)]
pub struct SchemaMetadata<'s> {
    pub possible_types: PossibleTypes<'s>,
    pub enum_values: HashMap<&'s str, HashSet<&'s str>>,
    pub type_fields: HashMap<&'s str, HashMap<&'s str, FieldTypeInfo<'s>>>,
    pub object_types: HashSet<&'s str>,
    pub scalar_types: HashSet<&'s str>,
    pub union_types: HashSet<&'s str>,
    pub interface_types: HashSet<&'s str>,
    pub input_objects: HashMap<&'s str, InputObjectInfo<'s>>,
    pub query_type_name: Option<&'s str>,
    pub mutation_type_name: Option<&'s str>,
    pub subscription_type_name: Option<&'s str>,
    /// Each subgraph's keys, from the supergraph: the consumer schema doesn't have them.
    /// The same `Arc` as the planner's `SupergraphState::entity_keys`, empty if not given.
    pub entity_keys: Arc<EntityKeys>,
}

impl<'s> SchemaMetadata<'s> {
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

    pub fn get_type_fields(&self, type_name: &str) -> Option<&HashMap<&'s str, FieldTypeInfo<'s>>> {
        self.type_fields.get(type_name)
    }

    /// Gets the list of types that implement an interface or are members of a union.
    /// Returns None if the type is not an interface or has no implementors.
    pub fn get_possible_types(&self, interface_name: &str) -> Option<&HashSet<&'s str>> {
        self.possible_types.map.get(interface_name)
    }

    /// The root type for `operation_kind`, `None` when the schema has none
    pub fn root_type_name(&self, operation_kind: Option<&OperationKind>) -> Option<&'s str> {
        match operation_kind {
            None | Some(OperationKind::Query) => self.query_type_name,
            Some(OperationKind::Mutation) => self.mutation_type_name,
            Some(OperationKind::Subscription) => self.subscription_type_name,
        }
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
pub struct PossibleTypes<'s> {
    map: HashMap<&'s str, HashSet<&'s str>>,
}

impl<'s> PossibleTypes<'s> {
    pub fn entity_satisfies_type_condition(&self, type_name: &str, type_condition: &str) -> bool {
        if type_name == type_condition {
            true
        } else if let Some(possible_types_of_type) = self.map.get(type_condition) {
            possible_types_of_type.contains(type_name)
        } else {
            false
        }
    }

    /// The types of an interface or union, the type itself not counted
    pub fn of(&self, type_name: &str) -> impl Iterator<Item = &str> {
        self.map.get(type_name).into_iter().flatten().copied()
    }
}

pub trait SchemaWithMetadata<'s> {
    fn schema_metadata(&self) -> SchemaMetadata<'s>;
}

impl<'s> SchemaWithMetadata<'s> for ConsumerSchema<'s> {
    fn schema_metadata(&self) -> SchemaMetadata<'s> {
        let mut first_possible_types: HashMap<&'s str, Vec<&'s str>> = HashMap::default();
        let mut type_fields: HashMap<&'s str, HashMap<&'s str, FieldTypeInfo<'s>>> =
            HashMap::default();
        let mut enum_values: HashMap<&'s str, HashSet<&'s str>> = HashMap::default();
        let mut scalar_types: HashSet<&'s str> =
            HashSet::from_iter(["Boolean", "Float", "Int", "ID", "String"]);
        let mut object_types: HashSet<&'s str> = HashSet::default();
        let mut union_types: HashSet<&'s str> = HashSet::default();
        let mut interface_types: HashSet<&'s str> = HashSet::default();
        let mut input_objects: HashMap<&'s str, InputObjectInfo<'s>> = HashMap::default();

        let doc = self.sdl();
        for t in doc.type_defs() {
            let name = t.name;
            match t.kind {
                Kind::Enum => {
                    enum_values.insert(name, t.values.iter().map(|v| v.name).collect());
                }
                Kind::Object => {
                    object_types.insert(name);
                    type_fields
                        .entry(name)
                        .or_default()
                        .extend(fields(&t.fields));
                    for &interface in &t.interfaces {
                        first_possible_types
                            .entry(interface)
                            .or_default()
                            .push(name);
                    }
                }
                Kind::Interface => {
                    interface_types.insert(name);
                    type_fields.insert(name, fields(&t.fields).collect());
                    for &interface in &t.interfaces {
                        first_possible_types
                            .entry(interface)
                            .or_default()
                            .push(name);
                    }
                }
                Kind::Union => {
                    union_types.insert(name);
                    first_possible_types.insert(name, t.members.clone());
                }
                Kind::Scalar => {
                    scalar_types.insert(name);
                }
                Kind::InputObject => {
                    let fields = t
                        .inputs
                        .iter()
                        .map(|field| InputFieldInfo {
                            name: field.name,
                            field_type: (&field.ty).into(),
                            has_default: field.default.is_some(),
                        })
                        .collect();
                    let is_one_of = t.dirs.iter().any(|d| d.name == "oneOf");
                    input_objects.insert(name, InputObjectInfo { fields, is_one_of });
                }
            }
        }

        // a type's possible types and theirs, one level down
        let mut map: HashMap<&'s str, HashSet<&'s str>> = HashMap::default();
        for (&x, ys) in &first_possible_types {
            let set = map.entry(x).or_default();
            for &y in ys {
                set.insert(y);
                set.extend(first_possible_types.get(y).into_iter().flatten().copied());
            }
        }

        SchemaMetadata {
            possible_types: PossibleTypes { map },
            enum_values,
            type_fields,
            object_types,
            scalar_types,
            union_types,
            interface_types,
            input_objects,
            query_type_name: doc.root_type("query", "Query"),
            mutation_type_name: doc.root_type("mutation", "Mutation"),
            subscription_type_name: doc.root_type("subscription", "Subscription"),
            entity_keys: Arc::default(),
        }
    }
}

fn fields<'d, 's: 'd>(
    list: &'d [sdl::Field<'s>],
) -> impl Iterator<Item = (&'s str, FieldTypeInfo<'s>)> + 'd {
    list.iter().map(|f| {
        (
            f.name,
            FieldTypeInfo {
                output_type_name: f.ty.inner(),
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
