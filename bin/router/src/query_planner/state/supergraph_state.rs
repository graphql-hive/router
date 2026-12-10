use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use std::{
    collections::BTreeSet,
    fmt::{Debug, Display},
    sync::Arc,
};

use graphql_tools::parser::query::Directive;
use graphql_tools::parser::schema as input;
use serde::{Deserialize, Serialize};
use tracing::instrument;

use crate::query_planner::{
    federation_spec::join_field::{OverrideLabel, Percentage},
    federation_spec::{
        demand_control::{CostDirective, ListSizeDirective},
        directives::{
            AuthenticatedDirective, ContextDirective, FederationDirective, JoinFieldDirective,
            JoinGraphDirective, JoinImplementsDirective, JoinTypeDirective,
            JoinUnionMemberDirective, PolicyDirective, RequiresScopesDirective,
        },
    },
};

use super::entity_keys::EntityKeys;

static BUILTIN_SCALARS: [&str; 5] = ["String", "Int", "Float", "Boolean", "ID"];

pub type SchemaDocument = input::Document<'static, String>;

#[derive(Debug, thiserror::Error, Clone)]
pub enum SupergraphStateError {
    #[error("Subgraph not found: '{0}'")]
    SubgraphNotFound(String),
    #[error("Root type not found for operation kind: '{0}'")]
    RootTypeNotFound(OperationKind),
}

#[derive(Debug, Default)]
pub struct ProgressiveOverrides {
    /// A set of all custom string labels used in `@override(label:)`
    /// Std set, the request pipeline keeps the labels it resolves in one.
    pub flags: std::collections::HashSet<String>,
    /// A set of all percentage values used in `@override(label:)`
    pub percentages: HashSet<Percentage>,
}

type InterfaceToObjectTypesMap = HashMap<String, BTreeSet<String>>;
type AbstractPossibleTypesMap = HashMap<String, HashSet<String>>;
type DefinitionMap = HashMap<String, SupergraphDefinition>;

/// Information about linked specifications used in the supergraph
/// (e.g., authenticated, requiresScopes, policy)
struct LinkedSpecifications {
    pub authenticated: bool,
    pub requires_scopes: bool,
    pub policy: bool,
}

impl LinkedSpecifications {
    fn from_schema(schema: &SchemaDocument) -> Self {
        let Some(schema_def) = schema.definitions.iter().find_map(|def| match def {
            input::Definition::SchemaDefinition(schema_def) => Some(schema_def),
            _ => None,
        }) else {
            return Self {
                authenticated: false,
                requires_scopes: false,
                policy: false,
            };
        };

        let mut authenticated = false;
        let mut requires_scopes = false;
        let mut policy = false;

        for directive in &schema_def.directives {
            // Found all of them? Stop searching.
            if authenticated && requires_scopes && policy {
                break;
            }

            if directive.name != "link" {
                continue;
            }

            let url = directive.arguments.iter().find_map(|(name, value)| {
                if name == "url" {
                    if let graphql_tools::parser::query::Value::String(s) = value {
                        return Some(s);
                    }
                }
                None
            });

            let Some(url) = url else {
                continue;
            };

            if !authenticated && url.starts_with("https://specs.apollo.dev/authenticated/") {
                authenticated = true;
            } else if !requires_scopes
                && url.starts_with("https://specs.apollo.dev/requiresScopes/")
            {
                requires_scopes = true;
            } else if !policy && url.starts_with("https://specs.apollo.dev/policy/") {
                policy = true;
            }
        }

        Self {
            authenticated,
            requires_scopes,
            policy,
        }
    }

