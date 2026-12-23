use std::{
    cell::RefCell,
    collections::HashSet,
    fmt::{Debug, Display},
    hash::Hash,
    sync::Arc,
};

use petgraph::graph::{EdgeIndex, EdgeReference as GraphEdgeReference, NodeIndex};

use crate::query_planner::{
    ast::type_aware_selection::TypeAwareSelection,
    federation_spec::directives::JoinFieldDirective,
    state::supergraph_state::{OperationKind, SubgraphName, TypeNode},
};

#[derive(Debug, Clone)]
pub struct EntityMove<'graph> {
    pub key: &'graph str,
    pub requirements: Arc<TypeAwareSelection<'graph>>,
    /// Indicates whether the move is to an interface entity.
    ///
    /// Object @key -> Object @key (@interfaceObject)
    ///
    /// Interface @key -> Interface @key
    pub is_interface: bool,
}

#[derive(Debug, Clone)]
pub struct InterfaceObjectTypeMove<'graph> {
    pub object_type_name: &'graph str,
    pub requirements: Arc<TypeAwareSelection<'graph>>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct ContextArgument<'graph> {
    pub name: String,
    pub type_in_graph: TypeNode,
    /// The selection parsed once for each type that declares this context.
    /// Shared by every field reading the same context selection in a subgraph.
    pub selections: Arc<[TypeAwareSelection<'graph>]>,
}

/// Represent a simple file move
#[derive(Debug, PartialEq, Clone)]
pub struct FieldMove<'graph> {
    pub name: &'graph str,
    pub type_name: &'graph str,
    pub is_leaf: bool,
    pub list_depth: usize,
    pub join_field: Option<&'graph JoinFieldDirective>,
    pub requirements: Option<Arc<TypeAwareSelection<'graph>>>,
    pub context_arguments: Vec<ContextArgument<'graph>>,
    pub override_rule: OverrideRule,
}

/// Represent a simple file move
#[derive(Debug, PartialEq, Clone)]
pub struct ReentryMove {
    pub name: String,
    pub type_name: String,
    pub list_depth: usize,
    /// The `@override` rule of the field it re-enters with, see `FieldMove`.
    pub override_rule: OverrideRule,
}

/// When a field can be resolved in its subgraph, as far as `@override` goes.
#[derive(Debug, PartialEq, Clone)]
pub enum OverrideRule {
    /// The field isn't part of an override.
    Always,
    /// Another subgraph took the field over for good.
    Never,
    /// This subgraph takes the field over from another one while the label is on.
    WhenActive(OverrideLabel),
    /// Another subgraph takes the field over while the label is on.
    UnlessActive(OverrideLabel),
}

impl OverrideRule {
    /// `taken_over` is set when another subgraph overrides the field, with its label if it has
    /// one. `own_label` is the label this subgraph overrides another one with. Being overridden
    /// wins when a field is both.
    pub fn new(
        taken_over: Option<Option<OverrideLabel>>,
        own_label: Option<OverrideLabel>,
    ) -> Self {
        match (taken_over, own_label) {
            (Some(Some(label)), _) => Self::UnlessActive(label),
            (Some(None), _) => Self::Never,
            (None, Some(label)) => Self::WhenActive(label),
            (None, None) => Self::Always,
        }
    }

    /// Whether the field is resolvable in its subgraph for the request.
    pub fn allows(&self, ctx: &PlannerOverrideContext) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::WhenActive(label) => ctx.is_active(label),
            Self::UnlessActive(label) => !ctx.is_active(label),
        }
    }
}

type ActiveFlags = HashSet<String>;

#[derive(Default)]
pub struct PlannerOverrideContext {
    active_flags: ActiveFlags,
    request_percentage_value: Percentage,
    /// The labels the planner asked about, see `recording`.
    asked: Option<RefCell<HashSet<OverrideLabel>>>,
}

impl PlannerOverrideContext {
    pub fn new(active_flags: ActiveFlags, request_percentage_value: Percentage) -> Self {
        Self {
            active_flags,
            request_percentage_value,
            asked: None,
        }
    }

