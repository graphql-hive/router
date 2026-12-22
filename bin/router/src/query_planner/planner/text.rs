//! Reading printed or written GraphQL text without parsing it: strings, brackets and `@defer`.

/// The index of the closing quote of the string starting at `i` (block strings too)
pub(crate) fn skip_string(b: &[u8], i: usize) -> usize {
    if b[i..].starts_with(b"\"\"\"") {
        let mut j = i + 3;
        while j < b.len() && !b[j..].starts_with(b"\"\"\"") {
            // the only escape in a block string is \"""
            j += if b[j..].starts_with(b"\\\"\"\"") {
                4
            } else {
                1
            };
        }
        return (j + 2).min(b.len());
    }
    let mut j = i + 1;
    while j < b.len() && b[j] != b'"' {
        j += if b[j] == b'\\' { 2 } else { 1 };
    }
    j
}

/// Where the bracket opened before `s` closes (strings skipped)
pub(crate) fn matching(s: &str, open: u8, close: u8) -> Option<usize> {
    let b = s.as_bytes();
    let (mut depth, mut i) = (0usize, 0);
    while i < b.len() {
        match b[i] {
            b'"' => i = skip_string(b, i),
            c if c == open => depth += 1,
            c if c == close => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// `s` split at `sep` outside brackets and strings
pub(crate) fn split_top(s: &str, sep: u8) -> Vec<&str> {
    let b = s.as_bytes();
    let (mut out, mut depth, mut start, mut i) = (Vec::new(), 0i32, 0, 0);
    while i < b.len() {
        match b[i] {
            b'"' => i = skip_string(b, i),
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// The `@defer` of a fragment's directives
struct DeferArgs<'t> {
    label: Option<Box<str>>,
    /// The `if:` variable
    if_var: Option<&'t str>,
    /// `@defer` is the only one of `@defer`, `@include` and `@skip` there
    alone: bool,
}

/// The `@defer` in a fragment's directives: its label and `if:` variable. `None` without one,
/// or with `if: false`.
pub(crate) fn defer_dir(text: &str) -> Option<(Option<Box<str>>, Option<&str>)> {
    defer_args(text).map(|d| (d.label, d.if_var))
}

/// Only `@defer` on it (and directives only the router knows), without `if: false`
pub(crate) fn bare_defer(text: &str) -> bool {
    defer_args(text).is_some_and(|d| d.alone)
}

/// The `@defer` of `text`, a fragment's directives. `None`: no `@defer`, or `if: false`. Read
/// token by token: a label may hold anything, `null` included.
fn defer_args(text: &str) -> Option<DeferArgs<'_>> {
    use graphql_tools::lex::{Lex, Tk};
    let mut lx = Lex::new(text);
    let mut dirs = 0;
    let mut found = None;
    while lx.tk != Tk::Eof {
        if lx.tk != Tk::Punct(b'@') {
            lx.bump();
            continue;
        }
        lx.bump();
        let defer = lx.is("defer");
        // only `@defer`, `@include` and `@skip` count, every other directive is left out
        if defer || lx.is("include") || lx.is("skip") {
            dirs += 1;
        }
        lx.bump();
        // the first `@defer` has the arguments, a later one only counts
        if !defer || found.is_some() {
            continue;
        }
        if lx.tk != Tk::Punct(b'(') {
            found = Some((None, None));
            continue;
        }
        lx.bump();
        let (mut label, mut var) = (None, None);
        while lx.tk == Tk::Name {
            let name = lx.text();
            lx.bump();
            if lx.tk != Tk::Punct(b':') {
                return None;
            }
            lx.bump();
            match (name, lx.tk) {
                ("label", Tk::Str) => {
                    label = Some(graphql_tools::unquote(&text[lx.start..lx.end]).into())
                }
                ("if", Tk::Name) if lx.is("false") => return None,
                ("if", Tk::Punct(b'$')) => {
                    lx.bump();
                    var = Some(lx.text());
                }
                _ => {}
            }
            lx.skip_group();
        }
        found = Some((label, var));
    }
    let (label, if_var) = found?;
    Some(DeferArgs {
        label,
        if_var,
        alone: dirs == 1,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn defer_args_read_by_token() {
        use super::{bare_defer, defer_dir};
        let d =
            |t: &str| defer_dir(t).map(|(l, v)| (l.map(|l| l.to_string()), v.map(str::to_string)));
        assert_eq!(d("@defer"), Some((None, None)));
        assert_eq!(d("@defer(label: null)"), Some((None, None)));
        assert_eq!(
            d(r#"@defer(label: "a)b")"#),
            Some((Some("a)b".into()), None))
        );
        assert_eq!(
            d(r#"@defer(label: "a\"b")"#),
            Some((Some("a\"b".into()), None))
        );
        assert_eq!(d("@defer(if: $label)"), Some((None, Some("label".into()))));
        assert_eq!(
            d(r#"@defer(label: "if: false", if: $d)"#),
            Some((Some("if: false".into()), Some("d".into())))
        );
        assert_eq!(d("@defer(if: false)"), None);
        assert_eq!(d("@skip(if: $defer)"), None);
        assert!(bare_defer(r#"@defer(label: "@x")"#));
        assert!(!bare_defer("@defer @skip(if: $s)"));
        assert!(!bare_defer("@defer(if: false)"));
    }
}
