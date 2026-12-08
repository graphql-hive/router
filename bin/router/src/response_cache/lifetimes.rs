//! Entry lifetimes from a `@cacheControl`-like directive in the supergraph, per type and per
//! field. Read once per supergraph, then once per fetch, kept with the plan.

use ahash::{HashMap as AHashMap, HashSet as AHashSet};
use graphql_tools::{
    parser::query::{self, Definition, OperationDefinition, Selection, SelectionSet},
    static_graphql::schema::{self, Document as SchemaDocument, TypeDefinition},
};

use crate::{
    config::response_cache::CacheControlDirectiveNames,
    executor::introspection::schema::SchemaMetadata,
};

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

/// Every type's and field's directive in the supergraph. Fields without one aren't kept.
#[derive(Debug, Default)]
pub struct CacheControlHints {
    types: AHashMap<Box<str>, Annotation>,
    /// Parent type -> field -> annotation.
    fields: AHashMap<Box<str>, AHashMap<Box<str>, Annotation>>,
}

impl CacheControlHints {
    /// Fails when the directive or its arguments aren't defined in the supergraph.
    pub fn from_supergraph(
        document: &SchemaDocument,
        names: &CacheControlDirectiveNames,
    ) -> Result<Self, String> {
        check_definition(document, names)?;
        let mut hints = Self::default();
        for definition in &document.definitions {
            let schema::Definition::TypeDefinition(type_definition) = definition else {
                continue;
            };
            let (type_name, directives, fields) = match type_definition {
                TypeDefinition::Object(t) => (&t.name, &t.directives, Some(&t.fields)),
                TypeDefinition::Interface(t) => (&t.name, &t.directives, Some(&t.fields)),
                TypeDefinition::Union(t) => (&t.name, &t.directives, None),
                _ => continue,
            };
            if let Some(annotation) = read_annotation(directives, names) {
                hints.types.insert(type_name.as_str().into(), annotation);
            }
            for field in fields.into_iter().flatten() {
                if let Some(annotation) = read_annotation(&field.directives, names) {
                    hints
                        .fields
                        .entry(type_name.as_str().into())
                        .or_default()
                        .insert(field.name.as_str().into(), annotation);
                }
            }
        }
        Ok(hints)
    }

