// Tiny GraphQL lexer shared by the SDL and operation parsers, plus a fast hasher.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default, Clone, Copy)]
pub struct Fx(u64);

impl Fx {
    #[inline]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, b: &[u8]) {
        for c in b.chunks(8) {
            let mut x = [0u8; 8];
            x[..c.len()].copy_from_slice(c);
            self.add(u64::from_le_bytes(x));
        }
    }
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64)
    }
    fn write_u16(&mut self, i: u16) {
        self.add(i as u64)
    }
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64)
    }
    fn write_u64(&mut self, i: u64) {
        self.add(i)
    }
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64)
    }
}

pub type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

/// Names to small ids. Strings borrow from the (leaked or long-lived) source text.
#[derive(Default)]
pub struct Interner<'a> {
    map: FxMap<&'a str, u32>,
    pub names: Vec<&'a str>,
}

impl<'a> Interner<'a> {
    pub fn intern(&mut self, s: &'a str) -> u32 {
        if let Some(&id) = self.map.get(s) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(s);
        self.map.insert(s, id);
        id
    }
    pub fn get(&self, s: &str) -> Option<u32> {
        self.map.get(s).copied()
    }
    pub fn name(&self, id: u32) -> &'a str {
        self.names[id as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tk {
    Name,
    Str,
    Num,
    P(u8),
    Spread,
    Eof,
}

#[derive(Clone)]
pub struct Lex<'a> {
    pub src: &'a str,
    s: &'a [u8],
    pos: usize,
    pub tk: Tk,
    pub start: usize,
    pub end: usize,
    /// End of the token before the current one
    prev: usize,
    /// Tokens it may still read (`limits.max_tokens`)
    left: u32,
    /// It stopped at the token limit: what's left reads as the end of the text
    pub over_limit: bool,
}

impl<'a> Lex<'a> {
    pub fn new(src: &'a str) -> Self {
        Self::with_limit(src, u32::MAX)
    }

    /// `new`, reading at most `max_tokens` tokens (every token counts once)
    pub fn with_limit(src: &'a str, max_tokens: u32) -> Self {
        let mut l = Lex {
            src,
            s: src.as_bytes(),
            pos: 0,
            tk: Tk::Eof,
            start: 0,
            end: 0,
            prev: 0,
            left: max_tokens,
            over_limit: false,
        };
        l.bump();
        l
    }

    /// Text of the current token (strings without quotes).
    pub fn text(&self) -> &'a str {
        match self.tk {
            // an unterminated one has no closing quotes to cut: nothing, never a cut character
            Tk::Str if self.s[self.start..].starts_with(b"\"\"\"") => {
                self.src.get(self.start + 3..self.end - 3).unwrap_or("")
            }
            Tk::Str => self.src.get(self.start + 1..self.end - 1).unwrap_or(""),
            _ => &self.src[self.start..self.end],
        }
    }

    pub fn is(&self, name: &str) -> bool {
        self.tk == Tk::Name && self.text() == name
    }

