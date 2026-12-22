use super::directives::FederationDirective;
use super::name_arg;
use crate::sdl::Directive;

#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct JoinUnionMemberDirective<'s> {
    pub graph: &'s str,
    pub member: &'s str,
}

impl JoinUnionMemberDirective<'_> {
    pub const NAME: &str = "join__unionMember";
}

impl<'s> FederationDirective<'s> for JoinUnionMemberDirective<'s> {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        self.graph.cmp(other.graph)
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'s>) -> Self {
        let name = |arg| directive.arg(arg).and_then(name_arg).unwrap_or_default();
        Self {
            graph: name("graph"),
            member: name("member"),
        }
    }
}
