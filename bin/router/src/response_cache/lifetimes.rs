//! Entry lifetimes from the cache control spec: `@join__directive(name: "hive__cacheControl")`
//! in the supergraph, per subgraph, per type and per field. Read once per supergraph, then
//! once per fetch, kept with the plan.
//!
//! The supergraph carries hints as the subgraphs wrote them. This is the only place that works
//! anything out from them:
//!
//! - An object type has its own hint. An interface's `maxAge` is its own, or else the lowest of
//!   the types it can be in that subgraph, like a union's. It's `PRIVATE` when any of them is.
//! - A field's `maxAge` is its own, or else its return type's. It's `PRIVATE` when either is. On
//!   an interface, it's the lowest over the types the object can be, each with its own field.
//! - A fetch gets the lowest `maxAge` of what it selects, and `PRIVATE` from any of it.
//! - In an entity fetch there's no field returning the entity, so its type's `maxAge` is what its
//!   fields without their own count as. `PRIVATE` on the type covers all of them.

use ahash::{HashMap as AHashMap, HashSet as AHashSet};
use graphql_tools::{
    parser::query::{self, Selection},
    static_graphql::schema::{self, Document as SchemaDocument, TypeDefinition},
};
use hive_federation_composition::cache::{
    CacheControl, CacheControlScope, CacheVersion, CACHE_CONTROL_JOIN_DIRECTIVE,
};
use smallvec::SmallVec;

use crate::{
    config::response_cache::{MissingMaxAge, MissingScope},
    executor::introspection::schema::SchemaMetadata,
    query_planner::state::entity_keys::{EntityKeys, KeysByType},
};

use super::{
    key::{CacheKeyPair, FetchKind},
    operation::{Fragments, Operation, Selected, Set},
    supergraph::{argument, join_directives, join_graphs, JoinGraphs},
    ENTITIES,
};

/// Who may get some data, from the hints about it. In order: the highest of several wins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    /// No hint says anything.
    #[default]
    Silent,
    /// Every hint says `PUBLIC`, so it's shared even when the request has credentials.
    Public,
    /// A hint has no `scope`. Shared, unless the request has credentials. `missing_scope: public`
    /// makes it `Public`.
    Unscoped,
    /// Some data has no hint at all, so nothing can make it `Public`. Only while compiling a
    /// fetch, then it's `Unscoped`.
    Unhinted,
    /// A hint says `PRIVATE`. Nothing undoes it.
    Private,
}

/// What the directive says about some data: the lowest `maxAge`, and who may get it.
/// `max_age: None` means no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hint {
    pub max_age: Option<u32>,
    pub scope: Scope,
}

impl Hint {
    /// What's not known, or has no `maxAge`, counts as.
    const UNCACHEABLE: Hint = Hint {
        max_age: Some(0),
        scope: Scope::Unscoped,
    };

    /// What the walk found, once `missing_scope` is applied.
    fn settle(&mut self, missing_scope: MissingScope) {
        self.scope = match (self.scope, missing_scope) {
            (Scope::Unscoped, MissingScope::Public) => Scope::Public,
            (Scope::Unhinted, _) => Scope::Unscoped,
            (scope, _) => scope,
        };
    }

    /// [`Self::merge`], with `reasons` taking the ones of `other` that decide.
    fn merge_with(
        &mut self,
        other: Hint,
        reasons: &mut Reasons,
        max_age: impl FnOnce() -> Box<str>,
        scope: impl FnOnce() -> Box<str>,
    ) {
        if other
            .max_age
            .is_some_and(|new| self.max_age.is_none_or(|known| new < known))
        {
            reasons.max_age = max_age();
        }
        if other.scope > self.scope {
            reasons.scope = scope();
        }
        self.merge(other);
    }

    fn merge(&mut self, other: Hint) {
        self.max_age = lowest(self.max_age, other.max_age);
        self.scope = self.scope.max(other.scope);
    }
}

fn lowest(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The hints of a fetch's entries together, for the client header and the store decision.
/// `complete` says every entry has a `max_age`, so without a header lifetime the fetch has one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HintSummary {
    pub hint: Hint,
    pub complete: bool,
}

impl HintSummary {
    pub fn of(hints: impl IntoIterator<Item = Hint>) -> Self {
        let mut summary = HintSummary {
            hint: Hint::default(),
            complete: true,
        };
        for hint in hints {
            summary.complete &= hint.max_age.is_some();
            summary.hint.merge(hint);
        }
        summary
    }
}

/// What a [`Hint`] came from, in words, for `allow_explain`.
#[derive(Clone, Debug, Default)]
pub struct Reasons {
    pub max_age: Box<str>,
    pub scope: Box<str>,
}

/// A directive as written, or what an abstract type gets from its members.
#[derive(Clone, Copy, Debug, Default)]
struct Annotation {
    hint: Hint,
    inherit: bool,
    /// Some member has neither a `maxAge` nor `inheritMaxAge`, so `max_age` isn't enough to
    /// cache by when a missing one counts as `0`.
    partial: bool,
    /// Which of the two are its members', for [`Reasons`].
    members_max_age: bool,
    members_scope: bool,
}

impl Annotation {
    /// An abstract type's: its own `maxAge` or `inheritMaxAge`, or else what its members say.
    /// Their scopes count either way, a `PRIVATE` one is never shared.
    fn of_abstract(own: Annotation, members: impl IntoIterator<Item = Annotation>) -> Annotation {
        let mut max_age = None;
        let mut scope = Scope::Silent;
        let mut all_inherit = true;
        let mut partial = false;
        let mut silent_member = false;
        for member in members {
            max_age = lowest(max_age, member.hint.max_age);
            scope = scope.max(member.hint.scope);
            silent_member |= member.hint.scope == Scope::Silent;
            all_inherit &= member.inherit;
            partial |= member.hint.max_age.is_none() && !member.inherit;
        }
        // one member's hint says nothing about another
        if silent_member && scope != Scope::Silent && own.hint.scope == Scope::Silent {
            scope = scope.max(Scope::Unhinted);
        }
        let members_scope = scope > own.hint.scope;
        let scope = scope.max(own.hint.scope);
        if own.hint.max_age.is_some() || own.inherit {
            return Annotation {
                hint: Hint { scope, ..own.hint },
                members_scope,
                ..own
            };
        }
        Annotation {
            hint: Hint { max_age, scope },
            inherit: all_inherit,
            partial,
            members_max_age: true,
            members_scope,
        }
    }
}

/// Every subgraph's hints. A subgraph missing here doesn't use the spec, and its fetches go
/// by their `Cache-Control` header alone.
#[derive(Debug, Default)]
pub struct CacheControlHints {
    subgraphs: AHashMap<Box<str>, SubgraphCacheSchema>,
}

/// What hints need of one subgraph's schema: the types and fields with a `@cacheControl`
/// (the rest aren't kept), what abstract types can be, return types and key fields.
#[derive(Debug, Default)]
pub struct SubgraphCacheSchema {
    types: AHashMap<Box<str>, Annotation>,
    /// Parent type -> field -> annotation.
    fields: AHashMap<Box<str>, AHashMap<Box<str>, Annotation>>,
    /// Interface or union -> the object types it can be in this subgraph, sorted. An
    /// `@interfaceObject` is only itself.
    possible_types: AHashMap<Box<str>, Vec<Box<str>>>,
    /// Parent type -> field -> return type, where this subgraph's differs from the
    /// supergraph's: `@join__field(type:)`.
    return_types: AHashMap<Box<str>, AHashMap<Box<str>, Box<str>>>,
    /// Entity type -> the top-level fields that are in every resolvable `@key` it's looked up
    /// by. Which key a lookup used isn't known here, so a field only some have isn't in it.
    key_fields: AHashMap<Box<str>, Vec<Box<str>>>,
}

/// Each entity type's fields that are in all of its keys.
fn key_fields_in_every_key(keys: Option<&KeysByType>) -> AHashMap<Box<str>, Vec<Box<str>>> {
    keys.into_iter()
        .flatten()
        .filter_map(|(type_name, keys)| {
            let (first, rest) = keys.split_first()?;
            let fields = first
                .iter()
                .filter(|field| rest.iter().all(|key| key.contains(field)))
                .map(|field| field.as_str().into())
                .collect();
            Some((type_name.as_str().into(), fields))
        })
        .collect()
}

