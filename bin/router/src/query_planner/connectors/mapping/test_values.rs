//! Lets tests write mapping inputs and expected outputs as `serde_json` values.

use serde_json::Value as TestValue;

use super::{to_document, At, Selection, SelectionExt, Variables};

/// Leaks the document, so that tests don't have to keep it.
pub(crate) fn input(value: &TestValue) -> At<'static, 'static> {
    At::Doc(Box::leak(Box::new(to_document(value))))
}

/// Goes through JSON text, so this also covers how the value is written.
pub(crate) fn to_test_value(value: &impl serde::Serialize) -> TestValue {
    serde_json::from_str(&sonic_rs::to_string(value).unwrap()).unwrap()
}

pub(crate) fn variables<const N: usize>(
    values: [(&'static str, TestValue); N],
) -> Variables<'static, 'static> {
    let mut variables = Variables::new(Box::leak(Box::default()));
    for (name, value) in values {
        variables.insert(name, input(&value));
    }
    variables
}

pub(crate) trait ApplyToTestValue {
    /// Evaluates a mapping on a `serde_json` value.
    fn apply_to(
        &self,
        value: &TestValue,
        variables: &Variables,
        problems: &mut usize,
    ) -> Result<Option<TestValue>, &'static str>;
}

impl ApplyToTestValue for Selection {
    fn apply_to(
        &self,
        value: &TestValue,
        variables: &Variables,
        problems: &mut usize,
    ) -> Result<Option<TestValue>, &'static str> {
        let value = to_document(value);
        let output = self.apply(At::Doc(&value), variables, problems)?;
        Ok(output.as_ref().map(to_test_value))
    }
}
