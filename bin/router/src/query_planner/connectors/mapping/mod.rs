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
pub use parser::ParseError;
pub use shape::{OutputShape, VariablePath};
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coalesce {
    Null,
    Missing,
}

macro_rules! methods {
    ($($variant:ident: $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Method { $($variant),+ }

        impl Method {
            fn parse(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$variant),)+
                    _ => None,
                }
            }

            fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

methods! {
    As: "as", Echo: "echo", Map: "map", Match: "match",
    First: "first", Last: "last", Slice: "slice", Size: "size", Entries: "entries",
    Get: "get", JoinNotNull: "joinNotNull", Filter: "filter", Find: "find",
    Eq: "eq", Ne: "ne", Gt: "gt", Gte: "gte", Lt: "lt", Lte: "lte",
    Not: "not", And: "and", Or: "or", In: "in", Contains: "contains",
    Add: "add", Sub: "sub", Mul: "mul", Div: "div", Mod: "mod",
    ToString: "toString", ParseInt: "parseInt", JsonParse: "jsonParse",
    JsonStringify: "jsonStringify", KeysToCamelCase: "keysToCamelCase",
    KeysToCamelCaseDeep: "keysToCamelCaseDeep", Split: "split", Trim: "trim",
    TrimStart: "trimStart", TrimEnd: "trimEnd", WithError: "withError",
    WithWarning: "withWarning",
}