impl CacheControlHints {
    /// `None` when the supergraph doesn't link the spec. Fails when it links a version this
    /// router doesn't know, since the link is `for: EXECUTION`.
    pub fn from_supergraph(
        document: &SchemaDocument,
        entity_keys: &EntityKeys,
    ) -> Result<Option<Self>, String> {
        if !links_spec(document)? {
            return Ok(None);
        }
        let graphs = join_graphs(document);
        let types = || {
            document
                .definitions
                .iter()
                .filter_map(|definition| match definition {
                    schema::Definition::TypeDefinition(definition) => Some(definition),
                    _ => None,
                })
        };
        let mut hints = Self::default();
        for definition in types() {
            let (type_name, directives, fields) = match definition {
                TypeDefinition::Object(t) => (&t.name, &t.directives, &t.fields),
                TypeDefinition::Interface(t) => (&t.name, &t.directives, &t.fields),
                _ => continue,
            };
            for (subgraph, args) in
                join_directives(directives, &graphs, &[CACHE_CONTROL_JOIN_DIRECTIVE])
            {
                hints
                    .subgraph_mut(subgraph)
                    .types
                    .insert(type_name.as_str().into(), read_annotation(args));
            }
            for field in fields {
                for (subgraph, args) in
                    join_directives(&field.directives, &graphs, &[CACHE_CONTROL_JOIN_DIRECTIVE])
                {
                    hints
                        .subgraph_mut(subgraph)
                        .fields
                        .entry(type_name.as_str().into())
                        .or_default()
                        .insert(field.name.as_str().into(), read_annotation(args));
                }
            }
        }
        // only the subgraphs that use the spec need their types
        for definition in types() {
            hints.add_type(definition, &graphs);
        }
        for (name, subgraph) in &mut hints.subgraphs {
            subgraph.resolve_abstract_types();
            subgraph.key_fields = key_fields_in_every_key(entity_keys.of_subgraph(name));
        }
        Ok(Some(hints))
    }

    /// Records what `definition` can be, and return, in each subgraph.
    fn add_type(&mut self, definition: &TypeDefinition, graphs: &JoinGraphs) {
        let possible = |hints: &mut Self, graph: &str, abstract_type: &str, member: &str| {
            if let Some(hints) = graphs
                .get(graph)
                .and_then(|name| hints.subgraphs.get_mut(name.as_str()))
            {
                hints
                    .possible_types
                    .entry(abstract_type.into())
                    .or_default()
                    .push(member.into());
            }
        };
        let (name, fields) = match definition {
            TypeDefinition::Object(object) => {
                for directive in object
                    .directives
                    .iter()
                    .filter(|d| d.name == "join__implements")
                {
                    if let (
                        Some(schema::Value::Enum(graph)),
                        Some(schema::Value::String(interface)),
                    ) = (
                        argument(directive, "graph"),
                        argument(directive, "interface"),
                    ) {
                        possible(self, graph, interface, &object.name);
                    }
                }
                (&object.name, &object.fields)
            }
            TypeDefinition::Interface(interface) => {
                for directive in interface
                    .directives
                    .iter()
                    .filter(|d| d.name == "join__type")
                {
                    if let (Some(schema::Value::Enum(graph)), Some(schema::Value::Boolean(true))) = (
                        argument(directive, "graph"),
                        argument(directive, "isInterfaceObject"),
                    ) {
                        possible(self, graph, &interface.name, &interface.name);
                    }
                }
                (&interface.name, &interface.fields)
            }
            TypeDefinition::Union(union) => {
                for directive in union
                    .directives
                    .iter()
                    .filter(|d| d.name == "join__unionMember")
                {
                    if let (Some(schema::Value::Enum(graph)), Some(schema::Value::String(member))) =
                        (argument(directive, "graph"), argument(directive, "member"))
                    {
                        possible(self, graph, &union.name, member);
                    }
                }
                return;
            }
            _ => return,
        };
        for field in fields {
            for directive in field.directives.iter().filter(|d| d.name == "join__field") {
                let (Some(schema::Value::Enum(graph)), Some(schema::Value::String(return_type))) =
                    (argument(directive, "graph"), argument(directive, "type"))
                else {
                    continue;
                };
                let Some(hints) = graphs
                    .get(graph)
                    .and_then(|name| self.subgraphs.get_mut(name.as_str()))
                else {
                    continue;
                };
                hints
                    .return_types
                    .entry(name.as_str().into())
                    .or_default()
                    .insert(
                        field.name.as_str().into(),
                        return_type
                            .trim_matches(|c: char| "[]! ".contains(c))
                            .into(),
                    );
            }
        }
    }

    fn subgraph_mut(&mut self, subgraph: String) -> &mut SubgraphCacheSchema {
        self.subgraphs.entry(subgraph.into()).or_default()
    }

    /// `None` when the subgraph doesn't use the spec.
    pub fn subgraph(&self, subgraph: &str) -> Option<&SubgraphCacheSchema> {
        self.subgraphs.get(subgraph)
    }
}

impl SubgraphCacheSchema {
    /// Gives each interface and union what [`Annotation::of_abstract`] says.
    fn resolve_abstract_types(&mut self) {
        for (name, members) in &mut self.possible_types {
            members.sort_unstable();
            members.dedup();
            // an `@interfaceObject` is like an object type here
            if members.len() == 1 && members[0] == *name {
                continue;
            }
            // members are object types, never one of the abstract types replaced here
            let of = |name: &str| self.types.get(name).copied().unwrap_or_default();
            let annotation =
                Annotation::of_abstract(of(name), members.iter().map(|member| of(member)));
            self.types.insert(name.clone(), annotation);
        }
    }

    fn type_annotation(&self, type_name: &str) -> Annotation {
        self.types.get(type_name).copied().unwrap_or_default()
    }

    fn is_key_field(&self, type_name: &str, field: &str) -> bool {
        self.key_fields
            .get(type_name)
            .is_some_and(|fields| fields.iter().any(|name| **name == *field))
    }

    fn field_annotation(&self, type_name: &str, field: &str) -> Annotation {
        self.fields
            .get(type_name)
            .and_then(|fields| fields.get(field))
            .copied()
            .unwrap_or_default()
    }
}

/// Whether `schema @link(url:)` names the spec. An unknown version is an error.
fn links_spec(document: &SchemaDocument) -> Result<bool, String> {
    let links = document
        .definitions
        .iter()
        .filter_map(|definition| match definition {
            schema::Definition::SchemaDefinition(schema) => Some(&schema.directives),
            _ => None,
        })
        .flatten()
        .filter(|directive| directive.name == "link");
    for link in links {
        let Some(schema::Value::String(url)) = argument(link, "url") else {
            continue;
        };
        match CacheVersion::of_url(url) {
            None => continue,
            Some(Ok(_)) => return Ok(true),
            Some(Err(_)) => {
                let supported: Vec<String> = CacheVersion::ALL
                    .iter()
                    .map(|version| version.url())
                    .collect();
                return Err(format!(
                    "the supergraph links {url}, this router supports {}",
                    supported.join(", ")
                ));
            }
        }
    }
    Ok(false)
}

/// A hint as [`CacheControl::from_arguments`] reads it: a `maxAge` that isn't a non-negative
/// `Int` is left out, and so is any `maxAge` next to `inheritMaxAge: true`.
fn read_annotation(args: &[(String, schema::Value)]) -> Annotation {
    let (mut max_age, mut scope, mut inherit) = (None, None, None);
    for (name, value) in args {
        match (name.as_str(), value) {
            // an `Int` too big for `i64` is no valid `maxAge` either
            ("maxAge", schema::Value::Int(number)) => max_age = number.as_i64(),
            ("scope", schema::Value::Enum(name)) => scope = Some(name.as_str()),
            ("inheritMaxAge", schema::Value::Boolean(value)) => inherit = Some(*value),
            _ => {}
        }
    }
    let hint = CacheControl::from_arguments(max_age, scope, inherit);
    Annotation {
        hint: Hint {
            max_age: hint.max_age,
            scope: match hint.scope {
                Some(CacheControlScope::Private) => Scope::Private,
                Some(CacheControlScope::Public) => Scope::Public,
                None => Scope::Unscoped,
            },
        },
        inherit: hint.inherit_max_age,
        ..Annotation::default()
    }
}

