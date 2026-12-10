//! The JSONSelection language used by connector declarations.

mod eval;
mod methods;
mod parser;
mod shape;
mod template;
#[cfg(test)]
mod tests;

use serde_json::Value;

use super::ConnectVersion;
pub use eval::{Problem, ProblemKind, Variables};
pub(crate) use methods::scalar_string;
pub use parser::ParseError;
pub use shape::{OutputShape, VariablePath};
pub(crate) use template::{has_dot_segments, validate_http_origin, UrlKind, URL_COMPONENT};
pub use template::{RenderError, StringTemplate, TemplateMode};

/// A connector mapping parsed for its declared Connect specification version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection(Expr);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Expr {
    Literal(Value),
    Array(Vec<Expr>),
    Fields(Vec<Member>),
    Object(Vec<Member>),
    LegacyObject(Vec<Member>),
    Path(Head, Vec<Step>, Option<Vec<Member>>),
    Coalesce(Coalesce, Vec<Expr>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Member {
    name: Option<String>,
    explicit_spread: bool,
    value: Expr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Head {
    Key(String),
    Dollar,
    At,
    Variable(String),
    Expression(Box<Expr>),
    Literal(Box<Expr>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    Key(String),
    Optional,
    Method(Method, Option<Vec<Expr>>),
    UnknownMethod(String, Option<Vec<Expr>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coalesce {
    Null,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::EnumString, strum::IntoStaticStr)]
#[strum(serialize_all = "camelCase")]
enum Method {
    As,
    Echo,
    Map,
    Match,
    First,
    Last,
    Slice,
    Size,
    Entries,
    Get,
    JoinNotNull,
    Filter,
    Find,
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    Not,
    And,
    Or,
    In,
    Contains,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    ToString,
    ParseInt,
    JsonParse,
    JsonStringify,
    KeysToCamelCase,
    KeysToCamelCaseDeep,
    Split,
    Trim,
    TrimStart,
    TrimEnd,
    WithError,
    WithWarning,
}

impl Method {
    fn parse(name: &str) -> Option<Self> {
        name.parse().ok()
    }

    fn name(self) -> &'static str {
        self.into()
    }
}