    /// Conditionally extract @authenticated directives based on whether the spec is enabled
    fn extract_authenticated_directives(
        &self,
        directives: &[Directive<'static, String>],
    ) -> Vec<AuthenticatedDirective> {
        if self.authenticated {
            SupergraphState::extract_directives::<AuthenticatedDirective>(directives)
        } else {
            Default::default()
        }
    }

    /// Conditionally extract @requiresScopes directives based on whether the spec is enabled
    fn extract_requires_scopes_directives(
        &self,
        directives: &[Directive<'static, String>],
    ) -> Vec<RequiresScopesDirective> {
        if self.requires_scopes {
            SupergraphState::extract_directives::<RequiresScopesDirective>(directives)
        } else {
            Default::default()
        }
    }

    /// Conditionally extract @policy directives based on whether the spec is enabled
    fn extract_policy_directives(
        &self,
        directives: &[Directive<'static, String>],
    ) -> Vec<PolicyDirective> {
        if self.policy {
            SupergraphState::extract_directives::<PolicyDirective>(directives)
        } else {
            Default::default()
        }
    }

    fn extract_cost_directive(
        &self,
        directives: &[Directive<'static, String>],
    ) -> Option<CostDirective> {
        SupergraphState::extract_directives::<CostDirective>(directives)
            .into_iter()
            .next()
    }

    fn extract_list_size_directive(
        &self,
        directives: &[Directive<'static, String>],
    ) -> Option<ListSizeDirective> {
        SupergraphState::extract_directives::<ListSizeDirective>(directives)
            .into_iter()
            .next()
    }
}

#[derive(Debug)]
pub struct SupergraphState {
    /// A map all of definitions (def_name, def) that exists in the schema.
    pub definitions: DefinitionMap,
    /// A map of (SUBGRAPH_ID, subgraph_name) to make it easy to resolve
    pub known_subgraphs: HashMap<String, String>,
    /// A set of all known scalars in this schema, including built-ins
    pub known_scalars: HashSet<String>,
    /// A map of (subgraph_name, endpoint) to make it easy to resolve
    /// Std map, the executor builds its subgraph clients from it.
    pub subgraph_endpoint_map: std::collections::HashMap<String, String>,
    /// The root entrypoints
    pub query_type: String,
    pub mutation_type: Option<String>,
    pub subscription_type: Option<String>,
    /// Abstract types (and objects) mapped to their possible concrete types across the supergraph.
    abstract_possible_types: AbstractPossibleTypesMap,
    /// A pre-computed set of all progressive override labels in the supergraph
    pub progressive_overrides: ProgressiveOverrides,
    /// Maps each context name to the object, interface, or union types that declare it.
    pub contexts: HashMap<String, Vec<String>>,
    /// Each subgraph's resolvable `@key`s, by entity type, parsed once. The graph's entity moves
    /// use them, and the executor's `SchemaMetadata` shares them.
    pub entity_keys: Arc<EntityKeys>,
}

impl SupergraphState {
    #[instrument(level = "trace", skip(schema), name = "new_supergraph_state")]
    pub fn new(schema: &SchemaDocument) -> Self {
        let (known_subgraphs, subgraph_endpoint_map) =
            Self::extract_subgraph_names_and_endpoints(schema);
        let linked_specs = LinkedSpecifications::from_schema(schema);

        let definitions = Self::build_map(schema, linked_specs);

        let interface_to_object_types = Self::create_interface_to_object_types(&definitions);

        let abstract_possible_types =
            Self::create_abstract_possible_types(&definitions, &interface_to_object_types);

        let progressive_overrides = Self::extract_progressive_overrides(schema);
        let contexts = Self::extract_contexts(&schema.definitions);

        let known_scalars = Self::extract_known_scalars(schema);
        let query_type = schema.query_type().name.to_string();
        let mutation_type = schema.mutation_type().map(|t| t.name.to_string());
        let subscription_type = schema.subscription_type().map(|t| t.name.to_string());

        let mut instance = Self {
            definitions,
            abstract_possible_types,
            progressive_overrides,
            contexts,
            known_subgraphs,
            subgraph_endpoint_map,
            known_scalars,
            query_type,
            mutation_type,
            subscription_type,
            entity_keys: Arc::default(),
        };

        instance.entity_keys = Arc::new(EntityKeys::new(&instance));

        instance
    }

    pub fn is_scalar_type(&self, type_name: &str) -> bool {
        if BUILTIN_SCALARS.contains(&type_name) {
            return true;
        }

        self.known_scalars.contains(type_name)
    }

    pub fn is_custom_scalar_type(&self, type_name: &str) -> bool {
        !BUILTIN_SCALARS.contains(&type_name) && self.known_scalars.contains(type_name)
    }

    /// Possible concrete types for `type_name` across the entire supergraph.
    pub(crate) fn all_possible_types(&self, type_name: &str) -> Option<&HashSet<String>> {
        self.abstract_possible_types.get(type_name)
    }

    fn create_interface_to_object_types(definitions: &DefinitionMap) -> InterfaceToObjectTypesMap {
        let mut interface_to_object_types = InterfaceToObjectTypesMap::new();

        for definition in definitions.values() {
            let SupergraphDefinition::Object(object_type) = definition else {
                continue;
            };

            for join_implements in &object_type.join_implements {
                interface_to_object_types
                    .entry(join_implements.interface.clone())
                    .or_default()
                    .insert(object_type.name.clone());
            }
        }

        interface_to_object_types
    }

    fn create_abstract_possible_types(
        definitions: &DefinitionMap,
        interface_to_object_types: &InterfaceToObjectTypesMap,
    ) -> AbstractPossibleTypesMap {
        let mut all = AbstractPossibleTypesMap::new();
        for (type_name, definition) in definitions {
            let possible = match definition {
                SupergraphDefinition::Object(_) => HashSet::from_iter([type_name.clone()]),
                SupergraphDefinition::Union(union_type) => union_type
                    .union_members
                    .iter()
                    .map(|member| member.member.clone())
                    .collect(),
                SupergraphDefinition::Interface(_) => interface_to_object_types
                    .get(type_name)
                    .map(|types| types.iter().cloned().collect())
                    .unwrap_or_default(),
                _ => continue,
            };
            all.insert(type_name.clone(), possible);
        }
        all
    }

    /// Every `@override(label:)` on a field of the supergraph
    fn extract_progressive_overrides(schema: &SchemaDocument) -> ProgressiveOverrides {
        let mut overrides = ProgressiveOverrides::default();
        for definition in &schema.definitions {
            let input::Definition::TypeDefinition(definition) = definition else {
                continue;
            };
            let directives: Box<dyn Iterator<Item = &[Directive<'static, String>]>> =
                match definition {
                    input::TypeDefinition::Object(t) => {
                        Box::new(t.fields.iter().map(|f| f.directives.as_slice()))
                    }
                    input::TypeDefinition::Interface(t) => {
                        Box::new(t.fields.iter().map(|f| f.directives.as_slice()))
                    }
                    input::TypeDefinition::InputObject(t) => {
                        Box::new(t.fields.iter().map(|f| f.directives.as_slice()))
                    }
                    _ => continue,
                };
            for directives in directives {
                for join_field in Self::extract_directives::<JoinFieldDirective>(directives) {
                    match join_field.override_label {
                        Some(OverrideLabel::Custom(flag)) => {
                            overrides.flags.insert(flag);
                        }
                        Some(OverrideLabel::Percentage(p)) => {
                            overrides.percentages.insert(p);
                        }
                        None => {}
                    }
                }
            }
        }
        overrides
    }

    fn extract_contexts(
        definitions: &[input::Definition<'static, String>],
    ) -> HashMap<String, Vec<String>> {
        let mut contexts: HashMap<String, Vec<String>> = HashMap::new();
        for definition in definitions {
            let (name, directives) = match definition {
                input::Definition::TypeDefinition(input::TypeDefinition::Object(object)) => {
                    (&object.name, &object.directives)
                }
                input::Definition::TypeDefinition(input::TypeDefinition::Interface(interface)) => {
                    (&interface.name, &interface.directives)
                }
                input::Definition::TypeDefinition(input::TypeDefinition::Union(union)) => {
                    (&union.name, &union.directives)
                }
                _ => continue,
            };
            for context in Self::extract_directives::<ContextDirective>(directives) {
                let types = contexts.entry(context.name).or_default();
                if !types.contains(name) {
                    types.push(name.clone());
                }
            }
        }
        contexts
    }

    fn extract_known_scalars(schema: &SchemaDocument) -> HashSet<String> {
        let mut set = HashSet::new();

        for def in schema.definitions.iter() {
            if let input::Definition::TypeDefinition(input::TypeDefinition::Scalar(scalar_type)) =
                def
            {
                set.insert(scalar_type.name.to_string());
            }
        }

        for builtin in BUILTIN_SCALARS {
            set.insert(builtin.to_string());
        }

        set
    }

    fn extract_subgraph_names_and_endpoints(
        schema: &SchemaDocument,
    ) -> (
        HashMap<String, String>,
        std::collections::HashMap<String, String>,
    ) {
        let mut subgraph_names_map = HashMap::new();
        let mut subgraph_endpoints_map = std::collections::HashMap::new();
        let join_graph_enum = schema.definitions.iter().find_map(|d| match d {
            input::Definition::TypeDefinition(input::TypeDefinition::Enum(e)) => {
                if e.name == "join__Graph" {
                    Some(e)
                } else {
                    None
                }
            }
            _ => None,
        });

        if let Some(join_graph_enum) = join_graph_enum {
            for enum_value in join_graph_enum.values.iter() {
                let graph_id = enum_value.name.to_string();
                let join_graphs =
                    Self::extract_directives::<JoinGraphDirective>(&enum_value.directives);

                if let Some(join_graph_directive) = join_graphs.first() {
                    subgraph_names_map.insert(graph_id, join_graph_directive.name.to_string());
                    subgraph_endpoints_map.insert(
                        join_graph_directive.name.to_string(),
                        join_graph_directive.url.to_string(),
                    );
                }
            }
        }

        (subgraph_names_map, subgraph_endpoints_map)
    }

    #[instrument(level = "trace", skip_all)]
    fn build_map(
        schema: &SchemaDocument,
        linked_specs: LinkedSpecifications,
    ) -> HashMap<String, SupergraphDefinition> {
        // Each of these scans the whole document, so look them up once, not per object type.
        let query_type = schema.query_type().name.as_str();
        let mutation_type = schema.mutation_type().map(|t| t.name.as_str());
        let subscription_type = schema.subscription_type().map(|t| t.name.as_str());
        let root_type_of = |name: &str| {
            if name == query_type {
                Some(OperationKind::Query)
            } else if mutation_type == Some(name) {
                Some(OperationKind::Mutation)
            } else if subscription_type == Some(name) {
                Some(OperationKind::Subscription)
            } else {
                None
            }
        };

        schema
            .definitions
            .iter()
            .filter_map(|definition| match definition {
                input::Definition::TypeDefinition(input::TypeDefinition::Object(object_type)) => {
                    Some((
                        object_type.name.to_string(),
                        SupergraphDefinition::Object(Self::build_object_type(
                            object_type,
                            root_type_of(&object_type.name),
                            &linked_specs,
                        )),
                    ))
                }
                input::Definition::TypeDefinition(input::TypeDefinition::Interface(
                    interface_type,
                )) => Some((
                    interface_type.name.to_string(),
                    SupergraphDefinition::Interface(Self::build_interface_type(
                        interface_type,
                        &linked_specs,
                    )),
                )),
                input::Definition::TypeDefinition(input::TypeDefinition::Enum(enum_type)) => {
                    Some((
                        enum_type.name.to_string(),
                        SupergraphDefinition::Enum(Self::build_enum_type(enum_type, &linked_specs)),
                    ))
                }
                input::Definition::TypeDefinition(input::TypeDefinition::Union(union_type)) => {
                    Some((
                        union_type.name.to_string(),
                        SupergraphDefinition::Union(Self::build_union_type(union_type)),
                    ))
                }
                input::Definition::TypeDefinition(input::TypeDefinition::Scalar(scalar_type)) => {
                    Some((
                        scalar_type.name.to_string(),
                        SupergraphDefinition::Scalar(Self::build_scalar_type(
                            scalar_type,
                            &linked_specs,
                        )),
                    ))
                }
                input::Definition::TypeDefinition(input::TypeDefinition::InputObject(
                    input_object_type,
                )) => Some((
                    input_object_type.name.to_string(),
                    SupergraphDefinition::InputObject(Self::build_input_object_type(
                        input_object_type,
                    )),
                )),
                _ => None,
            })
            .collect()
    }

    #[instrument(level = "trace", skip_all, fields(name = input_object_type.name))]
    fn build_input_object_type(
        input_object_type: &input::InputObjectType<'static, String>,
    ) -> SupergraphInputObjectType {
        SupergraphInputObjectType {
            name: input_object_type.name.to_string(),
            fields: Self::build_input_fields(&input_object_type.fields),
            join_type: Self::extract_directives::<JoinTypeDirective>(&input_object_type.directives),
        }
    }

    #[instrument(level = "trace", skip_all, fields(name = scalar_type.name))]
    fn build_scalar_type(
        scalar_type: &input::ScalarType<'static, String>,
        linked_specs: &LinkedSpecifications,
    ) -> SupergraphScalarType {
        SupergraphScalarType {
            name: scalar_type.name.to_string(),
            join_type: Self::extract_directives::<JoinTypeDirective>(&scalar_type.directives),
            authenticated: linked_specs.extract_authenticated_directives(&scalar_type.directives),
            requires_scopes: linked_specs
                .extract_requires_scopes_directives(&scalar_type.directives),
            policy: linked_specs.extract_policy_directives(&scalar_type.directives),
            cost: linked_specs.extract_cost_directive(&scalar_type.directives),
        }
    }

    #[instrument(level = "trace",skip(union_type), fields(name = union_type.name))]
    fn build_union_type(union_type: &input::UnionType<'static, String>) -> SupergraphUnionType {
        SupergraphUnionType {
            name: union_type.name.to_string(),
            join_type: Self::extract_directives::<JoinTypeDirective>(&union_type.directives),
            types: union_type.types.clone(),
            union_members: Self::extract_directives::<JoinUnionMemberDirective>(
                &union_type.directives,
            ),
        }
    }

    #[instrument(level = "trace",skip_all, fields(name = enum_type.name))]
    fn build_enum_type(
        enum_type: &input::EnumType<'static, String>,
        linked_specs: &LinkedSpecifications,
    ) -> SupergraphEnumType {
        let values: Vec<SupergraphEnumValueType> = enum_type
            .values
            .iter()
            .map(|value| SupergraphEnumValueType {
                name: value.name.to_string(),
            })
            .collect();

        SupergraphEnumType {
            name: enum_type.name.to_string(),
            join_type: Self::extract_directives::<JoinTypeDirective>(&enum_type.directives),
            authenticated: linked_specs.extract_authenticated_directives(&enum_type.directives),
            requires_scopes: linked_specs.extract_requires_scopes_directives(&enum_type.directives),
            policy: linked_specs.extract_policy_directives(&enum_type.directives),
            values,
            cost: linked_specs.extract_cost_directive(&enum_type.directives),
        }
    }

    #[instrument(level = "trace",skip_all, fields(fields_count = fields.len()))]
    fn build_fields(
        fields: &[input::Field<'static, String>],
        linked_specs: &LinkedSpecifications,
    ) -> HashMap<String, SupergraphField> {
        fields
            .iter()
            .map(|field| {
                (
                    field.name.to_string(),
                    SupergraphField {
                        name: field.name.to_string(),
                        field_type: (&field.field_type).into(),
                        directives: FieldDirectives {
                            authenticated: linked_specs
                                .extract_authenticated_directives(&field.directives),
                            requires_scopes: linked_specs
                                .extract_requires_scopes_directives(&field.directives),
                            policy: linked_specs.extract_policy_directives(&field.directives),
                            cost: linked_specs.extract_cost_directive(&field.directives),
                            list_size: linked_specs.extract_list_size_directive(&field.directives),
                            cost_by_arguments: field
                                .arguments
                                .iter()
                                .filter_map(|arg| {
                                    let cost = linked_specs.extract_cost_directive(&arg.directives);
                                    cost.map(|cost| (arg.name.to_string(), cost))
                                })
                                .collect(),
                        }
                        .boxed(),
                        argument_types: field
                            .arguments
                            .iter()
                            .map(|arg| (arg.name.to_string(), (&arg.value_type).into()))
                            .collect(),
                    },
                )
            })
            .collect()
    }

    #[instrument(level = "trace",skip(fields), fields(fields_count = fields.len()))]
    fn build_input_fields(
        fields: &[input::InputValue<'static, String>],
    ) -> HashMap<String, SupergraphField> {
        fields
            .iter()
            .map(|field| {
                (
                    field.name.to_string(),
                    SupergraphField {
                        name: field.name.to_string(),
                        field_type: (&field.value_type).into(),
                        directives: FieldDirectives {
                            cost: Self::extract_directives::<CostDirective>(&field.directives)
                                .into_iter()
                                .next(),
                            ..Default::default()
                        }
                        .boxed(),
                        argument_types: Default::default(),
                    },
                )
            })
            .collect()
    }

    #[instrument(level = "trace",skip_all, fields(name = interface_type.name))]
    fn build_interface_type(
        interface_type: &input::InterfaceType<'static, String>,
        linked_specs: &LinkedSpecifications,
    ) -> SupergraphInterfaceType {
        let fields = Self::build_fields(&interface_type.fields, linked_specs);

        SupergraphInterfaceType {
            name: interface_type.name.to_string(),
            fields,
            join_type: Self::extract_directives::<JoinTypeDirective>(&interface_type.directives),
            join_implements: Self::extract_directives::<JoinImplementsDirective>(
                &interface_type.directives,
            ),
            authenticated: linked_specs
                .extract_authenticated_directives(&interface_type.directives),
            requires_scopes: linked_specs
                .extract_requires_scopes_directives(&interface_type.directives),
            policy: linked_specs.extract_policy_directives(&interface_type.directives),
        }
    }

    #[instrument(level = "trace",skip_all, fields(name = object_type.name))]
    fn build_object_type(
        object_type: &input::ObjectType<'static, String>,
        root_type: Option<OperationKind>,
        linked_specs: &LinkedSpecifications,
    ) -> SupergraphObjectType {
        let fields = Self::build_fields(&object_type.fields, linked_specs);

        SupergraphObjectType {
            name: object_type.name.to_string(),
            fields,
            join_type: Self::extract_directives::<JoinTypeDirective>(&object_type.directives),
            join_implements: Self::extract_directives::<JoinImplementsDirective>(
                &object_type.directives,
            ),
            root_type,
            authenticated: linked_specs.extract_authenticated_directives(&object_type.directives),
            requires_scopes: linked_specs
                .extract_requires_scopes_directives(&object_type.directives),
            policy: linked_specs.extract_policy_directives(&object_type.directives),
            cost: linked_specs.extract_cost_directive(&object_type.directives),
        }
    }

    fn extract_directives<D: FederationDirective>(
        directives: &[Directive<'static, String>],
    ) -> Vec<D> {
        let mut result = directives
            .iter()
            .filter_map(|directive| {
                if D::is(directive) {
                    Some(D::parse(directive))
                } else {
                    None
                }
            })
            .collect::<Vec<D>>();

        result.sort_by(D::sort_order);
        result
    }

    pub fn root_type_name(
        &self,
        operation_kind: Option<&OperationKind>,
    ) -> Result<&str, SupergraphStateError> {
        match operation_kind {
            None | Some(OperationKind::Query) => Ok(&self.query_type),
            Some(OperationKind::Mutation) => {
                self.mutation_type
                    .as_deref()
                    .ok_or(SupergraphStateError::RootTypeNotFound(
                        OperationKind::Mutation,
                    ))
            }
            Some(OperationKind::Subscription) => {
                self.subscription_type
                    .as_deref()
                    .ok_or(SupergraphStateError::RootTypeNotFound(
                        OperationKind::Subscription,
                    ))
            }
        }
    }

    /// panics if the root type is not found for the given operation kind.
    /// Use only when you are sure the root type is present,
    /// like after the operation was validated to have matching root type.
    pub fn expect_root_type_name(&self, operation_kind: Option<&OperationKind>) -> &str {
        self.root_type_name(operation_kind)
            // SAFETY: The root type is guaranteed to exist for the given operation kind,
            // as the operation was validated.
            .unwrap_or_else(|err| panic!("{}", err))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum OperationKind {
    #[serde(rename = "query")]
    Query,
    #[serde(rename = "mutation")]
    Mutation,
    #[serde(rename = "subscription")]
    Subscription,
}

impl OperationKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            OperationKind::Query => "query",
            OperationKind::Mutation => "mutation",
            OperationKind::Subscription => "subscription",
        }
    }

    pub fn is_query(&self) -> bool {
        matches!(self, OperationKind::Query)
    }

    pub fn is_mutation(&self) -> bool {
        matches!(self, OperationKind::Mutation)
    }
}

impl Display for OperationKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OperationKind::Query => write!(f, "query"),
            OperationKind::Mutation => write!(f, "mutation"),
            OperationKind::Subscription => write!(f, "subscription"),
        }
    }
}

impl TryFrom<&str> for OperationKind {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "query" => Ok(OperationKind::Query),
            "mutation" => Ok(OperationKind::Mutation),
            "subscription" => Ok(OperationKind::Subscription),
            _ => Err("invalid operation kind".to_string()),
        }
    }
}

#[derive(Debug)]
pub enum SupergraphDefinition {
    Object(SupergraphObjectType),
    Interface(SupergraphInterfaceType),
    Union(SupergraphUnionType),
    Enum(SupergraphEnumType),
    Scalar(SupergraphScalarType),
    InputObject(SupergraphInputObjectType),
}

#[derive(Debug)]
pub struct SupergraphObjectType {
    pub name: String,
    pub fields: HashMap<String, SupergraphField>,
    pub join_type: Vec<JoinTypeDirective>,
    pub join_implements: Vec<JoinImplementsDirective>,
    pub root_type: Option<OperationKind>,
    pub requires_scopes: Vec<RequiresScopesDirective>,
    pub policy: Vec<PolicyDirective>,
    pub authenticated: Vec<AuthenticatedDirective>,
    pub cost: Option<CostDirective>,
}

impl SupergraphObjectType {}

impl SupergraphInterfaceType {}

#[derive(Debug)]
pub struct SupergraphInterfaceType {
    pub name: String,
    pub fields: HashMap<String, SupergraphField>,
    pub join_type: Vec<JoinTypeDirective>,
    pub join_implements: Vec<JoinImplementsDirective>,
    pub requires_scopes: Vec<RequiresScopesDirective>,
    pub policy: Vec<PolicyDirective>,
    pub authenticated: Vec<AuthenticatedDirective>,
}

#[derive(Debug)]
pub struct SupergraphEnumValueType {
    pub name: String,
}

#[derive(Debug)]
pub struct SupergraphInputObjectType {
    pub name: String,
    pub fields: HashMap<String, SupergraphField>,
    pub join_type: Vec<JoinTypeDirective>,
}

#[derive(Debug)]
pub struct SupergraphScalarType {
    pub name: String,
    pub join_type: Vec<JoinTypeDirective>,
    pub requires_scopes: Vec<RequiresScopesDirective>,
    pub policy: Vec<PolicyDirective>,
    pub authenticated: Vec<AuthenticatedDirective>,
    pub cost: Option<CostDirective>,
}

#[derive(Debug)]
pub struct SupergraphEnumType {
    pub name: String,
    pub values: Vec<SupergraphEnumValueType>,
    pub join_type: Vec<JoinTypeDirective>,
    pub requires_scopes: Vec<RequiresScopesDirective>,
    pub policy: Vec<PolicyDirective>,
    pub authenticated: Vec<AuthenticatedDirective>,
    pub cost: Option<CostDirective>,
}

impl SupergraphEnumType {}

#[derive(Debug)]
pub struct SupergraphUnionType {
    pub name: String,
    pub types: Vec<String>,
    pub join_type: Vec<JoinTypeDirective>,
    pub union_members: Vec<JoinUnionMemberDirective>,
}

impl SupergraphUnionType {}

impl SupergraphDefinition {
    pub fn name(&self) -> &str {
        match self {
            SupergraphDefinition::Object(object_type) => &object_type.name,
            SupergraphDefinition::Interface(interface_type) => &interface_type.name,
            SupergraphDefinition::Union(union_type) => &union_type.name,
            SupergraphDefinition::Enum(enum_type) => &enum_type.name,
            SupergraphDefinition::Scalar(scalar_type) => &scalar_type.name,
            SupergraphDefinition::InputObject(input_type) => &input_type.name,
        }
    }

    pub fn is_composite_type(&self) -> bool {
        matches!(
            self,
            SupergraphDefinition::Object(_)
                | SupergraphDefinition::Interface(_)
                | SupergraphDefinition::Union(_)
        )
    }

    pub fn is_interface_type(&self) -> bool {
        matches!(self, SupergraphDefinition::Interface(_))
    }

    pub fn fields(&self) -> &HashMap<String, SupergraphField> {
        static EMPTY: std::sync::LazyLock<HashMap<String, SupergraphField>> =
            std::sync::LazyLock::new(HashMap::<String, SupergraphField>::new);

        match self {
            SupergraphDefinition::Object(object_type) => &object_type.fields,
            SupergraphDefinition::Interface(interface_type) => &interface_type.fields,
            _ => &EMPTY,
        }
    }

    pub fn join_types(&self) -> &Vec<JoinTypeDirective> {
        match self {
            SupergraphDefinition::Object(object_type) => &object_type.join_type,
            SupergraphDefinition::Interface(interface_type) => &interface_type.join_type,
            SupergraphDefinition::Union(union_type) => &union_type.join_type,
            SupergraphDefinition::Enum(enum_type) => &enum_type.join_type,
            SupergraphDefinition::Scalar(scalar_type) => &scalar_type.join_type,
            SupergraphDefinition::InputObject(input_object_type) => &input_object_type.join_type,
        }
    }
}

#[derive(Debug)]
pub struct SupergraphField {
    pub name: String,
    pub field_type: TypeNode,
    /// (name, type) of each argument, in the order they're defined
    pub argument_types: Box<[(String, TypeNode)]>,
    /// Set only on the few fields with auth or cost directives, kept out of line so the rest
    /// stay small: a supergraph has 100k+ fields
    directives: Option<Box<FieldDirectives>>,
}

#[derive(Debug, Clone, Default)]
struct FieldDirectives {
    requires_scopes: Vec<RequiresScopesDirective>,
    policy: Vec<PolicyDirective>,
    authenticated: Vec<AuthenticatedDirective>,
    cost: Option<CostDirective>,
    list_size: Option<ListSizeDirective>,
    cost_by_arguments: Vec<(String, CostDirective)>,
}

impl FieldDirectives {
    fn is_empty(&self) -> bool {
        self.requires_scopes.is_empty()
            && self.policy.is_empty()
            && self.authenticated.is_empty()
            && self.cost.is_none()
            && self.list_size.is_none()
            && self.cost_by_arguments.is_empty()
    }

    fn boxed(self) -> Option<Box<Self>> {
        (!self.is_empty()).then(|| Box::new(self))
    }
}

impl SupergraphField {
    pub fn requires_scopes(&self) -> &[RequiresScopesDirective] {
        self.directives.as_ref().map_or(&[], |d| &d.requires_scopes)
    }

    pub fn policy(&self) -> &[PolicyDirective] {
        self.directives.as_ref().map_or(&[], |d| &d.policy)
    }

    pub fn authenticated(&self) -> &[AuthenticatedDirective] {
        self.directives.as_ref().map_or(&[], |d| &d.authenticated)
    }

    pub fn cost(&self) -> Option<&CostDirective> {
        self.directives.as_ref()?.cost.as_ref()
    }

    pub fn list_size(&self) -> Option<&ListSizeDirective> {
        self.directives.as_ref()?.list_size.as_ref()
    }

    /// The `@cost` on the argument `name`
    pub fn argument_cost(&self, name: &str) -> Option<&CostDirective> {
        let directives = self.directives.as_ref()?;
        directives
            .cost_by_arguments
            .iter()
            .find_map(|(argument, cost)| (argument == name).then_some(cost))
    }

    pub fn argument_type(&self, name: &str) -> Option<&TypeNode> {
        self.argument_types
            .iter()
            .find_map(|(argument, ty)| (argument == name).then_some(ty))
    }
}

impl SupergraphField {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum TypeNode {
    List(Box<TypeNode>),
    NonNull(Box<TypeNode>),
    Named(String),
}

impl TypeNode {
    pub fn is_non_null(&self) -> bool {
        matches!(self, TypeNode::NonNull(_))
    }

    pub fn unwrap_non_null(&self) -> &TypeNode {
        match self {
            TypeNode::NonNull(inner) => inner.unwrap_non_null(),
            _ => self,
        }
    }

    pub fn is_list(&self) -> bool {
        match self {
            TypeNode::List(_) => true,
            TypeNode::NonNull(inner) => inner.as_ref().is_list(),
            TypeNode::Named(_) => false,
        }
    }

    /// How many lists wrap the named type, `[[Product!]]!` is 2.
    pub fn list_depth(&self) -> usize {
        match self {
            TypeNode::List(inner) => 1 + inner.as_ref().list_depth(),
            TypeNode::NonNull(inner) => inner.as_ref().list_depth(),
            TypeNode::Named(_) => 0,
        }
    }

    pub fn inner_type(&self) -> &str {
        match self {
            TypeNode::List(inner) => inner.as_ref().inner_type(),
            TypeNode::NonNull(inner) => inner.as_ref().inner_type(),
            TypeNode::Named(name) => name,
        }
    }
}

impl Display for TypeNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypeNode::List(inner) => write!(f, "[{}]", inner),
            TypeNode::NonNull(inner) => write!(f, "{}!", inner),
            TypeNode::Named(name) => write!(f, "{}", name),
        }
    }
}

impl<'a, T: input::Text<'a>> From<&input::Type<'a, T>> for TypeNode {
    fn from(input_type: &input::Type<'a, T>) -> Self {
        match input_type {
            input::Type::ListType(inner) => TypeNode::List(Box::new(inner.as_ref().into())),
            input::Type::NonNullType(inner) => TypeNode::NonNull(Box::new(inner.as_ref().into())),
            input::Type::NamedType(name) => TypeNode::Named(name.as_ref().to_string()),
        }
    }
}

impl From<&crate::sdl::Ty<'_>> for TypeNode {
    fn from(ty: &crate::sdl::Ty<'_>) -> Self {
        match ty {
            crate::sdl::Ty::List(inner) => TypeNode::List(Box::new(inner.as_ref().into())),
            crate::sdl::Ty::NonNull(inner) => TypeNode::NonNull(Box::new(inner.as_ref().into())),
            crate::sdl::Ty::Named(name) => TypeNode::Named(name.to_string()),
        }
    }
}

