use combine::easy::{Error, Errors, Info};
use combine::{Positioned, StreamOnce};

use super::ast::*;
use super::error::{InternalError, ParseError};
use crate::parser::common::{
    unquote_block_string, unquote_string, Directive, Number, Text, Type, Value,
};
use crate::parser::position::Pos;
use crate::parser::tokenizer::{Kind, Token, TokenStream};

type ParseResult<'a, T> = Result<T, InternalError<'a>>;

/// What an error says was expected at a given spot. Clients see these messages, so they're
/// kept word for word from the old parser.
#[derive(Clone, Copy)]
struct Expect {
    label: &'static str,
    /// The old parser tried a few alternatives here, so a lexer error here also said
    /// "Unexpected end of input".
    choice: bool,
}

const fn one(label: &'static str) -> Expect {
    Expect {
        label,
        choice: false,
    }
}

const fn choice(label: &'static str) -> Expect {
    Expect {
        label,
        choice: true,
    }
}

const NOTHING: Expect = one("");
const END: Expect = one("end of input");
const DEFINITION: Expect = choice("{, query, mutation, subscription or fragment");
const OPERATION: Expect = choice("{, Name, (, $, :, = or )");
const BODY: Expect = choice("{");
const SELECTION: Expect = choice("Name");
const NEXT_SELECTION: Expect = one("}");
const SPREAD: Expect = choice("{, on or Name");
const NAME: Expect = one("Name");
const COLON: Expect = one(":");
const ON: Expect = one("on");
const DOLLAR: Expect = one("$");
const VALUE: Expect =
    choice("IntValue, FloatValue, StringValue, BlockString, true, false, null or Name");
const NEXT_ARGUMENT: Expect = one("Name, : or )");
const NEXT_LIST_ITEM: Expect = one("]");
const NEXT_OBJECT_FIELD: Expect = one("Name, : or }");
const TYPE: Expect = choice("Name or [");
const NEXT_VARIABLE: Expect = one("$, Name, :, = or )");

struct ParserCursor<'a> {
    stream: TokenStream<'a>,
}

impl<'a> ParserCursor<'a> {
    fn new(stream: TokenStream<'a>) -> Self {
        Self { stream }
    }

    fn pos(&self) -> Pos {
        self.stream.position()
    }

    fn offset(&self) -> usize {
        self.stream.offset()
    }

    /// Takes the token the last `peek` returned.
    #[inline]
    fn next(&mut self) -> ParseResult<'a, Token<'a>> {
        let pos = self.stream.position();
        self.stream.uncons().map_err(|e| Errors::new(pos, e))
    }

    #[inline(always)]
    fn peek(&mut self, expect: Expect) -> ParseResult<'a, Token<'a>> {
        match self.stream.peek_token() {
            Ok(Some(token)) => Ok(token),
            Ok(None) => Err(failure(self.pos(), Error::end_of_input(), expect)),
            Err(error) => Err(failure(self.pos(), error, expect)),
        }
    }