/// One fetch's hints, from its selections. Kept with the plan.
#[derive(Debug, Clone)]
pub enum FetchHints {
    /// Every root field and type the fetch selects.
    Root(Hint, Reasons),
    /// Per `_entities` field, a batch has one for each fetch it was merged from. An entity is
    /// cached by what that fetch selects, so another one's fields don't count.
    Entities(Box<[EntityHints]>),
}

/// One `_entities` field's hints, per entity type it has a fragment for: from the fields selected
/// for it, and the type's own hint.
#[derive(Debug, Clone)]
pub struct EntityHints {
    /// Its name in the response.
    alias: Box<str>,
    types: Vec<(Box<str>, Hint, Reasons)>,
}

impl FetchHints {
    /// `metadata` is the client's schema or the whole one, [`SchemaMetadata::whole`] is read. An
    /// operation that doesn't parse is uncacheable: whatever it selects could be `PRIVATE`.
    pub fn compile(
        operation: &str,
        metadata: &SchemaMetadata,
        hints: &SubgraphCacheSchema,
        missing_max_age: MissingMaxAge,
        missing_scope: MissingScope,
    ) -> Self {
        let mut fetch = Self::try_compile(operation, metadata.whole(), hints, missing_max_age)
            .unwrap_or_else(|| {
                let unread: Box<str> = "the router can't read the fetch's operation".into();
                let reasons = Reasons {
                    max_age: unread.clone(),
                    scope: unread,
                };
                FetchHints::Root(Hint::UNCACHEABLE, reasons)
            });
        match &mut fetch {
            FetchHints::Root(hint, _) => hint.settle(missing_scope),
            FetchHints::Entities(fields) => {
                for (_, hint, _) in fields.iter_mut().flat_map(|field| &mut field.types) {
                    hint.settle(missing_scope);
                }
            }
        }
        fetch
    }

    fn try_compile(
        operation: &str,
        metadata: &SchemaMetadata,
        hints: &SubgraphCacheSchema,
        missing_max_age: MissingMaxAge,
    ) -> Option<Self> {
        let document = query::parse_query::<&str>(operation).ok()?;
        let Operation {
            root: selection_set,
            fragments,
        } = Operation::of(&document);
        let mut walker = Walker {
            metadata,
            hints,
            missing_max_age,
            fragments: &fragments,
            seen: AHashSet::default(),
            hint: Hint::default(),
            reasons: Reasons::default(),
            default: TypeDefault::default(),
        };
        let selection_set = selection_set?;
        let entities: Vec<_> = selection_set
            .items
            .iter()
            .filter_map(|selection| match selection {
                Selection::Field(field) if field.name == ENTITIES => Some(field),
                _ => None,
            })
            .collect();
        if entities.is_empty() {
            let query_type = metadata.query_type();
            // a hint on the root type is a cap on each of its fetches
            let hint = hints.type_annotation(query_type).hint;
            let parents = SmallVec::from_slice(&[query_type]);
            let level = Level::Root {
                type_scoped: hint.scope != Scope::Silent,
            };
            let (hint, reasons) = walker.run(hint, query_type, &[selection_set], &parents, level);
            return Some(FetchHints::Root(hint, reasons));
        }
        let mut fields = Vec::with_capacity(entities.len());
        for field in entities {
            // a type can be in several fragments: together they're what's selected for it
            let mut selected: Vec<(&str, TypeSet, Vec<&Set>)> = Vec::new();
            for selection in walker.fragments.selections(&field.selection_set) {
                let (condition, children) = match selection {
                    Selected::Inline {
                        condition: Some(condition),
                        set,
                    }
                    | Selected::Spread { condition, set, .. } => (condition, set),
                    Selected::Inline {
                        condition: None, ..
                    }
                    | Selected::Field(_)
                    | Selected::Unknown(_) => continue,
                };
                let possible = walker.possible_types(condition);
                // an entity's `__typename` is its object type, so each one is walked as itself,
                // with its own hints. The router can also send the interface's name, when it got
                // the entity from an `@interfaceObject`: then it's any of its types.
                let mut entities: Vec<(&str, TypeSet)> = possible
                    .iter()
                    .map(|name| (*name, SmallVec::from_slice(&[*name])))
                    .collect();
                if !possible.contains(&condition) {
                    entities.push((condition, possible));
                }
                for (type_name, parents) in entities {
                    match selected.iter_mut().find(|(name, ..)| *name == type_name) {
                        Some((.., sets)) => sets.push(children),
                        None => selected.push((type_name, parents, vec![children])),
                    }
                }
            }
            let types = selected
                .into_iter()
                .map(|(type_name, parents, sets)| {
                    // uncacheable under `zero` without a `maxAge`. Nothing above an entity to
                    // inherit from, so `inheritMaxAge` doesn't help
                    let annotation = hints.type_annotation(type_name);
                    let mut hint = annotation.hint;
                    if missing_max_age == MissingMaxAge::Zero
                        && (hint.max_age.is_none() || annotation.partial)
                    {
                        hint.max_age = Some(0);
                    }
                    if hint.scope == Scope::Silent {
                        hint.scope = Scope::Unhinted;
                    }
                    let (hint, reasons) =
                        walker.run(hint, type_name, &sets, &parents, Level::Entity);
                    (type_name.into(), hint, reasons)
                })
                .collect();
            fields.push(EntityHints {
                alias: field.alias.unwrap_or(field.name).into(),
                types,
            });
        }
        Some(FetchHints::Entities(fields.into_boxed_slice()))
    }

    pub fn root(&self) -> Hint {
        match self {
            FetchHints::Root(hint, _) => *hint,
            FetchHints::Entities(_) => Hint::default(),
        }
    }

    /// The hint of an entity entry by the `_entities` field it's in, and its `__typename`. A
    /// type the field selects nothing for isn't known, so it's uncacheable.
    pub fn entity(&self, alias: &str, type_name: &str) -> Hint {
        self.known_entity(alias, type_name)
            .map_or(Hint::UNCACHEABLE, |(hint, _)| hint)
    }

    fn known_entity(&self, alias: &str, type_name: &str) -> Option<(Hint, &Reasons)> {
        match self {
            FetchHints::Entities(fields) => fields
                .iter()
                .find(|field| &*field.alias == alias)?
                .types
                .iter()
                .find(|(name, ..)| &**name == type_name)
                .map(|(_, hint, reasons)| (*hint, reasons)),
            FetchHints::Root(..) => None,
        }
    }

    /// The hint of an entry, and where it came from. `alias` is like in
    /// [`Self::entity`]. No reasons for an entity type the fetch selects nothing for.
    pub fn explained(&self, alias: &str, pair: &CacheKeyPair) -> (Hint, Option<&Reasons>) {
        match (self, pair.kind) {
            (FetchHints::Root(hint, reasons), FetchKind::Root) => (*hint, Some(reasons)),
            // the operation can't be read
            (FetchHints::Root(_, reasons), FetchKind::Entity) => (Hint::UNCACHEABLE, Some(reasons)),
            (FetchHints::Entities(_), FetchKind::Root) => (self.root(), None),
            (FetchHints::Entities(_), FetchKind::Entity) => self
                .known_entity(alias, &pair.type_name)
                .map_or((Hint::UNCACHEABLE, None), |(hint, why)| (hint, Some(why))),
        }
    }
}

/// The object types an object can be, sorted.
type TypeSet<'a> = SmallVec<[&'a str; 4]>;

struct Walker<'a, 'd> {
    /// The whole supergraph's.
    metadata: &'a SchemaMetadata,
    hints: &'a SubgraphCacheSchema,
    missing_max_age: MissingMaxAge,
    fragments: &'a Fragments<'d>,
    /// Fragments walked, and the types they were walked for: the same again adds nothing, and a
    /// cycle can't loop.
    seen: AHashSet<(&'d str, TypeSet<'a>)>,
    /// What the walk found so far.
    hint: Hint,
    reasons: Reasons,
    /// The walked entity type's `maxAge`.
    default: TypeDefault,
}

