use std::fmt::{self};

use combine::easy::{Error, Errors, Info};
use combine::error::StreamError;
use combine::stream::ResetStream;
use combine::{Positioned, StreamOnce};

use super::position::Pos;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Kind {
    Punctuator,
    Name,
    IntValue,
    FloatValue,
    StringValue,
    BlockString,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Token<'a> {
    pub kind: Kind,
    pub value: &'a str,
}

#[derive(Debug, PartialEq)]
pub struct TokenStream<'a> {
    buf: &'a str,
    state: TokenizerState,
    lookahead: Option<LookaheadToken<'a>>,
    token_limit: Option<usize>,
}

impl<'a> TokenStream<'a> {
    #[inline]
    pub(crate) fn offset(&self) -> usize {
        self.state.offset
    }

    #[inline(always)]
    pub(crate) fn peek_token(&mut self) -> Result<Option<Token<'a>>, Error<Token<'a>, Token<'a>>> {
        Ok(self.lookahead_token()?.map(|lookahead| lookahead.token))
    }

    #[inline(always)]
    pub(crate) fn next_token_untracked(
        &mut self,
    ) -> Result<Token<'a>, Error<Token<'a>, Token<'a>>> {
        let Some((token, after)) = self.scan_token_inner::<false>()? else {
            return Err(Error::end_of_input());
        };
        self.state = after;
        Ok(token)
    }
}