    #[inline]
    fn at_punct(&mut self, punct: &'static str, expect: Expect) -> ParseResult<'a, bool> {
        Ok(is_punct(self.peek(expect)?, punct))
    }

    #[inline]
    fn consume_punct(&mut self, punct: &'static str, expect: Expect) -> ParseResult<'a, bool> {
        if self.at_punct(punct, expect)? {
            self.next()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_punct(&mut self, punct: &'static str, expect: Expect) -> ParseResult<'a, ()> {
        let pos = self.pos();
        let token = self.peek(expect)?;
        if !is_punct(token, punct) {
            return Err(unexpected(pos, token, expect));
        }
        self.next()?;
        Ok(())
    }

    fn expect_name(&mut self, expect: Expect) -> ParseResult<'a, Token<'a>> {
        let pos = self.pos();
        let token = self.peek(expect)?;
        if token.kind != Kind::Name {
            return Err(unexpected(pos, token, expect));
        }
        self.next()
    }

    fn expect_keyword(&mut self, keyword: &'static str, expect: Expect) -> ParseResult<'a, ()> {
        let pos = self.pos();
        let token = self.peek(expect)?;
        if token.kind != Kind::Name || token.value != keyword {
            return Err(unexpected(pos, token, expect));
        }
        self.next()?;
        Ok(())
    }
}

/// An error for running out of input or hitting a lexer error.
#[cold]
fn failure<'a>(pos: Pos, error: Error<Token<'a>, Token<'a>>, expect: Expect) -> InternalError<'a> {
    let mut errors = Errors::new(pos, error);
    if expect.choice {
        errors.add_error(Error::end_of_input());
    }
    add_expected(&mut errors, expect);
    errors
}

#[cold]
fn unexpected<'a>(pos: Pos, token: Token<'a>, expect: Expect) -> InternalError<'a> {
    let mut errors = Errors::new(pos, Error::Unexpected(Info::Token(token)));
    add_expected(&mut errors, expect);
    errors
}

fn add_expected(errors: &mut InternalError<'_>, expect: Expect) {
    if !expect.label.is_empty() {
        errors.add_error(Error::Expected(Info::Static(expect.label)));
    }
}

#[inline]
fn is_punct(tok: Token<'_>, value: &str) -> bool {
    tok.kind == Kind::Punctuator && tok.value == value
}

fn other_error<'a, E>(pos: Pos, error: E) -> InternalError<'a>
where
    E: std::error::Error + Send + Sync + 'static,
{
    Errors::new(pos, Error::Other(Box::new(error)))
}

/// Reads a value. `expect` is what the error lists if there's no value here.
fn parse_value<'a, const ALLOW_VARIABLES: bool, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    expect: Expect,
) -> ParseResult<'a, Value<'a, S>> {
    let pos = c.pos();
    let tok = c.peek(expect)?;
    match tok.kind {
        Kind::Name => {
            c.next()?;
            Ok(match tok.value {
                "true" => Value::Boolean(true),
                "false" => Value::Boolean(false),
                "null" => Value::Null,
                _ => Value::Enum(S::Value::from(tok.value)),
            })
        }
        Kind::IntValue => {
            let num = tok.value.parse::<i64>().map_err(|e| other_error(pos, e))?;
            c.next()?;
            Ok(Value::Int(Number(num)))
        }
        Kind::FloatValue => {
            let val = tok.value.parse::<f64>().map_err(|e| other_error(pos, e))?;
            c.next()?;
            Ok(Value::Float(val))
        }
        Kind::StringValue => {
            let s = unquote_string(tok.value).map_err(|err| Errors::new(pos, err))?;
            c.next()?;
            Ok(Value::String(s))
        }
        Kind::BlockString => {
            let s = unquote_block_string(tok.value).map_err(|err| Errors::new(pos, err))?;
            c.next()?;
            Ok(Value::String(s))
        }
        Kind::Punctuator => match tok.value {
            "$" if ALLOW_VARIABLES => {
                c.next()?;
                let name_tok = c.expect_name(NAME)?;
                Ok(Value::Variable(S::Value::from(name_tok.value)))
            }
            "[" => {
                c.next()?;
                let mut items = Vec::new();
                while !c.consume_punct("]", NEXT_LIST_ITEM)? {
                    items.push(parse_value::<ALLOW_VARIABLES, S>(c, NEXT_LIST_ITEM)?);
                }
                Ok(Value::List(items))
            }
            "{" => {
                c.next()?;
                let mut items = Vec::new();
                while !c.consume_punct("}", NEXT_OBJECT_FIELD)? {
                    let name_tok = c.expect_name(NEXT_OBJECT_FIELD)?;
                    c.expect_punct(":", COLON)?;
                    let val = parse_value::<ALLOW_VARIABLES, S>(c, VALUE)?;
                    items.push((S::Value::from(name_tok.value), val));
                }
                Ok(Value::Object(items))
            }
            _ => Err(unexpected(pos, tok, expect)),
        },
    }
}

fn value<'a, S: Text<'a>>(c: &mut ParserCursor<'a>) -> ParseResult<'a, Value<'a, S>> {
    parse_value::<true, S>(c, VALUE)
}

fn const_value<'a, S: Text<'a>>(c: &mut ParserCursor<'a>) -> ParseResult<'a, Value<'a, S>> {
    parse_value::<false, S>(c, VALUE)
}

/// Reads a type. `after` is what the error lists if the input ends right after it.
fn parse_type<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    after: Expect,
) -> ParseResult<'a, Type<'a, S>> {
    let pos = c.pos();
    let tok = c.peek(TYPE)?;
    let typ = if is_punct(tok, "[") {
        c.next()?;
        let inner = parse_type::<S>(c, NEXT_LIST_ITEM)?;
        c.expect_punct("]", NEXT_LIST_ITEM)?;
        Type::ListType(Box::new(inner))
    } else if tok.kind == Kind::Name {
        c.next()?;
        Type::NamedType(S::Value::from(tok.value))
    } else {
        return Err(unexpected(pos, tok, TYPE));
    };
    if c.consume_punct("!", after)? {
        Ok(Type::NonNullType(Box::new(typ)))
    } else {
        Ok(typ)
    }
}

/// Reads optional arguments. `after` is what the error lists if the input ends where they
/// could start.
fn arguments<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    after: Expect,
) -> ParseResult<'a, Vec<(S::Value, Value<'a, S>)>> {
    if !c.consume_punct("(", after)? {
        return Ok(Vec::new());
    }
    let mut name = c.expect_name(NAME)?;
    let mut args = Vec::new();
    loop {
        c.expect_punct(":", COLON)?;
        let val = value::<S>(c)?;
        args.push((S::Value::from(name.value), val));
        if c.consume_punct(")", NEXT_ARGUMENT)? {
            return Ok(args);
        }
        name = c.expect_name(NEXT_ARGUMENT)?;
    }
}