/// An entity type's `maxAge`, for its fields without their own.
#[derive(Default)]
struct TypeDefault {
    max_age: Option<u32>,
    reason: Box<str>,
    /// A field was found that says how long the entity lives, by its own `maxAge` or by this one.
    decided: bool,
}

/// What a selection set is on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    /// The root type. `type_scoped` when its own hint has a `scope`.
    Root { type_scoped: bool },
    /// The entity itself.
    Entity,
    /// What a field returned.
    Nested,
}

impl<'a, 'd> Walker<'a, 'd> {
    /// `hint`, which is `type_name`'s, with the hints of everything selected on `parents` merged
    /// in. An entity's `maxAge` only counts for fields without their own, or when none is
    /// selected.
    fn run(
        &mut self,
        hint: Hint,
        type_name: &str,
        selection_sets: &[&'d Set<'d>],
        parents: &TypeSet<'a>,
        level: Level,
    ) -> (Hint, Reasons) {
        self.hint = Hint::default();
        self.reasons = Reasons::default();
        let hints = self.hints;
        let annotation = hints.type_annotation(type_name);
        let max_age = || self_max_age(hints, type_name, annotation, hint);
        let mut now = hint;
        if level == Level::Entity {
            now.max_age = None;
            self.default = TypeDefault {
                max_age: hint.max_age,
                reason: max_age(),
                decided: false,
            };
        }
        self.found(now, max_age, || type_scope(hints, type_name, annotation));
        self.seen.clear();
        for selection_set in selection_sets {
            self.walk(selection_set, parents, level);
        }
        if level == Level::Entity && !self.default.decided {
            self.found_default();
        }
        (self.hint, std::mem::take(&mut self.reasons))
    }

    /// Merges `hint`, keeping what it came from when it's what decides.
    fn found(
        &mut self,
        hint: Hint,
        max_age: impl FnOnce() -> Box<str>,
        scope: impl FnOnce() -> Box<str>,
    ) {
        self.hint
            .merge_with(hint, &mut self.reasons, max_age, scope);
    }

    /// Merges the entity type's `maxAge`.
    fn found_default(&mut self) {
        let hint = Hint {
            max_age: self.default.max_age,
            scope: Scope::Silent,
        };
        let reason = self.default.reason.clone();
        self.found(hint, || reason, Box::default);
        self.default.decided = true;
    }

    /// Merges what isn't known, so nothing can be assumed about it.
    fn found_unknown(&mut self, what: &str) {
        let reason = || format!("the router doesn't know `{what}` in this subgraph").into();
        self.found(Hint::UNCACHEABLE, reason, reason);
    }

    /// The object types of an interface or union in this subgraph, or the object type itself.
    /// Empty for a type that isn't known.
    fn possible_types(&self, type_name: &str) -> TypeSet<'a> {
        if let Some(types) = self.hints.possible_types.get(type_name) {
            return types.iter().map(|name| &**name).collect();
        }
        self.metadata
            .object_types
            .get(type_name)
            .into_iter()
            .map(String::as_str)
            .collect()
    }

    /// The return type of `parent.field` in this subgraph.
    fn return_type(&self, parent: &str, field: &str) -> Option<&'a str> {
        self.hints
            .return_types
            .get(parent)
            .and_then(|fields| fields.get(field))
            .map(|name| &**name)
            .or_else(|| {
                let fields = self.metadata.get_type_fields(parent)?;
                Some(fields.get(field)?.output_type_name.as_str())
            })
    }

    /// Merges the hints of every field selected on an object that's one of `parents`. The object
    /// can be any of them, so each one's own field counts.
    ///
    /// Under `zero`, a root field with no `maxAge`, its return type's included, counts as
    /// uncacheable, and so does a field returning an object, interface or union, unless it or
    /// that type says `inheritMaxAge`. Other fields, and every field under `unlimited`, take
    /// their parent's.
    ///
    /// A field of the entity itself takes the type's `maxAge` when it has none. A scalar of its
    /// `@key` doesn't: the entry is looked up by it, so it can't be out of date.
    fn walk(&mut self, selection_set: &'d Set<'d>, parents: &TypeSet<'a>, level: Level) {
        let fragments = self.fragments;
        for selected in fragments.selections(selection_set) {
            match selected {
                Selected::Field(field) => {
                    if field.name.starts_with("__") {
                        continue;
                    }
                    // only fields returning an object, interface or union have a selection set
                    let composite = !field.selection_set.items.is_empty();
                    let mut children = TypeSet::new();
                    // a type this subgraph doesn't have. Not expected, so nothing is assumed
                    if parents.is_empty() {
                        self.found_unknown(field.name);
                    }
                    for parent in parents {
                        let (return_type, returned) = if composite {
                            let Some(return_type) = self.return_type(parent, field.name) else {
                                self.found_unknown(&format!("{parent}.{}", field.name));
                                continue;
                            };
                            children.extend(self.possible_types(return_type));
                            (Some(return_type), self.hints.type_annotation(return_type))
                        } else {
                            (None, Annotation::default())
                        };
                        let own = self.hints.field_annotation(parent, field.name);
                        if level == Level::Entity {
                            if own.hint.max_age.is_some() {
                                self.default.decided = true;
                            } else if composite || !self.hints.is_key_field(parent, field.name) {
                                self.found_default();
                            }
                        }
                        let hint = self.field_hint(own, returned, composite, level);
                        let hints = self.hints;
                        self.found(
                            hint,
                            || {
                                if let Some(max_age) = own.hint.max_age {
                                    return format!("`maxAge: {max_age}` on `{parent}.{}`", field.name)
                                        .into();
                                }
                                match return_type {
                                    Some(name) if returned.hint.max_age == hint.max_age => {
                                        type_max_age(hints, name, returned)
                                    }
                                    Some(name) if returned.partial => format!(
                                        "no `maxAge` on `{parent}.{}` or `{}` (`missing_max_age: zero`)",
                                        field.name,
                                        member_with(hints, name, |m| {
                                            m.hint.max_age.is_none() && !m.inherit
                                        })
                                    )
                                    .into(),
                                    Some(name) => format!(
                                        "no `maxAge` on `{parent}.{}` or `{name}` (`missing_max_age: zero`)",
                                        field.name
                                    )
                                    .into(),
                                    None => format!(
                                        "no `maxAge` on `{parent}.{}` (`missing_max_age: zero`)",
                                        field.name
                                    )
                                    .into(),
                                }
                            },
                            || match return_type {
                                Some(name) if returned.hint.scope > own.hint.scope => {
                                    type_scope(hints, name, returned)
                                }
                                _ => scope_of(&format!("{parent}.{}", field.name), own.hint.scope),
                            },
                        );
                    }
                    if composite {
                        children.sort_unstable();
                        children.dedup();
                        self.walk(&field.selection_set, &children, Level::Nested);
                    }
                }
                // a condition has no hint to add: the field above has the hints of every type
                // its object can be. It only leaves fewer of them
                Selected::Inline {
                    condition: Some(condition),
                    set,
                } => {
                    let narrowed = self.narrow(parents, condition);
                    self.walk(set, &narrowed, level);
                }
                Selected::Inline {
                    condition: None,
                    set,
                } => self.walk(set, parents, level),
                Selected::Spread {
                    name,
                    condition,
                    set,
                } => {
                    let narrowed = self.narrow(parents, condition);
                    if self.seen.insert((name, narrowed.clone())) {
                        self.walk(set, &narrowed, level);
                    }
                }
                Selected::Unknown(name) => self.found_unknown(name),
            }
        }
    }

    /// The hint of a field on one object type, from its annotation and its return type's.
    fn field_hint(
        &self,
        own: Annotation,
        returned: Annotation,
        composite: bool,
        level: Level,
    ) -> Hint {
        // the field's `maxAge` wins, and without one it's its return type's. So its
        // `inheritMaxAge` only counts when the type has no `maxAge`. PRIVATE on either side
        // wins: a field can't make a private type's data shared.
        let mut hint = Hint {
            max_age: own.hint.max_age.or(returned.hint.max_age),
            scope: own.hint.scope.max(returned.hint.scope),
        };
        let missing = own.hint.max_age.is_none() && (hint.max_age.is_none() || returned.partial);
        let inherits =
            !matches!(level, Level::Root { .. }) && (!composite || own.inherit || returned.inherit);
        if missing && !inherits && self.missing_max_age == MissingMaxAge::Zero {
            hint.max_age = Some(0);
        }
        // a nested field without a hint is as shared as what it's in, a root field is in nothing
        // but the root type
        if hint.scope == Scope::Silent && level == (Level::Root { type_scoped: false }) {
            hint.scope = Scope::Unhinted;
        }
        hint
    }

    /// `parents` that match a type condition. When none do, all the condition's types: the
    /// subgraph wouldn't return anything for it, so it's only not to miss a hint.
    fn narrow(&self, parents: &TypeSet<'a>, condition: &str) -> TypeSet<'a> {
        let possible = self.possible_types(condition);
        let narrowed: TypeSet = parents
            .iter()
            .filter(|parent| possible.contains(parent))
            .copied()
            .collect();
        if narrowed.is_empty() {
            possible
        } else {
            narrowed
        }
    }
}

