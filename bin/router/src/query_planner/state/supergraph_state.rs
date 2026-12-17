use std::{borrow::Cow, cell::LazyCell, fmt::Display, sync::Arc};

use ahash::{HashMap, HashMapExt, HashSet};
use serde::{Deserialize, Serialize};
use tracing::instrument;

use crate::query_planner::federation_spec::{
    demand_control::{CostDirective, ListSizeDirective},
    directives::{
        AuthenticatedDirective, ContextDirective, FederationDirective, JoinFieldDirective,
        JoinGraphDirective, JoinImplementsDirective, JoinUnionMemberDirective, PolicyDirective,
        RequiresScopesDirective,
    },
    join_field::{OverrideLabel, Percentage},
    string_arg,
};
use crate::sdl::{Def, Directive, Document, Kind, Ty, TypeDef};

use super::entity_keys::EntityKeys;

static BUILTIN_SCALARS: [&str; 5] = ["String", "Int", "Float", "Boolean", "ID"];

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

type DefinitionMap<'s> = HashMap<&'s str, SupergraphDefinition<'s>>;
/// Finds an input object type by name
type FindInput<'f, 'd, 's> = &'f dyn Fn(&str) -> Option<&'d TypeDef<'s>>;

/// Which auth specs the supergraph links: their directives count only then
struct LinkedSpecifications {
    authenticated: bool,
    requires_scopes: bool,
    policy: bool,
}

impl LinkedSpecifications {
    fn from_document(document: &Document<'_>) -> Self {
        let mut specs = Self {
            authenticated: false,
            requires_scopes: false,
            policy: false,
        };
        let Some(schema) = document.defs.iter().find_map(|def| match def {
            Def::Schema(schema) if !schema.extend => Some(schema),
            _ => None,
        }) else {
            return specs;
        };
        for directive in schema.dirs.iter().filter(|d| d.name == "link") {
            let Some(url) = directive.arg("url").and_then(string_arg) else {
                continue;
            };
            specs.authenticated |= url.starts_with("https://specs.apollo.dev/authenticated/");
            specs.requires_scopes |= url.starts_with("https://specs.apollo.dev/requiresScopes/");
            specs.policy |= url.starts_with("https://specs.apollo.dev/policy/");
        }
        specs
    }

