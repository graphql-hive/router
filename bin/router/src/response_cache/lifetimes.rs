//! Entry lifetimes from the cache control spec: `@join__directive(name: "hive__cacheControl")`
//! in the supergraph, per subgraph, per type and per field. Read once per supergraph, then
//! once per fetch, kept with the plan.

use ahash::{HashMap as AHashMap, HashSet as AHashSet};
use graphql_tools::{
    parser::query::{self, Definition, OperationDefinition, Selection, SelectionSet},
    static_graphql::schema::{self, Document as SchemaDocument, TypeDefinition},
};

use crate::{
    config::response_cache::MissingMaxAge, executor::introspection::schema::SchemaMetadata,
};

use super::{
    schema_hash::{argument, join_graphs},
    tags::join_directives,
};

/// The spec's `@link` url, without the version.
const SPEC_URL: &str = "https://specs.graphql-hive.com/cache/";
const SUPPORTED_VERSIONS: [&str; 1] = ["v0.1"];
const DIRECTIVE_NAME: &str = "hive__cacheControl";

/// What the directive says about some data: the lowest `maxAge`, and whether anything was
/// `PRIVATE`. `max_age: None` means no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hint {
    pub max_age: Option<u32>,
    pub private: bool,
}

impl Hint {
    /// What a field or entity with no `maxAge` of its own counts as: uncacheable.
    const UNCACHEABLE: Hint = Hint {
        max_age: Some(0),
        private: false,
    };

