//! Text helpers: operation text for waves and @fromContext groups, @defer arguments, JSON strings.

use super::*;

/// Appends `tpl` with the wave number `w` where it has `\u{1}`
pub(super) fn push_wave(s: &mut String, tpl: &str, w: usize) {
    let mut parts = tpl.split('\u{1}');
    s.push_str(parts.next().unwrap_or(""));
    let mut digits = itoa::Buffer::new();
    let w = digits.format(w);
    for part in parts {
        s.push_str(w);
        s.push_str(part);
    }
}

/// An entity request (`query(<defs>){<fields>}<fragments>`) split for copies per wave, see
/// `CtxReq`
#[derive(Default)]
pub(super) struct CtxTemplate {
    /// The variable definitions every copy shares
    pub(super) shared: String,
    /// The variable definitions each copy gets its own of
    pub(super) defs: String,
    pub(super) fields: String,
    pub(super) frags: String,
}

/// The copied parts of `text`, an entity request. `grouped` are the variables each copy gets
/// its own of. `None` when the text isn't of that shape.
pub(super) fn ctx_template(text: &str, grouped: &[String]) -> Option<CtxTemplate> {
    let rest = text.strip_prefix("query(")?;
    let close = matching(rest, b'(', b')')?;
    let (defs, rest) = (&rest[..close], rest[close + 1..].strip_prefix('{')?);
    let close = matching(rest, b'{', b'}')?;
    let (fields, frags) = (&rest[..close], &rest[close + 1..]);
    let frag_names = fragment_names(frags);
    let (mut shared, mut copied) = (Vec::new(), Vec::new());
    for def in split_top(defs, b',') {
        let name = def.strip_prefix('$')?.split(':').next()?;
        if grouped.iter().any(|g| g == name) {
            copied.push(format!("${name}_\u{1}{}", &def[1 + name.len()..]));
            continue;
        }
        // a variable named like a copy (`$representations_0`) would be declared twice: no
        // copies, a request per group
        let copy_of = name
            .rsplit_once('_')
            .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if copy_of.is_some_and(|(base, _)| grouped.iter().any(|g| g == base)) {
            return None;
        }
        shared.push(def.to_string());
    }
    let mut out_fields = Vec::new();
    for field in split_top(fields, b' ') {
        // `_e3:_entities(...)` or `_entities(...)`
        let (key, call) = match field.split_once(':') {
            Some((k, c)) if !k.contains('(') => (k, c),
            _ => ("_entities", field),
        };
        out_fields.push(format!(
            "{key}_\u{1}:{}",
            wave_names(call, grouped, &frag_names)
        ));
    }
    Some(CtxTemplate {
        shared: shared.join(","),
        defs: copied.join(","),
        fields: out_fields.join(" "),
        frags: wave_names(frags, grouped, &frag_names),
    })
}

/// `text`, an entity request, without the `... on T` parts for the types of `all` other
/// than `name` (quoted) and without the fragments and variable definitions that leaves unused.
pub(super) fn only_types(text: &str, reps: &str, name: &[u8], all: &[&[u8]]) -> Option<String> {
    let call = format!("_entities(representations:${reps}){{");
    let at = find_outside_strings(text, &call)? + call.len();
    let close = at + matching(&text[at..], b'{', b'}')?;
    // `...on T{…}` has a space at the top: put the pieces back together
    let inner = &text[at..close];
    let mut items: Vec<&str> = Vec::new();
    let mut glue = false;
    for piece in split_top(inner, b' ') {
        match items.last_mut() {
            Some(last) if glue => {
                let start = last.as_ptr() as usize - inner.as_ptr() as usize;
                let end = piece.as_ptr() as usize - inner.as_ptr() as usize + piece.len();
                *last = &inner[start..end];
            }
            _ => items.push(piece),
        }
        glue = piece == "...on";
    }
    let kept: Vec<&str> = items
        .into_iter()
        .filter(|item| {
            let Some(rest) = item.strip_prefix("...on ") else {
                return true;
            };
            let ty = quoted(&rest[..rest.find(['{', ' ']).unwrap_or(rest.len())]);
            name == &*ty || !all.contains(&&*ty)
        })
        .collect();
    let body = format!("{}{}{}", &text[..at], kept.join(" "), &text[close..]);
    // drop definitions of what's no longer used
    let rest = body.strip_prefix("query(")?;
    let end = matching(rest, b'(', b')')?;
    let after = used_fragments(&rest[end + 1..])?;
    let after = after.as_str();
    let defs: Vec<&str> = split_top(&rest[..end], b',')
        .into_iter()
        .filter(|d| {
            let n = d.trim_start_matches('$').split(':').next().unwrap_or("");
            uses_var(after, n)
        })
        .collect();
    Some(if defs.is_empty() {
        format!("query{after}")
    } else {
        format!("query({}){after}", defs.join(","))
    })
}