/// Reads optional directives. `after` is what the error lists if the input ends where one
/// could start.
fn directives<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    after: Expect,
) -> ParseResult<'a, Vec<Directive<'a, S>>> {
    let mut dirs = Vec::new();
    while c.at_punct("@", after)? {
        let pos = c.pos();
        c.next()?;
        let name_tok = c.expect_name(NAME)?;
        let args = arguments::<S>(c, after)?;
        dirs.push(Directive {
            position: pos,
            name: S::Value::from(name_tok.value),
            arguments: args,
        });
    }
    Ok(dirs)
}

/// Reads `{ ... }`. `expect` is what the error lists if there's no `{` here.
fn selection_set<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    expect: Expect,
) -> ParseResult<'a, SelectionSet<'a, S>> {
    let start = c.pos();
    c.expect_punct("{", expect)?;
    let mut items = vec![selection::<S>(c, SELECTION)?];
    loop {
        let end = c.pos();
        if c.consume_punct("}", NEXT_SELECTION)? {
            return Ok(SelectionSet {
                span: (start, end),
                items,
            });
        }
        items.push(selection::<S>(c, NEXT_SELECTION)?);
    }
}

fn selection<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    expect: Expect,
) -> ParseResult<'a, Selection<'a, S>> {
    let pos = c.pos();
    let tok = c.peek(expect)?;
    if tok.kind == Kind::Name {
        return field::<S>(c).map(Selection::Field);
    }
    if !is_punct(tok, "...") {
        return Err(unexpected(pos, tok, expect));
    }
    c.next()?;
    let pos = c.pos();
    let next = c.peek(SPREAD)?;
    match next.kind {
        Kind::Name if next.value == "on" => {
            c.next()?;
            let name = c.expect_name(NAME)?;
            inline_fragment::<S>(c, pos, Some(TypeCondition::On(S::Value::from(name.value))))
        }
        Kind::Name => {
            c.next()?;
            let dirs = directives::<S>(c, NEXT_SELECTION)?;
            Ok(Selection::FragmentSpread(FragmentSpread {
                position: pos,
                fragment_name: S::Value::from(next.value),
                directives: dirs,
            }))
        }
        Kind::Punctuator if next.value == "@" || next.value == "{" => {
            inline_fragment::<S>(c, pos, None)
        }
        _ => Err(unexpected(pos, next, SPREAD)),
    }
}