    /// Auth and cost directives on a type, field or argument; `None` when there are none
    fn directives(&self, dirs: &[Directive<'_>]) -> Option<Box<Directives>> {
        let gated = |on: bool| if on { dirs } else { &[] };
        Directives {
            authenticated: extract(gated(self.authenticated)),
            requires_scopes: extract(gated(self.requires_scopes)),
            policy: extract(gated(self.policy)),
            cost: extract(dirs).into_iter().next(),
            list_size: extract(dirs).into_iter().next(),
            cost_by_arguments: Vec::new(),
        }
        .boxed()
    }
}

/// Every directive of kind `D` in `dirs`, in its sort order
fn extract<'s, D: FederationDirective<'s>>(dirs: &[Directive<'s>]) -> Vec<D> {
    let mut result: Vec<D> = dirs.iter().filter(|d| D::is(d)).map(D::parse).collect();
    result.sort_by(D::sort_order);
    result
}

/// The supergraph's types, subgraphs and keys, as normalization, auth, demand control and the
/// executor read them. Names borrow from the supergraph's text.
#[derive(Debug)]
pub struct SupergraphState<'s> {
    /// Every type definition, by name
    pub definitions: DefinitionMap<'s>,
    /// Subgraph id (the `join__Graph` value) -> subgraph name
    pub known_subgraphs: HashMap<&'s str, Cow<'s, str>>,
    /// A set of all known scalars in this schema, including built-ins
    known_scalars: HashSet<&'s str>,
    /// A map of (subgraph_name, endpoint) to make it easy to resolve
    /// Std map, the executor builds its subgraph clients from it.
    pub subgraph_endpoint_map: std::collections::HashMap<String, String>,
    /// The root entrypoints
    pub query_type: &'s str,
    pub mutation_type: Option<&'s str>,
    pub subscription_type: Option<&'s str>,
    /// Abstract types (and objects) mapped to their possible concrete types across the supergraph.
    abstract_possible_types: HashMap<&'s str, HashSet<&'s str>>,
    /// A pre-computed set of all progressive override labels in the supergraph
    pub progressive_overrides: ProgressiveOverrides,
    /// Maps each context name to the object, interface, or union types that declare it.
    pub contexts: HashMap<Cow<'s, str>, Vec<&'s str>>,
    /// Each subgraph's resolvable `@key`s, by entity type, parsed once. The executor's
    /// `SchemaMetadata` shares them.
    pub entity_keys: Arc<EntityKeys>,
}

impl<'s> SupergraphState<'s> {
    #[instrument(level = "trace", skip_all, name = "new_supergraph_state")]
    pub fn new(document: &Document<'s>) -> Self {
        let (known_subgraphs, subgraph_endpoint_map) = Self::subgraphs(document);
        let linked_specs = LinkedSpecifications::from_document(document);

        let query_type = document
            .root_type("query", "Query")
            // `Schemas::new` turns a supergraph down without one
            .expect("Query type not found in schema");
        let mutation_type = document.root_type("mutation", "Mutation");
        let subscription_type = document.root_type("subscription", "Subscription");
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

        // only a nested `@listSize` slicing argument needs it, most supergraphs have none
        let input_objects = LazyCell::new(|| {
            let inputs = document.type_defs().filter(|t| t.kind == Kind::InputObject);
            inputs.map(|t| (t.name, t)).collect::<HashMap<_, _>>()
        });
        let find_input = |name: &str| input_objects.get(name).copied();

        let mut definitions = DefinitionMap::new();
        let mut known_scalars: HashSet<&'s str> = BUILTIN_SCALARS.into_iter().collect();
        let mut implementations: HashMap<&'s str, HashSet<&'s str>> = HashMap::new();
        let mut abstract_possible_types: HashMap<&'s str, HashSet<&'s str>> = HashMap::new();
        let mut progressive_overrides = ProgressiveOverrides::default();
        let mut contexts: HashMap<Cow<'s, str>, Vec<&'s str>> = HashMap::new();

        for ty in document.type_defs() {
            match ty.kind {
                Kind::Scalar => {
                    known_scalars.insert(ty.name);
                }
                Kind::Object => {
                    abstract_possible_types.insert(ty.name, HashSet::from_iter([ty.name]));
                    for implements in extract::<JoinImplementsDirective>(&ty.dirs) {
                        implementations
                            .entry(implements.interface)
                            .or_default()
                            .insert(ty.name);
                    }
                }
                Kind::Union => {
                    let members = extract::<JoinUnionMemberDirective>(&ty.dirs)
                        .into_iter()
                        .map(|member| member.member)
                        .collect();
                    abstract_possible_types.insert(ty.name, members);
                }
                _ => {}
            }
            if matches!(ty.kind, Kind::Object | Kind::Interface | Kind::Union) {
                for context in extract::<ContextDirective>(&ty.dirs) {
                    let types = contexts.entry(context.name).or_default();
                    if !types.contains(&ty.name) {
                        types.push(ty.name);
                    }
                }
            }
            Self::collect_overrides(ty, &mut progressive_overrides);
            let root_type = (ty.kind == Kind::Object)
                .then(|| root_type_of(ty.name))
                .flatten();
            definitions.insert(
                ty.name,
                SupergraphDefinition::new(ty, root_type, &linked_specs, &find_input),
            );
        }
        for ty in document.type_defs().filter(|t| t.kind == Kind::Interface) {
            let objects = implementations.remove(ty.name).unwrap_or_default();
            abstract_possible_types.insert(ty.name, objects);
        }

        let entity_keys = Arc::new(EntityKeys::new(document, &known_subgraphs));

        Self {
            definitions,
            known_subgraphs,
            known_scalars,
            subgraph_endpoint_map,
            query_type,
            mutation_type,
            subscription_type,
            abstract_possible_types,
            progressive_overrides,
            contexts,
            entity_keys,
        }
    }

    pub fn is_scalar_type(&self, type_name: &str) -> bool {
        self.known_scalars.contains(type_name)
    }

    pub fn is_custom_scalar_type(&self, type_name: &str) -> bool {
        !BUILTIN_SCALARS.contains(&type_name) && self.known_scalars.contains(type_name)
    }

