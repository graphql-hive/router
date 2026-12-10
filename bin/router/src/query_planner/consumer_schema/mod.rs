pub(crate) mod build;

use crate::query_planner::planner::lex::FxMap;
use crate::sdl::{self, Def, Document, TypeDef};

/// The schema clients see, read off the supergraph's text
pub struct ConsumerSchema<'s> {
    /// Same supergraph text and options, same hash: tells schemas apart in caches
    pub hash: u64,
    sdl: Document<'s>,
    /// type name -> its definition's index in `sdl.defs`, the first definition of a name
    type_index: FxMap<&'s str, usize>,
}

impl std::fmt::Debug for ConsumerSchema<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsumerSchema")
            .field("hash", &self.hash)
            .finish()
    }
}

impl<'s> ConsumerSchema<'s> {
    /// `text` is the supergraph's SDL. `defer` adds the `@defer` directive, so operations that
    /// use it pass validation and introspection shows it.
    pub fn new(text: &'s str, defer: bool) -> Result<Self, String> {
        Ok(Self::from_supergraph(text, &sdl::parse(text)?, defer))
    }

    /// [`new`](Self::new), with the supergraph already read: `supergraph` is `text` parsed
    pub fn from_supergraph(text: &'s str, supergraph: &Document<'s>, defer: bool) -> Self {
        let sdl = build::consumer_document(supergraph, defer);
        let mut type_index = FxMap::default();
        for (i, def) in sdl.defs.iter().enumerate() {
            if let Def::Type(t) = def {
                if !t.extend {
                    type_index.entry(t.name).or_insert(i);
                }
            }
        }
        let hash = xxhash_rust::xxh3::xxh3_64_with_seed(text.as_bytes(), defer as u64);
        Self {
            hash,
            sdl,
            type_index,
        }
    }

    /// The consumer schema as [`crate::sdl`] reads it
    pub fn sdl(&self) -> &Document<'s> {
        &self.sdl
    }

    /// The first definition of a type by that name, extensions left out
    pub fn type_by_name(&self, name: &str) -> Option<&TypeDef<'s>> {
        match &self.sdl.defs[*self.type_index.get(name)?] {
            Def::Type(t) => Some(t),
            _ => None,
        }
    }
}

#[cfg(test)]
mod test {
    use super::ConsumerSchema;
    use crate::sdl::Def;

    #[test]
    fn does_not_duplicate_built_in_directives_defined_in_supergraph() {
        let text = r#"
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
            "#;
        let consumer_schema = ConsumerSchema::new(text, false).unwrap();
        let directive_count = |name: &str| {
            consumer_schema
                .sdl()
                .defs
                .iter()
                .filter(|d| matches!(d, Def::Directive(dir) if dir.name == name))
                .count()
        };

        for name in ["oneOf", "deprecated", "skip", "include", "specifiedBy"] {
            assert_eq!(directive_count(name), 1, "@{name} should be defined once");
        }
    }
}
