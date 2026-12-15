use serde_json::{Number, Value};

use super::{Coalesce, ConnectVersion, Expr, Head, Member, Selection, Step};

pub(crate) const MAX_DEPTH: usize = 64;

/// A JSONSelection syntax error at a byte offset in the expression.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason} at byte {offset}")]
pub struct ParseError {
    /// The zero-based byte offset in the original input.
    pub offset: usize,
    /// The syntax problem at this offset.
    pub reason: String,
}

impl Selection {
    /// Parses a complete JSONSelection using the grammar for `version`.
    pub fn parse(source: &str, version: ConnectVersion) -> Result<Self, ParseError> {
        let mut parser = Parser::new(source, version);
        let trial = if parser.modern {
            Some(parser.expr(0))
        } else if parser.early {
            Some(parser.path(0))
        } else {
            None
        };
        let trial_error = match trial {
            Some(Ok(expr)) if expr.single_key().is_none() && parser.end("") => {
                return Ok(Self(expr));
            }
            Some(Err(error)) => Some(error),
            _ => None,
        };
        parser.offset = 0;
        let fields = parser.members("", 0).map_err(|error| {
            trial_error
                .filter(|trial| trial.offset > error.offset)
                .unwrap_or(error)
        })?;
        if let [member] = fields.as_slice() {
            if member.name.is_none() && !member.explicit_spread {
                return Ok(Self(member.value.clone()));
            }
        }
        Ok(Self(Expr::Fields(fields)))
    }
}

impl Expr {
    fn single_key(&self) -> Option<&str> {
        match self {
            Self::Path(Head::Key(key), steps, _)
                if steps.iter().all(|step| matches!(step, Step::Optional)) =>
            {
                Some(key)
            }
            _ => None,
        }
    }
}