    fn merge(&mut self, other: Hint) {
        self.max_age = match (self.max_age, other.max_age) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.private |= other.private;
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

/// A directive as written: its hint, and whether it says `inheritMaxAge`.
#[derive(Clone, Copy, Debug, Default)]
struct Annotation {
    hint: Hint,
    inherit: bool,
}

impl Annotation {
    /// What an abstract type gets from its members: the lowest `maxAge` when each has one or
    /// says `inheritMaxAge`, `inheritMaxAge` when all of them do, and private when any is.
    /// A member with neither would be `0`, so then there's no `maxAge` at all.
    fn of_members(members: impl IntoIterator<Item = Annotation>) -> Option<Annotation> {
        let mut max_age: Option<u32> = None;
        let mut private = false;
        let mut covered = true;
        let mut all_inherit = true;
        for member in members {
            private |= member.hint.private;
            all_inherit &= member.inherit;
            match member.hint.max_age {
                Some(age) => max_age = Some(max_age.map_or(age, |m| m.min(age))),
                None => covered &= member.inherit,
            }
        }
        let annotation = Annotation {
            hint: Hint {
                max_age: max_age.filter(|_| covered),
                private,
            },
            inherit: covered && all_inherit,
        };
        let says_something = annotation.hint.max_age.is_some() || private || annotation.inherit;
        says_something.then_some(annotation)
    }
}

/// Every subgraph's hints. A subgraph missing here doesn't use the spec, and its fetches go
/// by their `Cache-Control` header alone.
#[derive(Debug, Default)]
pub struct CacheControlHints {
    subgraphs: AHashMap<Box<str>, SubgraphHints>,
}

/// One subgraph's types and fields with a directive. The rest aren't kept.
#[derive(Debug, Default)]
pub struct SubgraphHints {
    types: AHashMap<Box<str>, Annotation>,
    /// Parent type -> field -> annotation.
    fields: AHashMap<Box<str>, AHashMap<Box<str>, Annotation>>,
}

impl CacheControlHints {
    /// `None` when the supergraph doesn't link the spec. Fails when it links a version this
    /// router doesn't know, since the link is `for: EXECUTION`.
    pub fn from_supergraph(document: &SchemaDocument) -> Result<Option<Self>, String> {
        if !links_spec(document)? {
            return Ok(None);
        }
        let graphs: AHashMap<String, String> = join_graphs(document).into_iter().collect();
        let mut hints = Self::default();
        let mut unions = Vec::new();
        for definition in &document.definitions {
            let schema::Definition::TypeDefinition(type_definition) = definition else {
                continue;
            };
            let (type_name, directives, fields) = match type_definition {
                TypeDefinition::Object(t) => (&t.name, &t.directives, &t.fields),
                TypeDefinition::Interface(t) => (&t.name, &t.directives, &t.fields),
                TypeDefinition::Union(u) => {
                    unions.push(u);
                    continue;
                }
                _ => continue,
            };
            for (subgraph, args) in join_directives(directives, &graphs, &[DIRECTIVE_NAME]) {
                hints
                    .subgraph_mut(subgraph)
                    .types
                    .insert(type_name.as_str().into(), read_annotation(args));
            }
            for field in fields {
                for (subgraph, args) in
                    join_directives(&field.directives, &graphs, &[DIRECTIVE_NAME])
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
        for union in unions {
            hints.add_union(union, &graphs);
        }
        Ok(Some(hints))
    }

    /// A union can't carry the directive, so it gets its members' hints, per subgraph. Only
    /// subgraphs that use the spec, and only the members they have.
    fn add_union(&mut self, union: &schema::UnionType, graphs: &AHashMap<String, String>) {
        let mut members: AHashMap<&str, Vec<&str>> = AHashMap::default();
        for directive in union
            .directives
            .iter()
            .filter(|d| d.name == "join__unionMember")
        {
            let (Some(schema::Value::Enum(graph)), Some(schema::Value::String(member))) =
                (argument(directive, "graph"), argument(directive, "member"))
            else {
                continue;
            };
            let Some(subgraph) = graphs.get(graph) else {
                continue;
            };
            members.entry(subgraph).or_default().push(member);
        }
        for (subgraph, members) in members {
            let Some(hints) = self.subgraphs.get_mut(subgraph) else {
                continue;
            };
            let annotations = members.iter().map(|m| hints.type_annotation(m));
            if let Some(annotation) = Annotation::of_members(annotations) {
                hints.types.insert(union.name.as_str().into(), annotation);
            }
        }
    }

    fn subgraph_mut(&mut self, subgraph: String) -> &mut SubgraphHints {
        self.subgraphs.entry(subgraph.into()).or_default()
    }

    /// `None` when the subgraph doesn't use the spec.
    pub fn subgraph(&self, subgraph: &str) -> Option<&SubgraphHints> {
        self.subgraphs.get(subgraph)
    }
}

impl SubgraphHints {
    fn type_hint(&self, type_name: &str) -> Hint {
        self.type_annotation(type_name).hint
    }

    fn type_annotation(&self, type_name: &str) -> Annotation {
        self.types.get(type_name).copied().unwrap_or_default()
    }

    fn field_annotation(&self, type_name: &str, field: &str) -> Annotation {
        self.fields
            .get(type_name)
            .and_then(|fields| fields.get(field))
            .copied()
            .unwrap_or_default()
    }

    /// An entity's own hint: its type's, uncacheable under `zero` when that has no `maxAge`.
    /// Nothing above an entity in its fetch to inherit from, so `inheritMaxAge` doesn't help.
    fn entity_type_hint(&self, type_name: &str, missing_max_age: MissingMaxAge) -> Hint {
        let hint = self.type_hint(type_name);
        match hint.max_age {
            Some(_) => hint,
            None if missing_max_age == MissingMaxAge::Unlimited => hint,
            None => Hint {
                private: hint.private,
                ..Hint::UNCACHEABLE
            },
        }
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
        let Some(version) = url.strip_prefix(SPEC_URL) else {
            continue;
        };
        if !SUPPORTED_VERSIONS.contains(&version) {
            return Err(format!(
                "the supergraph links {url}, this router supports {SPEC_URL}{}",
                SUPPORTED_VERSIONS.join(", ")
            ));
        }
        return Ok(true);
    }
    Ok(false)
}

/// A `maxAge` that isn't a non-negative `Int` is left out, and so is any `maxAge` next to
/// `inheritMaxAge: true`.
fn read_annotation(args: &[(String, schema::Value)]) -> Annotation {
    let mut annotation = Annotation::default();
    for (name, value) in args {
        match (name.as_str(), value) {
            ("maxAge", schema::Value::Int(number)) => {
                annotation.hint.max_age = number.as_i64().and_then(|n| u32::try_from(n).ok());
            }
            ("scope", schema::Value::Enum(scope)) => annotation.hint.private = scope == "PRIVATE",
            ("inheritMaxAge", schema::Value::Boolean(inherit)) => annotation.inherit = *inherit,
            _ => {}
        }
    }
    if annotation.inherit {
        annotation.hint.max_age = None;
    }
    annotation
}

/// One fetch's hints, from its selections. Kept with the plan.
#[derive(Debug, Clone)]
pub enum FetchHints {
    /// Every root field and statically known type the fetch selects.
    Root(Hint),
    /// Per entity type the fetch has a fragment for: the type's own hint, plus the fields
    /// selected for it. Several `_entities` fields with the same type merge, the lowest wins.
    Entities(Box<[(Box<str>, Hint)]>),
}

impl FetchHints {
    /// `None` when the operation doesn't parse.
    pub fn compile(
        operation: &str,
        metadata: &SchemaMetadata,
        hints: &SubgraphHints,
        missing_max_age: MissingMaxAge,
    ) -> Option<Self> {
        let document = query::parse_query::<&str>(operation).ok()?;
        let mut fragments = AHashMap::default();
        let mut selection_set = None;
        for definition in &document.definitions {
            match definition {
                Definition::Fragment(fragment) => {
                    let query::TypeCondition::On(condition) = fragment.type_condition;
                    fragments.insert(fragment.name, (condition, &fragment.selection_set));
                }
                Definition::Operation(OperationDefinition::Query(query)) => {
                    selection_set = Some(&query.selection_set);
                }
                Definition::Operation(OperationDefinition::SelectionSet(set)) => {
                    selection_set = Some(set);
                }
                _ => {}
            }
        }
        let walker = Walker {
            metadata,
            hints,
            missing_max_age,
            fragments,
        };
        let selection_set = selection_set?;
        let entities: Vec<_> = selection_set
            .items
            .iter()
            .filter_map(|selection| match selection {
                Selection::Field(field) if field.name == "_entities" => Some(field),
                _ => None,
            })
            .collect();
        if entities.is_empty() {
            let query_type = metadata.query_type_name.as_deref().unwrap_or("Query");
            let mut hint = hints.type_hint(query_type);
            walker.walk(
                selection_set,
                query_type,
                true,
                &mut hint,
                &mut AHashSet::default(),
            );
            return Some(FetchHints::Root(hint));
        }
        let mut types: Vec<(Box<str>, Hint)> = Vec::new();
        for field in entities {
            for selection in &field.selection_set.items {
                let (condition, children) = match selection {
                    Selection::InlineFragment(inline) => match &inline.type_condition {
                        Some(query::TypeCondition::On(condition)) => {
                            (*condition, &inline.selection_set)
                        }
                        None => continue,
                    },
                    Selection::FragmentSpread(spread) => {
                        match walker.fragments.get(spread.fragment_name) {
                            Some((condition, children)) => (*condition, *children),
                            None => continue,
                        }
                    }
                    Selection::Field(_) => continue,
                };
                // an entity's `__typename` is its object type, so each one is walked as
                // itself, with its own hints, not the interface's. With `@interfaceObject`
                // it's the interface, which possible types include too.
                for type_name in metadata.possible_types.get_possible_types(condition) {
                    let mut hint = hints.entity_type_hint(&type_name, missing_max_age);
                    walker.walk(
                        children,
                        &type_name,
                        false,
                        &mut hint,
                        &mut AHashSet::default(),
                    );
                    match types.iter_mut().find(|(name, _)| **name == *type_name) {
                        Some((_, known)) => known.merge(hint),
                        None => types.push((type_name.into(), hint)),
                    }
                }
            }
        }
        Some(FetchHints::Entities(types.into_boxed_slice()))
    }

    pub fn root(&self) -> Hint {
        match self {
            FetchHints::Root(hint) => *hint,
            FetchHints::Entities(_) => Hint::default(),
        }
    }

    /// The hint of an entity entry by its `__typename`. A type the fetch selects nothing
    /// for isn't known, so it's uncacheable.
    pub fn entity(&self, type_name: &str) -> Hint {
        match self {
            FetchHints::Entities(types) => types
                .iter()
                .find(|(name, _)| &**name == type_name)
                .map_or(Hint::UNCACHEABLE, |(_, hint)| *hint),
            FetchHints::Root(_) => Hint::UNCACHEABLE,
        }
    }
}

struct Walker<'a, 'd> {
    metadata: &'a SchemaMetadata,
    hints: &'a SubgraphHints,
    missing_max_age: MissingMaxAge,
    fragments: AHashMap<&'d str, (&'d str, &'d SelectionSet<'d, &'d str>)>,
}

impl<'d> Walker<'_, 'd> {
    /// Merges the hints of every field under `parent`, and of fragments' conditions. A field's
    /// `maxAge` is its own, or its return type's, and it's private if either is. Under `zero`, a
    /// root field with no `maxAge`, its return type's included, counts as uncacheable, and so
    /// does a field returning an object, interface or union, unless it or that type says
    /// `inheritMaxAge`. Other fields, and every field under `unlimited`, take their parent's.
    fn walk(
        &self,
        selection_set: &'d SelectionSet<'d, &'d str>,
        parent: &str,
        root: bool,
        hint: &mut Hint,
        spread: &mut AHashSet<&'d str>,
    ) {
        for selection in &selection_set.items {
            match selection {
                Selection::Field(field) => {
                    if field.name.starts_with("__") {
                        continue;
                    }
                    let annotation = self.hints.field_annotation(parent, field.name);
                    // only composite fields have a selection set
                    let output = (!field.selection_set.items.is_empty())
                        .then(|| {
                            self.metadata
                                .get_type_fields(parent)
                                .and_then(|fields| fields.get(field.name))
                        })
                        .flatten()
                        .map(|output| output.output_type_name.as_str());
                    // the field's `maxAge` wins, and without one it's its return type's. So its
                    // `inheritMaxAge` only counts when the type has no `maxAge`. PRIVATE on
                    // either side wins: a field can't make a private type's data shared.
                    let returned = output
                        .map(|output| self.hints.type_annotation(output))
                        .unwrap_or_default();
                    let mut own = Hint {
                        max_age: annotation.hint.max_age.or(returned.hint.max_age),
                        private: annotation.hint.private || returned.hint.private,
                    };
                    let inherit = annotation.inherit || returned.inherit;
                    let uncacheable = self.missing_max_age == MissingMaxAge::Zero
                        && (root || (output.is_some() && !inherit));
                    if own.max_age.is_none() && uncacheable {
                        own.max_age = Hint::UNCACHEABLE.max_age;
                    }
                    hint.merge(own);
                    if let Some(output) = output {
                        self.walk(&field.selection_set, output, false, hint, spread);
                    }
                }
                Selection::InlineFragment(inline) => {
                    let condition = match &inline.type_condition {
                        Some(query::TypeCondition::On(condition)) => {
                            hint.merge(self.hints.type_hint(condition));
                            *condition
                        }
                        None => parent,
                    };
                    self.walk(&inline.selection_set, condition, root, hint, spread);
                }
                Selection::FragmentSpread(fragment) => {
                    // each fragment's hints count once, and a cycle can't loop
                    if !spread.insert(fragment.fragment_name) {
                        continue;
                    }
                    if let Some((condition, children)) = self.fragments.get(fragment.fragment_name)
                    {
                        hint.merge(self.hints.type_hint(condition));
                        self.walk(children, condition, root, hint, spread);
                    }
                }
            }
        }
    }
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
  @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 60, scope: PRIVATE})
{
  id: ID!
  title: String @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 10})
}

