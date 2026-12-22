use std::borrow::Cow;

use super::directives::FederationDirective;
use super::string_arg;
use crate::sdl::Directive;

#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct JoinGraphDirective<'s> {
    pub name: Cow<'s, str>,
    pub url: Cow<'s, str>,
}

impl JoinGraphDirective<'_> {
    pub const NAME: &str = "join__graph";
}

impl<'s> FederationDirective<'s> for JoinGraphDirective<'s> {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        self.name.cmp(&other.name)
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'s>) -> Self {
        let string = |arg| directive.arg(arg).and_then(string_arg).unwrap_or_default();
        Self {
            name: string("name"),
            url: string("url"),
        }
    }
}