fn inline_fragment<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    pos: Pos,
    type_condition: Option<TypeCondition<'a, S>>,
) -> ParseResult<'a, Selection<'a, S>> {
    let dirs = directives::<S>(c, BODY)?;
    let sel_set = selection_set::<S>(c, BODY)?;
    Ok(Selection::InlineFragment(InlineFragment {
        position: pos,
        type_condition,
        directives: dirs,
        selection_set: sel_set,
    }))
}

fn field<'a, S: Text<'a>>(c: &mut ParserCursor<'a>) -> ParseResult<'a, Field<'a, S>> {
    let pos = c.pos();
    let first = S::Value::from(c.next()?.value);
    let (alias, name) = if c.consume_punct(":", NEXT_SELECTION)? {
        let second = c.expect_name(NAME)?;
        (Some(first), S::Value::from(second.value))
    } else {
        (None, first)
    };
    let args = arguments::<S>(c, NEXT_SELECTION)?;
    let dirs = directives::<S>(c, NEXT_SELECTION)?;
    let sel_set = if c.at_punct("{", NEXT_SELECTION)? {
        selection_set::<S>(c, NEXT_SELECTION)?
    } else {
        SelectionSet {
            span: (pos, pos),
            items: Vec::new(),
        }
    };
    Ok(Field {
        position: pos,
        alias,
        name,
        arguments: args,
        directives: dirs,
        selection_set: sel_set,
    })
}

/// Reads one variable definition. `expect` is what the error lists if it doesn't start here.
fn variable_definition<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    expect: Expect,
) -> ParseResult<'a, VariableDefinition<'a, S>> {
    let pos = c.pos();
    let next = c.peek(expect)?;
    if next.kind == Kind::StringValue || next.kind == Kind::BlockString {
        // The description has no meaning for execution, so it's validated and dropped.
        c.next()?;
        let unquoted = if next.kind == Kind::StringValue {
            unquote_string(next.value)
        } else {
            unquote_block_string(next.value)
        };
        unquoted.map_err(|err| Errors::new(pos, err))?;
        c.expect_punct("$", DOLLAR)?;
    } else if is_punct(next, "$") {
        c.next()?;
    } else {
        return Err(unexpected(pos, next, expect));
    }
    let name_tok = c.expect_name(NAME)?;
    c.expect_punct(":", COLON)?;
    let var_type = parse_type::<S>(c, NEXT_VARIABLE)?;
    let default_val = if c.consume_punct("=", NEXT_VARIABLE)? {
        Some(const_value::<S>(c)?)
    } else {
        None
    };
    Ok(VariableDefinition {
        position: pos,
        name: S::Value::from(name_tok.value),
        var_type,
        default_value: default_val,
    })
}

fn variable_definitions<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
    after: Expect,
) -> ParseResult<'a, Vec<VariableDefinition<'a, S>>> {
    if !c.consume_punct("(", after)? {
        return Ok(Vec::new());
    }
    let mut vars = vec![variable_definition::<S>(c, NOTHING)?];
    while !c.consume_punct(")", NEXT_VARIABLE)? {
        vars.push(variable_definition::<S>(c, NEXT_VARIABLE)?);
    }
    Ok(vars)
}

struct OperationParts<'a, S: Text<'a>> {
    name: Option<S::Value>,
    variable_definitions: Vec<VariableDefinition<'a, S>>,
    directives: Vec<Directive<'a, S>>,
    selection_set: SelectionSet<'a, S>,
}

