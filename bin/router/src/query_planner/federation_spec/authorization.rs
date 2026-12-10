use std::collections::BTreeMap;

use super::directives::FederationDirective;
use crate::query_planner::ast::value::Value as AstValue;
use crate::sdl::{unquote, Dir, Value};

/// A schema value as the AST holds it. Auth directives keep their arguments this way, so the
/// code that validates them reads one shape.
fn ast_value(value: &Value<'_>) -> AstValue {
    match value {
        Value::Var(name) => AstValue::Variable(name.to_string()),
        Value::Int(value) => AstValue::Int(*value),
        Value::Float(value) => AstValue::Float(*value),
        Value::Str(raw) => AstValue::String(unquote(raw).into_owned()),
        Value::Bool(value) => AstValue::Boolean(*value),
        Value::Null => AstValue::Null,
        Value::Enum(name) => AstValue::Enum(name.to_string()),
        Value::List(items) => AstValue::List(items.iter().map(ast_value).collect()),
        Value::Object(fields) => AstValue::Object(
            fields
                .iter()
                .map(|(name, value)| (name.to_string(), ast_value(value)))
                .collect::<BTreeMap<_, _>>(),
        ),
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct AuthenticatedDirective {}

impl AuthenticatedDirective {
    pub const NAME: &str = "authenticated";
}

impl FederationDirective<'_> for AuthenticatedDirective {
    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(_directive: &Dir<'_>) -> Self {
        Self {}
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RequiresScopesDirective {
    pub scopes: AstValue,
}

impl RequiresScopesDirective {
    pub const NAME: &str = "requiresScopes";
}

impl FederationDirective<'_> for RequiresScopesDirective {
    fn directive_name() -> &'static str {
        Self::NAME
    }

    // only reads: the auth code validates the value and reports errors
    fn parse(directive: &Dir<'_>) -> Self {
        Self {
            scopes: directive.arg("scopes").map_or(AstValue::Null, ast_value),
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PolicyDirective {
    pub policies: AstValue,
}

impl PolicyDirective {
    pub const NAME: &str = "policy";
}

impl FederationDirective<'_> for PolicyDirective {
    fn directive_name() -> &'static str {
        Self::NAME
    }

    // only reads, like `@requiresScopes`
    fn parse(directive: &Dir<'_>) -> Self {
        Self {
            policies: directive.arg("policies").map_or(AstValue::Null, ast_value),
        }
    }
}
