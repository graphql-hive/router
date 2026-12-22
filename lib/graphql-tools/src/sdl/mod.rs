//! Schema documents (SDL), read with the planner's lexer. Everything borrows from the text it
//! was read from, see [`Schema`] for one that holds its text.

mod parse;
mod print;

pub use crate::doc::{Ty, Value};
pub use parse::parse;

#[derive(Clone, Debug, Default)]
pub struct Document<'a> {
    pub defs: Vec<Def<'a>>,
    /// String values (not descriptions) with escapes or in block quotes, decoded once, by the
    /// address their token starts at. The rest are slices of the text. An address and not an
    /// offset, since a consumer schema puts together definitions from several texts.
    pub decoded: Vec<(usize, Box<str>)>,
}

/// Same definitions, same document: `decoded` is keyed by where the text sits in memory
impl PartialEq for Document<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.defs == other.defs
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Def<'a> {
    Schema(SchemaDef<'a>),
    Type(TypeDef<'a>),
    Directive(DirectiveDef<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Scalar,
    Object,
    Interface,
    Union,
    Enum,
    InputObject,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SchemaDef<'a> {
    /// raw string token, quotes included
    pub description: Option<&'a str>,
    pub extend: bool,
    pub dirs: Vec<Directive<'a>>,
    /// (`query` / `mutation` / `subscription`, type name)
    pub ops: Vec<(&'a str, &'a str)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypeDef<'a> {
    pub description: Option<&'a str>,
    pub extend: bool,
    pub kind: Kind,
    pub name: &'a str,
    pub interfaces: Vec<&'a str>,
    pub dirs: Vec<Directive<'a>>,
    /// objects and interfaces
    pub fields: Vec<Field<'a>>,
    /// unions
    pub members: Vec<&'a str>,
    /// enums
    pub values: Vec<EnumValue<'a>>,
    /// input objects
    pub inputs: Vec<InputValue<'a>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Field<'a> {
    pub description: Option<&'a str>,
    pub name: &'a str,
    pub args: Vec<InputValue<'a>>,
    pub ty: Ty<'a>,
    pub dirs: Vec<Directive<'a>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputValue<'a> {
    pub description: Option<&'a str>,
    pub name: &'a str,
    pub ty: Ty<'a>,
    pub default: Option<Value<'a>>,
    pub dirs: Vec<Directive<'a>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EnumValue<'a> {
    pub description: Option<&'a str>,
    pub name: &'a str,
    pub dirs: Vec<Directive<'a>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Directive<'a> {
    pub name: &'a str,
    pub args: Vec<(&'a str, Value<'a>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DirectiveDef<'a> {
    pub description: Option<&'a str>,
    pub name: &'a str,
    pub args: Vec<InputValue<'a>>,
    pub repeatable: bool,
    pub locations: Vec<&'a str>,
}

impl<'a> Directive<'a> {
    pub fn arg(&self, name: &str) -> Option<&Value<'a>> {
        self.args.iter().find(|(n, _)| *n == name).map(|(_, v)| v)
    }
}

impl<'a> Document<'a> {
    /// The text of a string value read off this document: quotes off, escapes worked out
    pub fn string<'d>(&'d self, raw: &'d str) -> &'d str {
        let at = raw.as_ptr() as usize;
        if let Ok(i) = self.decoded.binary_search_by_key(&at, |(at, _)| *at) {
            return &self.decoded[i].1;
        }
        match unquote(raw) {
            std::borrow::Cow::Borrowed(text) => text,
            std::borrow::Cow::Owned(_) => {
                debug_assert!(false, "a string value from another document: {raw}");
                ""
            }
        }
    }

    pub fn types(&self) -> impl Iterator<Item = &TypeDef<'a>> {
        self.defs.iter().filter_map(|d| match d {
            Def::Type(t) => Some(t),
            _ => None,
        })
    }

    /// The type definitions, extensions left out
    pub fn type_defs(&self) -> impl Iterator<Item = &TypeDef<'a>> {
        self.types().filter(|t| !t.extend)
    }

    /// The root type of `op` (`query`, `mutation`, `subscription`): the first schema
    /// definition naming one, else the first object type called `fallback` (`Query`, ...)
    pub fn root_type(&self, op: &str, fallback: &str) -> Option<&'a str> {
        let named = self.defs.iter().find_map(|d| match d {
            Def::Schema(s) if !s.extend => s.ops.iter().find(|(o, _)| *o == op).map(|(_, t)| *t),
            _ => None,
        });
        named.or_else(|| {
            self.type_defs()
                .find(|t| t.kind == Kind::Object && t.name == fallback)
                .map(|t| t.name)
        })
    }
}

/// The text of a string token: quotes off, escapes and block indentation worked out
pub fn unquote(raw: &str) -> std::borrow::Cow<'_, str> {
    crate::unquote(raw)
}
