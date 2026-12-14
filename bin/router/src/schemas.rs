//! What the router reads from one supergraph's SDL: the consumer schema, its metadata, the
//! planner's and the validator's schemas. They all borrow the SDL text.

use std::sync::Arc;

use crate::executor::introspection::schema::{SchemaMetadata, SchemaWithMetadata};
use crate::pipeline::validation::fast::Schema as ValidationSchema;
use crate::query_planner::consumer_schema::ConsumerSchema;
use crate::query_planner::fast::PlannerSchemas;
use crate::query_planner::state::supergraph_state::SupergraphState;

#[derive(Default)]
pub struct SchemaOptions {
    /// adds `@defer` to the consumer schema
    pub defer: bool,
    /// see `query_planner.experimental_abstract_type_folding`
    pub abstract_type_folding: bool,
}

pub struct Schemas<'s> {
    /// The supergraph's types, subgraphs and keys, as normalization and the executor read them
    pub supergraph_state: SupergraphState<'s>,
    pub consumer_schema: ConsumerSchema<'s>,
    pub metadata: SchemaMetadata<'s>,
    pub fast_planner: PlannerSchemas<'s>,
    pub fast_validation: ValidationSchema<'s>,
}

impl<'s> Schemas<'s> {
    /// `text` is the supergraph's SDL
    pub fn new(text: &'s str, options: SchemaOptions) -> Result<Self, String> {
        let supergraph = crate::sdl::parse(text)?;
        // an empty or cut-off text parses fine, but it's no supergraph
        if supergraph.root_type("query", "Query").is_none() {
            return Err("the supergraph has no query type".into());
        }
        let supergraph_state = SupergraphState::new(&supergraph);
        let consumer_schema = ConsumerSchema::from_supergraph(text, &supergraph, options.defer);
        drop(supergraph);
        let metadata = SchemaMetadata {
            entity_keys: Arc::clone(&supergraph_state.entity_keys),
            ..consumer_schema.schema_metadata()
        };
        let fast_planner =
            PlannerSchemas::new(text)?.with_abstract_type_folding(options.abstract_type_folding);
        let fast_validation = ValidationSchema::new(consumer_schema.sdl());
        Ok(Schemas {
            supergraph_state,
            consumer_schema,
            metadata,
            fast_planner,
            fast_validation,
        })
    }
}

/// [`Schemas`] together with the SDL they borrow, for a supergraph that's shared and kept
pub struct LoadedSchemas {
    // declared before the text, so it's dropped first
    schemas: Schemas<'static>,
    text: Arc<str>,
}

impl LoadedSchemas {
    /// `text` is the supergraph's SDL
    pub fn new(text: impl Into<Arc<str>>, options: SchemaOptions) -> Result<Self, String> {
        let text: Arc<str> = text.into();
        // SAFETY: the only `'static` here is a lie told to the field. The text's heap bytes
        // never move and outlive `schemas` (field order), and `get` hands `schemas` out tied
        // to `&self`, never as `'static`
        let src: &'static str = unsafe { &*(text.as_ref() as *const str) };
        let schemas = Schemas::new(src, options)?;
        Ok(Self { schemas, text })
    }

    // clippy compares the two pointer types with lifetimes erased, so it calls the cast a no-op
    #[allow(clippy::unnecessary_cast)]
    pub fn get<'a>(&'a self) -> &'a Schemas<'a> {
        // SAFETY: shortens `'static` to `&self`'s lifetime. Not automatic because the planner's
        // label-set cache makes `Schemas` invariant, and that cache only ever holds schemas
        // read from this same text
        unsafe { &*(&self.schemas as *const Schemas<'static> as *const Schemas<'a>) }
    }

    /// The supergraph's SDL, the text the schemas borrow
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The same text, for whatever else reads it without a copy
    pub fn shared_text(&self) -> &Arc<str> {
        &self.text
    }
}

#[cfg(test)]
mod tests {
    use super::{SchemaOptions, Schemas};

    /// A storage poll can read an empty or cut-off file: that's an error, the old supergraph stays
    #[test]
    fn a_supergraph_without_a_query_type_is_turned_down() {
        for text in ["", "type NewType { id: ID! }"] {
            assert!(Schemas::new(text, SchemaOptions::default()).is_err());
        }
    }
}
