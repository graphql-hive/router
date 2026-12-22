//! SDL into a [`Document`], same acceptance as graphql-tools for what supergraphs use

use super::*;
use crate::doc::{ValueReader, MAX_DEPTH};
use crate::lex::{Lex, Tk};

pub fn parse(src: &str) -> Result<Document<'_>, String> {
    let mut p = Parser {
        lexer: Lex::new(src),
        values: ValueReader::new(MAX_DEPTH),
    };
    let mut defs = Vec::new();
    while p.lexer.tk != Tk::Eof {
        defs.push(p.def()?);
    }
    // pushed in text order, so sorted by address already
    let base = src.as_ptr() as usize;
    let decoded = p.values.decoded.into_iter();
    Ok(Document {
        defs,
        decoded: decoded
            .map(|(at, text)| (base + at as usize, text))
            .collect(),
    })
}

struct Parser<'a> {
    lexer: Lex<'a>,
    values: ValueReader,
}

impl<'a> Parser<'a> {
    fn eat(&mut self, c: u8) -> bool {
        if self.lexer.tk != Tk::Punct(c) {
            return false;
        }
        self.lexer.bump();
        true
    }

    fn eat_name(&mut self, name: &str) -> bool {
        if !self.lexer.is(name) {
            return false;
        }
        self.lexer.bump();
        true
    }