/// The first type `name` can be that `matches`, or `name` itself.
fn member_with<'a>(
    hints: &'a SubgraphCacheSchema,
    name: &'a str,
    matches: impl Fn(Annotation) -> bool,
) -> &'a str {
    hints
        .possible_types
        .get(name)
        .into_iter()
        .flatten()
        .map(|member| &**member)
        .find(|member| matches(hints.type_annotation(member)))
        .unwrap_or(name)
}

fn type_max_age(hints: &SubgraphCacheSchema, name: &str, annotation: Annotation) -> Box<str> {
    let max_age = annotation.hint.max_age;
    let from = match annotation.members_max_age {
        true => member_with(hints, name, |member| member.hint.max_age == max_age),
        false => name,
    };
    format!("`maxAge: {}` on `{from}`", max_age.unwrap_or_default()).into()
}

/// Like [`type_max_age`], for a type nothing returns: the root type, or an entity's. `hint` is
/// what its annotation counts as.
fn self_max_age(
    hints: &SubgraphCacheSchema,
    name: &str,
    annotation: Annotation,
    hint: Hint,
) -> Box<str> {
    if annotation.hint.max_age == hint.max_age {
        return type_max_age(hints, name, annotation);
    }
    let from = match annotation.partial {
        true => member_with(hints, name, |m| m.hint.max_age.is_none() && !m.inherit),
        false => name,
    };
    format!("no `maxAge` on `{from}` (`missing_max_age: zero`)").into()
}

fn type_scope(hints: &SubgraphCacheSchema, name: &str, annotation: Annotation) -> Box<str> {
    let scope = annotation.hint.scope;
    let wanted = match scope {
        Scope::Unhinted => Scope::Silent,
        scope => scope,
    };
    let from = match annotation.members_scope {
        true => member_with(hints, name, |member| member.hint.scope == wanted),
        false => name,
    };
    scope_of(from, scope)
}

fn scope_of(coordinate: &str, scope: Scope) -> Box<str> {
    match scope {
        Scope::Private => format!("`scope: PRIVATE` on `{coordinate}`"),
        Scope::Public => format!("`scope: PUBLIC` on `{coordinate}`"),
        Scope::Unscoped => {
            format!("the hint on `{coordinate}` has no `scope` (`missing_scope: private`)")
        }
        Scope::Silent | Scope::Unhinted => format!("`{coordinate}` has no hint"),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::plugins::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};

    /// PRODUCTS uses the spec, REVIEWS writes other hints for `Product`, ACCOUNTS uses none.
    const SUPERGRAPH: &str = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)
  @link(url: "https://specs.graphql-hive.com/cache/v0.1", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__DirectiveArguments
scalar join__FieldSet
scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

enum join__Graph {
  ACCOUNTS @join__graph(name: "accounts", url: "http://localhost:4002")
  PRODUCTS @join__graph(name: "products", url: "http://localhost:4001")
  REVIEWS @join__graph(name: "reviews", url: "http://localhost:4003")
}

interface Media
  @join__type(graph: PRODUCTS, key: "id")
{
  id: ID!
  title: String
}

union Thing
  @join__type(graph: PRODUCTS)
  @join__unionMember(graph: PRODUCTS, member: "Book")
  @join__unionMember(graph: PRODUCTS, member: "Shop")
  = Book | Shop

type Book implements Media
  @join__implements(graph: PRODUCTS, interface: "Media")
  @join__type(graph: PRODUCTS, key: "id")
  @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 300})
{
  id: ID!
  title: String
}

type Movie implements Media
  @join__implements(graph: PRODUCTS, interface: "Media")
  @join__type(graph: PRODUCTS, key: "id")
  @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 60, scope: PRIVATE})
{
  id: ID!
  title: String @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 10})
}

type Product
  @join__type(graph: PRODUCTS, key: "upc")
  @join__type(graph: REVIEWS, key: "upc")
  @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 30})
  @join__directive(graphs: [REVIEWS], name: "hive__cacheControl", args: {maxAge: 5})
{
  upc: String!
  name: String @join__field(graph: PRODUCTS)
  price: Int @join__field(graph: PRODUCTS) @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 10})
  inheritedSeller: Seller @join__field(graph: PRODUCTS) @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {inheritMaxAge: true})
  rating: Int @join__field(graph: REVIEWS)
}

type Seller
  @join__type(graph: PRODUCTS, key: "id")
  @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 20, scope: PRIVATE})
{
  id: ID!
  name: String
}

type Shop @join__type(graph: PRODUCTS, key: "id") {
  id: ID!
}

type StoreHours @join__type(graph: PRODUCTS) {
  openingTimes: [OpeningTime]
}

type OpeningTime @join__type(graph: PRODUCTS) {
  day: String
}

type User @join__type(graph: ACCOUNTS, key: "id") {
  id: ID!
}

