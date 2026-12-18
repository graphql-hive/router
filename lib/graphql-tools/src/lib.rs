//! GraphQL documents that borrow from the text they were read from: operations ([`doc`]) and
//! schemas ([`sdl`]), on one lexer ([`lex`]), and operation [`validation`] against a schema.

pub mod doc;
pub mod lex;
pub mod sdl;
pub mod validation;

#[cfg(test)]
mod parser_whitespace_tests;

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
    block_value(&raw[3..raw.len() - 3])
}

/// What a block string's inside stands for: `\"""` is `"""`, lines split on `\n`, `\r\n` or a
/// lone `\r`, the common indent (spaces and tabs only, over the lines after the first that
/// aren't blank) goes from every line after the first, so do blank lines at the start and end
pub fn block_value(raw: &str) -> String {
    let raw = raw
        .replace("\\\"\"\"", "\"\"\"")
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let lines: Vec<&str> = raw.split('\n').collect();
    let indent = |l: &str| l.len() - l.trim_start_matches([' ', '\t']).len();
    let common = lines[1..]
        .iter()
        .filter(|l| indent(l) < l.len())
        .map(|l| indent(l))
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .enumerate()
        .map(|(n, l)| if n == 0 { l } else { &l[common.min(l.len())..] })
        .collect();
    let blank = |l: &&str| l.trim_matches([' ', '\t']).is_empty();
    let first = lines.iter().position(|l| !blank(l)).unwrap_or(lines.len());
    let last = lines
        .iter()
        .rposition(|l| !blank(l))
        .map_or(first, |n| n + 1);
    lines[first..last].join("\n")
}

#[cfg(test)]
mod tests {
    use super::unquote;

    #[test]
    fn block_string_splits_on_a_lone_cr() {
        assert_eq!(unquote("\"\"\"\n  x\r  y\n\"\"\""), "x\ny");
    }

    // a whitespace-only line shorter than the common indent comes out empty
    #[test]
    fn block_string_short_blank_line_goes_empty() {
        assert_eq!(unquote("\"\"\"\n  x\n \n  y\n\"\"\""), "x\n\ny");
    }

    // only spaces and tabs are indent: a no-break space isn't, so nothing's common here
    #[test]
    fn block_string_keeps_unicode_whitespace() {
        assert_eq!(unquote("\"\"\"\n  x\n\u{a0} y\n\"\"\""), "  x\n\u{a0} y");
    }
}
