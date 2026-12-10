pub(crate) mod build;
pub(crate) mod prune_inacessible;
pub(crate) mod strip_schema_internals;

use std::{
    hash::{Hash as _, Hasher},
    sync::Arc,
};

use graphql_tools::static_graphql::schema::{Definition, Document, TypeDefinition};
use prune_inacessible::PruneInaccessible;
use strip_schema_internals::StripSchemaInternals;

pub struct ConsumerSchema {
    pub document: Arc<Document>,
    pub hash: u64,
    // before `_text`: dropped first
    sdl: crate::sdl::Document<'static>,
    /// type name -> its definition's index in `sdl.defs`, the first definition of a name
    type_index: crate::query_planner::planner::lex::FxMap<&'static str, usize>,
    _text: Arc<str>,
}

impl std::fmt::Debug for ConsumerSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsumerSchema")
            .field("hash", &self.hash)
            .finish()
    }
}

impl ConsumerSchema {
    /// `defer` adds the `@defer` directive, so operations that use it pass validation
    /// and introspection shows it.
    pub fn new_from_supergraph(supergraph: &Document, defer: bool) -> Self {
        let document: Arc<Document> = Self::create_consumer_schema(supergraph, defer).into();
        let hash = {
            let mut hasher = xxhash_rust::xxh3::Xxh3::new();
            document.hash(&mut hasher);
            hasher.finish()
        };
        let text: Arc<str> = supergraph.to_string().into();
        // SAFETY: the document points only into `text`'s heap bytes and static text; `text`
        // never moves and lives as long as `self`. `sdl()` hands it out with `self`'s lifetime
        let src: &'static str = unsafe { &*(text.as_ref() as *const str) };
        let supergraph_sdl = crate::sdl::parse(src).expect("a printed schema reads back");
        let sdl = build::consumer_document(&supergraph_sdl, defer);
        let mut type_index = crate::query_planner::planner::lex::FxMap::default();
        for (i, def) in sdl.defs.iter().enumerate() {
            if let crate::sdl::Def::Type(t) = def {
                if !t.extend {
                    type_index.entry(t.name).or_insert(i);
                }
            }
        }
        Self {
            document,
            hash,
            sdl,
            type_index,
            _text: text,
        }
    }

    /// The consumer schema as [`crate::sdl`] reads it
    pub fn sdl(&self) -> &crate::sdl::Document<'_> {
        &self.sdl
    }

    /// The first definition of a type by that name, extensions left out
    pub fn type_by_name(&self, name: &str) -> Option<&crate::sdl::TypeDef<'_>> {
        match &self.sdl.defs[*self.type_index.get(name)?] {
            crate::sdl::Def::Type(t) => Some(t),
            _ => None,
        }
    }

    fn create_consumer_schema(supergraph: &Document, defer: bool) -> Document {
        let mut result = PruneInaccessible::prune(supergraph);
        result = StripSchemaInternals::strip_schema_internals(&result);
        // Add introspection schema to the consumer schema
        let introspection_schema = include_str!("introspection_schema.graphql");
        let mut parsed_introspection_schema =
            graphql_tools::parser::schema::parse_schema(introspection_schema).unwrap();

        let query_type_name = result
            .query_type_name()
            .map(|name| name.to_string())
            // SAFETY: Supergraph is guaranteed to have a query type, it's one of the validation rules
            .expect("Query type not found in schema");

        parsed_introspection_schema
            .definitions
            .iter_mut()
            .for_each(|def| {
                match def {
                    Definition::TypeDefinition(TypeDefinition::Object(
                        type_def_in_introspection,
                    )) => {
                        if type_def_in_introspection.name == "Query" {
                            match result.definitions.iter_mut().find(|d| {
                                if let Definition::TypeDefinition(TypeDefinition::Object(
                                    query_def,
                                )) = d
                                {
                                    query_def.name == query_type_name
                                } else {
                                    false
                                }
                            }) {
                                Some(Definition::TypeDefinition(TypeDefinition::Object(
                                    query_def,
                                ))) => {
                                    // Query type already exists, extend it
                                    query_def
                                        .fields
                                        .extend(type_def_in_introspection.fields.clone());
                                }
                                _ => {
                                    // Add the Query type from introspection schema
                                    result.definitions.push(def.clone());
                                }
                            }
                        } else {
                            // Add other types from introspection schema
                            result.definitions.push(def.clone());
                        }
                    }
                    Definition::DirectiveDefinition(directive_def_in_introspection) => {
                        // Supergraphs may already define built-in directives (e.g. `@oneOf`),
                        // keep theirs to avoid duplicate definitions
                        let already_defined = result.definitions.iter().any(|d| {
                            matches!(
                                d,
                                Definition::DirectiveDefinition(existing)
                                    if existing.name == directive_def_in_introspection.name
                            )
                        });
                        if !already_defined {
                            result.definitions.push(def.clone());
                        }
                    }
                    _ => result.definitions.push(def.clone()),
                }
            });
        if defer {
            let defer_directive = graphql_tools::parser::schema::parse_schema(
                "directive @defer(if: Boolean! = true, label: String) on FRAGMENT_SPREAD | INLINE_FRAGMENT",
            )
            .expect("valid @defer definition");
            let already_defined = result.definitions.iter().any(|d| {
                matches!(d, Definition::DirectiveDefinition(existing) if existing.name == "defer")
            });
            if !already_defined {
                result.definitions.extend(defer_directive.definitions);
            }
        }
        result
    }
}

#[cfg(test)]
mod test {
    use graphql_tools::static_graphql::schema::Definition;

    use crate::query_planner::utils::parsing::parse_schema;

    use super::ConsumerSchema;

    #[test]
    fn does_not_duplicate_built_in_directives_defined_in_supergraph() {
        let supergraph = parse_schema(
            r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
              query: Query
            }

            directive @oneOf on INPUT_OBJECT
            directive @deprecated(
              reason: String = "No longer supported"
            ) on FIELD_DEFINITION | ARGUMENT_DEFINITION | INPUT_FIELD_DEFINITION | ENUM_VALUE

            input Filter @oneOf {
              id: ID
              name: String
            }

            type Query {
              search(filter: Filter!, old: String @deprecated): String
            }
            "#,
        );

        let consumer_schema = ConsumerSchema::new_from_supergraph(&supergraph, false);
        let directive_count = |name: &str| {
            consumer_schema
                .document
                .definitions
                .iter()
                .filter(|d| matches!(d, Definition::DirectiveDefinition(dir) if dir.name == name))
                .count()
        };

        for name in ["oneOf", "deprecated", "skip", "include", "specifiedBy"] {
            assert_eq!(directive_count(name), 1, "@{name} should be defined once");
        }
    }
}