type Query @join__type(graph: ACCOUNTS) @join__type(graph: PRODUCTS) {
  products: [Product] @join__field(graph: PRODUCTS) @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 60})
  media: [Media] @join__field(graph: PRODUCTS)
  things: [Thing] @join__field(graph: PRODUCTS)
  shops: [Shop] @join__field(graph: PRODUCTS)
  storeHours: StoreHours @join__field(graph: PRODUCTS) @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 3600})
  version: String @join__field(graph: PRODUCTS)
  me: User @join__field(graph: ACCOUNTS)
}
"#;

    fn setup() -> (Supergraph, CacheControlHints) {
        let supergraph =
            Supergraph::from_sdl("test", SUPERGRAPH, SupergraphOptions::with_response_cache())
                .unwrap();
        let hints = CacheControlHints::from_supergraph(
            &supergraph.supergraph_schema,
            &supergraph.metadata.entity_keys,
        )
        .unwrap()
        .unwrap();
        (supergraph, hints)
    }

    fn hint(max_age: u32, private: bool) -> Hint {
        Hint {
            max_age: Some(max_age),
            scope: if private {
                Scope::Private
            } else {
                Scope::Unscoped
            },
        }
    }

    /// What says nothing.
    const NO_LIMIT: Hint = Hint {
        max_age: None,
        scope: Scope::Unscoped,
    };

    fn compile(
        supergraph: &Supergraph,
        hints: &CacheControlHints,
        subgraph: &str,
        missing_max_age: MissingMaxAge,
        operation: &str,
    ) -> FetchHints {
        FetchHints::compile(
            operation,
            &supergraph.metadata,
            hints.subgraph(subgraph).unwrap(),
            missing_max_age,
            MissingScope::Private,
        )
    }

    fn root(supergraph: &Supergraph, hints: &CacheControlHints, operation: &str) -> Hint {
        compile(
            supergraph,
            hints,
            "products",
            MissingMaxAge::Zero,
            operation,
        )
        .root()
    }

    #[test]
    fn missing_max_age_unlimited_never_limits() {
        let (supergraph, hints) = setup();
        let root = |operation| {
            compile(
                &supergraph,
                &hints,
                "products",
                MissingMaxAge::Unlimited,
                operation,
            )
            .root()
        };
        assert_eq!(
            root("{ storeHours { openingTimes { day } } }"),
            hint(3600, false)
        );
        // root fields without a maxAge leave it to the header
        assert_eq!(
            root("{ storeHours { openingTimes { day } } version }"),
            hint(3600, false)
        );
        assert_eq!(root("{ shops { id } }"), NO_LIMIT);
        // and so do entity types without one
        let fetch = compile(
            &supergraph,
            &hints,
            "products",
            MissingMaxAge::Unlimited,
            "query($r:[_Any!]!){_entities(representations:$r){...on Shop{id}...on Seller{id}}}",
        );
        assert_eq!(fetch.entity(ENTITIES, "Shop"), NO_LIMIT);
        // what a union's members do say still counts: Book's 300
        assert_eq!(root("{ things { __typename } }"), hint(300, false));
        assert_eq!(fetch.entity(ENTITIES, "Seller"), hint(20, true));
    }

    #[test]
    fn each_subgraph_reads_only_its_own_hints() {
        let (supergraph, hints) = setup();
        let operation = "query($r:[_Any!]!){_entities(representations:$r){...on Product{upc}}}";
        let products = compile(
            &supergraph,
            &hints,
            "products",
            MissingMaxAge::Zero,
            operation,
        );
        let reviews = compile(
            &supergraph,
            &hints,
            "reviews",
            MissingMaxAge::Zero,
            operation,
        );
        assert_eq!(products.entity(ENTITIES, "Product"), hint(30, false));
        assert_eq!(reviews.entity(ENTITIES, "Product"), hint(5, false));
        // a subgraph with no hints doesn't use the spec, its header decides
        assert!(hints.subgraph("accounts").is_none());
    }

    #[test]
    fn the_spec_is_read_only_when_linked_and_known() {
        let parse = |sdl: &str| {
            let supergraph =
                Supergraph::from_sdl("test", sdl, SupergraphOptions::with_response_cache())
                    .unwrap();
            CacheControlHints::from_supergraph(
                &supergraph.supergraph_schema,
                &supergraph.metadata.entity_keys,
            )
        };
        let unlinked = SUPERGRAPH.replace(
            "@link(url: \"https://specs.graphql-hive.com/cache/v0.1\", for: EXECUTION)",
            "",
        );
        assert!(parse(&unlinked).unwrap().is_none());
        let newer = SUPERGRAPH.replace("cache/v0.1", "cache/v0.2");
        let error = parse(&newer).unwrap_err();
        assert!(error.contains("cache/v0.2"), "{error}");
    }

    #[test]
    fn summaries_know_whether_every_entry_has_a_max_age() {
        let summary = HintSummary::of([hint(30, false), hint(10, true)]);
        assert_eq!(summary.hint, hint(10, true));
        assert!(summary.complete);
        assert!(!HintSummary::of([hint(30, false), Hint::default()]).complete);
    }

    /// `types` in a supergraph of two subgraphs, A and B. `@cc(...)` is A's hint, `@ccB(...)` B's.
    fn small(types: &str) -> (Supergraph, CacheControlHints) {
        let mut sdl = SUPERGRAPH[..SUPERGRAPH.find("enum join__Graph").unwrap()].to_string();
        sdl.push_str(
            r#"directive @inaccessible on FIELD_DEFINITION | OBJECT | INTERFACE | UNION
enum join__Graph {
  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
}
"#,
        );
        let mut rest = types;
        while let Some(at) = rest.find("@cc") {
            sdl.push_str(&rest[..at]);
            let (graph, args) = match rest[at..].strip_prefix("@ccB(") {
                Some(args) => ("B", args),
                None => ("A", &rest[at + "@cc(".len()..]),
            };
            let end = args.find(')').unwrap();
            sdl.push_str(&format!(
                r#"@join__directive(graphs: [{graph}], name: "hive__cacheControl", args: {{{}}})"#,
                &args[..end]
            ));
            rest = &args[end + 1..];
        }
        sdl.push_str(rest);
        let supergraph =
            Supergraph::from_sdl("test", &sdl, SupergraphOptions::with_response_cache()).unwrap();
        let hints = CacheControlHints::from_supergraph(
            &supergraph.supergraph_schema,
            &supergraph.metadata.entity_keys,
        )
        .unwrap()
        .unwrap();
        (supergraph, hints)
    }

    fn small_root(types: &str, operation: &str) -> Hint {
        let (supergraph, hints) = small(types);
        compile(&supergraph, &hints, "a", MissingMaxAge::Zero, operation).root()
    }

    #[test]
    fn hints_behind_inaccessible_are_read() {
        // the public schema has neither `internal` nor Secret, but `@requires` can select them
        let types = r#"
type Query @join__type(graph: A) {
  user: User @cc(maxAge: 300)
}
type User @join__type(graph: A, key: "id") {
  id: ID!
  internal: Secret @inaccessible
}
type Secret @join__type(graph: A, key: "id") @inaccessible @cc(maxAge: 10, scope: PRIVATE) {
  id: ID!
  token: String @inaccessible
}
"#;
        assert_eq!(
            small_root(types, "{ user { internal { token } } }"),
            hint(10, true)
        );
        let (supergraph, hints) = small(types);
        assert!(!supergraph.metadata.type_fields.contains_key("Secret"));
        let fetch = compile(
            &supergraph,
            &hints,
            "a",
            MissingMaxAge::Zero,
            "query($r:[_Any!]!){_entities(representations:$r){...on Secret{token}}}",
        );
        assert_eq!(fetch.entity(ENTITIES, "Secret"), hint(10, true));
    }

    const ACCOUNTS: &str = r#"