struct Parser<'a> {
    source: &'a str,
    offset: usize,
    early: bool,
    modern: bool,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str, version: ConnectVersion) -> Self {
        Self {
            source,
            offset: 0,
            early: matches!(version, ConnectVersion::V0_1 | ConnectVersion::V0_2),
            modern: version == ConnectVersion::V0_4,
        }
    }

    fn rest(&self) -> &'a str {
        &self.source[self.offset..]
    }

    fn trivia(&mut self) {
        loop {
            self.offset += self.rest().len()
                - self
                    .rest()
                    .trim_start_matches([' ', '\t', '\r', '\n'])
                    .len();
            if !self.rest().starts_with('#') {
                break;
            }
            self.offset += self.rest().find('\n').unwrap_or(self.rest().len());
        }
    }

    fn end(&mut self, end: &str) -> bool {
        self.trivia();
        if end.is_empty() {
            self.rest().is_empty()
        } else {
            self.rest().starts_with(end)
        }
    }

    fn eat(&mut self, token: &str) -> bool {
        let start = self.offset;
        self.trivia();
        if self.rest().starts_with(token) {
            self.offset += token.len();
            true
        } else {
            self.offset = start;
            false
        }
    }

    fn expect(&mut self, token: &str) -> Result<(), ParseError> {
        self.trivia();
        if self.eat(token) {
            Ok(())
        } else {
            Err(self.error(format!("expected '{token}'")))
        }
    }

    fn error(&self, reason: impl Into<String>) -> ParseError {
        ParseError {
            offset: self.offset,
            reason: reason.into(),
        }
    }

    fn depth(&self, depth: usize) -> Result<(), ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error("mapping expression is too deeply nested"));
        }
        Ok(())
    }

    fn ident(&mut self) -> Option<&'a str> {
        let text = self.rest();
        if !matches!(
            text.as_bytes().first(),
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'_')
        ) {
            return None;
        }
        let len = text
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count();
        self.offset += len;
        Some(&text[..len])
    }

    fn key(&mut self) -> Result<String, ParseError> {
        self.trivia();
        let quote = self.rest().chars().next();
        if let Some(quote @ ('\'' | '"')) = quote {
            let mut escaped = false;
            let mut text = String::new();
            let start = self.offset;
            for (i, ch) in self.rest()[1..].char_indices() {
                if escaped {
                    text.push(if ch == 'n' { '\n' } else { ch });
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == quote {
                    self.offset = start + i + 2;
                    return Ok(text);
                } else {
                    text.push(ch);
                }
            }
            return Err(self.error("unterminated string"));
        }
        self.ident()
            .map(str::to_owned)
            .ok_or_else(|| self.error("expected a key"))
    }

    fn members(&mut self, end: &str, depth: usize) -> Result<Vec<Member>, ParseError> {
        self.depth(depth)?;
        let mut fields = Vec::new();
        let mut comma_mode = None;
        let mut anonymous = false;
        while !self.end(end) {
            let explicit_spread = self.modern && self.eat("...");
            let start = self.offset;
            let name = if !explicit_spread {
                self.key().ok().filter(|_| self.eat(":"))
            } else {
                None
            };
            if name.is_none() {
                self.offset = start;
            }
            let value = match &name {
                Some(_) if self.eat("{") => {
                    let fields = self.members("}", depth + 1)?;
                    self.expect("}")?;
                    Expr::Fields(fields)
                }
                Some(_) if self.modern => self.expr(depth)?,
                _ => self.path(depth)?,
            };
            let name = name.or_else(|| {
                (!explicit_spread)
                    .then(|| value.single_key().map(str::to_owned))
                    .flatten()
            });
            let is_anonymous =
                name.is_none() && !explicit_spread && !matches!(&value, Expr::Path(_, _, Some(_)));
            if (is_anonymous && (self.early || !fields.is_empty())) || anonymous {
                return Err(self.error(
                    "an unnamed path must be the only selection or end with a subselection",
                ));
            }
            anonymous = is_anonymous;
            fields.push(Member {
                name,
                explicit_spread,
                value,
            });
            if self
                .source
                .as_bytes()
                .get(self.offset - 1)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                && self
                    .rest()
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                return Err(self.error("selection items cannot split an identifier or number"));
            }
            if self.modern && self.separator(end, &mut comma_mode)? {
                break;
            }
        }
        Ok(fields)
    }

    fn separator(&mut self, end: &str, mode: &mut Option<bool>) -> Result<bool, ParseError> {
        let comma = self.eat(",");
        if !comma && self.end(end) {
            return Ok(true);
        }
        if mode.is_some_and(|previous| previous != comma) {
            return Err(self.error("cannot mix comma-separated and unseparated items"));
        }
        *mode = Some(comma);
        Ok(self.end(end))
    }

    fn list(&mut self, end: &str, depth: usize) -> Result<Vec<Expr>, ParseError> {
        self.depth(depth)?;
        let mut items = Vec::new();
        while !self.end(end) {
            items.push(self.expr(depth)?);
            if self.end(end) {
                break;
            }
            self.expect(",")?;
        }
        self.expect(end)?;
        Ok(items)
    }

    fn expr(&mut self, depth: usize) -> Result<Expr, ParseError> {
        let left = self.primary(depth)?;
        if self.early {
            return Ok(left);
        }
        let mut chain = None;
        while let Some(operator) = if self.eat("??") {
            Some(Coalesce::Null)
        } else if self.eat("?!") {
            Some(Coalesce::Missing)
        } else {
            None
        } {
            let (first, rest) = chain.get_or_insert_with(|| (operator, vec![left.clone()]));
            if *first != operator {
                return Err(self.error("cannot mix ?? and ?! in one operator chain"));
            }
            rest.push(self.primary(depth)?);
        }
        Ok(chain.map_or(left, |(op, operands)| Expr::Coalesce(op, operands)))
    }

    fn primary(&mut self, depth: usize) -> Result<Expr, ParseError> {
        self.depth(depth)?;
        self.trivia();
        let start = self.offset;
        let expr = if self.eat("{") {
            let expr = if self.modern {
                Expr::Object(self.members("}", depth + 1)?)
            } else {
                let mut members = Vec::new();
                while !self.end("}") {
                    let key = self.key()?;
                    self.expect(":")?;
                    let value = self.expr(depth + 1)?;
                    members.push(Member {
                        name: Some(key),
                        explicit_spread: false,
                        value,
                    });
                    if self.end("}") {
                        break;
                    }
                    self.expect(",")?;
                }
                Expr::LegacyObject(members)
            };
            self.expect("}")?;
            expr
        } else if self.eat("[") {
            // unlike selection sets, apollo's array parser still requires commas in v0.4.
            Expr::Array(self.list("]", depth + 1)?)
        } else if matches!(self.rest().as_bytes().first(), Some(b'\'' | b'"')) {
            Expr::Literal(Value::String(self.key()?))
        } else if matches!(
            self.rest().as_bytes().first(),
            Some(b'0'..=b'9' | b'-' | b'.')
        ) {
            Expr::Literal(Value::Number(self.number()?))
        } else {
            match self.ident() {
                Some("true") => Expr::Literal(Value::Bool(true)),
                Some("false") => Expr::Literal(Value::Bool(false)),
                Some("null") => Expr::Literal(Value::Null),
                _ => {
                    self.offset = start;
                    let path = self.path(depth)?;
                    if self.early && path.single_key().is_some() {
                        return Err(self.error("a single-key expression must start with $."));
                    }
                    return Ok(path);
                }
            }
        };
        let after_literal = self.offset;
        if self.end("{")
            && matches!(
                &expr,
                Expr::Literal(Value::String(_) | Value::Bool(_) | Value::Null)
            )
        {
            self.offset = start;
            let path = self.path(depth)?;
            if self.early && path.single_key().is_some() {
                return Err(self.error("a single-key expression must start with $."));
            }
            return Ok(path);
        }
        self.offset = after_literal;
        let steps = self.steps(depth)?;
        if steps.is_empty() {
            Ok(expr)
        } else {
            Ok(Expr::Path(Head::Literal(Box::new(expr)), steps, None))
        }
    }

    fn number(&mut self) -> Result<Number, ParseError> {
        let negative = self.eat("-");
        self.trivia();
        let integer = self.digits();
        let before_dot = self.offset;
        let fraction = if self.eat(".") {
            self.trivia();
            let fraction = self.digits();
            if fraction.is_empty()
                && matches!(
                    self.rest().as_bytes().first(),
                    Some(b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'\'' | b'"')
                )
            {
                self.offset = before_dot;
                None
            } else {
                Some(fraction)
            }
        } else {
            None
        };
        if integer.is_empty() && fraction.is_none_or(str::is_empty) {
            return Err(self.error("expected a number"));
        }
        let mut number = String::new();
        if negative {
            number.push('-');
        }
        let integer = integer.trim_start_matches('0');
        number.push_str(if integer.is_empty() { "0" } else { integer });
        if let Some(fraction) = fraction {
            number.push('.');
            number.push_str(if fraction.is_empty() { "0" } else { fraction });
        }
        number.parse().map_err(|_| self.error("invalid number"))
    }

    fn digits(&mut self) -> &'a str {
        let text = self.rest();
        let len = text.bytes().take_while(u8::is_ascii_digit).count();
        self.offset += len;
        &text[..len]
    }

    fn path(&mut self, depth: usize) -> Result<Expr, ParseError> {
        self.depth(depth)?;
        let head = if self.eat("$(") {
            let expr = self.expr(depth + 1)?;
            self.expect(")")?;
            Head::Expression(Box::new(expr))
        } else if self.eat("$") {
            self.ident()
                .map_or(Head::Dollar, |name| Head::Variable(name.to_owned()))
        } else if self.eat("@") {
            Head::At
        } else {
            Head::Key(self.key()?)
        };
        let steps = self.steps(depth)?;
        let nested = if self.eat("{") {
            let fields = self.members("}", depth + 1)?;
            self.expect("}")?;
            Some(fields)
        } else {
            None
        };
        Ok(Expr::Path(head, steps, nested))
    }

    fn steps(&mut self, depth: usize) -> Result<Vec<Step>, ParseError> {
        let mut steps = Vec::new();
        loop {
            let step = if self.eat("->") {
                self.trivia();
                let method = self
                    .ident()
                    .ok_or_else(|| self.error("expected a method name"))?;
                let args = if self.eat("(") {
                    Some(self.list(")", depth + 1)?)
                } else {
                    None
                };
                match method.parse() {
                    Ok(method) => Step::Method(method, args),
                    Err(_) => Step::UnknownMethod(method.to_owned(), args),
                }
            } else {
                let before = self.offset;
                self.trivia();
                if !self.rest().starts_with("...") && self.eat(".") {
                    Step::Key(self.key()?)
                } else if !self.early
                    && !self.rest().starts_with("??")
                    && !self.rest().starts_with("?!")
                    && self.eat("?")
                {
                    Step::Optional
                } else {
                    self.offset = before;
                    break;
                }
            };
            self.depth(depth + steps.len() + 1)?;
            steps.push(step);
        }
        Ok(steps)
    }
}