    /// Possible concrete types for `type_name` across the entire supergraph.
    pub(crate) fn all_possible_types(&self, type_name: &str) -> Option<&HashSet<&'s str>> {
        self.abstract_possible_types.get(type_name)
    }

    /// Every `@override(label:)` on the type's fields
    fn collect_overrides(ty: &TypeDef<'s>, overrides: &mut ProgressiveOverrides) {
        let fields = ty.fields.iter().map(|f| &f.dirs);
        let inputs = ty.inputs.iter().map(|f| &f.dirs);
        for dirs in fields.chain(inputs) {
            for directive in dirs.iter().filter(|d| d.name == JoinFieldDirective::NAME) {
                match JoinFieldDirective::override_label(directive) {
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

    /// The `join__Graph` values: subgraph id -> name, and name -> url
    #[allow(clippy::type_complexity)]
    fn subgraphs(
        document: &Document<'s>,
    ) -> (
        HashMap<&'s str, Cow<'s, str>>,
        std::collections::HashMap<String, String>,
    ) {
        let mut names = HashMap::new();
        let mut endpoints = std::collections::HashMap::new();
        let Some(graphs) = document
            .type_defs()
            .find(|t| t.kind == Kind::Enum && t.name == "join__Graph")
        else {
            return (names, endpoints);
        };
        for value in &graphs.values {
            let Some(graph) = extract::<JoinGraphDirective>(&value.dirs)
                .into_iter()
                .next()
            else {
                continue;
            };
            endpoints.insert(graph.name.to_string(), graph.url.into_owned());
            names.insert(value.name, graph.name);
        }
        (names, endpoints)
    }

    pub fn root_type_name(
        &self,
        operation_kind: Option<&OperationKind>,
    ) -> Result<&'s str, SupergraphStateError> {
        match operation_kind {
            None | Some(OperationKind::Query) => Ok(self.query_type),
            Some(OperationKind::Mutation) => {
                self.mutation_type
                    .ok_or(SupergraphStateError::RootTypeNotFound(
                        OperationKind::Mutation,
                    ))
            }
            Some(OperationKind::Subscription) => {
                self.subscription_type
                    .ok_or(SupergraphStateError::RootTypeNotFound(
                        OperationKind::Subscription,
                    ))
            }
        }
    }

    /// panics if the root type is not found for the given operation kind.
    /// Use only when you are sure the root type is present,
    /// like after the operation was validated to have matching root type.
    pub fn expect_root_type_name(&self, operation_kind: Option<&OperationKind>) -> &'s str {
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

/// A type of the supergraph
#[derive(Debug)]
pub struct SupergraphDefinition<'s> {
    pub name: &'s str,
    pub kind: Kind,
    /// Fields of an object, interface or input object
    pub fields: HashMap<&'s str, SupergraphField<'s>>,
    /// Values of an enum, members of a union, as written
    pub members: Box<[&'s str]>,
    /// For a root object type, which root it is
    pub root_type: Option<OperationKind>,
    /// Auth and `@cost` on the type, set only when there are any
    directives: Option<Box<Directives>>,
}

impl<'s> SupergraphDefinition<'s> {
    fn new<'d>(
        ty: &'d TypeDef<'s>,
        root_type: Option<OperationKind>,
        linked_specs: &LinkedSpecifications,
        find_input: FindInput<'_, 'd, 's>,
    ) -> Self {
        let fields = match ty.kind {
            Kind::Object | Kind::Interface => ty
                .fields
                .iter()
                .map(|field| {
                    let built = SupergraphField::new(field, linked_specs, find_input);
                    (field.name, built)
                })
                .collect(),
            Kind::InputObject => ty
                .inputs
                .iter()
                .map(|field| (field.name, SupergraphField::input(field)))
                .collect(),
            _ => HashMap::new(),
        };
        let members = match ty.kind {
            Kind::Enum => ty.values.iter().map(|v| v.name).collect(),
            Kind::Union => ty.members.iter().copied().collect(),
            _ => Box::default(),
        };
        let directives = match ty.kind {
            // unions and input objects carry none the router reads
            Kind::Union | Kind::InputObject => None,
            _ => linked_specs.directives(&ty.dirs),
        };
        Self {
            name: ty.name,
            kind: ty.kind,
            fields,
            members,
            root_type,
            directives,
        }
    }

    pub fn name(&self) -> &'s str {
        self.name
    }

    pub fn is_composite_type(&self) -> bool {
        matches!(self.kind, Kind::Object | Kind::Interface | Kind::Union)
    }

    pub fn is_interface_type(&self) -> bool {
        self.kind == Kind::Interface
    }

    /// Fields of an object or interface: empty for anything else
    pub fn fields(&self) -> &HashMap<&'s str, SupergraphField<'s>> {
        static EMPTY: std::sync::LazyLock<HashMap<&str, SupergraphField<'static>>> =
            std::sync::LazyLock::new(HashMap::new);
        match self.kind {
            Kind::Object | Kind::Interface => &self.fields,
            _ => &EMPTY,
        }
    }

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
}

/// A field of an object, interface or input object
#[derive(Debug)]
pub struct SupergraphField<'s> {
    pub name: &'s str,
    pub field_type: Ty<'s>,
    /// (name, type) of each argument, in the order they're defined
    pub argument_types: Box<[(&'s str, Ty<'s>)]>,
    /// Set only on the few fields with auth or cost directives, kept out of line so the rest
    /// stay small: a supergraph has 100k+ fields
    directives: Option<Box<Directives>>,
}

/// Auth and cost directives of a type or field
#[derive(Debug, Clone, Default)]
struct Directives {
    requires_scopes: Vec<RequiresScopesDirective>,
    policy: Vec<PolicyDirective>,
    authenticated: Vec<AuthenticatedDirective>,
    cost: Option<CostDirective>,
    list_size: Option<ListSizeDirective>,
    cost_by_arguments: Vec<(String, CostDirective)>,
}

impl Directives {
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

impl<'s> SupergraphField<'s> {
    fn new<'d>(
        field: &'d crate::sdl::Field<'s>,
        linked_specs: &LinkedSpecifications,
        find_input: FindInput<'_, 'd, 's>,
    ) -> Self {
        let mut directives = linked_specs
            .directives(&field.dirs)
            .map(|d| *d)
            .unwrap_or_default();
        let slicing = directives
            .list_size
            .as_mut()
            .and_then(|size| size.slicing_arguments.as_mut());
        for path in slicing.into_iter().flatten() {
            Arc::make_mut(path).resolve(&field.args, find_input);
        }
        directives.cost_by_arguments = field
            .args
            .iter()
            .filter_map(|arg| {
                let cost = extract::<CostDirective>(&arg.dirs).into_iter().next()?;
                Some((arg.name.to_string(), cost))
            })
            .collect();
        Self {
            name: field.name,
            field_type: field.ty.clone(),
            argument_types: field
                .args
                .iter()
                .map(|arg| (arg.name, arg.ty.clone()))
                .collect(),
            directives: directives.boxed(),
        }
    }

