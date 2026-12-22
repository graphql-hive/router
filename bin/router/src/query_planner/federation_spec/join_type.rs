use std::borrow::Cow;

use super::directives::FederationDirective;
use super::{name_arg, string_arg};
use crate::sdl::{Directive, Value};

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct JoinTypeDirective<'s> {
    pub graph_id: &'s str,
    pub key: Option<Cow<'s, str>>,
    pub extension: bool,
    pub resolvable: bool,
    pub is_interface_object: bool,
}

impl JoinTypeDirective<'_> {
    pub const NAME: &str = "join__type";
}

impl<'s> FederationDirective<'s> for JoinTypeDirective<'s> {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        self.graph_id.cmp(other.graph_id)
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'s>) -> Self {
        let mut result = Self {
            graph_id: "",
            key: None,
            extension: false,
            resolvable: true,
            is_interface_object: false,
        };
        for (name, value) in &directive.args {
            match (*name, value) {
                ("graph", value) => result.graph_id = name_arg(value).unwrap_or_default(),
                ("key", value) => result.key = string_arg(value),
                ("extension", Value::Bool(value)) => result.extension = *value,
                ("resolvable", Value::Bool(value)) => result.resolvable = *value,
                ("isInterfaceObject", Value::Bool(value)) => result.is_interface_object = *value,
                _ => {}
            }
        }
        result
    }
}