    /// Also records the labels the planner asks about. Nothing else about the overrides decides
    /// how a plan looks, so every request that has the same ones of these labels on gets the same
    /// plan.
    pub fn recording(active_flags: ActiveFlags, request_percentage_value: Percentage) -> Self {
        Self {
            asked: Some(RefCell::default()),
            ..Self::new(active_flags, request_percentage_value)
        }
    }

    /// The labels the planner asked about, none when they weren't recorded.
    pub fn into_asked(self) -> HashSet<OverrideLabel> {
        self.asked.map(RefCell::into_inner).unwrap_or_default()
    }

    pub fn from_percentage(value: f64) -> Self {
        Self {
            asked: None,
            active_flags: Default::default(),
            request_percentage_value: (value * (PERCENTAGE_SCALE_FACTOR as f64)) as u64,
        }
    }

    pub fn from_flag(value: String) -> Self {
        Self {
            asked: None,
            active_flags: HashSet::from([value]),
            request_percentage_value: 0,
        }
    }

    pub fn is_flag_active(&self, flag_name: &str) -> bool {
        self.active_flags.contains(flag_name)
    }

    pub fn is_in_range(&self, percentage: &Percentage) -> bool {
        &self.request_percentage_value < percentage
    }

    /// Whether an `@override` label is on for the request.
    fn is_active(&self, label: &OverrideLabel) -> bool {
        if let Some(asked) = &self.asked {
            if !asked.borrow().contains(label) {
                asked.borrow_mut().insert(label.clone());
            }
        }
        match label {
            OverrideLabel::Custom(flag_name) => self.is_flag_active(flag_name),
            OverrideLabel::Percentage(percentage) => self.is_in_range(percentage),
        }
    }
}

/// Represents a percentage value
/// as I.F multiplied by 100_000_000
/// Where I is a number between 0 and 100
/// and F represents 8 fraction digits.
/// Min 000.00000000
/// Max 100.00000000
///
/// Why 8? That's the maximum precision composition allows.
pub type Percentage = u64;
pub const PERCENTAGE_SCALE_FACTOR: u64 = 100_000_000;

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub enum OverrideLabel {
    Custom(String),
    Percentage(Percentage),
}

impl Display for OverrideLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OverrideLabel::Custom(label) => write!(f, "{}", label),
            OverrideLabel::Percentage(percentage) => {
                write!(f, "{}%", percentage / PERCENTAGE_SCALE_FACTOR)
            }
        }
    }
}

/// What every move but a field move costs: entity moves, re-entries, abstract and interface
/// object moves. A field move costs 1.
pub const NON_FIELD_MOVE_COST: u64 = 1000;