/// Reads what follows `query`, `mutation` or `subscription`.
fn operation_parts<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
) -> ParseResult<'a, OperationParts<'a, S>> {
    // Right after the keyword the error lists more than once something else was read.
    let mut expect = OPERATION;
    let name = if c.peek(expect)?.kind == Kind::Name {
        expect = BODY;
        Some(S::Value::from(c.next()?.value))
    } else {
        None
    };
    let variable_definitions = variable_definitions::<S>(c, expect)?;
    if !variable_definitions.is_empty() {
        expect = BODY;
    }
    // Any token not peeked yet comes after something that was read, so `BODY` is right.
    let directives = directives::<S>(c, BODY)?;
    if !directives.is_empty() {
        expect = BODY;
    }
    Ok(OperationParts {
        name,
        variable_definitions,
        directives,
        selection_set: selection_set::<S>(c, expect)?,
    })
}

fn operation_definition<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
) -> ParseResult<'a, OperationDefinition<'a, S>> {
    let pos = c.pos();
    let tok = c.peek(DEFINITION)?;
    if is_punct(tok, "{") {
        return Ok(OperationDefinition::SelectionSet(selection_set::<S>(
            c, DEFINITION,
        )?));
    }
    c.next()?;
    let parts = operation_parts::<S>(c)?;
    Ok(match tok.value {
        "query" => OperationDefinition::Query(Query {
            position: pos,
            name: parts.name,
            variable_definitions: parts.variable_definitions,
            directives: parts.directives,
            selection_set: parts.selection_set,
        }),
        "mutation" => OperationDefinition::Mutation(Mutation {
            position: pos,
            name: parts.name,
            variable_definitions: parts.variable_definitions,
            directives: parts.directives,
            selection_set: parts.selection_set,
        }),
        _ => OperationDefinition::Subscription(Subscription {
            position: pos,
            name: parts.name,
            variable_definitions: parts.variable_definitions,
            directives: parts.directives,
            selection_set: parts.selection_set,
        }),
    })
}

fn fragment_definition<'a, S: Text<'a>>(
    c: &mut ParserCursor<'a>,
) -> ParseResult<'a, FragmentDefinition<'a, S>> {
    let pos = c.pos();
    c.next()?;
    let name = c.expect_name(NAME)?;
    c.expect_keyword("on", ON)?;
    let type_cond_name = c.expect_name(NAME)?;
    let dirs = directives::<S>(c, BODY)?;
    let sel_set = selection_set::<S>(c, BODY)?;
    Ok(FragmentDefinition {
        position: pos,
        name: S::Value::from(name.value),
        type_condition: TypeCondition::On(S::Value::from(type_cond_name.value)),
        directives: dirs,
        selection_set: sel_set,
    })
}

fn starts_definition(tok: Token<'_>) -> bool {
    match tok.kind {
        Kind::Punctuator => tok.value == "{",
        Kind::Name => matches!(
            tok.value,
            "query" | "mutation" | "subscription" | "fragment"
        ),
        _ => false,
    }
}

fn definition<'a, S: Text<'a>>(c: &mut ParserCursor<'a>) -> ParseResult<'a, Definition<'a, S>> {
    let pos = c.pos();
    let tok = c.peek(DEFINITION)?;
    if !starts_definition(tok) {
        return Err(unexpected(pos, tok, DEFINITION));
    }
    if tok.value == "fragment" {
        fragment_definition::<S>(c).map(Definition::Fragment)
    } else {
        operation_definition::<S>(c).map(Definition::Operation)
    }
}

fn document<'a, S: Text<'a>>(c: &mut ParserCursor<'a>) -> ParseResult<'a, Document<'a, S>> {
    let mut defs = vec![definition::<S>(c)?];
    loop {
        let pos = c.pos();
        let tok = match c.stream.peek_token() {
            Ok(Some(tok)) => tok,
            Ok(None) => return Ok(Document { definitions: defs }),
            // The old parser dropped the lexer error once a definition was read.
            Err(_) => return Err(Errors::new(pos, Error::Expected(Info::Static(END.label)))),
        };
        if !starts_definition(tok) {
            return Err(unexpected(pos, tok, END));
        }
        defs.push(definition::<S>(c)?);
    }
}

