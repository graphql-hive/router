// graphql-tools conventions for what ends up in error messages: line and column of a token,
// how values print, how strings unescape.

use super::doc::Value;
use std::borrow::Cow;
use std::fmt::Write;

/// Line and column (1-based) of each offset, counted the way graphql-tools' tokenizer counts:
/// a tab is 8 columns, `\r` and a BOM are none, a string counts chars, a comment ends at `\r`
/// or `\n`. Offsets are token starts. One pass for all of them.
pub fn positions(src: &str, offs: &[u32]) -> Vec<(usize, usize)> {
    let mut out = vec![(0, 0); offs.len()];
    let mut order: Vec<usize> = (0..offs.len()).collect();
    order.sort_by_key(|&i| offs[i]);
    let mut next = 0;
    let (mut line, mut col) = (1usize, 1usize);
    let b = src.as_bytes();
    let mut i = 0;
    loop {
        // skip whitespace and comments
        while let Some(c) = src[i..].chars().next() {
            match c {
                '\u{feff}' | '\r' => {}
                '\t' => col += 8,
                '\n' => {
                    line += 1;
                    col = 1;
                }
                ' ' | ',' => col += 1,
                '#' => {
                    let rest = &src[i..];
                    match rest.find(['\r', '\n']) {
                        Some(e) => {
                            i += e + 1;
                            line += 1;
                            col = 1;
                        }
                        None => i = src.len(),
                    }
                    continue;
                }
                _ => break,
            }
            i += c.len_utf8();
        }
        while next < order.len() && offs[order[next]] as usize <= i {
            out[order[next]] = (line, col);
            next += 1;
        }
        if next == order.len() || i >= b.len() {
            break;
        }
        i = token(src, i, &mut line, &mut col);
    }
    for &k in &order[next..] {
        out[k] = (line, col);
    }
    out
}

// Steps over one token, returns where it ends.
fn token(src: &str, i: usize, line: &mut usize, col: &mut usize) -> usize {
    let b = src.as_bytes();
    let rest = &src[i..];
    match b[i] {
        b'"' if rest.starts_with("\"\"\"") => {
            let tail = &rest[3..];
            let mut len = rest.len();
            for (e, _) in tail.match_indices("\"\"\"") {
                if !tail[..e].ends_with('\\') {
                    len = e + 6;
                    break;
                }
            }
            let val = &rest[..len];
            let lines = val.bytes().filter(|&x| x == b'\n').count();
            *line += lines;
            if lines > 0 {
                let from = val.rfind('\n').unwrap() + 1;
                *col = val[from..].chars().count() + 1;
            } else {
                *col += val.chars().count();
            }
            i + len
        }
        b'"' => {
            let mut n = 1;
            let mut escaped = false;
            for (idx, c) in rest.char_indices().skip(1) {
                n += 1;
                if c == '"' && !escaped {
                    *col += n;
                    return i + idx + 1;
                }
                escaped = !escaped && c == '\\';
            }
            src.len()
        }
        b'.' if rest.starts_with("...") => {
            *col += 3;
            i + 3
        }
        b'_' | b'a'..=b'z' | b'A'..=b'Z' => {
            let n = rest
                .bytes()
                .position(|c| !(c.is_ascii_alphanumeric() || c == b'_'))
                .unwrap_or(rest.len());
            *col += n;
            i + n
        }
        b'-' | b'0'..=b'9' => {
            let n = rest
                .bytes()
                .skip(1)
                .position(|c| {
                    matches!(
                        c,
                        b' ' | b'\n'
                            | b'\r'
                            | b'\t'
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
                    )
                })
                .map_or(rest.len(), |p| p + 1);
            *col += n;
            i + n
        }
        _ => {
            let n = rest.chars().next().map_or(1, char::len_utf8);
            *col += 1;
            i + n
        }
    }
}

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

/// Prints a value the way graphql-tools' `Display` does.
pub fn value(v: &Value, out: &mut String) {
    match v {
        Value::Var(n) => {
            out.push('$');
            out.push_str(n);
        }
        Value::Int(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Float(f) => {
            let _ = write!(out, "{f}");
        }
        Value::Str(raw) => quoted(&unquote(raw), out),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Null => out.push_str("null"),
        Value::Enum(n) => out.push_str(n),
        Value::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                value(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (i, (k, item)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(k);
                out.push_str(": ");
                value(item, out);
            }
            out.push('}');
        }
    }
}

pub fn value_string(v: &Value) -> String {
    let mut s = String::new();
    value(v, &mut s);
    s
}

// graphql-tools' write_quoted, at indent 0 (values never print nested deeper)
fn quoted(s: &str, out: &mut String) {
    let mut has_newline = false;
    let mut has_nonprintable = false;
    for c in s.chars() {
        match c {
            '\n' => has_newline = true,
            '\r' | '\t' | '\u{0020}'..='\u{FFFF}' => {}
            _ => has_nonprintable = true,
        }
    }
    if !has_newline || has_nonprintable {
        out.push('"');
        for c in s.chars() {
            match c {
                '\r' => out.push_str(r"\r"),
                '\n' => out.push_str(r"\n"),
                '\t' => out.push_str(r"\t"),
                '"' => out.push_str("\\\""),
                '\\' => out.push_str(r"\\"),
                '\u{0020}'..='\u{FFFF}' => out.push(c),
                _ => {
                    let _ = write!(out, "\\u{:04}", c as u32);
                }
            }
        }
        out.push('"');
        return;
    }
    out.push_str(r#"""""#);
    out.push('\n');
    for line in s.lines() {
        if !line.trim().is_empty() {
            out.push_str("  ");
            out.push_str(&line.replace(r#"""""#, r#"\""""#));
        }
        out.push('\n');
    }
    out.push_str(r#"""""#);
}

/// graphql-tools' `Value::compare`: object fields in any order, strings by what they stand for.
pub fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => a == b,
        (Value::Str(a), Value::Str(b)) => a == b || unquote(a) == unquote(b),
        (Value::Enum(a), Value::Enum(b)) => a == b,
        (Value::Var(a), Value::Var(b)) => a == b,
        (Value::List(a), Value::List(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            if a.len() != b.len() {
                return false;
            }
            let mut matched = vec![false; b.len()];
            for (ka, va) in a {
                let found = b
                    .iter()
                    .enumerate()
                    .position(|(i, (kb, vb))| !matched[i] && ka == kb && same_value(va, vb));
                match found {
                    Some(i) => matched[i] = true,
                    None => return false,
                }
            }
            true
        }
        _ => false,
    }
}

/// Every `$variable` in a value, in order.
pub fn vars_in<'a>(v: &Value<'a>, out: &mut Vec<&'a str>) {
    match v {
        Value::Var(n) => out.push(n),
        Value::List(items) => items.iter().for_each(|i| vars_in(i, out)),
        Value::Object(fields) => fields.iter().for_each(|(_, i)| vars_in(i, out)),
        _ => {}
    }
}