#[derive(Clone)]
pub enum Edge<'graph> {
    SubgraphEntrypoint {
        name: SubgraphName,
        operation_kind: OperationKind,
    },
    FieldMove(Box<FieldMove<'graph>>),
    /// Boxed like `FieldMove`: it's rare, and inline it would make every edge bigger.
    ReentryMove(Box<ReentryMove>),
    EntityMove(EntityMove<'graph>),
    /// join__implements
    AbstractMove(&'graph str),
    /// A special edge representing a case where an inline fragment is used with a condition,
    /// and we don't really move anywhere, but we need to ensure that
    /// the condition is preserved when planning the query.
    Selfie(&'graph str),
    /// Represents a special case where going from @interfaceObject
    /// to an object type due to the `__typename` field usage,
    /// or usage of a type condition (fragment),
    /// is not possible as the interface is fake, it's an object type,
    /// so there's no subgraph-level information about object types
    /// implementing the interface,
    /// and resolving the `__typename` in the subgraph
    /// would result in a incorrect value (name of the @interfaceObject type).
    /// This enum variant tells the Query Planner to do an entity call,
    /// to verify the type condition or resolve the __typename.
    InterfaceObjectTypeMove(InterfaceObjectTypeMove<'graph>),
}

/// An edge with its ends, like petgraph's own, which only its iterators make. This one can be
/// made from an edge's index without going through the edges before it.
#[derive(Debug, Clone, Copy)]
pub struct EdgeReference<'a> {
    index: EdgeIndex,
    source: NodeIndex,
    target: NodeIndex,
    weight: &'a Edge<'a>,
}

impl<'a> EdgeReference<'a> {
    pub(crate) fn new(index: EdgeIndex, edge: &'a petgraph::graph::Edge<Edge<'a>>) -> Self {
        Self {
            index,
            source: edge.source(),
            target: edge.target(),
            weight: &edge.weight,
        }
    }

    pub fn id(&self) -> EdgeIndex {
        self.index
    }

    pub fn source(&self) -> NodeIndex {
        self.source
    }

    pub fn target(&self) -> NodeIndex {
        self.target
    }

    pub fn weight(&self) -> &'a Edge<'a> {
        self.weight
    }
}

impl<'a> From<GraphEdgeReference<'a, Edge<'a>>> for EdgeReference<'a> {
    fn from(edge: GraphEdgeReference<'a, Edge<'a>>) -> Self {
        use petgraph::visit::EdgeRef;
        Self {
            index: edge.id(),
            source: edge.source(),
            target: edge.target(),
            weight: edge.weight(),
        }
    }
}

impl<'graph> Edge<'graph> {
    pub fn create_entity_move(
        key: &'graph str,
        selection: Arc<TypeAwareSelection<'graph>>,
        is_interface: bool,
    ) -> Self {
        Self::EntityMove(EntityMove {
            key,
            requirements: selection,
            is_interface,
        })
    }

    pub fn create_interface_object_type_move(
        object_type_name: &'graph str,
        selection: Arc<TypeAwareSelection<'graph>>,
    ) -> Self {
        Self::InterfaceObjectTypeMove(InterfaceObjectTypeMove {
            object_type_name,
            requirements: selection,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_field_move(
        name: &'graph str,
        type_name: &'graph str,
        is_leaf: bool,
        list_depth: usize,
        join_field: Option<&'graph JoinFieldDirective>,
        requirements: Option<Arc<TypeAwareSelection<'graph>>>,
        context_arguments: Vec<ContextArgument<'graph>>,
        taken_over: Option<Option<OverrideLabel>>,
    ) -> Self {
        let override_rule = OverrideRule::new(
            taken_over,
            join_field.and_then(|jf| jf.override_label.clone()),
        );

        Self::FieldMove(Box::new(FieldMove {
            name,
            type_name,
            is_leaf,
            list_depth,
            join_field,
            requirements,
            context_arguments,
            override_rule,
        }))
    }

    pub fn create_reentry_move(
        name: String,
        type_name: String,
        list_depth: usize,
        join_field: Option<&JoinFieldDirective>,
        taken_over: Option<Option<OverrideLabel>>,
    ) -> Self {
        Self::ReentryMove(Box::new(ReentryMove {
            name,
            type_name,
            list_depth,
            override_rule: OverrideRule::new(
                taken_over,
                join_field.and_then(|jf| jf.override_label.clone()),
            ),
        }))
    }

    /// Whether the edge can be taken for the request, as far as `@override` goes. Only a field
    /// and the re-entry next to it have override rules.
    pub fn satisfies_override_rules(&self, ctx: &PlannerOverrideContext) -> bool {
        match self {
            Self::FieldMove(field_move) => field_move.override_rule.allows(ctx),
            Self::ReentryMove(reentry) => reentry.override_rule.allows(ctx),
            _ => true,
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Self::FieldMove(fm) => fm.name,
            Self::ReentryMove(fm) => &fm.name,
            Self::EntityMove(EntityMove { key, .. }) => key,
            Self::AbstractMove(id) => id,
            Self::Selfie(_) => "selfie",
            Self::SubgraphEntrypoint { name, .. } => &name.0,
            Self::InterfaceObjectTypeMove(InterfaceObjectTypeMove {
                object_type_name, ..
            }) => object_type_name,
        }
    }

    pub fn requirements(&self) -> Option<&TypeAwareSelection<'_>> {
        match self {
            Self::EntityMove(entity_move) => Some(entity_move.requirements.as_ref()),
            Self::InterfaceObjectTypeMove(m) => Some(m.requirements.as_ref()),
            Self::FieldMove(field_move) => field_move.requirements.as_deref(),
            _ => None,
        }
    }

    pub fn cost(&self) -> u64 {
        let move_cost = match self {
            Self::FieldMove(_) => 1,
            _ => NON_FIELD_MOVE_COST,
        };

        let requirement_cost = match self.requirements() {
            Some(selection) => selection.selection_set.cost(),
            None => 0,
        };

        // context cost depends on the matched ancestor, so pathfinder costs the resolved
        // selection instead of charging every possible declaring type here.

        move_cost + requirement_cost
    }
}

impl Display for Edge<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Edge::SubgraphEntrypoint { name, .. } => write!(f, "{}", name.0),
            Edge::EntityMove(EntityMove { .. }) => write!(f, "🔑"),
            Edge::AbstractMove(_) => write!(f, "🔮"),
            Edge::Selfie(_) => write!(f, "🤳"),
            Edge::FieldMove(field_move) => write!(f, "{}", field_move.name),
            Edge::InterfaceObjectTypeMove(m) => write!(f, "🔎 {}", m.object_type_name),
            Edge::ReentryMove(fm) => write!(f, "🔁 {}", fm.name),
        }?;

        if let Some(reqs) = self.requirements() {
            write!(f, "🧩{}", reqs.selection_set)?
        };

        Ok(())
    }
}

impl Debug for Edge<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Edge::SubgraphEntrypoint { name, .. } => write!(f, "🚪 subgraph({})", name.0),
            Edge::ReentryMove(fm) => write!(f, "🔁 {}", fm.name),
            Edge::FieldMove(fm) => {
                // Start with the field name
                let mut result = write!(f, "{}", fm.name);

                // Add requires directive if present
                if let Some(jf) = &fm.join_field {
                    if let Some(req) = &jf.requires {
                        result = result.and_then(|_| write!(f, " @requires({})", req));
                    }

                    // Add provides directive if present
                    if jf.provides.is_some() {
                        result = result.and_then(|_| write!(f, " @provides"));
                    }

                    // Add other relevant directives like external, override, etc.
                    if jf.external {
                        result = result.and_then(|_| write!(f, " @external"));
                    }

                    if let Some(override_from) = &jf.override_value {
                        let label = jf
                            .override_label
                            .as_ref()
                            .map_or("".to_string(), |label| format!(", label: {}", label));

                        result = result.and_then(|_| {
                            write!(f, " @override(from: {}{})", override_from, label)
                        });
                    }
                }

                result
            }
            Edge::EntityMove(EntityMove { key, .. }) => {
                write!(f, "🔑 {}", key)
            }
            Edge::AbstractMove(name) => write!(f, "🔮 {}", name),
            Edge::Selfie(_) => write!(f, "🤳"),
            Edge::InterfaceObjectTypeMove(m) => write!(f, "🔎 {}", m.object_type_name),
        }
    }
}

impl PartialEq for Edge<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Edge::SubgraphEntrypoint { name: graph_id, .. },
                Edge::SubgraphEntrypoint {
                    name: other_graph_id,
                    ..
                },
            ) => graph_id == other_graph_id,
            (Edge::FieldMove(fm1), Edge::FieldMove(fm2)) => fm1 == fm2,
            (Edge::ReentryMove(rm1), Edge::ReentryMove(rm2)) => rm1 == rm2,
            (
                Edge::EntityMove(EntityMove { key, .. }),
                Edge::EntityMove(EntityMove { key: other_key, .. }),
            ) => key == other_key,

            (Edge::AbstractMove(name), Edge::AbstractMove(other_name)) => name == other_name,
            (Edge::InterfaceObjectTypeMove(st), Edge::InterfaceObjectTypeMove(ot)) => {
                st.object_type_name == ot.object_type_name
            }

            _ => false,
        }
    }
}