impl TryFrom<&str> for TypeNode {
    type Error = &'static str;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        // The implementation now assumes the string is pre-trimmed.
        // We add a check for an empty string, which is invalid.
        if s.is_empty() {
            return Err("Input string for type parsing cannot be empty.");
        }

        // 1. Check for the NonNull operator `!` at the end.
        if let Some(inner) = s.strip_suffix('!') {
            // Recursively parse the inner type.
            let inner_type = TypeNode::try_from(inner)?;
            return Ok(TypeNode::NonNull(Box::new(inner_type)));
        }

        // 2. Check for the List operator `[]`.
        if let Some(inner) = s.strip_prefix('[') {
            if let Some(inner_content) = inner.strip_suffix(']') {
                // Recursively parse the content inside the brackets.
                let inner_type = TypeNode::try_from(inner_content)?;
                return Ok(TypeNode::List(Box::new(inner_type)));
            } else {
                return Err("Mismatched brackets in list type");
            }
        }

        // 3. Base Case: Handle the Named type.
        if !s.contains(['[', ']', '!']) {
            Ok(TypeNode::Named(s.to_string()))
        } else {
            Err("Invalid named type format")
        }
    }
}

#[cfg(test)]
mod tests {
    use ahash::HashSet;

    use crate::query_planner::utils::parsing::parse_schema;

    use super::SupergraphState;

    #[test]
    fn precomputes_possible_abstract_types() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixture/tests/partial-union-complex.supergraph.graphql"
        );
        let supergraph =
            SupergraphState::new(&parse_schema(&std::fs::read_to_string(path).unwrap()));

        let expected_all = HashSet::from_iter([
            "Common".to_string(),
            "OnlyA".to_string(),
            "OnlyB".to_string(),
        ]);
        assert_eq!(supergraph.all_possible_types("Action"), Some(&expected_all));

        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixture/tests/abstract-types.supergraph.graphql"
        );
        let supergraph =
            SupergraphState::new(&parse_schema(&std::fs::read_to_string(path).unwrap()));
        let expected_implementors =
            HashSet::from_iter(["Book".to_string(), "Magazine".to_string()]);
        assert_eq!(
            supergraph.all_possible_types("Product"),
            Some(&expected_implementors)
        );
    }
}
