//! GraphQL documents that borrow from the text they were read from: operations ([`doc`]) and
//! schemas ([`sdl`]), on one lexer ([`lex`]), and operation [`validation`] against a schema.

pub mod doc;
pub mod lex;
pub mod sdl;
pub mod validation;

use std::borrow::Cow;

/// The string a string token stands for.
pub fn unquote(raw: &str) -> Cow<'_, str> {
    if raw.starts_with("\"\"\"") {
        return Cow::Owned(unquote_block(raw));
    }
    let inner = &raw[1..raw.len() - 1];
    if !inner.contains('\\') {
        return Cow::Borrowed(inner);
    }
    let mut res = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            res.push(c);
            continue;
        }
        match chars.next() {
            Some(c @ ('"' | '\\' | '/')) => res.push(c),
            // graphql-tools turns \b into U+0010, kept for the same messages
            Some('b') => res.push('\u{0010}'),
            Some('f') => res.push('\u{000C}'),
            Some('n') => res.push('\n'),
            Some('r') => res.push('\r'),
            Some('t') => res.push('\t'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    res.push(c);
                }
            }
            _ => {}
        }
    }
    Cow::Owned(res)
}

fn unquote_block(raw: &str) -> String {
    let lines = raw[3..raw.len() - 3].lines();
    let mut common_indent = usize::MAX;
    let mut first = None;
    let mut last = 0;
    for (idx, line) in lines.clone().enumerate() {
        let indent = line.len() - line.trim_start().len();
        if indent == line.len() {
            continue;
        }
        first.get_or_insert(idx);
        last = idx;
        if idx != 0 {
            common_indent = common_indent.min(indent);
        }
    }
    let Some(first) = first else {
        return String::new();
    };
    let mut out = String::new();
    let picked = lines
        .enumerate()
        .skip(first)
        .take(last - first + 1)
        .map(|(idx, line)| {
            if idx != 0 && line.len() >= common_indent {
                &line[common_indent..]
            } else {
                line
            }
        })
        .map(|x| x.replace(r#"\""""#, r#"""""#));
    for (n, line) in picked.enumerate() {
        if n > 0 {
            out.push('\n');
        }
        out.push_str(&line);
    }
    out
}