union SearchResult
  @join__type(graph: PRODUCTS)
  @join__unionMember(graph: PRODUCTS, member: "Book")
  @join__unionMember(graph: PRODUCTS, member: "Movie")
  = Book | Movie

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
  seller: Seller @join__field(graph: PRODUCTS)
  publicSeller: Seller @join__field(graph: PRODUCTS) @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {scope: PUBLIC})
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
  inheritedTimes: [OpeningTime] @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {inheritMaxAge: true})
  holidays: Holidays
}

type OpeningTime @join__type(graph: PRODUCTS) {
  day: String
}

type Holidays
  @join__type(graph: PRODUCTS)
  @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {inheritMaxAge: true})
{
  dates: [String]
}

type User @join__type(graph: ACCOUNTS, key: "id") {
  id: ID!
}

type Query @join__type(graph: ACCOUNTS) @join__type(graph: PRODUCTS) {
  products: [Product] @join__field(graph: PRODUCTS) @join__directive(graphs: [PRODUCTS], name: "hive__cacheControl", args: {maxAge: 60})
  media: [Media] @join__field(graph: PRODUCTS)
  search: [SearchResult] @join__field(graph: PRODUCTS)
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
        let hints = CacheControlHints::from_supergraph(&supergraph.supergraph_schema)
            .unwrap()
            .unwrap();
        (supergraph, hints)
    }

    fn hint(max_age: u32, private: bool) -> Hint {
        Hint {
            max_age: Some(max_age),
            private,
        }
    }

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
        )
        .unwrap()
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
    fn root_fetches_take_the_lowest_of_fields_and_types() {
        let (supergraph, hints) = setup();
        let root = |operation| root(&supergraph, &hints, operation);
        // Query.products' 60 wins over Product's 30
        assert_eq!(root("{ products { upc name } }"), hint(60, false));
        // Product.price 10
        assert_eq!(root("{ products { upc price } }"), hint(10, false));
        // a fragment's condition counts: Product's 30
        assert_eq!(
            root("{ products { ...P } } fragment P on Product { name } "),
            hint(30, false)
        );
        // Seller's 20 and PRIVATE, through `seller`, which says nothing
        assert_eq!(root("{ products { seller { id } } }"), hint(20, true));
        // a field's PUBLIC doesn't undo its type's PRIVATE
        assert_eq!(root("{ products { publicSeller { id } } }"), hint(20, true));
        // a field's inheritMaxAge doesn't count when its type has a maxAge
        assert_eq!(
            root("{ products { inheritedSeller { id } } }"),
            hint(20, true)
        );
        // a root field with no maxAge is uncacheable, whatever it returns
        assert_eq!(root("{ shops { id } }"), hint(0, false));
        assert_eq!(root("{ version }"), hint(0, false));
    }

    #[test]
    fn fields_returning_objects_need_a_max_age_or_inherit_max_age() {
        let (supergraph, hints) = setup();
        let root = |operation| root(&supergraph, &hints, operation);
        // StoreHours and OpeningTime say nothing, and `openingTimes` returns an object
        assert_eq!(
            root("{ storeHours { openingTimes { day } } }"),
            hint(0, false)
        );
        // `inheritMaxAge` on the field takes Query.storeHours' 3600
        assert_eq!(
            root("{ storeHours { inheritedTimes { day } } }"),
            hint(3600, false)
        );
        // and on the returned type, the same
        assert_eq!(
            root("{ storeHours { holidays { dates } } }"),
            hint(3600, false)
        );
        // scalars take their parent's
        assert_eq!(root("{ storeHours { __typename } }"), hint(3600, false));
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
        assert_eq!(root("{ shops { id } }"), Hint::default());
        // and so do entity types without one
        let fetch = compile(
            &supergraph,
            &hints,
            "products",
            MissingMaxAge::Unlimited,
            "query($r:[_Any!]!){_entities(representations:$r){...on Shop{id}...on Seller{id}}}",
        );
        assert_eq!(fetch.entity("Shop"), Hint::default());
        assert_eq!(fetch.entity("Seller"), hint(20, true));
    }

    #[test]
    fn interface_fields_use_the_interfaces_hints() {
        let (supergraph, hints) = setup();
        let root = |operation| root(&supergraph, &hints, operation);
        // Media carries Movie's 60 and PRIVATE, whichever type comes back
        assert_eq!(root("{ media { id } }"), hint(60, true));
        assert_eq!(root("{ media { title } }"), hint(10, true));
    }

    #[test]
    fn unions_get_their_members_hints() {
        let (supergraph, hints) = setup();
        let root = |operation| root(&supergraph, &hints, operation);
        // Book's 300 and Movie's 60 and PRIVATE
        assert_eq!(root("{ search { __typename } }"), hint(60, true));
        // Shop has no maxAge, so the union has none either
        assert_eq!(root("{ things { __typename } }"), hint(0, false));
    }

    #[test]
    fn entity_fetches_get_a_hint_per_type() {
        let (supergraph, hints) = setup();
        let fetch = compile(
            &supergraph,
            &hints,
            "products",
            MissingMaxAge::Zero,
            "query($r:[_Any!]!){_entities(representations:$r){...on Product{name price}...on Seller{name}...on Shop{id}}}",
        );
        assert_eq!(fetch.entity("Product"), hint(10, false));
        assert_eq!(fetch.entity("Seller"), hint(20, true));
        // an entity type with no maxAge is uncacheable
        assert_eq!(fetch.entity("Shop"), hint(0, false));
        // so is a type the fetch selects nothing for
        assert_eq!(fetch.entity("Book"), hint(0, false));
    }

    #[test]
    fn entities_behind_an_interface_get_their_own_types_hints() {
        let (supergraph, hints) = setup();
        let fetch = compile(
            &supergraph,
            &hints,
            "products",
            MissingMaxAge::Zero,
            "query($r:[_Any!]!){_entities(representations:$r){...on Media{id}}}",
        );
        // by `__typename`: a Book isn't held to Movie's lifetime
        assert_eq!(fetch.entity("Book"), hint(300, false));
        assert_eq!(fetch.entity("Movie"), hint(60, true));
        // an @interfaceObject's `__typename` is the interface
        assert_eq!(fetch.entity("Media"), hint(60, true));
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
        assert_eq!(products.entity("Product"), hint(30, false));
        assert_eq!(reviews.entity("Product"), hint(5, false));
        // a subgraph with no hints doesn't use the spec, its header decides
        assert!(hints.subgraph("accounts").is_none());
    }

    #[test]
    fn the_spec_is_read_only_when_linked_and_known() {
        let parse = |sdl: &str| {
            let supergraph =
                Supergraph::from_sdl("test", sdl, SupergraphOptions::with_response_cache())
                    .unwrap();
            CacheControlHints::from_supergraph(&supergraph.supergraph_schema)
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
}
