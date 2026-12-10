//! What the router reads from one supergraph's SDL: the consumer schema, its metadata, the
//! planner's and the validator's schemas. They all borrow the SDL text.

use std::sync::Arc;

use graphql_tools::static_graphql::schema::Document;

use crate::executor::introspection::schema::{SchemaMetadata, SchemaWithMetadata};
use crate::pipeline::validation::fast::Schema as ValidationSchema;
use crate::query_planner::consumer_schema::ConsumerSchema;
use crate::query_planner::fast::FastSchema;
use crate::query_planner::state::entity_keys::EntityKeys;

#[derive(Default)]
pub struct SchemaOptions {
    /// adds `@defer` to the consumer schema
    pub defer: bool,
    /// see `query_planner.experimental_abstract_type_folding`
    pub abstract_type_folding: bool,
    /// the supergraph's keys, for [`SchemaMetadata::entity_keys`]
    pub entity_keys: Arc<EntityKeys>,
}

pub struct Schemas<'s> {
    pub consumer_schema: ConsumerSchema<'s>,
    pub metadata: SchemaMetadata<'s>,
    pub fast_planner: FastSchema<'s>,
    pub fast_validation: ValidationSchema<'s>,
}

impl<'s> Schemas<'s> {
    /// `text` is the supergraph's SDL, `supergraph` the same schema as graphql-tools reads it
    pub fn new(
        supergraph: &Document,
        text: &'s str,
        options: SchemaOptions,
    ) -> Result<Self, String> {
        let consumer_schema = ConsumerSchema::new_from_supergraph(supergraph, text, options.defer);
        let metadata = SchemaMetadata {
            entity_keys: options.entity_keys,
            ..consumer_schema.schema_metadata()
        };
        let fast_planner =
            FastSchema::new(text)?.with_abstract_type_folding(options.abstract_type_folding);
        let fast_validation = ValidationSchema::new(consumer_schema.sdl());
        Ok(Schemas {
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
    pub fn new(supergraph: &Document, options: SchemaOptions) -> Result<Self, String> {
        let text: Arc<str> = supergraph.to_string().into();
        // SAFETY: the only `'static` here is a lie told to the field. The text's heap bytes
        // never move and outlive `schemas` (field order), and `get` hands `schemas` out tied
        // to `&self`, never as `'static`
        let src: &'static str = unsafe { &*(text.as_ref() as *const str) };
        let schemas = Schemas::new(supergraph, src, options)?;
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
}
