use super::directives::FederationDirective;
use super::name_arg;
use crate::sdl::Directive;

#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct JoinImplementsDirective<'s> {
    pub graph_id: &'s str,
    pub interface: &'s str,
}

impl JoinImplementsDirective<'_> {
    pub const NAME: &str = "join__implements";
}

impl<'s> FederationDirective<'s> for JoinImplementsDirective<'s> {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        self.graph_id.cmp(other.graph_id)
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'s>) -> Self {
        let name = |arg| directive.arg(arg).and_then(name_arg).unwrap_or_default();
        Self {
            graph_id: name("graph"),
            interface: name("interface"),
        }
    }
}
