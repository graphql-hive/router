//! SDL into a [`Document`], same acceptance as graphql-tools for what supergraphs use

use super::*;
use crate::doc::{check_string, number};
use crate::lex::{Lex, Tk};

pub fn parse(src: &str) -> Result<Document<'_>, String> {
    let mut p = P {
        lx: Lex::new(src),
        decoded: Vec::new(),
    };
    let mut defs = Vec::new();
    while p.lx.tk != Tk::Eof {
        defs.push(p.def()?);
    }
    // pushed in text order, so sorted by address already
    Ok(Document {
        defs,
        decoded: p.decoded,
    })
}

struct P<'a> {
    lx: Lex<'a>,
    decoded: Vec<(usize, Box<str>)>,
}

impl<'a> P<'a> {
    fn raw(&self) -> &'a str {
        &self.lx.src[self.lx.start..self.lx.end]
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.lx.tk != Tk::P(c) {
            return false;
        }
        self.lx.bump();
        true
    }

    fn eat_name(&mut self, name: &str) -> bool {
        if !self.lx.is(name) {
            return false;
        }
        self.lx.bump();
        true
    }

    fn desc(&mut self) -> Result<Option<&'a str>, String> {
        if self.lx.tk != Tk::Str {
            return Ok(None);
        }
        Ok(Some(self.string()?))
    }

    fn string(&mut self) -> Result<&'a str, String> {
        let raw = self.raw();
        if !raw.starts_with("\"\"\"") {
            check_string(raw).map_err(|e| self.lx.err(&e))?;
        } else if raw.len() < 6 || !raw.ends_with("\"\"\"") {
            return Err(self.lx.err("unterminated block string"));
        }
        self.lx.bump();
        Ok(raw)
    }

    fn def(&mut self) -> Result<Def<'a>, String> {
        let desc = self.desc()?;
        let extend = self.eat_name("extend");
        if self.lx.tk != Tk::Name {
            return Err(self.lx.err("expected a definition"));
        }
        let word = self.lx.text();
        self.lx.bump();
        let kind = match word {
            "schema" => return self.schema(desc, extend).map(Def::Schema),
            "directive" => return self.directive(desc).map(Def::Directive),
            "scalar" => Kind::Scalar,
            "type" => Kind::Object,
            "interface" => Kind::Interface,
            "union" => Kind::Union,
            "enum" => Kind::Enum,
            "input" => Kind::InputObject,
            _ => return Err(self.lx.err(&format!("unexpected \"{word}\""))),
        };
        let mut t = TypeDef {
            desc,
            extend,
            kind,
            name: self.lx.name()?,
            interfaces: Vec::new(),
            dirs: Vec::new(),
            fields: Vec::new(),
            members: Vec::new(),
            values: Vec::new(),
            inputs: Vec::new(),
        };
        if matches!(kind, Kind::Object | Kind::Interface) && self.eat_name("implements") {
            self.eat(b'&');
            t.interfaces.push(self.lx.name()?);
            while self.eat(b'&') {
                t.interfaces.push(self.lx.name()?);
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
                t.members.push(self.lx.name()?);
                while self.eat(b'|') {
                    t.members.push(self.lx.name()?);
                }
            }
            Kind::Enum if self.eat(b'{') => {
                while !self.eat(b'}') {
                    let desc = self.desc()?;
                    let name = self.lx.name()?;
                    let dirs = self.dirs()?;
                    t.values.push(EnumValue { desc, name, dirs });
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

    fn schema(&mut self, desc: Option<&'a str>, extend: bool) -> Result<SchemaDef<'a>, String> {
        let dirs = self.dirs()?;
        let mut ops = Vec::new();
        if self.eat(b'{') {
            while !self.eat(b'}') {
                let op = self.lx.name()?;
                self.lx.expect(b':')?;
                ops.push((op, self.lx.name()?));
            }
        }
        Ok(SchemaDef {
            desc,
            extend,
            dirs,
            ops,
        })
    }

    fn directive(&mut self, desc: Option<&'a str>) -> Result<DirectiveDef<'a>, String> {
        self.lx.expect(b'@')?;
        let name = self.lx.name()?;
        let args = self.args()?;
        let repeatable = self.eat_name("repeatable");
        if !self.eat_name("on") {
            return Err(self.lx.err("expected \"on\""));
        }
        self.eat(b'|');
        let mut locations = vec![self.lx.name()?];
        while self.eat(b'|') {
            locations.push(self.lx.name()?);
        }
        Ok(DirectiveDef {
            desc,
            name,
            args,
            repeatable,
            locations,
        })
    }

    fn field(&mut self) -> Result<Field<'a>, String> {
        let desc = self.desc()?;
        let name = self.lx.name()?;
        let args = self.args()?;
        self.lx.expect(b':')?;
        let ty = self.ty()?;
        let dirs = self.dirs()?;
        Ok(Field {
            desc,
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
        let desc = self.desc()?;
        let name = self.lx.name()?;
        self.lx.expect(b':')?;
        let ty = self.ty()?;
        let default = if self.eat(b'=') {
            Some(self.value()?)
        } else {
            None
        };
        let dirs = self.dirs()?;
        Ok(InputValue {
            desc,
            name,
            ty,
            default,
            dirs,
        })
    }

    fn ty(&mut self) -> Result<Ty<'a>, String> {
        let t = if self.eat(b'[') {
            let t = self.ty()?;
            self.lx.expect(b']')?;
            Ty::List(Box::new(t))
        } else {
            Ty::Named(self.lx.name()?)
        };
        if !self.eat(b'!') {
            return Ok(t);
        }
        Ok(Ty::NonNull(Box::new(t)))
    }

    fn dirs(&mut self) -> Result<Vec<Dir<'a>>, String> {
        let mut dirs = Vec::new();
        while self.eat(b'@') {
            let name = self.lx.name()?;
            let mut args = Vec::new();
            if self.eat(b'(') {
                while !self.eat(b')') {
                    let arg = self.lx.name()?;
                    self.lx.expect(b':')?;
                    args.push((arg, self.value()?));
                }
            }
            dirs.push(Dir { name, args });
        }
        Ok(dirs)
    }

    fn value(&mut self) -> Result<Value<'a>, String> {
        match self.lx.tk {
            Tk::Name => {
                let v = match self.lx.text() {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    "null" => Value::Null,
                    t => Value::Enum(t),
                };
                self.lx.bump();
                Ok(v)
            }
            Tk::Num => {
                let v = number(self.lx.text()).ok_or_else(|| self.lx.err("bad number"))?;
                self.lx.bump();
                Ok(v)
            }
            Tk::Str => {
                let raw = self.string()?;
                if let std::borrow::Cow::Owned(text) = super::unquote(raw) {
                    self.decoded.push((raw.as_ptr() as usize, text.into()));
                }
                Ok(Value::Str(raw))
            }
            Tk::P(b'[') => {
                self.lx.bump();
                let mut items = Vec::new();
                while !self.eat(b']') {
                    if self.lx.tk == Tk::Eof {
                        return Err(self.lx.err("expected ']'"));
                    }
                    items.push(self.value()?);
                }
                Ok(Value::List(items))
            }
            Tk::P(b'{') => {
                self.lx.bump();
                let mut fields = Vec::new();
                while !self.eat(b'}') {
                    let name = self.lx.name()?;
                    self.lx.expect(b':')?;
                    fields.push((name, self.value()?));
                }
                Ok(Value::Object(fields))
            }
            _ => Err(self.lx.err("expected a value")),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unterminated_block_string_is_an_error() {
        assert!(super::parse("type Query{x(a:String=\"\"\"").is_err());
        assert!(super::parse("type Query @a(b: \"\"\"ab").is_err());
    }
}