/// Parse a complete GraphQL document into the borrowed AST representation.
pub fn parse_query<'a, S>(s: &'a str) -> Result<Document<'a, S>, ParseError>
where
    S: Text<'a>,
{
    let tokens = TokenStream::new(s);
    parse_query_impl(tokens)
}

/// Parse a complete document while limiting the number of lexical tokens.
/// Ignored input and EOF do not consume the budget.
pub fn parse_query_with_token_limit<'a, S>(
    s: &'a str,
    token_limit: usize,
) -> Result<Document<'a, S>, ParseError>
where
    S: Text<'a>,
{
    let tokens = TokenStream::new_with_token_limit(s, token_limit);
    parse_query_impl(tokens)
}

fn parse_query_impl<'a, S>(tokens: TokenStream<'a>) -> Result<Document<'a, S>, ParseError>
where
    S: Text<'a>,
{
    let mut c = ParserCursor::new(tokens);
    document::<S>(&mut c).map_err(ParseError::from)
}

/// Parse one executable definition and return the unparsed source suffix.
pub fn consume_definition<'a, S>(s: &'a str) -> Result<(Definition<'a, S>, &'a str), ParseError>
where
    S: Text<'a>,
{
    let tokens = TokenStream::new(s);
    let mut c = ParserCursor::new(tokens);
    let def = definition::<S>(&mut c).map_err(ParseError::from)?;
    let remainder = &s[c.offset()..];
    Ok((def, remainder))
}

#[cfg(test)]
mod tests {
    use super::{consume_definition, parse_query, parse_query_with_token_limit};
    use crate::parser::query::{Definition, OperationDefinition, Selection, Value};

    /// Clients see these, so they stay the same as the old combine parser's.
    #[test]
    fn error_messages() {
        let cases = [
            ("", "1:1\nUnexpected end of input\nExpected {, query, mutation, subscription or fragment"),
            ("{ i bad query", "1:14\nUnexpected end of input\nExpected }"),
            ("{ }", "1:3\nUnexpected `}[Punctuator]`\nExpected Name"),
            ("{ a } }", "1:7\nUnexpected `}[Punctuator]`\nExpected end of input"),
            ("{ a } ~", "1:7\nExpected end of input"),
            ("{ ~ }", "1:3\nUnexpected unexpected character '~'\nUnexpected end of input\nExpected Name"),
            ("{ ...", "1:6\nUnexpected end of input\nExpected {, on or Name"),
            ("{ a(b: ", "1:8\nUnexpected end of input\nExpected IntValue, FloatValue, StringValue, BlockString, true, false, null or Name"),
            ("{ a(b: 1 !", "1:10\nUnexpected `![Punctuator]`\nExpected Name, : or )"),
            ("{ a(b: [1 )", "1:11\nUnexpected `)[Punctuator]`\nExpected ]"),
            ("{ a(b: 01) }", "1:8\nUnexpected unsupported integer \"01\"\nUnexpected end of input\nExpected IntValue, FloatValue, StringValue, BlockString, true, false, null or Name"),
            ("{ a(b: \"\\q\") }", "1:8\nUnexpected bad escaped char 'q'"),
            ("{ a(b: 1e+) }", "1:8\ninvalid float literal"),
            ("query", "1:6\nUnexpected end of input\nExpected {, Name, (, $, :, = or )"),
            ("query Q()", "1:9\nUnexpected `)[Punctuator]`"),
            ("query Q($a: Int @x", "1:17\nUnexpected `@[Punctuator]`\nExpected $, Name, :, = or )"),
            ("query Q($a:", "1:12\nUnexpected end of input\nExpected Name or ["),
            ("fragment F", "1:11\nUnexpected end of input\nExpected on"),
        ];
        for (query, expected) in cases {
            let error = parse_query::<String>(query).unwrap_err().to_string();
            assert_eq!(error, format!("Parse error at {expected}\n"), "{query:?}");
        }
    }