/// Splits `source` into its tokens, each with the byte range it covers in `source`. A string or a
/// block string is a single token, so nothing inside one is ever read as a name.
pub fn spanned_tokens(source: &str) -> Result<Vec<(Kind, std::ops::Range<usize>)>, String> {
    let mut stream = TokenStream::new(source);
    let mut tokens = Vec::new();
    loop {
        match stream.uncons() {
            Ok(token) => {
                // the value is a slice of `source`
                let start = token.value.as_ptr() as usize - source.as_ptr() as usize;
                tokens.push((token.kind, start..start + token.value.len()));
            }
            Err(ref error) if error == &Error::end_of_input() => return Ok(tokens),
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Byte offsets index the source; columns count characters according to the
/// parser's established conventions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TokenizerState {
    offset: usize,
    position: Pos,
    recursion_limit: usize,
    token_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TokenCacheKey {
    // Position is determined by the immutable source prefix at `offset`; the
    // cached after-state still carries it for fast commit.
    offset: usize,
    recursion_limit: usize,
    token_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LookaheadToken<'a> {
    before: TokenCacheKey,
    token: Token<'a>,
    after: TokenizerState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    state: TokenizerState,
}

impl<'a> StreamOnce for TokenStream<'a> {
    type Token = Token<'a>;
    type Range = Token<'a>;
    type Position = Pos;
    type Error = Errors<Token<'a>, Token<'a>, Pos>;

    #[inline(always)]
    fn uncons(&mut self) -> Result<Self::Token, Error<Token<'a>, Token<'a>>> {
        if let Some(lookahead) = self.lookahead {
            if lookahead.before == self.token_cache_key() {
                self.lookahead = None;
                self.state = lookahead.after;
                return Ok(lookahead.token);
            }
        }

        let Some((token, after)) = self.scan_token_uncached()? else {
            self.lookahead = None;
            return Err(Error::end_of_input());
        };
        self.state = after;
        Ok(token)
    }
}

impl<'a> TokenStream<'a> {
    #[inline(always)]
    fn token_cache_key(&self) -> TokenCacheKey {
        TokenCacheKey {
            offset: self.state.offset,
            recursion_limit: self.state.recursion_limit,
            token_count: self.state.token_count,
        }
    }

    #[inline(always)]
    fn lookahead_token(
        &mut self,
    ) -> Result<Option<LookaheadToken<'a>>, Error<Token<'a>, Token<'a>>> {
        if let Some(lookahead) = self.lookahead {
            if lookahead.before == self.token_cache_key() {
                return Ok(Some(lookahead));
            }
        }

        let Some((token, after)) = self.scan_token()? else {
            self.lookahead = None;
            return Ok(None);
        };
        let lookahead = LookaheadToken {
            before: self.token_cache_key(),
            token,
            after,
        };
        self.lookahead = Some(lookahead);
        Ok(Some(lookahead))
    }

    #[inline(never)]
    fn scan_token_uncached(
        &self,
    ) -> Result<Option<(Token<'a>, TokenizerState)>, Error<Token<'a>, Token<'a>>> {
        self.scan_token()
    }
}

impl<'a> Positioned for TokenStream<'a> {
    fn position(&self) -> Self::Position {
        self.state.position
    }
}

impl<'a> ResetStream for TokenStream<'a> {
    type Checkpoint = Checkpoint;
    fn checkpoint(&self) -> Self::Checkpoint {
        Checkpoint { state: self.state }
    }
    fn reset(&mut self, checkpoint: Checkpoint) -> Result<(), Self::Error> {
        self.state = checkpoint.state;
        if self
            .lookahead
            .is_some_and(|lookahead| lookahead.before != self.token_cache_key())
        {
            self.lookahead = None;
        }
        Ok(())
    }
}

#[inline(always)]
fn is_name_byte(b: u8) -> bool {
    matches!(b, b'_' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')
}

#[inline(always)]
fn is_name_start_byte(b: u8) -> bool {
    matches!(b, b'_' | b'a'..=b'z' | b'A'..=b'Z')
}

#[inline(always)]
fn digit_end(bytes: &[u8], mut index: usize) -> usize {
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
    }
    index
}

#[inline]
fn line_break_len(bytes: &[u8], index: usize) -> Option<usize> {
    match bytes.get(index) {
        Some(b'\r') => Some(if bytes.get(index + 1) == Some(&b'\n') {
            2
        } else {
            1
        }),
        Some(b'\n') => Some(1),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NumberToken {
    length: usize,
    kind: Kind,
}

fn scan_number(bytes: &[u8], start: usize) -> Option<NumberToken> {
    let mut index = start;
    if bytes.get(index) == Some(&b'-') {
        index += 1;
    }

    match *bytes.get(index)? {
        b'0' => {
            index += 1;
            if bytes.get(index).is_some_and(u8::is_ascii_digit) {
                return None;
            }
        }
        byte if (b'1'..=b'9').contains(&byte) => {
            index += 1;
            index = digit_end(bytes, index);
        }
        _ => return None,
    }

    let mut is_float = false;
    if bytes.get(index) == Some(&b'.') {
        if !bytes.get(index + 1).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        is_float = true;
        index += 2;
        index = digit_end(bytes, index);
    }

    if bytes
        .get(index)
        .is_some_and(|byte| *byte == b'e' || *byte == b'E')
    {
        let mut exponent = index + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        if !bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        is_float = true;
        index = exponent + 1;
        index = digit_end(bytes, index);
    }

    if bytes
        .get(index)
        .copied()
        .is_some_and(|byte| is_name_start_byte(byte) || byte == b'.')
    {
        return None;
    }

    Some(NumberToken {
        length: index - start,
        kind: if is_float {
            Kind::FloatValue
        } else {
            Kind::IntValue
        },
    })
}

/// Decodes the escape starting at `index`, giving the char and how many bytes it took.
/// `\u` takes exactly four hex digits, and a lone surrogate is rejected.
pub(crate) fn decode_escape(bytes: &[u8], index: usize) -> Option<(char, usize)> {
    debug_assert_eq!(bytes.get(index), Some(&b'\\'));
    let value = match *bytes.get(index + 1)? {
        escaped @ (b'"' | b'\\' | b'/') => escaped as char,
        b'b' => '\u{0008}',
        b'f' => '\u{000c}',
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'u' => {
            // `from_str_radix` takes a leading `+`, and the old parser accepted `\u+041`
            let digits = std::str::from_utf8(bytes.get(index + 2..index + 6)?).ok()?;
            let code_point = u32::from_str_radix(digits, 16).ok()?;
            return char::from_u32(code_point).map(|value| (value, 6));
        }
        _ => return None,
    };
    Some((value, 2))
}

const DEFAULT_RECURSION_LIMIT: usize = 50;
const TAB_COLUMN_WIDTH: usize = 8;
const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";
const BLOCK_STRING_DELIMITER: &str = "\"\"\"";

impl<'a> TokenStream<'a> {
    pub fn new(s: &'a str) -> TokenStream<'a> {
        Self::with_recursion_limit(s, DEFAULT_RECURSION_LIMIT, None)
    }

    pub fn new_with_token_limit(s: &'a str, token_limit: usize) -> TokenStream<'a> {
        Self::with_recursion_limit(s, DEFAULT_RECURSION_LIMIT, Some(token_limit))
    }

    pub(crate) fn new_without_position_tracking(s: &'a str) -> TokenStream<'a> {
        let mut me = TokenStream {
            buf: s,
            state: TokenizerState {
                offset: 0,
                position: Pos { line: 1, column: 1 },
                recursion_limit: DEFAULT_RECURSION_LIMIT,
                token_count: 0,
            },
            lookahead: None,
            token_limit: None,
        };
        skip_ignored::<false>(me.buf.as_bytes(), &mut me.state);
        me
    }

    /// Increasing this limit may let malicious input exhaust the call stack.
    pub(crate) fn with_recursion_limit(
        s: &'a str,
        recursion_limit: usize,
        token_limit: Option<usize>,
    ) -> TokenStream<'a> {
        let mut me = TokenStream {
            buf: s,
            state: TokenizerState {
                offset: 0,
                position: Pos { line: 1, column: 1 },
                recursion_limit,
                token_count: 0,
            },
            lookahead: None,
            token_limit,
        };
        skip_ignored::<true>(me.buf.as_bytes(), &mut me.state);
        me
    }

    #[inline(always)]
    fn scan_token(
        &self,
    ) -> Result<Option<(Token<'a>, TokenizerState)>, Error<Token<'a>, Token<'a>>> {
        self.scan_token_inner::<true>()
    }

    #[inline(always)]
    fn scan_token_inner<const TRACK_POSITION: bool>(
        &self,
    ) -> Result<Option<(Token<'a>, TokenizerState)>, Error<Token<'a>, Token<'a>>> {
        let before = self.state;
        let bytes = self.buf.as_bytes();
        let Some(&first) = bytes.get(before.offset) else {
            // EOF is checked before the token budget so an exact-limit input
            // can finish successfully.
            return Ok(None);
        };
        if self
            .token_limit
            .is_some_and(|limit| before.token_count >= limit)
        {
            return Err(Error::message_static_message("Token limit exceeded"));
        }

        use Kind::*;
        let (kind, length, mut after) = match first {
            b'(' | b'[' | b'{' => {
                let recursion_limit = before
                    .recursion_limit
                    .checked_sub(1)
                    .ok_or_else(|| Error::message_static_message("Recursion limit exceeded"))?;
                let mut after = before;
                after.recursion_limit = recursion_limit;
                (Punctuator, 1, after)
            }
            b')' | b']' | b'}' => {
                let mut after = before;
                after.recursion_limit = after.recursion_limit.saturating_add(1);
                (Punctuator, 1, after)
            }
            b'!' | b'$' | b':' | b'=' | b'@' | b'|' | b'&' => (Punctuator, 1, before),
            b'.' => {
                if self.buf[before.offset..].starts_with("...") {
                    (Punctuator, 3, before)
                } else {
                    let c = self.buf[before.offset..].chars().next().unwrap();
                    return Err(Error::Unexpected(Info::Owned(
                        format_args!("bare dot {:?} is not supported, only \"...\"", c).to_string(),
                    )));
                }
            }
            b'_' | b'a'..=b'z' | b'A'..=b'Z' => {
                let mut end = before.offset + 1;
                while end < bytes.len() && is_name_byte(bytes[end]) {
                    end += 1;
                }
                (Name, end - before.offset, before)
            }
            b'-' | b'0'..=b'9' => {
                let number = match scan_number(bytes, before.offset) {
                    Some(number) if !glued_to_number(&bytes[before.offset + number.length..]) => {
                        number
                    }
                    _ => old_number(&self.buf[before.offset..])?,
                };
                (number.kind, number.length, before)
            }
            b'"' => return self.scan_string_impl::<TRACK_POSITION>(before),
            _ => {
                let c = self.buf[before.offset..].chars().next().unwrap();
                return Err(Error::Unexpected(Info::Owned(
                    format_args!("unexpected character {:?}", c).to_string(),
                )));
            }
        };

        after.offset += length;
        if TRACK_POSITION {
            after.position.column += length;
        }
        // Strings and floats don't count toward the limit, the old lexer skipped them and
        // `max_tokens` values were picked with that count.
        if self.token_limit.is_some() && kind != FloatValue {
            after.token_count += 1;
        }
        skip_ignored::<TRACK_POSITION>(bytes, &mut after);
        let token = Token {
            kind,
            value: &self.buf[before.offset..before.offset + length],
        };
        Ok(Some((token, after)))
    }

    fn scan_string_impl<const TRACK_POSITION: bool>(
        &self,
        before: TokenizerState,
    ) -> Result<Option<(Token<'a>, TokenizerState)>, Error<Token<'a>, Token<'a>>> {
        let bytes = self.buf.as_bytes();
        let start = before.offset;
        if self.buf[start..].starts_with(BLOCK_STRING_DELIMITER) {
            let tail = &self.buf[start + BLOCK_STRING_DELIMITER.len()..];
            for (end, _) in tail.match_indices(BLOCK_STRING_DELIMITER) {
                // `\"""` is an escaped quote, not the end, even after another backslash
                if !tail[..end].ends_with('\\') {
                    let length = BLOCK_STRING_DELIMITER.len() + end + BLOCK_STRING_DELIMITER.len();
                    let mut after = before;
                    if TRACK_POSITION {
                        self.update_position(&mut after, length);
                    } else {
                        after.offset += length;
                    }
                    skip_ignored::<TRACK_POSITION>(bytes, &mut after);
                    return Ok(Some((
                        Token {
                            kind: Kind::BlockString,
                            value: &self.buf[start..start + length],
                        },
                        after,
                    )));
                }
            }
            return Err(Error::Unexpected(Info::Owned(
                "unterminated block string value".to_string(),
            )));
        }

        let mut index = start + 1;
        let mut columns = 1;
        while index < bytes.len() {
            match bytes[index] {
                b'\\' => {
                    // Only `\"` and `\\` matter for finding the end. The parser checks the
                    // escapes when it reads the string.
                    let step = if matches!(bytes.get(index + 1), Some(b'"' | b'\\')) {
                        2
                    } else {
                        1
                    };
                    index += step;
                    if TRACK_POSITION {
                        columns += step;
                    }
                }
                b'"' => {
                    let length = index + 1 - start;
                    let mut after = before;
                    after.offset += length;
                    if TRACK_POSITION {
                        after.position.column += columns + 1;
                    }
                    skip_ignored::<TRACK_POSITION>(bytes, &mut after);
                    return Ok(Some((
                        Token {
                            kind: Kind::StringValue,
                            value: &self.buf[start..start + length],
                        },
                        after,
                    )));
                }
                // the old parser let `\r` through, only `\n` ends a string early
                b'\n' => {
                    return Err(Error::Unexpected(Info::Owned(
                        "unterminated string value".to_string(),
                    )));
                }
                byte if !byte.is_ascii() => {
                    index += utf8_char_len(byte);
                    if TRACK_POSITION {
                        columns += 1;
                    }
                }
                _ => {
                    index += 1;
                    if TRACK_POSITION {
                        columns += 1;
                    }
                }
            }
        }
        Err(Error::Unexpected(Info::Owned(
            "unterminated string value".to_string(),
        )))
    }

    fn update_position(&self, state: &mut TokenizerState, length: usize) {
        let value = &self.buf[state.offset..state.offset + length];
        state.offset += length;
        let bytes = value.as_bytes();
        let mut line_offset = 0;
        let mut index = 0;
        while index < bytes.len() {
            if let Some(line_length) = line_break_len(bytes, index) {
                state.position.line += 1;
                index += line_length;
                line_offset = index;
            } else {
                index += 1;
            }
        }
        if line_offset > 0 {
            state.position.column = value[line_offset..].chars().count() + 1;
        } else {
            state.position.column += value.chars().count();
        }
    }
}

/// Finds the first bad escape in a string's content and describes it the way the old parser did.
#[cold]
pub(crate) fn check_escapes(content: &str) -> Result<(), Error<Token<'static>, Token<'static>>> {
    let unexpected = |message: String| Err(Error::Unexpected(Info::Owned(message)));
    let mut chars = content.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            continue;
        }
        // the lexer pairs a backslash with `"` or `\\`, so it's never the last char
        match chars.next().unwrap_or('\\') {
            '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' => {}
            'u' => {
                let digits: String = chars.by_ref().take(4).collect();
                if digits.chars().count() < 4 {
                    return unexpected(format!(
                        "\\u must have 4 characters after it, only found '{digits}'"
                    ));
                }
                let valid = u32::from_str_radix(&digits, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .is_some();
                if !valid {
                    return unexpected(format!("{digits} is not a valid unicode code point"));
                }
            }
            other => return unexpected(format!("bad escaped char {other:?}")),
        }
    }
    Ok(())
}

/// The old lexer read a number up to the next separator, so a byte that can't start a token
/// right after a number was reported as part of the number.
#[inline]
fn glued_to_number(rest: &[u8]) -> bool {
    rest.first().is_some_and(|&byte| {
        !matches!(
            byte,
            b' ' | b'\t'
                | b'\n'
                | b'\r'
                | b','
                | b'#'
                | b'!'
                | b'$'
                | b':'
                | b'='
                | b'@'
                | b'|'
                | b'&'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'"'
                | b'-'
                | b'.'
                | b'_'
                | b'0'..=b'9'
                | b'a'..=b'z'
                | b'A'..=b'Z'
        ) && !rest.starts_with(UTF8_BOM)
    })
}

/// Reads a number the way the old lexer did: the text up to the next separator, a float if it
/// has `.`, `e` or `E` in it. Only used when our own scan says no. A few odd ones like `1e+` got
/// through the old checks, so they still lex and fail later when read as a float.
#[cold]
fn old_number(rest: &str) -> Result<NumberToken, Error<Token<'static>, Token<'static>>> {
    let length = rest[1..]
        .find([
            ' ', '\n', '\r', '\t', ',', '#', '!', '$', ':', '=', '@', '|', '&', '(', ')', '[', ']',
            '{', '}',
        ])
        .map_or(rest.len(), |index| index + 1);
    let value = &rest[..length];
    let real = value[1..].rfind('.').map(|index| index + 1);
    let exponent = value[1..].rfind(['e', 'E']).map(|index| index + 1);
    let (kind, valid) = match (exponent, real) {
        (None, None) => (Kind::IntValue, old_int_check(value)),
        (Some(e), Some(r)) => (
            Kind::FloatValue,
            e > r
                && old_int_check(&value[..r])
                && is_digits(&value[r + 1..e])
                && old_exponent_check(&value[e + 1..]),
        ),
        (Some(e), None) => (
            Kind::FloatValue,
            old_int_check(&value[..e]) && old_exponent_check(&value[e + 1..]),
        ),
        (None, Some(r)) => (
            Kind::FloatValue,
            old_int_check(&value[..r]) && is_digits(&value[r + 1..]),
        ),
    };
    if valid {
        return Ok(NumberToken { length, kind });
    }
    let what = if kind == Kind::IntValue {
        "integer"
    } else {
        "float"
    };
    Err(Error::Unexpected(Info::Owned(format!(
        "unsupported {what} {value:?}"
    ))))
}

fn old_int_check(value: &str) -> bool {
    value == "0"
        || value == "-0"
        || (!value.starts_with('0')
            && value != "-"
            && !value.starts_with("-0")
            && value[1..].bytes().all(|b| b.is_ascii_digit()))
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

/// Copied as is, including the bug that rejects `0` and `9` as the first exponent digit.
fn old_exponent_check(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return false;
    };
    if first != '-' && first != '+' && (first <= '0' || first >= '9') {
        return false;
    }
    value[first.len_utf8()..]
        .bytes()
        .all(|b| b.is_ascii_digit())
}

#[inline(always)]
fn skip_ignored<const TRACK_POSITION: bool>(bytes: &[u8], state: &mut TokenizerState) {
    let end = bytes.len();
    let mut index = state.offset;

    if !TRACK_POSITION {
        loop {
            if index >= end {
                state.offset = index;
                return;
            }
            match bytes[index] {
                b' ' | b',' | b'\t' => index += 1,
                0xef if bytes[index..].starts_with(UTF8_BOM) => index += UTF8_BOM.len(),
                b'#' => {
                    index += 1;
                    while index < end && !matches!(bytes[index], b'\r' | b'\n') {
                        index += 1;
                    }
                }
                b'\r' | b'\n' => {
                    index += line_break_len(bytes, index).unwrap();
                }
                _ => {
                    state.offset = index;
                    return;
                }
            }
        }
    }

    loop {
        if index >= end {
            state.offset = index;
            return;
        }
        if let Some(length) = line_break_len(bytes, index) {
            state.position.column = 1;
            state.position.line += 1;
            index += length;
            continue;
        }
        match bytes[index] {
            b' ' | b',' => {
                state.position.column += 1;
                index += 1;
            }
            b'\t' => {
                state.position.column += TAB_COLUMN_WIDTH;
                index += 1;
            }
            0xef if bytes[index..].starts_with(UTF8_BOM) => {
                index += UTF8_BOM.len();
            }
            b'#' => {
                index += 1;
                while index < end {
                    if let Some(length) = line_break_len(bytes, index) {
                        state.position.column = 1;
                        state.position.line += 1;
                        index += length;
                        break;
                    }
                    index += 1;
                }
            }
            _ => break,
        }
    }
    state.offset = index;
}

fn utf8_char_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first < 0xe0 {
        2
    } else if first < 0xf0 {
        3
    } else {
        4
    }
}

impl<'a> fmt::Display for Token<'a> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}[{:?}]", self.value, self.kind)
    }
}

#[cfg(test)]
mod test {
    #[test]
    fn spanned_tokens_cover_whole_tokens() {
        let source = "query($a:ID){f(s:\"\"\"\n  x$a\n\"\"\" t:\"$a\")}";
        let tokens = super::spanned_tokens(source).unwrap();
        let names: Vec<&str> = tokens
            .iter()
            .filter(|(kind, _)| *kind == super::Kind::Name)
            .map(|(_, span)| &source[span.clone()])
            .collect();
        // the `$a` inside both strings stays part of the string
        assert_eq!(names, ["query", "a", "ID", "f", "s", "t"]);
        let strings: Vec<&str> = tokens
            .iter()
            .filter(|(kind, _)| matches!(kind, super::Kind::StringValue | super::Kind::BlockString))
            .map(|(_, span)| &source[span.clone()])
            .collect();
        assert_eq!(strings, ["\"\"\"\n  x$a\n\"\"\"", "\"$a\""]);
    }

    use super::Kind::*;
    use super::{Kind, TokenStream};
    use crate::parser::Pos;
    use combine::easy::Error;

    use combine::stream::ResetStream;
    use combine::{Positioned, StreamOnce};

    fn tok_str(s: &str) -> Vec<&str> {
        let mut r = Vec::new();
        let mut s = TokenStream::new(s);
        loop {
            match s.uncons() {
                Ok(x) => r.push(x.value),
                Err(ref e) if e == &Error::end_of_input() => break,
                Err(e) => panic!("Parse error at {}: {}", s.position(), e),
            }
        }
        r
    }
    fn tok_typ(s: &str) -> Vec<Kind> {
        let mut r = Vec::new();
        let mut s = TokenStream::new(s);
        loop {
            match s.uncons() {
                Ok(x) => r.push(x.kind),
                Err(ref e) if e == &Error::end_of_input() => break,
                Err(e) => panic!("Parse error at {}: {}", s.position(), e),
            }
        }
        r
    }

    #[test]
    fn comments_and_commas() {
        assert_eq!(tok_str("# hello { world }"), &[] as &[&str]);
        assert_eq!(tok_str("# x\n,,,"), &[] as &[&str]);
        assert_eq!(tok_str(", ,,  ,,,  # x"), &[] as &[&str]);
    }

    #[test]
    fn simple() {
        assert_eq!(tok_str("a { b }"), ["a", "{", "b", "}"]);
        assert_eq!(tok_typ("a { b }"), [Name, Punctuator, Name, Punctuator]);
    }

    #[test]
    fn query() {
        assert_eq!(
            tok_str(
                "query Query {
            object { field }
        }"
            ),
            ["query", "Query", "{", "object", "{", "field", "}", "}"]
        );
    }

    #[test]
    fn fragment() {
        assert_eq!(tok_str("a { ...b }"), ["a", "{", "...", "b", "}"]);
    }

    #[test]
    fn int() {
        assert_eq!(tok_str("0"), ["0"]);
        assert_eq!(tok_str("0,"), ["0"]);
        assert_eq!(tok_str("0# x"), ["0"]);
        assert_eq!(tok_typ("0"), [IntValue]);
        assert_eq!(tok_str("-0"), ["-0"]);
        assert_eq!(tok_typ("-0"), [IntValue]);
        assert_eq!(tok_str("-1"), ["-1"]);
        assert_eq!(tok_typ("-1"), [IntValue]);
        assert_eq!(tok_str("-132"), ["-132"]);
        assert_eq!(tok_typ("-132"), [IntValue]);
        assert_eq!(tok_str("132"), ["132"]);
        assert_eq!(tok_typ("132"), [IntValue]);
        assert_eq!(
            tok_str("a(x: 10) { b }"),
            ["a", "(", "x", ":", "10", ")", "{", "b", "}"]
        );
        assert_eq!(
            tok_typ("a(x: 10) { b }"),
            [
                Name, Punctuator, Name, Punctuator, IntValue, Punctuator, Punctuator, Name,
                Punctuator
            ]
        );
    }

    // TODO(tailhook) fix errors in parser and check error message
    #[test]
    #[should_panic]
    fn zero_int() {
        tok_str("01");
    }
    #[test]
    #[should_panic]
    fn zero_int4() {
        tok_str("00001");
    }
    #[test]
    #[should_panic]
    fn minus_int() {
        tok_str("-");
    }
    #[test]
    #[should_panic]
    fn minus_zero_int() {
        tok_str("-01");
    }
    #[test]
    #[should_panic]
    fn minus_zero_int4() {
        tok_str("-00001");
    }
    #[test]
    #[should_panic]
    fn letters_int() {
        tok_str("0bbc");
    }

    #[test]
    fn float() {
        assert_eq!(tok_str("0.0"), ["0.0"]);
        assert_eq!(tok_typ("0.0"), [FloatValue]);
        assert_eq!(tok_str("-0.0"), ["-0.0"]);
        assert_eq!(tok_typ("-0.0"), [FloatValue]);
        assert_eq!(tok_str("-1.0"), ["-1.0"]);
        assert_eq!(tok_typ("-1.0"), [FloatValue]);
        assert_eq!(tok_str("-1.023"), ["-1.023"]);
        assert_eq!(tok_typ("-1.023"), [FloatValue]);
        assert_eq!(tok_str("-132.0"), ["-132.0"]);
        assert_eq!(tok_typ("-132.0"), [FloatValue]);
        assert_eq!(tok_str("132.0"), ["132.0"]);
        assert_eq!(tok_typ("132.0"), [FloatValue]);
        assert_eq!(tok_str("0e+0"), ["0e+0"]);
        assert_eq!(tok_typ("0e+0"), [FloatValue]);
        assert_eq!(tok_str("0.0e+0"), ["0.0e+0"]);
        assert_eq!(tok_typ("0.0e+0"), [FloatValue]);
        assert_eq!(tok_str("-0e+0"), ["-0e+0"]);
        assert_eq!(tok_typ("-0e+0"), [FloatValue]);
        assert_eq!(tok_str("-1e+0"), ["-1e+0"]);
        assert_eq!(tok_typ("-1e+0"), [FloatValue]);
        assert_eq!(tok_str("-132e+0"), ["-132e+0"]);
        assert_eq!(tok_typ("-132e+0"), [FloatValue]);
        assert_eq!(tok_str("132e+0"), ["132e+0"]);
        assert_eq!(tok_typ("132e+0"), [FloatValue]);
        assert_eq!(
            tok_str("a(x: 10.0) { b }"),
            ["a", "(", "x", ":", "10.0", ")", "{", "b", "}"]
        );
        assert_eq!(
            tok_typ("a(x: 10.0) { b }"),
            [
                Name, Punctuator, Name, Punctuator, FloatValue, Punctuator, Punctuator, Name,
                Punctuator
            ]
        );
        assert_eq!(tok_str("1.23e4"), ["1.23e4"]);
        assert_eq!(tok_typ("1.23e4"), [FloatValue]);
        assert_eq!(tok_str("1e9"), ["1e9"]);
        assert_eq!(tok_typ("1e9"), [FloatValue]);
    }

    // TODO(tailhook) fix errors in parser and check error message
    #[test]
    #[should_panic]
    fn no_int_float() {
        tok_str(".0");
    }
    #[test]
    #[should_panic]
    fn no_int_float1() {
        tok_str(".1");
    }
    #[test]
    #[should_panic]
    fn zero_float() {
        tok_str("01.0");
    }
    #[test]
    #[should_panic]
    fn zero_float4() {
        tok_str("00001.0");
    }
    #[test]
    #[should_panic]
    fn minus_float() {
        tok_str("-.0");
    }
    #[test]
    #[should_panic]
    fn minus_zero_float() {
        tok_str("-01.0");
    }
    #[test]
    #[should_panic]
    fn minus_zero_float4() {
        tok_str("-00001.0");
    }
    #[test]
    #[should_panic]
    fn letters_float() {
        tok_str("0bbc.0");
    }
    #[test]
    #[should_panic]
    fn letters_float2() {
        tok_str("0.bbc");
    }
    #[test]
    #[should_panic]
    fn letters_float3() {
        tok_str("0.bbce0");
    }
    #[test]
    fn exp_without_sign_float() {
        assert_eq!(tok_str("0e0"), ["0e0"]);
        assert_eq!(tok_typ("0e0"), [FloatValue]);
    }
    #[test]
    #[should_panic]
    fn unterminated_string() {
        tok_str(r#""hello\""#);
    }
    #[test]
    #[should_panic]
    fn extra_unterminated_string() {
        tok_str(r#""hello\\\""#);
    }

    #[test]
    fn string() {
        assert_eq!(tok_str(r#""""#), [r#""""#]);
        assert_eq!(tok_typ(r#""""#), [StringValue]);
        assert_eq!(tok_str(r#""hello""#), [r#""hello""#]);
        assert_eq!(tok_str(r#""hello\\""#), [r#""hello\\""#]);
        assert_eq!(tok_str(r#""hello\\\\""#), [r#""hello\\\\""#]);
        assert_eq!(tok_str(r#""he\\llo""#), [r#""he\\llo""#]);
        assert_eq!(tok_typ(r#""hello""#), [StringValue]);
        assert_eq!(tok_str(r#""my\"quote""#), [r#""my\"quote""#]);
        assert_eq!(tok_typ(r#""my\"quote""#), [StringValue]);
    }

    #[test]
    fn escaped_string_characters() {
        assert_eq!(tok_str(r#""line\n\b""#), [r#""line\n\b""#]);
        // escapes get checked when the parser reads the string, not here
        assert!(TokenStream::new(r#""bad\q""#).uncons().is_ok());
        assert!(TokenStream::new(r#""bad\u12zz""#).uncons().is_ok());

        // the old parser accepted a raw `\r` in a string
        assert!(TokenStream::new("\"line\r\"").uncons().is_ok());
    }

    #[test]
    fn line_terminators_preserve_positions() {
        let stream = TokenStream::new("# comment\r\nfield");
        assert_eq!(stream.position(), Pos { line: 2, column: 1 });

        let mut stream = TokenStream::new("\"\"\"one\r\n two\"\"\"");
        assert_eq!(stream.uncons().unwrap().kind, BlockString);
        assert_eq!(stream.position(), Pos { line: 2, column: 8 });
    }

    #[test]
    fn peek_and_checkpoint_replay_are_logically_transparent() {
        let mut stream = TokenStream::new("{ field } [value]");
        let checkpoint = stream.checkpoint();
        let peeked = stream.peek_token().unwrap().unwrap();
        assert_eq!(peeked.value, "{");
        assert_eq!(stream.offset(), 0);
        assert_eq!(stream.position(), Pos { line: 1, column: 1 });

        let first = stream.uncons().unwrap();
        let second = stream.uncons().unwrap();
        let after_two = (stream.offset(), stream.position());
        stream.reset(checkpoint).unwrap();
        assert_eq!(stream.uncons().unwrap(), first);
        assert_eq!(stream.uncons().unwrap(), second);
        assert_eq!((stream.offset(), stream.position()), after_two);
    }

    #[test]
    fn block_string() {
        assert_eq!(tok_str(r#""""""""#), [r#""""""""#]);
        assert_eq!(tok_typ(r#""""""""#), [BlockString]);
        assert_eq!(tok_str(r#""""hello""""#), [r#""""hello""""#]);
        assert_eq!(tok_typ(r#""""hello""""#), [BlockString]);
        assert_eq!(tok_str(r#""""my "quote" """"#), [r#""""my "quote" """"#]);
        assert_eq!(tok_typ(r#""""my "quote" """"#), [BlockString]);
        assert_eq!(tok_str(r#""""\"""quote" """"#), [r#""""\"""quote" """"#]);
        assert_eq!(tok_typ(r#""""\"""quote" """"#), [BlockString]);
    }
}