/// Where `pat` first shows up in `s`, skipping strings (a variable's default can hold the
/// same text)
fn find_outside_strings(s: &str, pat: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'"' {
            i = skip_string(b, i) + 1;
            continue;
        }
        if b[i..].starts_with(pat.as_bytes()) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// `s`, an operation's selection set and the fragment definitions after it, without the
/// fragments nothing spreads any more (an unused one makes the request invalid)
fn used_fragments(s: &str) -> Option<String> {
    let op_end = 2 + matching(s.get(1..)?, b'{', b'}')?;
    let (op, mut rest) = s.split_at(op_end);
    // (name, definition with the space in front of it)
    let mut defs = Vec::new();
    while !rest.trim_start().is_empty() {
        let start = rest.len() - rest.trim_start().len();
        let open = start + rest[start..].find('{')?;
        let close = open + 1 + matching(&rest[open + 1..], b'{', b'}')?;
        let name = rest[start..].strip_prefix("fragment ")?.split(' ').next()?;
        defs.push((name, &rest[..=close]));
        rest = &rest[close + 1..];
    }
    // what the operation reaches, through the fragments it reaches too
    let mut kept = vec![false; defs.len()];
    let mut reached = vec![op];
    while let Some(from) = reached.pop() {
        for (i, &(name, def)) in defs.iter().enumerate() {
            if !kept[i] && spreads(from, name) {
                kept[i] = true;
                reached.push(def);
            }
        }
    }
    let mut out = op.to_string();
    for (&(_, def), _) in defs.iter().zip(&kept).filter(|(_, &k)| k) {
        out.push_str(def);
    }
    Some(out)
}

/// Whether `text` has `...name` (the whole name); one inside a string isn't one
fn spreads(text: &str, name: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'"' {
            i = skip_string(b, i) + 1;
            continue;
        }
        if !b[i..].starts_with(b"...") {
            i += 1;
            continue;
        }
        let rest = text[i + 3..].trim_start();
        let whole =
            |after: &str| !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        if rest.strip_prefix(name).is_some_and(whole) {
            return true;
        }
        i += 3;
    }
    false
}