    #[test]
    fn rejects_empty_required_constructs() {
        assert!(parse_query::<String>("{}").is_err());
        assert!(parse_query::<String>("{ field() }").is_err());
        assert!(parse_query::<String>("query Example() { field }").is_err());
    }

    #[test]
    fn variable_definition_descriptions() {
        let ast = |q| parse_query::<String>(q).unwrap().to_string();
        assert_eq!(
            ast(r#"query ("a" $a: Int, """b""" $b: String = "x") { f(a: $a, b: $b) }"#),
            ast(r#"query ($a: Int, $b: String = "x") { f(a: $a, b: $b) }"#),
        );
        assert!(parse_query::<String>(r#"query ("bad\q" $a: Int) { f }"#).is_err());
        assert!(parse_query::<String>(r#"query ("a") { f }"#).is_err());
    }

    #[test]
    fn rejects_variables_in_nested_defaults() {
        assert!(parse_query::<String>("query Example($x: Int = [$y]) { field }").is_err());
        assert!(parse_query::<String>("query Example($x: Int = { value: $y }) { field }").is_err());
    }

    #[test]
    fn parses_escaped_strings() {
        let document = parse_query::<String>(r#"{ field(value: "line\n\b") }"#).unwrap();
        let Definition::Operation(OperationDefinition::SelectionSet(selection_set)) =
            &document.definitions[0]
        else {
            panic!("expected a selection set");
        };
        let Selection::Field(field) = &selection_set.items[0] else {
            panic!("expected a field");
        };
        assert_eq!(
            field.arguments[0].1,
            Value::String("line\n\u{0008}".to_string())
        );
    }

    #[test]
    fn token_limit_is_an_error() {
        assert!(parse_query_with_token_limit::<String>(
            "query First { first } query Second { second }",
            5,
        )
        .is_err());
    }

    #[test]
    fn token_limits_skip_strings_and_floats_and_accept_exact_eof() {
        for limit in [3, 4] {
            assert!(parse_query_with_token_limit::<&str>("{ a }", limit).is_ok());
        }
        assert!(parse_query_with_token_limit::<&str>("{ a }", 2).is_err());

        for query in [r#"{ f(a: "x") }"#, r#"{ f(a: """x""") }"#, "{ f(a: 1.5) }"] {
            assert!(
                parse_query_with_token_limit::<&str>(query, 7).is_ok(),
                "{query}"
            );
            assert!(
                parse_query_with_token_limit::<&str>(query, 6).is_err(),
                "{query}"
            );
        }
        assert!(parse_query_with_token_limit::<&str>("{ a }   # trailing", 3).is_ok());
    }

    #[test]
    fn token_limit_zero_distinguishes_empty_and_nonempty_input() {
        assert!(parse_query_with_token_limit::<&str>("", 0).is_err());
        assert!(parse_query_with_token_limit::<&str>("   # ignored", 0).is_err());
        let error = parse_query_with_token_limit::<&str>("{ a }", 0).unwrap_err();
        assert!(error.to_string().contains("Token limit exceeded"));
    }

    #[test]
    fn consume_definition_does_not_lex_the_remainder() {
        let (_, remainder) = consume_definition::<&str>("query { a } ? not GraphQL").unwrap();
        assert_eq!(remainder, "? not GraphQL");
    }

    #[test]
    fn selection_span_ends_at_closing_brace() {
        let document = parse_query::<String>("{ field } # trailing\n").unwrap();
        let Definition::Operation(OperationDefinition::SelectionSet(selection_set)) =
            &document.definitions[0]
        else {
            panic!("expected a selection set");
        };
        assert_eq!(
            selection_set.span.1,
            crate::parser::Pos { line: 1, column: 9 }
        );
    }
}
