//! The JSONSelection language used by connector declarations.

mod eval;
mod methods;
mod parser;
mod prune;
mod shape;
mod template;
#[cfg(test)]
mod tests;

use serde_json::Value;

pub use super::expand::FieldSet;
use super::ConnectVersion;
pub use eval::Variables;
pub use methods::scalar_string;
pub use parser::ParseError;
pub(crate) use parser::MAX_DEPTH;
pub use shape::{OutputShape, VariablePath};
pub use template::{
    has_dot_segments, validate_http_origin, RenderError, StringTemplate, TemplateMode, UrlKind,
    URL_COMPONENT,
};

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
    Encode,
    Decode,
    KeysToCamelCase,
    KeysToCamelCaseDeep,
    Split,
    Trim,
    TrimStart,
    TrimEnd,
    WithError,
    WithWarning,
}