    fn description(&mut self) -> Result<Option<&'a str>, String> {
        if self.lexer.tk != Tk::Str {
            return Ok(None);
        }
        Ok(Some(self.values.description(&mut self.lexer)?))
    }

    fn def(&mut self) -> Result<Def<'a>, String> {
        let description = self.description()?;
        let extend = self.eat_name("extend");
        if self.lexer.tk != Tk::Name {
            return Err(self.lexer.err("expected a definition"));
        }
        let word = self.lexer.text();
        self.lexer.bump();
        let kind = match word {
            "schema" => return self.schema(description, extend).map(Def::Schema),
            "directive" => return self.directive(description).map(Def::Directive),
            "scalar" => Kind::Scalar,
            "type" => Kind::Object,
            "interface" => Kind::Interface,
            "union" => Kind::Union,
            "enum" => Kind::Enum,
            "input" => Kind::InputObject,
            _ => return Err(self.lexer.err(&format!("unexpected \"{word}\""))),
        };
        let mut t = TypeDef {
            description,
            extend,
            kind,
            name: self.lexer.name()?,
            interfaces: Vec::new(),
            dirs: Vec::new(),
            fields: Vec::new(),
            members: Vec::new(),
            values: Vec::new(),
            inputs: Vec::new(),
        };
        if matches!(kind, Kind::Object | Kind::Interface) && self.eat_name("implements") {
            self.eat(b'&');
            t.interfaces.push(self.lexer.name()?);
            while self.eat(b'&') {
                t.interfaces.push(self.lexer.name()?);
            }
        }
        t.dirs = self.dirs()?;
        match kind {
            Kind::Object | Kind::Interface if self.eat(b'{') => {
                while !self.eat(b'}') {
                    t.fields.push(self.field()?);
                }
            }
            Kind::Union if self.eat(b'=') => {
                self.eat(b'|');
                t.members.push(self.lexer.name()?);
                while self.eat(b'|') {
                    t.members.push(self.lexer.name()?);
                }
            }
            Kind::Enum if self.eat(b'{') => {
                while !self.eat(b'}') {
                    let description = self.description()?;
                    let name = self.lexer.name()?;
                    let dirs = self.dirs()?;
                    t.values.push(EnumValue {
                        description,
                        name,
                        dirs,
                    });
                }
            }
            Kind::InputObject if self.eat(b'{') => {
                while !self.eat(b'}') {
                    t.inputs.push(self.input_value()?);
                }
            }
            _ => {}
        }
        Ok(Def::Type(t))
    }

    fn schema(
        &mut self,
        description: Option<&'a str>,
        extend: bool,
    ) -> Result<SchemaDef<'a>, String> {
        let dirs = self.dirs()?;
        let mut ops = Vec::new();
        if self.eat(b'{') {
            while !self.eat(b'}') {
                let op = self.lexer.name()?;
                self.lexer.expect(b':')?;
                ops.push((op, self.lexer.name()?));
            }
        }
        Ok(SchemaDef {
            description,
            extend,
            dirs,
            ops,
        })
    }

    fn directive(&mut self, description: Option<&'a str>) -> Result<DirectiveDef<'a>, String> {
        self.lexer.expect(b'@')?;
        let name = self.lexer.name()?;
        let args = self.args()?;
        let repeatable = self.eat_name("repeatable");
        if !self.eat_name("on") {
            return Err(self.lexer.err("expected \"on\""));
        }
        self.eat(b'|');
        let mut locations = vec![self.lexer.name()?];
        while self.eat(b'|') {
            locations.push(self.lexer.name()?);
        }
        Ok(DirectiveDef {
            description,
            name,
            args,
            repeatable,
            locations,
        })
    }

    fn field(&mut self) -> Result<Field<'a>, String> {
        let description = self.description()?;
        let name = self.lexer.name()?;
        let args = self.args()?;
        self.lexer.expect(b':')?;
        let ty = self.values.ty(&mut self.lexer)?;
        let dirs = self.dirs()?;
        Ok(Field {
            description,
            name,
            args,
            ty,
            dirs,
        })
    }

    fn args(&mut self) -> Result<Vec<InputValue<'a>>, String> {
        let mut args = Vec::new();
        if !self.eat(b'(') {
            return Ok(args);
        }
        while !self.eat(b')') {
            args.push(self.input_value()?);
        }
        Ok(args)
    }

    fn input_value(&mut self) -> Result<InputValue<'a>, String> {
        let description = self.description()?;
        let name = self.lexer.name()?;
        self.lexer.expect(b':')?;
        let ty = self.values.ty(&mut self.lexer)?;
        let default = if self.eat(b'=') {
            Some(self.values.value(&mut self.lexer, true)?)
        } else {
            None
        };
        let dirs = self.dirs()?;
        Ok(InputValue {
            description,
            name,
            ty,
            default,
            dirs,
        })
    }

    fn dirs(&mut self) -> Result<Vec<Directive<'a>>, String> {
        let mut dirs = Vec::new();
        while self.eat(b'@') {
            let name = self.lexer.name()?;
            let mut args = Vec::new();
            if self.eat(b'(') {
                while !self.eat(b')') {
                    let arg = self.lexer.name()?;
                    self.lexer.expect(b':')?;
                    args.push((arg, self.values.value(&mut self.lexer, true)?));
                }
            }
            dirs.push(Directive { name, args });
        }
        Ok(dirs)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unterminated_block_string_is_an_error() {
        assert!(super::parse("type Query{x(a:String=\"\"\"").is_err());
        assert!(super::parse("type Query @a(b: \"\"\"ab").is_err());
    }

    /// Brackets nest at most 50 deep, in default values and types alike, so a deep one is an
    /// error and not a stack overflow
    #[test]
    fn deep_nesting_is_an_error() {
        let deep = |depth: usize| {
            format!(
                "type Query {{ f(a: {}Int{} = {}1{}): Int }}",
                "[".repeat(depth),
                "]".repeat(depth),
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        assert!(super::parse(&deep(40)).is_ok());
        assert!(super::parse(&deep(100_000)).is_err());
        let value = format!(
            "type Query {{ f(a: Int = {}1{}): Int }}",
            "{a: ".repeat(100_000),
            "}".repeat(100_000)
        );
        assert!(super::parse(&value).is_err());
        let ty = format!(
            "type Query {{ f: {}Int{} }}",
            "[".repeat(100_000),
            "]".repeat(100_000)
        );
        assert!(super::parse(&ty).is_err());
    }
}