interface Account @join__type(graph: A) INTERFACE_HINT {
  id: ID!
  item: Item
}
type User implements Account @join__type(graph: A) @join__implements(graph: A, interface: "Account") @cc(maxAge: 1000) {
  id: ID!
  item: Item @cc(maxAge: 600)
}
type Admin implements Account @join__type(graph: A) @join__implements(graph: A, interface: "Account") @cc(maxAge: 700ADMIN_SCOPE) {
  id: ID!
  item: Item
}
type Item @join__type(graph: A) @cc(maxAge: 5) {
  x: Int
}
type Query @join__type(graph: A) {
  account: Account
  hinted: Account @cc(maxAge: 900)
}
"#;

    fn accounts(interface_hint: &str, admin_scope: &str, operation: &str) -> Hint {
        let types = ACCOUNTS
            .replace("INTERFACE_HINT", interface_hint)
            .replace("ADMIN_SCOPE", admin_scope);
        small_root(&types, operation)
    }

    #[test]
    fn an_interfaces_own_hint_wins_but_never_over_private() {
        // the rest is in the spec's examples. A PUBLIC interface doesn't undo a PRIVATE type
        assert_eq!(
            accounts(
                "@cc(maxAge: 800, scope: PUBLIC)",
                ", scope: PRIVATE",
                "{ account { id } }"
            ),
            hint(800, true)
        );
        // with only a scope, the lifetime is still its types'
        assert_eq!(
            accounts("@cc(scope: PRIVATE)", "", "{ account { id } }"),
            hint(700, true)
        );
        // a fragment counts again for each type it's spread under: Admin.item has no hint, so Item's 5
        assert_eq!(
            accounts(
                "",
                "",
                "{ account { ... on User { ...F } ... on Admin { ...F } } } fragment F on Account { item { x } }"
            ),
            hint(5, false)
        );
    }

    #[test]
    fn an_interface_object_is_only_itself() {
        let (supergraph, hints) = small(
            r#"
interface Media @join__type(graph: A, key: "id") @join__type(graph: B, key: "id", isInterfaceObject: true) @ccB(maxAge: 30) {
  id: ID!
  rating: Int @join__field(graph: B) @ccB(maxAge: 5)
}
type Book implements Media @join__type(graph: A, key: "id") @join__implements(graph: A, interface: "Media") @cc(maxAge: 100) {
  id: ID!
  rating: Int @join__field
}
type Query @join__type(graph: A) @join__type(graph: B) {
  media: Media @join__field(graph: A)
  top: Media @join__field(graph: B)
}
"#,
        );
        let compile = |subgraph: &str, operation: &str| {
            compile(
                &supergraph,
                &hints,
                subgraph,
                MissingMaxAge::Zero,
                operation,
            )
        };
        let entities = |fields: &str| {
            format!(
                "query($r:[_Any!]!){{_entities(representations:$r){{...on Media{{{fields}}}}}}}"
            )
        };
        assert_eq!(
            compile("b", &entities("id")).entity(ENTITIES, "Media"),
            hint(30, false)
        );
        assert_eq!(
            compile("b", &entities("rating")).entity(ENTITIES, "Media"),
            hint(5, false)
        );
        assert_eq!(compile("b", "{ top { id } }").root(), hint(30, false));
        // the subgraph with the real interface doesn't see B's hint
        assert_eq!(compile("a", "{ media { id } }").root(), hint(100, false));

        // an entity sent by a real interface's name can be any of its types: Movie's 60,
        // private, though a Book alone gets 300
        let (supergraph, hints) = setup();
        let fetch = self::compile(
            &supergraph,
            &hints,
            "products",
            MissingMaxAge::Zero,
            "query($r:[_Any!]!){_entities(representations:$r){...on Media{id}}}",
        );
        assert_eq!(fetch.entity(ENTITIES, "Media"), hint(60, true));
    }

    #[test]
    fn a_fields_type_is_the_subgraphs_own() {
        // A returns a Book where the supergraph has Media, so Movie doesn't count
        let types = r#"
interface Media @join__type(graph: A) @join__type(graph: B) { id: ID! }
type Book implements Media @join__type(graph: A) @join__type(graph: B) @join__implements(graph: A, interface: "Media") @join__implements(graph: B, interface: "Media") @cc(maxAge: 100) { id: ID! }
type Movie implements Media @join__type(graph: A) @join__type(graph: B) @join__implements(graph: A, interface: "Media") @join__implements(graph: B, interface: "Media") @cc(maxAge: 1) { id: ID! }
type Query @join__type(graph: A) @join__type(graph: B) {
  media: [Media!] @join__field(graph: A, type: "[Book!]") @join__field(graph: B, type: "[Media!]")
}
"#;
        assert_eq!(small_root(types, "{ media { id } }"), hint(100, false));
    }

    #[test]
    fn public_only_when_every_hint_says_so() {
        let types = r#"
union Mixed @join__type(graph: A) @join__unionMember(graph: A, member: "Item") @join__unionMember(graph: A, member: "Bare") = Item | Bare
union Result @join__type(graph: A) @join__unionMember(graph: A, member: "Item") @join__unionMember(graph: A, member: "Quiet") = Item | Quiet
type Item @join__type(graph: A, key: "id") @cc(maxAge: 60, scope: PUBLIC) {
  id: ID!
  price: Int @cc(maxAge: 10)
  stock: Int @cc(maxAge: 10, scope: PUBLIC)
  owner: Owner
}
type Quiet @join__type(graph: A, key: "id") @cc(inheritMaxAge: true) { id: ID! }
type Bare @join__type(graph: A, key: "id") { id: ID! }
type Owner @join__type(graph: A, key: "id") @cc(maxAge: 60, scope: PRIVATE) { id: ID! }
type Query @join__type(graph: A) {
  item: Item
  overridden: Item @cc(maxAge: 100)
  search: Result
  mixed: Mixed
  owner: Owner @cc(scope: PUBLIC)
  bare: Bare
}
"#;
        let (supergraph, hints) = small(types);
        let scope = |operation| {
            compile(
                &supergraph,
                &hints,
                "a",
                MissingMaxAge::Unlimited,
                operation,
            )
            .root()
            .scope
        };
        // nothing under it needs a hint of its own
        assert_eq!(scope("{ item { id } }"), Scope::Public);
        assert_eq!(scope("{ item { id stock } }"), Scope::Public);
        // a hint without a scope doesn't say it's shareable
        assert_eq!(scope("{ item { price } }"), Scope::Unscoped);
        assert_eq!(scope("{ overridden { id } }"), Scope::Unscoped);
        assert_eq!(scope("{ search { __typename } }"), Scope::Unscoped);
        // nor does a root field without any hint, next to one that is
        assert_eq!(scope("{ item { id } bare { id } }"), Scope::Unscoped);
        // PRIVATE always wins
        assert_eq!(scope("{ item { owner { id } } }"), Scope::Private);
        assert_eq!(scope("{ owner { id } }"), Scope::Private);

        let entities = compile(
            &supergraph,
            &hints,
            "a",
            MissingMaxAge::Zero,
            "query($r:[_Any!]!){_entities(representations:$r){...on Item{id} ...on Bare{id}}}",
        );
        assert_eq!(entities.entity(ENTITIES, "Item").scope, Scope::Public);
        assert_eq!(entities.entity(ENTITIES, "Bare"), hint(0, false));
        assert_eq!(entities.entity(ENTITIES, "Unknown"), hint(0, false));

        // `missing_scope: public` counts a hint without a scope as PUBLIC
        let compile = |operation| {
            FetchHints::compile(
                operation,
                &supergraph.metadata,
                hints.subgraph("a").unwrap(),
                MissingMaxAge::Unlimited,
                MissingScope::Public,
            )
        };
        let scope = |operation| compile(operation).root().scope;
        assert_eq!(scope("{ item { price } }"), Scope::Public);
        assert_eq!(scope("{ overridden { id } }"), Scope::Public);
        assert_eq!(scope("{ search { __typename } }"), Scope::Public);
        // but not data without a hint, and PRIVATE still wins
        assert_eq!(scope("{ bare { id } }"), Scope::Unscoped);
        assert_eq!(scope("{ item { id } bare { id } }"), Scope::Unscoped);
        assert_eq!(scope("{ mixed { __typename } }"), Scope::Unscoped);
        assert_eq!(scope("{ item { owner { id } } }"), Scope::Private);
        let entities = compile(
            "query($r:[_Any!]!){_entities(representations:$r){...on Quiet{id} ...on Bare{id} ...on Owner{id}}}",
        );
        assert_eq!(entities.entity(ENTITIES, "Quiet").scope, Scope::Public);
        assert_eq!(entities.entity(ENTITIES, "Bare").scope, Scope::Unscoped);
        assert_eq!(entities.entity(ENTITIES, "Owner").scope, Scope::Private);
    }

    #[test]
    fn each_alias_of_a_batch_has_its_own_hints() {
        let (supergraph, hints) = small(
            r#"
type Query @join__type(graph: A) { item: Item }
type Item @join__type(graph: A, key: "id") @cc(maxAge: 60, scope: PUBLIC) {
  id: ID!
  name: String
  price: Int @cc(maxAge: 5, scope: PRIVATE)
}
"#,
        );
        let fetch = compile(
            &supergraph,
            &hints,
            "a",
            MissingMaxAge::Zero,
            "query($r:[_Any!]!){_e0:_entities(representations:$r){...on Item{name}} _e1:_entities(representations:$r){...on Item{price}}}",
        );
        assert_eq!(
            fetch.entity("_e0", "Item"),
            Hint {
                max_age: Some(60),
                scope: Scope::Public
            }
        );
        assert_eq!(fetch.entity("_e1", "Item"), hint(5, true));
        assert_eq!(fetch.entity("_e2", "Item"), hint(0, false));
    }

    const LIFETIMES: &str = r#"