/// Whether `text` has `$name` (the whole name); a `$` inside a string (`"$s"`) isn't one
pub(super) fn uses_var(text: &str, name: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => i = skip_string(b, i),
            b'$' => {
                // `$ x` is legal too
                let rest =
                    text[i + 1..].trim_start_matches([' ', '\t', '\n', '\r', ',', '\u{feff}']);
                if rest.strip_prefix(name).is_some_and(|after| {
                    !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                }) {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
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

/// `s` split at `sep` outside brackets and strings
pub(super) fn split_top(s: &str, sep: u8) -> Vec<&str> {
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

/// `fragment ` at `i` starts a definition: only outside every selection set, since inside
/// one it's just a field named `fragment`
fn defines_fragment(s: &str, i: usize, depth: i32) -> bool {
    depth == 0 && s[i..].starts_with("fragment ") && (i == 0 || s.as_bytes()[i - 1] == b' ')
}

/// The names of the fragments defined in `s`, skipping what's inside strings
fn fragment_names(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let (mut out, mut i, mut depth) = (Vec::new(), 0, 0i32);
    while i < b.len() {
        match b[i] {
            b'"' => {
                i = skip_string(b, i) + 1;
                continue;
            }
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        if b[i] == b'f' && defines_fragment(s, i, depth) {
            let rest = &s[i + 9..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            out.push(&rest[..end]);
        }
        i += 1;
    }
    out
}

/// `s` with each `$v` of `grouped` and each fragment of `frags` (spread or defined) given
/// the wave mark
pub(super) fn wave_names(s: &str, grouped: &[String], frags: &[&str]) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 16);
    let (mut i, mut copied, mut depth) = (0, 0, 0i32);
    let name_at = |j: usize| {
        let end = s[j..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(s.len(), |e| j + e);
        (&s[j..end], end)
    };
    while i < b.len() {
        let mark = match b[i] {
            b'"' => {
                i = skip_string(b, i) + 1;
                continue;
            }
            b'$' => {
                let (n, end) = name_at(i + 1);
                grouped.iter().any(|g| g == n).then_some(end)
            }
            b'.' if s[i..].starts_with("...") => {
                let (n, end) = name_at(i + 3);
                frags.contains(&n).then_some(end)
            }
            b'{' | b'}' => {
                depth += if b[i] == b'{' { 1 } else { -1 };
                None
            }
            b'f' if defines_fragment(s, i, depth) => {
                let (n, end) = name_at(i + 9);
                frags.contains(&n).then_some(end)
            }
            _ => None,
        };
        match mark {
            Some(end) => {
                out.push_str(&s[copied..end]);
                out.push_str("_\u{1}");
                copied = end;
                i = end;
            }
            None => i += 1,
        }
    }
    out.push_str(&s[copied..]);
    out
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
        if lx.tk != Tk::P(b'@') {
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
        if lx.tk != Tk::P(b'(') {
            found = Some((None, None));
            continue;
        }
        lx.bump();
        let (mut label, mut var) = (None, None);
        while lx.tk == Tk::Name {
            let name = lx.text();
            lx.bump();
            if lx.tk != Tk::P(b':') {
                return None;
            }
            lx.bump();
            match (name, lx.tk) {
                ("label", Tk::Str) => {
                    label = Some(graphql_tools::unquote(&text[lx.start..lx.end]).into())
                }
                ("if", Tk::Name) if lx.is("false") => return None,
                ("if", Tk::P(b'$')) => {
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

/// `name` in quotes: a GraphQL name, which never needs a JSON escape
pub(crate) fn quoted(name: &str) -> Box<[u8]> {
    let mut q = Vec::with_capacity(name.len() + 2);
    q.push(b'"');
    q.extend_from_slice(name.as_bytes());
    q.push(b'"');
    q.into()
}

/// `"name":`, the key of a JSON object member
pub(crate) fn json_key(name: &str) -> Box<[u8]> {
    let mut key = Vec::with_capacity(name.len() + 3);
    json_string(&mut key, name);
    key.push(b':');
    key.into()
}

/// Where the first byte that needs a JSON escape is: 8 bytes at a time while none of them
/// can be, then byte by byte.
pub(super) fn next_escape(b: &[u8]) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    // a byte of `v` is 0 => its high bit in the result (bytes above it may be false hits)
    let zero = |v: u64| v.wrapping_sub(LO) & !v & HI;
    let mut i = 0;
    for chunk in b.as_chunks::<8>().0 {
        let v = u64::from_le_bytes(*chunk);
        let control = v.wrapping_sub(LO * 0x20) & !v & HI;
        if control | zero(v ^ (LO * b'"' as u64)) | zero(v ^ (LO * b'\\' as u64)) != 0 {
            break;
        }
        i += 8;
    }
    b[i..]
        .iter()
        .position(|&c| c == b'"' || c == b'\\' || c < 0x20)
        .map(|p| p + i)
}

/// Appends `s` as a JSON string
pub fn json_string(out: &mut Vec<u8>, s: &str) {
    out.reserve(s.len() + 2);
    out.push(b'"');
    let mut rest = s.as_bytes();
    // copy runs between the bytes that need an escape, not byte by byte
    while let Some(i) = next_escape(rest) {
        out.extend_from_slice(&rest[..i]);
        match rest[i] {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b => out.extend_from_slice(format!("\\u{b:04x}").as_bytes()),
        }
        rest = &rest[i + 1..];
    }
    out.extend_from_slice(rest);
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    // `fragment on` inside a string isn't a fragment named `on`: `...on` keeps its name
    #[test]
    fn fragment_words_in_strings_are_no_fragments() {
        let frags = r#"fragment F on T{p(a:"fragment on")}"#;
        assert_eq!(super::fragment_names(frags), ["F"]);
        let text = format!(
            "query($r:[_Any!]!){{_entities(representations:$r){{...on T{{...F}}}}}}{frags}"
        );
        let super::CtxTemplate { fields, frags, .. } =
            super::ctx_template(&text, &["r".to_string()]).unwrap();
        assert!(fields.contains("...on T{...F_\u{1}}"), "{fields}");
        assert!(frags.contains("fragment F_\u{1} on T"), "{frags}");
    }

    // a field named `fragment` next to a field `on` is no fragment named `on`: `...on` stays
    #[test]
    fn fragment_field_is_no_fragment() {
        let frags = "fragment F on T{tag fragment on} fragment G on T{x}";
        assert_eq!(super::fragment_names(frags), ["F", "G"]);
        let names = super::fragment_names(frags);
        let out = super::wave_names(
            "{...on T{...F}} fragment F on T{tag fragment on}",
            &[],
            &names,
        );
        assert_eq!(
            out,
            "{...on T{...F_\u{1}}} fragment F_\u{1} on T{tag fragment on}"
        );
    }

    // in a block string the only escape is \""", so a lone backslash doesn't eat the next byte
    #[test]
    fn skip_string_block_escapes() {
        let a = br#""""x\\""" y""" $real"#;
        assert_eq!(super::skip_string(a, 0), 13);
        let b = br#""""a\""""""" $real"#;
        assert_eq!(super::skip_string(b, 0), 10);
        assert!(super::uses_var(r#"f(a: """x\\""" y""", b: $real)"#, "real"));
    }

    // the lexer skips a byte order mark, so `$<BOM>x` is `$x`
    #[test]
    fn uses_var_skips_a_byte_order_mark() {
        assert!(super::uses_var("f(a:$\u{feff}x)", "x"));
    }

    // a client variable named like a group's copy turns the copies off: it'd be declared twice
    #[test]
    fn a_variable_named_like_a_copy_turns_copies_off() {
        let grouped = ["representations".to_string()];
        let text = "query($representations:[_Any!]!,$s:Int){_entities(representations:$representations){...on I{price(scale:$s)}}}";
        assert!(super::ctx_template(text, &grouped).is_some());
        let clash = text.replace("$s", "$representations_0");
        assert!(super::ctx_template(&clash, &grouped).is_none(), "{clash}");
    }

    // dropping a type's part drops the fragments only it spread, and the variables only they
    // read: an unused fragment makes the request invalid
    #[test]
    fn only_types_drops_fragments_left_unused() {
        let text = "query($r:[_Any!]!,$c:String!,$s:Int){_entities(representations:$r){...on Book{price(ctx:$c)} ...on Movie{a:related{...MF} b:related{...MF}}}} fragment MF on Movie{title(s:$s) ...ID} fragment ID on Movie{id}";
        let all: [&[u8]; 2] = [b"\"Book\"", b"\"Movie\""];
        let book = super::only_types(text, "r", all[0], &all).unwrap();
        assert_eq!(
            book,
            "query($r:[_Any!]!,$c:String!){_entities(representations:$r){...on Book{price(ctx:$c)}}}"
        );
        let movie = super::only_types(text, "r", all[1], &all).unwrap();
        assert_eq!(
            movie,
            "query($r:[_Any!]!,$s:Int){_entities(representations:$r){...on Movie{a:related{...MF} b:related{...MF}}}} fragment MF on Movie{title(s:$s) ...ID} fragment ID on Movie{id}"
        );
    }

    // a variable's default holding the same `_entities(...)` text isn't the call
    #[test]
    fn only_types_skips_the_call_text_inside_a_default() {
        let text = r#"query($r:[_Any!]!,$n:String="_entities(representations:$r){...on Movie{x}}"){_entities(representations:$r){...on Book{a(n:$n)} ...on Movie{b(n:$n)}}}"#;
        let all: [&[u8]; 2] = [b"\"Book\"", b"\"Movie\""];
        let book = super::only_types(text, "r", all[0], &all).unwrap();
        assert_eq!(
            book,
            r#"query($r:[_Any!]!,$n:String="_entities(representations:$r){...on Movie{x}}"){_entities(representations:$r){...on Book{a(n:$n)}}}"#
        );
    }

    #[test]
    fn uses_var_with_space_after_dollar() {
        assert!(super::uses_var("{f(a:$ x)}", "x"));
        assert!(!super::uses_var("{f(a:$ xy)}", "x"));
    }
}
