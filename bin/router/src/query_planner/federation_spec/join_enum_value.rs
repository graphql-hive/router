use graphql_tools::parser::schema::{Directive, Value};

use super::directives::FederationDirective;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct JoinEnumValueDirective {
    pub graph: String,
}

impl JoinEnumValueDirective {
    pub const NAME: &str = "join__enumValue";
}

impl FederationDirective for JoinEnumValueDirective {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        self.graph.cmp(&other.graph)
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'_, String>) -> Self
    where
        Self: Sized,
    {
        let mut result = Self::default();

        for (arg_name, arg_value) in &directive.arguments {
            if arg_name.eq("graph") {
                match arg_value {
                    Value::String(value) => result.graph = value.clone(),
                    Value::Enum(value) => result.graph = value.clone(),
                    _ => {}
                }
            }
        }

        result
    }
}
