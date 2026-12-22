use crate::query_planner::federation_spec::{
    directives::FederationDirective, string_arg, FederationRules,
};
use crate::sdl::{Directive, Value};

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
type DotNotationFieldList = Vec<String>;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ListSizeDirective {
    pub assumed_size: Option<usize>,
    /// `slicingArguments` is a list of lists of field names used to slice the list.
    /// To access nested fields, use dot notation (e.g. `
    /// ["inputFieldName.subInputField", "otherField"]` will be parsed into `[["inputFieldName"], ["subInputField"], ["otherField"]]`).
    pub slicing_arguments: Option<Vec<DotNotationFieldList>>,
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
                    let parsed: Vec<DotNotationFieldList> = items
                        .iter()
                        .filter_map(string_arg)
                        .map(|path| path.split('.').map(str::to_string).collect())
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