    /// A field of an input object: only its `@cost` is read
    fn input(field: &crate::sdl::InputValue<'s>) -> Self {
        Self {
            name: field.name,
            field_type: field.ty.clone(),
            argument_types: Box::default(),
            directives: Directives {
                cost: extract(&field.dirs).into_iter().next(),
                ..Default::default()
            }
            .boxed(),
        }
    }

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

    pub fn argument_type(&self, name: &str) -> Option<&Ty<'s>> {
        self.argument_types
            .iter()
            .find_map(|(argument, ty)| (*argument == name).then_some(ty))
    }
}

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

    use super::SupergraphState;

    #[test]
    fn precomputes_possible_abstract_types() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixture/tests/partial-union-complex.supergraph.graphql"
        );
        let text = std::fs::read_to_string(path).unwrap();
        let supergraph = SupergraphState::new(&crate::sdl::parse(&text).unwrap());
        let expected_all = HashSet::from_iter(["Common", "OnlyA", "OnlyB"]);
        assert_eq!(supergraph.all_possible_types("Action"), Some(&expected_all));

        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixture/tests/abstract-types.supergraph.graphql"
        );
        let text = std::fs::read_to_string(path).unwrap();
        let supergraph = SupergraphState::new(&crate::sdl::parse(&text).unwrap());
        let expected_implementors = HashSet::from_iter(["Book", "Magazine"]);
        assert_eq!(
            supergraph.all_possible_types("Product"),
            Some(&expected_implementors)
        );
    }
}
