//! Schema documents (SDL), read with the planner's lexer. Everything borrows from the text it
//! was read from, see [`Schema`] for one that holds its text.

mod parse;
mod print;

pub use crate::query_planner::planner::doc::{Ty, Value};
pub use parse::parse;

#[derive(Clone, Debug, Default)]
pub struct Document<'a> {
    pub defs: Vec<Def<'a>>,
    /// String values (not descriptions) with escapes or in block quotes, decoded once, by the
    /// address their token starts at. The rest are slices of the text.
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
    pub desc: Option<&'a str>,
    pub extend: bool,
    pub dirs: Vec<Dir<'a>>,
    /// (`query` / `mutation` / `subscription`, type name)
    pub ops: Vec<(&'a str, &'a str)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypeDef<'a> {
    pub desc: Option<&'a str>,
    pub extend: bool,
    pub kind: Kind,
    pub name: &'a str,
    pub interfaces: Vec<&'a str>,
    pub dirs: Vec<Dir<'a>>,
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
    pub desc: Option<&'a str>,
    pub name: &'a str,
    pub args: Vec<InputValue<'a>>,
    pub ty: Ty<'a>,
    pub dirs: Vec<Dir<'a>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputValue<'a> {
    pub desc: Option<&'a str>,
    pub name: &'a str,
    pub ty: Ty<'a>,
    pub default: Option<Value<'a>>,
    pub dirs: Vec<Dir<'a>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EnumValue<'a> {
    pub desc: Option<&'a str>,
    pub name: &'a str,
    pub dirs: Vec<Dir<'a>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dir<'a> {
    pub name: &'a str,
    pub args: Vec<(&'a str, Value<'a>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DirectiveDef<'a> {
    pub desc: Option<&'a str>,
    pub name: &'a str,
    pub args: Vec<InputValue<'a>>,
    pub repeatable: bool,
    pub locations: Vec<&'a str>,
}

impl<'a> Dir<'a> {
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
            // a token from another document: never the case for values read off this one
            std::borrow::Cow::Owned(_) => "",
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
    crate::pipeline::validation::fast::fmt::unquote(raw)
}

#[cfg(test)]
mod tests {
    use graphql_tools::parser::parse_schema;

    /// Every schema in the repo's fixtures reads the same as graphql-tools reads it, and our
    /// printed text reads back to the same document
    #[test]
    fn same_as_graphql_tools() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let mut files = Vec::new();
        for dir in [
            "bin/router/fixture",
            "e2e",
            "lib/graphql-tools/src/parser/tests/schemas",
        ] {
            collect(&std::path::Path::new(root).join(dir), &mut files);
        }
        let mut checked = 0;
        for path in files {
            let text = std::fs::read_to_string(&path).unwrap();
            let Ok(theirs) = parse_schema::<String>(&text) else {
                continue;
            };
            let ours = super::parse(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let printed = ours.to_string();
            assert_eq!(
                parse_schema::<String>(&printed).unwrap().to_string(),
                theirs.to_string(),
                "{}",
                path.display()
            );
            assert_eq!(super::parse(&printed).unwrap(), ours, "{}", path.display());
            checked += 1;
        }
        assert!(checked > 150, "only {checked} schemas");
    }

    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect(&p, out);
            // the multi-MB bench supergraphs take too long in a debug build
            } else if p.extension().is_some_and(|x| x == "graphql")
                && e.metadata().is_ok_and(|m| m.len() < 1_000_000)
            {
                out.push(p);
            }
        }
    }
}
