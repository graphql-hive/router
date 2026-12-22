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
pub(crate) use template::{TemplateExt, TemplateMode};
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

    /// Returns a mapping that skips unneeded output fields where safe. An empty set
    /// requests the whole value. The result may still contain extra fields, including
    /// `__typename`, so callers must still project it onto the requested fields.
    fn prune(&self, fields: &FieldSet) -> Self;
}