    pub fn bump(&mut self) {
        self.prev = self.end;
        self.skip_ignored();
        self.start = self.pos;
        if self.pos >= self.s.len() {
            self.tk = Tk::Eof;
            self.end = self.pos;
            return;
        }
        if self.left == 0 {
            self.over_limit = true;
            self.tk = Tk::Eof;
            self.end = self.pos;
            return;
        }
        self.left -= 1;
        let c = self.s[self.pos];
        self.tk = match c {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                while self.pos < self.s.len() && is_name_byte(self.s[self.pos]) {
                    self.pos += 1;
                }
                Tk::Name
            }
            b'-' | b'0'..=b'9' => {
                self.pos += 1;
                while self.pos < self.s.len()
                    && matches!(
                        self.s[self.pos],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                    )
                {
                    self.pos += 1;
                }
                // a name can't start right after a number (`123on`): one bad number, not two
                // values
                while self.pos < self.s.len() && is_name_byte(self.s[self.pos]) {
                    self.pos += 1;
                }
                Tk::Num
            }
            b'"' => {
                self.string();
                Tk::Str
            }
            b'.' if self.s[self.pos..].starts_with(b"...") => {
                self.pos += 3;
                Tk::Spread
            }
            // a character no token starts with: whole, so the text is never cut inside it
            0x80.. => {
                let len = self.src[self.pos..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8);
                self.pos += len;
                Tk::P(c)
            }
            _ => {
                self.pos += 1;
                Tk::P(c)
            }
        };
        self.end = self.pos;
    }

    fn skip_ignored(&mut self) {
        while self.pos < self.s.len() {
            match self.s[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' | b',' => self.pos += 1,
                // the byte order mark
                0xEF if self.s[self.pos..].starts_with(b"\xEF\xBB\xBF") => self.pos += 3,
                b'#' => {
                    // a comment ends at either line terminator
                    while self.pos < self.s.len() && !matches!(self.s[self.pos], b'\n' | b'\r') {
                        self.pos += 1;
                    }
                }
                _ => return,
            }
        }
    }

    fn string(&mut self) {
        self.pos = string_end(self.s, self.pos);
    }

    pub fn expect(&mut self, p: u8) -> Result<(), String> {
        if self.tk != Tk::P(p) {
            return Err(self.err(&format!("expected '{}'", p as char)));
        }
        self.bump();
        Ok(())
    }

    pub fn name(&mut self) -> Result<&'a str, String> {
        if self.tk != Tk::Name {
            return Err(self.err("expected a name"));
        }
        let t = self.text();
        self.bump();
        Ok(t)
    }

    /// `msg` and what it found instead
    #[cold]
    pub fn err(&self, msg: &str) -> String {
        format!("{msg}, found {}", self.found())
    }

    /// The current token, for an error
    fn found(&self) -> String {
        match self.tk {
            Tk::Eof => "the end of the document".into(),
            Tk::Str => "a string".into(),
            Tk::Name | Tk::Num | Tk::Spread | Tk::P(_) => {
                format!("`{}`", &self.src[self.start..self.end])
            }
        }
    }

    /// Skips a balanced (...) / [...] / {...} group starting at the current token.
    pub fn skip_group(&mut self) {
        let mut depth = 0i32;
        loop {
            match self.tk {
                Tk::P(b'(') | Tk::P(b'[') | Tk::P(b'{') => depth += 1,
                Tk::P(b')') | Tk::P(b']') | Tk::P(b'}') => depth -= 1,
                Tk::Eof => return,
                _ => {}
            }
            self.bump();
            if depth <= 0 {
                return;
            }
        }
    }

    /// Skips `@name(args)` directives, returns the byte span they covered.
    pub fn skip_directives(&mut self) -> (u32, u32) {
        let start = self.start;
        let mut end = start;
        while self.tk == Tk::P(b'@') {
            self.bump();
            self.bump();
            if self.tk == Tk::P(b'(') {
                self.skip_group_end(&mut end);
            } else {
                end = self.prev_end();
            }
        }
        (start as u32, end as u32)
    }

    fn skip_group_end(&mut self, end: &mut usize) {
        let mut depth = 0i32;
        loop {
            match self.tk {
                Tk::P(b'(') | Tk::P(b'[') | Tk::P(b'{') => depth += 1,
                Tk::P(b')') | Tk::P(b']') | Tk::P(b'}') => depth -= 1,
                Tk::Eof => return,
                _ => {}
            }
            *end = self.end;
            self.bump();
            if depth <= 0 {
                return;
            }
        }
    }

    /// Skips a balanced group and returns its span.
    pub fn group_span(&mut self) -> (u32, u32) {
        let start = self.start;
        let mut end = start;
        self.skip_group_end(&mut end);
        (start as u32, end as u32)
    }

    /// End of the token just consumed, before any whitespace or comments after it
    pub fn prev_end(&self) -> usize {
        self.prev
    }
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Copies source text collapsing whitespace runs (and commas) to one space. Comments go,
/// strings are copied as they are.
pub fn push_min(out: &mut String, text: &str) {
    let b = text.as_bytes();
    let mut space = false;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'#' {
            while i < b.len() && !matches!(b[i], b'\n' | b'\r') {
                i += 1;
            }
            space = true;
            continue;
        }
        if c.is_ascii_whitespace() || c == b',' {
            space = true;
            i += 1;
            continue;
        }
        // a BOM is ignored like whitespace, so `$<BOM>x` is `$x`
        if b[i..].starts_with(b"\xEF\xBB\xBF") {
            space = true;
            i += 3;
            continue;
        }
        let end = if c == b'"' {
            string_end(b, i)
        } else {
            i + text[i..].chars().next().map_or(1, char::len_utf8)
        };
        let spaced = space
            && !out.ends_with(['(', '[', '{', ':', '$', ' '])
            && !matches!(c, b')' | b']' | b'}' | b':');
        // two strings always get a space: a block string goes out as `""`, and `""` glued
        // to the next string reads as a block string quote
        if spaced || (c == b'"' && out.ends_with('"')) {
            out.push(' ');
        }
        space = false;
        let token = &text[i..end];
        if token.len() >= 6 && token.starts_with("\"\"\"") && token.ends_with("\"\"\"") {
            // a block string goes out plain: a subgraph comparing two copies of a field
            // by their printed arguments sees `\"\"\"a\"\"\"` and `"a"` as different
            push_quoted(out, &crate::unquote(token));
        } else {
            out.push_str(token);
        }
        i = end;
    }
}