type Query @join__type(graph: A) {
  products: [Product]
  brand: Brand
}
type Product @join__type(graph: A, key: "id") @cc(maxAge: 60) {
  id: ID!
  name: String @cc(maxAge: 3600)
  rating: Float
}
type Brand @join__type(graph: A, key: "id") {
  id: ID!
  country: String
}
type Keys @join__type(graph: A, key: "id sku org { id }") @join__type(graph: A, key: "id") @join__type(graph: A, key: "ean", resolvable: false) @cc(maxAge: 60) {
  id: ID!
  sku: String
  ean: String
  org: Org
  name: String @cc(maxAge: 3600)
}
type Org @join__type(graph: A) { id: ID! }
"#;

    #[test]
    fn an_entitys_fields_can_live_longer_than_its_type_says() {
        let (supergraph, hints) = small(LIFETIMES);
        let entity_with = |type_name: &str, fragments: &str| {
            let operation =
                format!("query($r:[_Any!]!){{_entities(representations:$r){{{fragments}}}}}");
            compile(&supergraph, &hints, "a", MissingMaxAge::Zero, &operation)
                .entity(ENTITIES, type_name)
        };
        let entity = |type_name: &str, fields: &str| {
            entity_with(type_name, &format!("...on {type_name}{{{fields}}}"))
        };
        // the rest is in the spec's examples. `sku` isn't in every key, so it can be out of date. Lookups don't use `ean`
        assert_eq!(entity("Keys", "id name"), hint(3600, false));
        assert_eq!(entity("Keys", "sku name"), hint(60, false));
        assert_eq!(entity("Keys", "ean name"), hint(60, false));
        // several fragments on a type are one selection
        assert_eq!(
            entity_with(
                "Product",
                "...on Product{id} ...on Product{... on Product{name}}"
            ),
            hint(3600, false)
        );
        // a field's inheritMaxAge doesn't count when its type has a maxAge: still Seller's
        let (supergraph, hints) = setup();
        assert_eq!(
            root(
                &supergraph,
                &hints,
                "{ products { inheritedSeller { id } } }"
            ),
            hint(20, true)
        );
    }

    /// A subgraph's schema as the supergraph has it, for [`small`]. One definition per line.
    fn as_supergraph(subgraph: &str) -> String {
        let mut sdl = String::new();
        for line in subgraph.replace("@cacheControl(", "@cc(").lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            let join = match words.as_slice() {
                ["union", _, "=", members @ ..] => members
                    .iter()
                    .filter(|word| **word != "|")
                    .map(|name| format!(r#" @join__unionMember(graph: A, member: "{name}")"#))
                    .collect(),
                [_, _, "implements", interface, ..] => {
                    format!(r#" @join__implements(graph: A, interface: "{interface}")"#)
                }
                ["type" | "interface", ..] => String::new(),
                _ => {
                    sdl.push_str(line);
                    sdl.push('\n');
                    continue;
                }
            };
            let keys: Vec<&str> = line
                .split("@key(fields: \"")
                .skip(1)
                .map(|rest| rest.split('"').next().unwrap())
                .collect();
            let mut joins: String = keys
                .iter()
                .map(|key| format!(r#" @join__type(graph: A, key: "{key}")"#))
                .collect();
            if keys.is_empty() {
                joins.push_str(" @join__type(graph: A)");
            }
            joins.push_str(&join);
            let mut line = line.to_string();
            for key in keys {
                line = line.replace(&format!(r#" @key(fields: "{key}")"#), "");
            }
            // directives go before the body, or before a union's members
            let at = line.find(['{', '=']).unwrap();
            line.insert_str(at, &format!("{} ", joins.trim_start()));
            sdl.push_str(&line);
            sdl.push('\n');
        }
        sdl
    }

    /// Every row of the spec's examples, sections 5.2 to 5.5 of `docs/cache-control.spec.md` in
    /// graphql-hive/federation-composition-rs. Keep the two the same.
    #[test]
    fn the_specs_examples() {
        let mut schema = None;
        let mut rows = 0;
        let mut wrong = Vec::new();
        let mut lines = include_str!("cache_control_examples.md").lines();
        while let Some(line) = lines.next() {
            if line == "```graphql" {
                let subgraph: Vec<&str> =
                    lines.by_ref().take_while(|line| *line != "```").collect();
                schema = Some(small(&as_supergraph(&subgraph.join("\n"))));
                continue;
            }
            let Some(row) = line.strip_prefix("| `") else {
                continue;
            };
            let (fetch, rest) = row.split_once('`').unwrap();
            // "`Media { title }` of a `Book`": the entity's `__typename`
            let (typename, expected) = rest.split_once('|').unwrap();
            let typename = typename.split('`').nth(1);
            let expected = expected.trim();
            let digits = expected
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(expected.len());
            let private = expected[digits..].starts_with(", private");
            let expected = (expected[..digits].parse::<u32>().unwrap(), private);

            let (supergraph, hints) = schema.as_ref().expect("a schema before the first row");
            let compile =
                |operation: &str| compile(supergraph, hints, "a", MissingMaxAge::Zero, operation);
            let hint = if fetch.starts_with('{') {
                compile(fetch).root()
            } else {
                let condition = fetch.split(' ').next().unwrap();
                compile(&format!(
                    "query($r:[_Any!]!){{_entities(representations:$r){{...on {fetch}}}}}"
                ))
                .entity(ENTITIES, typename.unwrap_or(condition))
            };
            let actual = (hint.max_age.unwrap(), hint.scope == Scope::Private);
            if actual != expected {
                wrong.push(format!(
                    "{fetch} {typename:?}: {actual:?}, not {expected:?}"
                ));
            }
            rows += 1;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        assert!(rows > 100, "only {rows} rows were read");
    }

    #[test]
    fn reasons_name_what_decided() {
        let reasons = |types: &str, operation: &str| {
            let (supergraph, hints) = small(types);
            match compile(&supergraph, &hints, "a", MissingMaxAge::Zero, operation) {
                FetchHints::Root(_, reasons) => (reasons.max_age, reasons.scope),
                FetchHints::Entities(fields) => {
                    let (_, _, reasons) = &fields[0].types[0];
                    (reasons.max_age.clone(), reasons.scope.clone())
                }
            }
        };
        let accounts = |interface_hint: &str, admin_scope: &str, operation: &str| {
            let types = ACCOUNTS
                .replace("INTERFACE_HINT", interface_hint)
                .replace("ADMIN_SCOPE", admin_scope);
            reasons(&types, operation)
        };
        // the member that decides for an interface, or the interface's own
        let (max_age, scope) = accounts("", ", scope: PRIVATE", "{ account { id } }");
        assert_eq!(&*max_age, "`maxAge: 700` on `Admin`");
        assert_eq!(&*scope, "`scope: PRIVATE` on `Admin`");
        let (max_age, _) = accounts("@cc(maxAge: 800)", "", "{ account { id } }");
        assert_eq!(&*max_age, "`maxAge: 800` on `Account`");
        // deeper, and lower
        let (max_age, _) = accounts("", "", "{ hinted { item { x } } }");
        assert_eq!(&*max_age, "`maxAge: 5` on `Item`");

        let types = r#"
type Query @join__type(graph: A) {
  bare: Bare
  count: Int
  item: Item @cc(maxAge: 60)
}
type Bare @join__type(graph: A, key: "id") { id: ID! }
type Item @join__type(graph: A, key: "id") @cc(maxAge: 0) { id: ID! }
"#;
        let missing = |operation| reasons(types, operation).0;
        assert_eq!(
            &*missing("{ bare { id } }"),
            "no `maxAge` on `Query.bare` or `Bare` (`missing_max_age: zero`)"
        );
        assert_eq!(
            &*missing("{ count }"),
            "no `maxAge` on `Query.count` (`missing_max_age: zero`)"
        );
        assert_eq!(
            &*missing("query($r:[_Any!]!){_entities(representations:$r){...on Bare{id}}}"),
            "no `maxAge` on `Bare` (`missing_max_age: zero`)"
        );
        assert_eq!(
            &*missing("query($r:[_Any!]!){_entities(representations:$r){...on Item{id}}}"),
            "`maxAge: 0` on `Item`"
        );
        // the field, or the type for a field without one
        let entity = |fields: &str| {
            let operation = format!(
                "query($r:[_Any!]!){{_entities(representations:$r){{...on Product{{{fields}}}}}}}"
            );
            reasons(LIFETIMES, &operation).0
        };
        assert_eq!(&*entity("id name"), "`maxAge: 3600` on `Product.name`");
        assert_eq!(&*entity("name rating"), "`maxAge: 60` on `Product`");
        assert_eq!(
            &*reasons(types, "{ bare { id } }").1,
            "`Query.bare` has no hint"
        );
    }

    #[test]
    fn whats_not_understood_is_uncacheable() {
        let (supergraph, hints) = setup();
        for operation in [
            "{ products {",
            "{ products { nope { id } } }",
            "{ products { ...Missing } }",
        ] {
            assert_eq!(
                compile(
                    &supergraph,
                    &hints,
                    "products",
                    MissingMaxAge::Unlimited,
                    operation
                )
                .root()
                .max_age,
                Some(0),
                "{operation}"
            );
        }
    }
}
