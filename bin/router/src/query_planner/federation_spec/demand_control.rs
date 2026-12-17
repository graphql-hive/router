use std::sync::Arc;

use sonic_rs::{JsonContainerTrait, JsonValueTrait};

use crate::query_planner::federation_spec::{
    directives::FederationDirective, string_arg, FederationRules,
};
use crate::sdl::{Directive, InputValue, Kind, TypeDef, Value};

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CostDirective {
    pub weight: u64,
}

impl CostDirective {
    pub const NAME: &str = "cost";
}

impl FederationDirective<'_> for CostDirective {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        self.weight.cmp(&other.weight)
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'_>) -> Self {
        if let Some(Value::Int(weight)) = directive.arg("weight") {
            return Self {
                weight: u64::try_from(*weight)
                    .expect("'cost' directive 'weight' argument must be a non-negative integer"),
            };
        }

        panic!(
            "'cost' directive is missing required 'weight' argument that must be a non-negative integer"
        );
    }
}

type FieldCoordinateSteps = Vec<String>;

/// One of `slicingArguments`: the argument's name, then for a nested one (`page.first`) the
/// input fields to go through
#[derive(Debug, Clone, Default, Eq, PartialEq, Ord, PartialOrd)]
pub struct SlicingPath {
    pub steps: Vec<String>,
    /// For each step, the list size when the request leaves it out: what its default in the
    /// schema gives. Worked out once, so a request never reads a default.
    pub when_missing: Vec<Option<u64>>,
    /// Whether the last step is a list, its size is how many items it has
    pub is_list: bool,
}

/// What a value written in a document comes to as a list size
pub(crate) enum LiteralSize<'v> {
    /// `None` when it's no size, like `null`
    Known(Option<u64>),
    /// Up to a variable, whose value is read from this step on
    Variable(&'v str, usize),
}

impl SlicingPath {
    /// Fills in what the schema says about the path, an argument in `arguments`
    pub(crate) fn resolve<'d, 's: 'd>(
        &mut self,
        arguments: &'d [InputValue<'s>],
        type_named: &dyn Fn(&str) -> Option<&'d TypeDef<'s>>,
    ) {
        let mut inputs = arguments;
        let mut defaults = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            let input = inputs.iter().find(|input| input.name == step);
            defaults.push(input.and_then(|input| input.default.as_ref()));
            self.is_list = input.is_some_and(|input| input.ty.unwrap_non_null().is_list());
            inputs = input
                .and_then(|input| type_named(input.ty.inner()))
                .filter(|ty| ty.kind == Kind::InputObject)
                .map_or(&[], |ty| &ty.inputs);
        }
        self.when_missing = vec![None; self.steps.len()];
        // the last step first: a default can leave out the steps after its own
        for (step, default) in defaults.into_iter().enumerate().rev() {
            self.when_missing[step] =
                default.and_then(|default| match self.literal_size(default, step + 1) {
                    LiteralSize::Known(size) => size,
                    LiteralSize::Variable(..) => None,
                });
        }
    }

    /// The size when the request leaves out what `step` names
    pub(crate) fn missing(&self, step: usize) -> Option<u64> {
        self.when_missing.get(step).copied().flatten()
    }

    /// The size `value` gives, where `value` is what the first `step` steps lead to
    pub(crate) fn literal_size<'v>(&self, value: &'v Value<'_>, step: usize) -> LiteralSize<'v> {
        LiteralSize::Known(match (value, self.steps.get(step)) {
            (Value::Var(name), _) => return LiteralSize::Variable(name, step),
            (Value::Object(fields), Some(name)) => {
                match fields.iter().find(|(field, _)| field == name) {
                    Some((_, nested)) => return self.literal_size(nested, step + 1),
                    None => self.missing(step),
                }
            }
            (_, Some(_)) | (Value::Null, None) => None,
            (Value::List(items), None) => Some(items.len() as u64),
            // one item where a list is expected is a list of one
            (_, None) if self.is_list => Some(1),
            (Value::Int(size), None) => Some((*size).max(0) as u64),
            _ => None,
        })
    }

    /// `literal_size` of a variable's value
    pub(crate) fn json_size(&self, value: &sonic_rs::Value, step: usize) -> Option<u64> {
        if let Some(name) = self.steps.get(step) {
            return match value.as_object()?.get(name) {
                Some(nested) => self.json_size(nested, step + 1),
                None => self.missing(step),
            };
        }
        if value.is_null() {
            return None;
        }
        if let Some(items) = value.as_array() {
            return Some(items.len() as u64);
        }
        if self.is_list {
            return Some(1);
        }
        value
            .as_u64()
            .or_else(|| value.as_i64().map(|size| size.max(0) as u64))
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ListSizeDirective {
    pub assumed_size: Option<usize>,
    /// `slicingArguments` is a list of lists of field names used to slice the list.
    /// To access nested fields, use dot notation (e.g. `
    /// ["inputFieldName.subInputField", "otherField"]` will be parsed into `[["inputFieldName", "subInputField"], ["otherField"]]`).
    pub slicing_arguments: Option<Vec<Arc<SlicingPath>>>,
    /// `sizedFields` is a list of field coordinate steps used to access nested fields.
    pub sized_fields: Option<Vec<FieldCoordinateSteps>>,
    pub require_one_slicing_argument: bool,
}

impl ListSizeDirective {
    pub const NAME: &str = "listSize";
}

impl FederationDirective<'_> for ListSizeDirective {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        // Compare all arguments nestedly
        self.assumed_size
            .cmp(&other.assumed_size)
            .then(self.slicing_arguments.cmp(&other.slicing_arguments))
            .then(self.sized_fields.cmp(&other.sized_fields))
            .then(
                self.require_one_slicing_argument
                    .cmp(&other.require_one_slicing_argument),
            )
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'_>) -> Self {
        let mut assumed_size = None;
        let mut slicing_arguments = None;
        let mut sized_fields = None;
        let mut require_one_slicing_argument = true;

        for (arg_name, arg_value) in &directive.args {
            match (*arg_name, arg_value) {
                ("assumedSize", Value::Int(value)) => {
                    assumed_size = Some(usize::try_from(*value).expect(
                        "'listSize' directive 'assumedSize' argument must be a non-negative integer",
                    ));
                }
                ("slicingArguments", Value::List(items)) => {
                    let parsed: Vec<Arc<SlicingPath>> = items
                        .iter()
                        .filter_map(string_arg)
                        .map(|path| {
                            Arc::new(SlicingPath {
                                steps: path.split('.').map(str::to_string).collect(),
                                ..Default::default()
                            })
                        })
                        .collect();
                    if !parsed.is_empty() {
                        slicing_arguments = Some(parsed);
                    }
                }
                ("sizedFields", Value::List(items)) => {
                    let parsed: Vec<FieldCoordinateSteps> = items
                        .iter()
                        .filter_map(string_arg)
                        .map(|selection| {
                            FederationRules::parse_list_size_sized_fields(&selection)
                                .expect("failed to parse sizedFields")
                        })
                        .collect();
                    if !parsed.is_empty() {
                        sized_fields = Some(parsed);
                    }
                }
                ("requireOneSlicingArgument", Value::Bool(value)) => {
                    require_one_slicing_argument = *value;
                }
                _ => {}
            }
        }

        Self {
            assumed_size,
            slicing_arguments,
            sized_fields,
            require_one_slicing_argument,
        }
    }
}