/// `value` as a plain string token
fn push_quoted(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Just past the string starting at `i` (`"…"` or `"""…"""`)
fn string_end(b: &[u8], i: usize) -> usize {
    if b[i..].starts_with(b"\"\"\"") {
        let mut j = i + 3;
        while j < b.len() {
            if b[j..].starts_with(b"\\\"\"\"") {
                j += 4;
            } else if b[j..].starts_with(b"\"\"\"") {
                return j + 3;
            } else {
                j += 1;
            }
        }
        return b.len();
    }
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return j + 1,
            _ => j += 1,
        }
    }
    b.len()
}

#[cfg(test)]
mod tests {
    #[test]
    fn block_string_ends_after_an_escaped_one() {
        // `\\"""` is a backslash and an escaped `"""`, the string goes on to `y`
        let doc = crate::doc::parse(r#"{ f(a: """x\\""" y""") g }"#).unwrap();
        assert_eq!(doc.fields.len(), 2);
    }

    #[test]
    fn push_min_drops_a_bom() {
        let mut out = String::new();
        super::push_min(
            &mut out,
            "($BOMx: Int, a:BOM b)".replace("BOM", "\u{FEFF}").as_str(),
        );
        assert_eq!(out, "($x:Int a:b)");
    }

    /// Tokens as the lexer reads them, strings by their value
    fn tokens(text: &str) -> Vec<String> {
        let mut l = super::Lex::new(text);
        let mut out = vec![];
        while l.tk != super::Tk::Eof {
            out.push(match l.tk {
                super::Tk::Str => crate::unquote(&text[l.start..l.end]).into_owned(),
                _ => l.text().to_string(),
            });
            l.bump();
        }
        out
    }

    #[test]
    fn push_min_keeps_strings_apart() {
        for text in [
            r#"[""" """""" """""" """ $s]"#,
            r#"(a: """ """"x")"#,
            r#"(a: "x""""y""")"#,
        ] {
            let mut out = String::new();
            super::push_min(&mut out, text);
            assert_eq!(tokens(&out), tokens(text), "{text} -> {out}");
        }
    }

    #[test]
    fn push_min_glues_dollar_to_its_name() {
        let mut out = String::new();
        super::push_min(&mut out, "(a: $ x)");
        assert_eq!(out, "(a:$x)");
    }

    #[test]
    fn push_min_drops_comments_and_keeps_strings() {
        let mut out = String::new();
        super::push_min(
            &mut out,
            "(# a comment, with \"quotes\"\n  a: \"x,  y # z\" ,  b: \"\"\"one,\n two\"\"\" c: [1, 2])",
        );
        assert_eq!(out, "(a:\"x,  y # z\" b:\"one,\\ntwo\" c:[1 2])");
    }
}
