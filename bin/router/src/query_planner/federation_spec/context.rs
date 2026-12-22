use std::borrow::Cow;

use super::directives::FederationDirective;
use super::string_arg;
use crate::sdl::Directive;

#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ContextDirective<'s> {
    pub name: Cow<'s, str>,
}

impl ContextDirective<'_> {
    pub const NAME: &str = "context";
    pub const FROM_CONTEXT_NAME: &str = "context__fromContext";
}

impl<'s> FederationDirective<'s> for ContextDirective<'s> {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        self.name.cmp(&other.name)
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'s>) -> Self {
        Self {
            name: directive
                .arg("name")
                .and_then(string_arg)
                .unwrap_or_default(),
        }
    }
}