    pub fn type_hint(&self, type_name: &str) -> Hint {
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

    /// An entity's own hint: its type's, uncacheable when that has no `maxAge`. Nothing
    /// above an entity in its fetch to inherit from, so `inheritMaxAge` doesn't help.
    fn entity_type_hint(&self, type_name: &str) -> Hint {
        let hint = self.type_hint(type_name);
        match hint.max_age {
            Some(_) => hint,
            None => Hint {
                private: hint.private,
                ..Hint::UNCACHEABLE
            },
        }
    }

    /// The hint of an entity entry of `type_name` in a fetch with `fetch`'s selections.
    pub fn entity_hint(&self, fetch: &FetchHints, type_name: &str) -> Hint {
        match fetch {
            FetchHints::Entities(types) => types
                .iter()
                .find(|(name, _)| &**name == type_name)
                .map(|(_, hint)| *hint)
                .unwrap_or_else(|| self.entity_type_hint(type_name)),
            FetchHints::Root(_) => self.entity_type_hint(type_name),
        }
    }
}

fn check_definition(
    document: &SchemaDocument,
    names: &CacheControlDirectiveNames,
) -> Result<(), String> {
    let definition = document
        .definitions
        .iter()
        .find_map(|definition| match definition {
            schema::Definition::DirectiveDefinition(d) if d.name == names.name => Some(d),
            _ => None,
        })
        .ok_or_else(|| {
            format!(
                "the supergraph has no @{} directive. It's kept in the supergraph only when \
                 subgraphs link it and use @composeDirective",
                names.name
            )
        })?;
    let arguments = std::iter::once(&names.max_age_argument).chain(&names.scope_argument);
    for argument in arguments {
        if !definition.arguments.iter().any(|a| &a.name == argument) {
            return Err(format!(
                "@{} in the supergraph has no '{argument}' argument",
                names.name
            ));
        }
    }
    Ok(())
}

/// The directive, `None` when it isn't there. A `maxAge` that isn't a non-negative `Int` is
/// left out, and so is any `maxAge` next to `inheritMaxAge: true`.
fn read_annotation(
    directives: &[schema::Directive],
    names: &CacheControlDirectiveNames,
) -> Option<Annotation> {
    let directive = directives.iter().find(|d| d.name == names.name)?;
    let mut annotation = Annotation::default();
    for (name, value) in &directive.arguments {
        if *name == names.max_age_argument {
            if let schema::Value::Int(number) = value {
                annotation.hint.max_age = number.as_i64().and_then(|n| u32::try_from(n).ok());
            }
        } else if names.scope_argument.as_ref() == Some(name) {
            annotation.hint.private =
                matches!(value, schema::Value::Enum(scope) if scope == "PRIVATE");
        } else if names.inherit_max_age_argument.as_ref() == Some(name) {
            annotation.inherit = matches!(value, schema::Value::Boolean(true));
        }
    }
    if annotation.inherit {
        annotation.hint.max_age = None;
    }
    Some(annotation)
}

/// One fetch's hints, from its selections. Kept with the plan.
#[derive(Debug, Clone)]
pub enum FetchHints {
    /// Every root field and statically known type the fetch selects.
    Root(Hint),
    /// Per concrete entity type the fetch has a fragment for: the type's own hint, plus its
    /// fragments' fields and types. Several `_entities` fields with the same type merge, the
    /// lowest wins.
    Entities(Box<[(Box<str>, Hint)]>),
}

impl FetchHints {
    /// `None` when the operation doesn't parse.
    pub fn compile(
        operation: &str,
        metadata: &SchemaMetadata,
        hints: &CacheControlHints,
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
                let mut hint = hints.type_hint(condition);
                walker.walk(
                    children,
                    condition,
                    false,
                    &mut hint,
                    &mut AHashSet::default(),
                );
                for type_name in metadata.possible_types.get_possible_types(condition) {
                    match types.iter_mut().find(|(name, _)| **name == *type_name) {
                        Some((_, known)) => known.merge(hint),
                        None => {
                            let mut own = hints.entity_type_hint(&type_name);
                            own.merge(hint);
                            types.push((type_name.into(), own));
                        }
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
}

struct Walker<'a, 'd> {
    metadata: &'a SchemaMetadata,
    hints: &'a CacheControlHints,
    fragments: AHashMap<&'d str, (&'d str, &'d SelectionSet<'d, &'d str>)>,
}

impl<'d> Walker<'_, 'd> {
    /// Merges the hints of every field under `parent`, and of every type known statically:
    /// fields' return types and fragments' conditions. A field with no `maxAge`, its return
    /// type's included, counts as uncacheable when it's a root field, or when it returns an
    /// object, interface or union and neither it nor that type says `inheritMaxAge`. Other
    /// fields take their parent's.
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
                    let mut own = annotation.hint;
                    // only composite fields have a selection set
                    let output = (!field.selection_set.items.is_empty())
                        .then(|| {
                            self.metadata
                                .get_type_fields(parent)
                                .and_then(|fields| fields.get(field.name))
                        })
                        .flatten()
                        .map(|output| output.output_type_name.as_str());
                    let mut inherit = annotation.inherit;
                    if let Some(output) = output {
                        let returned = self.hints.type_annotation(output);
                        own.merge(returned.hint);
                        inherit |= returned.inherit;
                    }
                    if own.max_age.is_none() && (root || (output.is_some() && !inherit)) {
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

    const SUPERGRAPH: &str = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
  @link(url: "https://myspecs.dev/cache/v1.0", import: ["@cacheControl"])
{
  query: Query
}

directive @cacheControl(maxAge: Int, scope: CacheControlScope, inheritMaxAge: Boolean) on FIELD_DEFINITION | OBJECT | INTERFACE | UNION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet
scalar link__Import

enum CacheControlScope @join__type(graph: PRODUCTS) {
  PUBLIC @join__enumValue(graph: PRODUCTS)
  PRIVATE @join__enumValue(graph: PRODUCTS)
}

enum link__Purpose {
  SECURITY
  EXECUTION
}

enum join__Graph {
  PRODUCTS @join__graph(name: "products", url: "http://localhost:4001")
}

type Product @join__type(graph: PRODUCTS, key: "upc") @cacheControl(maxAge: 30) {
  upc: String!
  name: String
  price: Int @cacheControl(maxAge: 10)
  seller: Seller
}

type Seller @join__type(graph: PRODUCTS, key: "id") @cacheControl(maxAge: 20, scope: PRIVATE) {
  id: ID!
  name: String
}

type Shop @join__type(graph: PRODUCTS, key: "id") {
  id: ID!
}

type StoreHours @join__type(graph: PRODUCTS) {
  openingTimes: [OpeningTime]
  inheritedTimes: [OpeningTime] @cacheControl(inheritMaxAge: true)
  holidays: Holidays
}

type OpeningTime @join__type(graph: PRODUCTS) {
  day: String
}

type Holidays @join__type(graph: PRODUCTS) @cacheControl(inheritMaxAge: true) {
  dates: [String]
}

type Query @join__type(graph: PRODUCTS) {
  products: [Product] @cacheControl(maxAge: 60)
  shops: [Shop]
  storeHours: StoreHours @cacheControl(maxAge: 3600)
  version: String
}
"#;

    fn names() -> CacheControlDirectiveNames {
        CacheControlDirectiveNames {
            scope_argument: Some("scope".into()),
            inherit_max_age_argument: Some("inheritMaxAge".into()),
            ..Default::default()
        }
    }

    fn setup() -> (Supergraph, CacheControlHints) {
        let supergraph =
            Supergraph::from_sdl("test", SUPERGRAPH, SupergraphOptions::with_response_cache())
                .unwrap();
        let hints =
            CacheControlHints::from_supergraph(&supergraph.supergraph_schema, &names()).unwrap();
        (supergraph, hints)
    }

    fn hint(max_age: u32, private: bool) -> Hint {
        Hint {
            max_age: Some(max_age),
            private,
        }
    }

    #[test]
    fn root_fetches_take_the_lowest_of_fields_and_types() {
        let (supergraph, hints) = setup();
        let root = |operation| {
            FetchHints::compile(operation, &supergraph.metadata, &hints)
                .unwrap()
                .root()
        };
        // Query.products 60, Product 30
        assert_eq!(root("{ products { upc name } }"), hint(30, false));
        // Product.price 10
        assert_eq!(root("{ products { upc price } }"), hint(10, false));
        // Seller 20 and PRIVATE, through a fragment
        assert_eq!(
            root("{ products { ...P } } fragment P on Product { seller { id } }"),
            hint(20, true)
        );
        // a root field with no maxAge is uncacheable, whatever it returns
        assert_eq!(root("{ shops { id } }"), hint(0, false));
        assert_eq!(root("{ version }"), hint(0, false));
    }

    #[test]
    fn fields_returning_objects_need_a_max_age_or_inherit_max_age() {
        let (supergraph, hints) = setup();
        let root = |operation| {
            FetchHints::compile(operation, &supergraph.metadata, &hints)
                .unwrap()
                .root()
        };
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
    fn entity_fetches_get_a_hint_per_type() {
        let (supergraph, hints) = setup();
        let fetch = FetchHints::compile(
            "query($representations:[_Any!]!){_entities(representations:$representations){...on Product{name price}...on Seller{name}}}",
            &supergraph.metadata,
            &hints,
        )
        .unwrap();
        assert_eq!(hints.entity_hint(&fetch, "Product"), hint(10, false));
        assert_eq!(hints.entity_hint(&fetch, "Seller"), hint(20, true));
        // a type the fetch has no fragment for gets its own hint only, and one with no
        // maxAge is uncacheable
        assert_eq!(hints.entity_hint(&fetch, "Shop"), hint(0, false));
    }

    #[test]
    fn a_missing_directive_or_argument_fails() {
        let supergraph =
            Supergraph::from_sdl("test", SUPERGRAPH, SupergraphOptions::with_response_cache())
                .unwrap();
        let error = CacheControlHints::from_supergraph(
            &supergraph.supergraph_schema,
            &CacheControlDirectiveNames {
                name: "cache".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(error.contains("no @cache directive"), "{error}");
        let error = CacheControlHints::from_supergraph(
            &supergraph.supergraph_schema,
            &CacheControlDirectiveNames {
                scope_argument: Some("visibility".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(error.contains("no 'visibility' argument"), "{error}");
    }

    #[test]
    fn summaries_know_whether_every_entry_has_a_max_age() {
        let summary = HintSummary::of([hint(30, false), hint(10, true)]);
        assert_eq!(summary.hint, hint(10, true));
        assert!(summary.complete);
        assert!(!HintSummary::of([hint(30, false), Hint::default()]).complete);
    }
}
