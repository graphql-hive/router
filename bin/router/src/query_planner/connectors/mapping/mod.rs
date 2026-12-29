//! Evaluation of the JSONSelection mappings that composition parses. Only the router evaluates
//! them, so this lives here rather than in `hive_federation_composition::connectors`.

mod eval;
mod methods;
mod prune;
mod template;
#[cfg(test)]
pub(crate) mod test_values;
#[cfg(test)]
mod tests;
mod value;

pub(crate) use eval::Variables;
pub(crate) use hive_federation_composition::connectors::mapping::*;
// the syntax tree isn't a stable api, composition only exposes it for us here
pub(crate) use hive_federation_composition::connectors::mapping::__internal::*;
pub(crate) use methods::scalar_string;
pub(crate) use prune::FieldSetExt;
pub(crate) use template::{ChannelError, TemplateExt, TemplateMode};
pub(crate) use value::{
    keep, to_document, At, Documents, Field, Fields, Items, Json, ObjectBuilder, Val, View,
};

pub(crate) trait SelectionExt {
    /// Evaluates this selection. Missing output is `None`, distinct from JSON null. Adds the
    /// number of mapping problems hit along the way to `problems`. Exhausting the evaluation
    /// budget counts as a problem and returns an error. The output refers to the documents it
    /// comes from.
    fn apply<'a, 'v>(
        &'v self,
        input: At<'a, 'v>,
        variables: &'a Variables<'a, 'v>,
        problems: &mut usize,
    ) -> Result<Option<Json<'v>>, &'static str>;

    /// Events may omit object fields, but other mapping failures invalidate the message.
    fn apply_event<'a, 'v>(
        &'v self,
        input: At<'a, 'v>,
        variables: &'a Variables<'a, 'v>,
    ) -> Option<Json<'v>>;

    /// Returns a mapping that skips unneeded output fields where safe. An empty set
    /// requests the whole value. The result may still contain extra fields, including
    /// `__typename`, so callers must still project it onto the requested fields.
    fn prune(&self, fields: &FieldSet) -> Self;
}

/// The mapping runtime for `benches/connector_mapping_benches.rs`, which can't see crate internals.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod bench {
    use std::hint::black_box;

    use sonic_rs::Value;

    use super::{At, Documents, Selection, SelectionExt};
    use hive_federation_composition::connectors::ConnectVersion::V0_4;

    pub struct Variables(super::Variables<'static, 'static>);

    impl Variables {
        /// Leaks the values, which live as long as the benchmark anyway.
        pub fn new<const N: usize>(values: [(&'static str, Value); N]) -> Self {
            let mut variables = super::Variables::new(Box::leak(Box::default()));
            for (name, value) in values {
                variables.insert(name, At::Doc(Box::leak(Box::new(value))));
            }
            Self(variables)
        }
    }

    pub struct Mapping(Selection);

    impl Mapping {
        pub fn parse(text: &str) -> Self {
            Self(Selection::parse(text, V0_4).unwrap_or_else(|err| panic!("{text}: {err}")))
        }

        /// Evaluates the mapping and drops the output. Returns whether there was any.
        pub fn apply(
            &self,
            input: &Value,
            variables: &Variables,
            problems: &mut usize,
        ) -> Result<bool, &'static str> {
            let documents = Documents::new();
            let variables = variables.0.overlay(&documents);
            let output = self.0.apply(At::Doc(input), &variables, problems)?;
            Ok(black_box(output).is_some())
        }
    }
}
