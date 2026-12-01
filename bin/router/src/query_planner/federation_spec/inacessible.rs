use graphql_tools::parser::schema::Directive;

use super::directives::FederationDirective;

#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct InaccessibleDirective;

impl InaccessibleDirective {
    pub const NAME: &str = "inaccessible";
}

impl FederationDirective for InaccessibleDirective {
    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(_: &Directive<'_, String>) -> Self {
        Self
    }
}
