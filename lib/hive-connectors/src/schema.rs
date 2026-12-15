use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use crate::{ConnectVersion, Connector, Source};

/// The schema visible to connectors in one subgraph, before or after expansion.
/// Type references and default values use GraphQL SDL, not JSON. Field sets omit the outer braces.
#[derive(Debug)]
pub struct SubgraphSchema {
    /// The graph identifier, such as a `join__Graph` enum value.
    pub graph: String,
    /// The subgraph name used in connector coordinates.
    pub name: String,
    /// The Connect specification version of the original subgraph.
    pub version: ConnectVersion,
    /// The query root type, if present.
    pub query: Option<String>,
    /// The mutation root type, if present.
    pub mutation: Option<String>,
    /// The subscription root type, if present.
    pub subscription: Option<String>,
    /// The local type definitions by name. Built-in scalars may be implicit.
    pub types: BTreeMap<String, TypeDefinition>,
    /// The compiled sources by name. Synthetic subgraphs have no connector directives.
    pub sources: BTreeMap<String, Arc<Source>>,
    /// The connectors in declaration order, which determines their indices and occurrences.
    pub connectors: Vec<Arc<Connector>>,
}

impl SubgraphSchema {
    /// Creates an empty schema with no operation roots.
    pub fn new(graph: String, name: String, version: ConnectVersion) -> Self {
        Self {
            graph,
            name,
            version,
            query: None,
            mutation: None,
            subscription: None,
            types: BTreeMap::new(),
            sources: BTreeMap::new(),
            connectors: Vec::new(),
        }
    }
}

/// The kind of a GraphQL type definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeKind {
    /// An object with output fields.
    Object,
    /// An interface implemented by other types.
    Interface,
    /// A union of object types.
    Union,
    /// An enumeration of named values.
    Enum,
    /// A scalar leaf type.
    Scalar,
    /// An object used as input.
    InputObject,
}

/// A type and its federation metadata in one subgraph.
#[derive(Debug, Clone)]
pub struct TypeDefinition {
    /// The kind of declaration in the subgraph.
    pub kind: TypeKind,
    /// The fields of an object, interface or input object, keyed by name.
    pub fields: BTreeMap<String, Field>,
    /// The implemented interfaces in declaration order.
    pub implements: Vec<String>,
    /// The names of the union's member types.
    pub members: BTreeSet<String>,
    /// The values defined by this subgraph for an enum.
    pub enum_values: BTreeSet<String>,
    /// The entity keys in declaration order.
    pub keys: Vec<Key>,
    /// Whether this type represents an interface via `@interfaceObject`.
    pub interface_object: bool,
    /// Whether the subgraph extends this type.
    pub extension: bool,
    /// Whether the type has `@external`.
    pub external: bool,
    /// Whether the type has `@shareable`.
    pub shareable: bool,
}

impl TypeDefinition {
    /// Creates a type with no fields, members or federation directives.
    pub fn new(kind: TypeKind) -> Self {
        Self {
            kind,
            fields: BTreeMap::new(),
            implements: Vec::new(),
            members: BTreeSet::new(),
            enum_values: BTreeSet::new(),
            keys: Vec::new(),
            interface_object: false,
            extension: false,
            external: false,
            shareable: false,
        }
    }
}

/// A federation entity key. A resolvable key marks an entity entry point after expansion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// The field set identifying the entity.
    pub fields: String,
    /// Whether the subgraph can resolve representations using this key.
    pub resolvable: bool,
}

/// A field argument in the subgraph schema.
#[derive(Debug, Clone)]
pub struct Argument {
    /// The GraphQL input type, including list and non-null wrappers.
    pub ty: String,
    /// The default value as a GraphQL literal, if declared.
    pub default_value: Option<String>,
}

/// An output field or input object field in the subgraph schema.
#[derive(Debug, Clone, Default)]
pub struct Field {
    /// The GraphQL type, including list and non-null wrappers, for example `[Book!]!`.
    pub ty: String,
    /// The arguments of an output field by name.
    pub arguments: BTreeMap<String, Argument>,
    /// The default value of an input object field as a GraphQL literal, if declared.
    pub default_value: Option<String>,
    /// Whether the field is declared but not resolved here.
    pub external: bool,
    /// Whether the field has `@shareable`.
    pub shareable: bool,
    /// The field set required to resolve this field.
    pub requires: Option<String>,
    /// The field set supplied only along this path.
    pub provides: Option<String>,
    /// The source subgraph named by `@override(from:)`.
    pub override_from: Option<String>,
    /// The progressive override label, if present.
    pub override_label: Option<String>,
    /// Whether the overridden field is still used in this subgraph.
    pub used_overridden: bool,
    /// Whether another subgraph declares an override for this field.
    pub overridden: bool,
}
