//! Turns hard-coded field argument values into variables, so `{ user(id: "1") }` and
//! `{ user(id: "2") }` both plan as `query($_v0: ID!) { user(id: $_v0) }` and share one plan.
//! See `query_planner.arguments_to_variables` in the config.
//!
//! Works on the client's text: each extracted literal is swapped for its variable, everything
//! else stays as the client wrote it, and the new variables go into the operation's header.
//! Only field arguments are touched; directive arguments stay, the planner reads
//! `@skip`/`@include`/`@defer` as written.

use sonic_rs::Value as Json;

use super::doc::{Def, Doc, Op, OpKind, Range, Sel, Ty, Value};
use super::lex::{Lex, Tk};
use crate::query_planner::state::supergraph_state::SupergraphState;
use graphql_tools::validation::fmt::vars_in;

/// A hard-coded argument value turned into a variable
#[derive(Debug, Clone)]
pub struct ExtractedArgument {
    pub name: String,
    pub value: Json,
    /// Where the value was written, like `Query.user(id:)`. The client never wrote `$_v0`, so
    /// errors about its value point here instead.
    pub argument: String,
}

/// The text to plan and the values its new variables hold
pub struct Extracted {
    pub text: String,
    pub arguments: Vec<ExtractedArgument>,
}

/// `None` when there's nothing to extract
pub fn extract(
    doc: &Doc<'_>,
    op: &Op<'_>,
    root_type: &str,
    supergraph: &SupergraphState,
) -> Option<Extracted> {
    let mut extractor = Extractor {
        doc,
        supergraph,
        client_variables: doc.vars(op.vars).iter().map(|v| v.name).collect(),
        next_index: 0,
        found: Vec::new(),
        by_literal: std::collections::HashMap::new(),
        edits: Vec::new(),
        seen: Vec::new(),
    };
    extractor.set(op.set, root_type);
    if extractor.found.is_empty() {
        return None;
    }
    let definitions: Vec<String> = extractor
        .found
        .iter()
        .map(|found| format!("${}: {}", found.name, found.ty))
        .collect();
    extractor
        .edits
        .push(header(doc, op, &definitions.join(", "))?);
    // the other operations go: the new variables would be undefined in the fragments they
    // share. A definition ends where the next one starts.
    for Range { start, end } in dropped_operations(doc, op) {
        extractor
            .edits
            .push((start as usize, end as usize, String::new()));
    }
    extractor.edits.sort_by_key(|(at, ..)| *at);

    let mut text = String::with_capacity(doc.src.len() + 64);
    let mut done = 0;
    for (start, end, replacement) in &extractor.edits {
        text.push_str(&doc.src[done..*start]);
        text.push_str(replacement);
        done = *end;
    }
    text.push_str(&doc.src[done..]);
    let arguments = extractor
        .found
        .into_iter()
        .map(|found| ExtractedArgument {
            name: found.name,
            value: found.value,
            argument: found.argument,
        })
        .collect();
    Some(Extracted { text, arguments })
}

/// Byte ranges the rewrite leaves out, in document order.
pub(crate) fn dropped_operations<'d>(
    doc: &'d Doc<'_>,
    op: &Op<'_>,
) -> impl Iterator<Item = Range> + 'd {
    let keep = op.pos;
    doc.defs.iter().enumerate().filter_map(move |(i, def)| {
        let Def::Op(n) = *def else { return None };
        let start = doc.ops[n as usize].pos;
        if start == keep {
            return None;
        }
        let end = match doc.defs.get(i + 1).copied() {
            Some(Def::Op(n)) => doc.ops[n as usize].pos,
            Some(Def::Frag(n)) => doc.frags[n as usize].pos,
            None => doc.src.len() as u32,
        };
        Some(Range::new(start, end))
    })
}

struct Found<'d> {
    name: String,
    ty: &'d Ty<'d>,
    value: Json,
    argument: String,
}

struct Extractor<'d, 'a> {
    doc: &'d Doc<'a>,
    supergraph: &'d SupergraphState<'d>,
    client_variables: Vec<&'a str>,
    next_index: usize,
    found: Vec<Found<'d>>,
    /// (type, the literal by what it stands for: `literal_key`) -> its spot in `found`
    by_literal: std::collections::HashMap<String, usize>,
    /// (start, end, replacement) byte ranges of the text
    edits: Vec<(usize, usize, String)>,
    /// fragments already rewritten, a fragment's text is the same wherever it's spread
    seen: Vec<&'a str>,
}

impl<'d, 'a> Extractor<'d, 'a> {
    fn set(&mut self, set: Range, parent_type: &str) {
        let doc = self.doc;
        for &sel in doc.set(set) {
            // `@skip(if: true)` never runs, its values aren't the request's
            if always_skipped(doc, sel) {
                continue;
            }
            match sel {
                Sel::Field(i) => self.field(i as usize, parent_type),
                Sel::Inline(i) => {
                    let inline = &doc.inlines[i as usize];
                    self.set(inline.set, inline.cond.unwrap_or(parent_type));
                }
                Sel::Spread(i) => {
                    let name = doc.spreads[i as usize].name;
                    if self.seen.contains(&name) {
                        continue;
                    }
                    self.seen.push(name);
                    if let Some(fragment) = doc.frags.iter().rfind(|f| f.name == name) {
                        self.set(fragment.set, fragment.cond);
                    }
                }
            }
        }
    }

    fn field(&mut self, i: usize, parent_type: &str) {
        let doc = self.doc;
        let field = &doc.fields[i];
        let supergraph = self.supergraph;
        let Some(definition) = supergraph
            .definitions
            .get(parent_type)
            .and_then(|def| def.fields().get(field.name))
        else {
            return;
        };
        let args = doc.args(field.args);
        // only the extracted values are written again, the rest is copied as the client wrote it
        let mut spans = None;
        for (n, arg) in args.iter().enumerate() {
            let Some(ty) = definition.argument_type(arg.name) else {
                continue;
            };
            // `{ id: $id, name: "a" }` stays as it is, pulling out the literal parts one by one
            // isn't worth it
            let mut vars = Vec::new();
            vars_in(&arg.value, &mut vars);
            if !vars.is_empty() {
                continue;
            }
            let spans = spans.get_or_insert_with(|| value_spans(doc.src, field.args_span));
            let Some(&(start, end)) = spans.get(n) else {
                continue;
            };
            let argument = || format!("{parent_type}.{}({}:)", field.name, arg.name);
            let name = self.variable_for(ty, &arg.value, argument);
            // `a:"x"b:"y"` has no gap between the values, `$_v0b` would be one name
            let glued = doc
                .src
                .as_bytes()
                .get(end)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
            let gap = if glued { " " } else { "" };
            self.edits.push((start, end, format!("${name}{gap}")));
        }
        if !field.set.is_empty() {
            self.set(field.set, definition.field_type.inner());
        }
    }

    /// Equal values of the same type share a variable, so two fields with the same arguments
    /// still read as the same field
    fn variable_for(
        &mut self,
        ty: &'d Ty<'d>,
        value: &'d Value<'a>,
        argument: impl FnOnce() -> String,
    ) -> String {
        // by what they stand for, not how they're written: `"a"` and `"""a"""` are one value,
        // `{a: 1, b: 2}` and `{b: 2, a: 1}` too, `"a\n"` and `"a"` aren't
        let mut key = format!("{ty} ");
        literal_key(self.doc, value, &mut key);
        if let Some(&at) = self.by_literal.get(&key) {
            return self.found[at].name.clone();
        }
        self.by_literal.insert(key, self.found.len());
        let name = loop {
            let name = format!("_v{}", self.next_index);
            self.next_index += 1;
            if !self.client_variables.contains(&name.as_str()) {
                break name;
            }
        };
        self.found.push(Found {
            name: name.clone(),
            ty,
            value: json(self.doc, value),
            argument: argument(),
        });
        name
    }
}

fn always_skipped(doc: &Doc<'_>, sel: Sel) -> bool {
    doc.sel_dirs(sel).iter().any(|d| {
        let literal = |b| {
            doc.args(d.args)
                .iter()
                .any(|a| a.name == "if" && matches!(a.value, Value::Bool(v) if v == b))
        };
        match d.name {
            "skip" => literal(true),
            "include" => literal(false),
            _ => false,
        }
    })
}

/// A literal by what it stands for, onto `out`: equal for equal values. Strings decoded (the
/// parser did that already), floats by their bits (`0.0` and `-0.0` are two values), object
/// fields in any order. Each part says how long it is or where it ends, so two values never
/// run together into a third.
fn literal_key(doc: &Doc<'_>, value: &Value<'_>, out: &mut String) {
    use std::fmt::Write;
    match value {
        Value::Null | Value::Var(_) => out.push('n'),
        Value::Bool(b) => out.push(if *b { 't' } else { 'f' }),
        Value::Int(n) => {
            let _ = write!(out, "i{n};");
        }
        Value::Float(f) => {
            let _ = write!(out, "d{};", f.to_bits());
        }
        Value::Str(raw) => {
            let text = doc.string(raw);
            let _ = write!(out, "s{}:{text}", text.len());
        }
        Value::Enum(name) => {
            let _ = write!(out, "e{}:{name}", name.len());
        }
        Value::List(items) => {
            out.push('[');
            items.iter().for_each(|item| literal_key(doc, item, out));
            out.push(']');
        }
        Value::Object(fields) => {
            let mut members: Vec<String> = fields
                .iter()
                .map(|(name, item)| {
                    let mut member = format!("{}:{name}", name.len());
                    literal_key(doc, item, &mut member);
                    member
                })
                .collect();
            members.sort_unstable();
            out.push('{');
            members.iter().for_each(|m| out.push_str(m));
            out.push('}');
        }
    }
}

/// Where each argument's value is, in the text of a field's `(...)`
fn value_spans(src: &str, span: Range) -> Vec<(usize, usize)> {
    let at = span.start as usize;
    let mut lx = Lex::new(&src[span.indexes()]);
    let mut spans = Vec::new();
    // the `(`
    lx.bump();
    while lx.tk == Tk::Name {
        // the name and the `:`
        lx.bump();
        lx.bump();
        let from = at + lx.start;
        match lx.tk {
            Tk::Punct(b'[') | Tk::Punct(b'{') => lx.skip_group(),
            // `$ x` is legal
            Tk::Punct(b'$') => {
                lx.bump();
                lx.bump();
            }
            _ => lx.bump(),
        }
        spans.push((from, at + lx.prev_end()));
    }
    spans
}

/// Where the new variable definitions go: into the operation's `(...)`, or a new one after its
/// name. A shorthand `{ ... }` becomes `query(...) { ... }`.
fn header(doc: &Doc<'_>, op: &Op<'_>, definitions: &str) -> Option<(usize, usize, String)> {
    let at = op.pos as usize;
    if op.kind == OpKind::Shorthand {
        return Some((at, at, format!("query({definitions})")));
    }
    let mut lx = Lex::new(&doc.src[at..]);
    // the keyword, then the name if there is one
    lx.bump();
    if lx.tk == Tk::Name {
        lx.bump();
    }
    if lx.tk != Tk::Punct(b'(') {
        let end = at + lx.prev_end();
        return Some((end, end, format!("({definitions})")));
    }
    let mut depth = 0;
    loop {
        match lx.tk {
            Tk::Punct(b'(') => depth += 1,
            Tk::Punct(b')') if depth == 1 => {
                let close = at + lx.start;
                return Some((close, close, format!(", {definitions}")));
            }
            Tk::Punct(b')') => depth -= 1,
            Tk::Eof => return None,
            _ => {}
        }
        lx.bump();
    }
}

/// A literal as the JSON value of the variable that holds it; an enum value is its name
fn json(doc: &Doc<'_>, value: &Value<'_>) -> Json {
    match value {
        Value::Null | Value::Var(_) => Json::new_null(),
        Value::Bool(b) => Json::from(*b),
        Value::Int(n) => Json::from(*n),
        Value::Float(f) => Json::new_f64(*f).unwrap_or_default(),
        Value::Str(raw) => Json::from(doc.string(raw)),
        Value::Enum(name) => Json::from(*name),
        Value::List(items) => items
            .iter()
            .map(|item| json(doc, item))
            .collect::<Vec<_>>()
            .into(),
        // parsed from its text, so the keys keep the client's order (inserting doesn't);
        // once per operation
        Value::Object(fields) => {
            let members: Vec<String> = fields
                .iter()
                .map(|(key, item)| {
                    format!(
                        "{}:{}",
                        sonic_rs::to_string(key).unwrap_or_default(),
                        sonic_rs::to_string(&json(doc, item)).unwrap_or_default()
                    )
                })
                .collect();
            sonic_rs::from_str(&format!("{{{}}}", members.join(","))).unwrap_or_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::extract;
    use crate::query_planner::planner::doc::parse;
    use crate::query_planner::state::supergraph_state::SupergraphState;

    const SCHEMA: &str = r#"
      enum Status { ACTIVE INACTIVE }

      input Filter { status: Status, tags: [String!] }

      interface Node { id: ID! }

      type User implements Node {
        id: ID!
        name(upper: Boolean): String
        friends(first: Int!, filter: Filter): [User!]!
      }

      type Post implements Node {
        id: ID!
        title(upper: Boolean): String
      }

      type Query {
        user(id: ID!): User
        node(id: ID!): Node
        users(ids: [ID!]!, status: Status, filter: Filter): [User!]!
      }
    "#;

    fn run(query: &str) -> String {
        run_op(query, 0)
    }

    fn run_op(query: &str, op: usize) -> String {
        let supergraph = SupergraphState::new(&crate::sdl::parse(SCHEMA).unwrap());
        let doc = parse(query).unwrap();
        let Some(extracted) = extract(&doc, &doc.ops[op], "Query", &supergraph) else {
            return "<nothing>".into();
        };
        let values: Vec<String> = extracted
            .arguments
            .iter()
            .map(|a| format!("{} = {} at {}", a.name, a.value, a.argument))
            .collect();
        format!("{}\n{}", extracted.text, values.join("\n"))
    }

    #[test]
    fn scalars_enums_lists_objects_and_strings() {
        insta::assert_snapshot!(run(
            r#"{ user(id: 1) { name(upper: true) friends(first: 10, filter: { status: ACTIVE, tags: ["a\"b"] }) { id } } users(ids: "2", status: INACTIVE) { id } }"#
        ));
    }

    #[test]
    fn leaves_client_variables_alone_and_avoids_their_names() {
        insta::assert_snapshot!(run(
            r#"query Q($_v0: ID!, $first: Int!) { user(id: $_v0) { friends(first: $first, filter: { status: $_v0 }) { id } name(upper: false) } }"#
        ));
    }

    #[test]
    fn copies_share_a_variable_and_fragments_are_written_once() {
        insta::assert_snapshot!(run(
            r#"query Named { node(id: "1") { ...U ... on Post { title(upper: true) } } a: user(id: "1") { ...U } } fragment U on User { name(upper: true) }"#
        ));
    }

    #[test]
    fn skips_statically_skipped_selections() {
        assert_eq!(
            run(r#"{ a: user(id: "unused") @skip(if: true) { id } b: user(id: "used") { id } ... @include(if: false) { c: user(id: "gone") { id } } }"#),
            "query($_v0: ID!){ a: user(id: \"unused\") @skip(if: true) { id } b: user(id: $_v0) { id } ... @include(if: false) { c: user(id: \"gone\") { id } } }\n\
             _v0 = \"used\" at Query.user(id:)"
        );
    }

    #[test]
    fn other_operations_go() {
        assert_eq!(
            run_op(
                r#"query A { user(id: "1") { ...U } } query B { node(id: "2") { ...U } } fragment U on User { name(upper: true) }"#,
                1
            ),
            "query B($_v0: ID!, $_v1: Boolean) { node(id: $_v0) { ...U } } fragment U on User { name(upper: $_v1) }\n\
             _v0 = \"2\" at Query.node(id:)\n_v1 = true at User.name(upper:)"
        );
    }

    #[test]
    fn comments_after_the_name_stay_comments() {
        assert_eq!(
            run("query GetUser # c\n{ user(id: \"1\") { id } }"),
            "query GetUser($_v0: ID!) # c\n{ user(id: $_v0) { id } }\n_v0 = \"1\" at Query.user(id:)"
        );
        assert_eq!(
            run("query # c\n{ user(id: \"1\") { id } }"),
            "query($_v0: ID!) # c\n{ user(id: $_v0) { id } }\n_v0 = \"1\" at Query.user(id:)"
        );
    }

    #[test]
    fn glued_values_stay_separate_names() {
        let out = run(r#"{ users(ids:"x"status:ACTIVE) { id } }"#);
        let text = out.lines().next().unwrap();
        assert!(text.contains("ids:$_v0 status:$_v1"), "{out}");
        assert!(
            crate::query_planner::planner::doc::parse(text).is_ok(),
            "{out}"
        );
    }

    #[test]
    fn zero_and_negative_zero_are_two_values() {
        let out =
            run("{ a: user(id: 0.0) { id } b: user(id: -0.0) { id } c: user(id: 0.0) { id } }");
        assert!(
            out.contains("a: user(id: $_v0)")
                && out.contains("b: user(id: $_v1)")
                && out.contains("c: user(id: $_v0)"),
            "{out}"
        );
    }

    // strings by their value: a trailing newline makes another value
    #[test]
    fn strings_differing_by_a_trailing_newline() {
        assert_eq!(
            run(r#"{ a: user(id: "x\ny") { id } b: user(id: "x\ny\n") { id } }"#),
            "query($_v0: ID!, $_v1: ID!){ a: user(id: $_v0) { id } b: user(id: $_v1) { id } }\n\
             _v0 = \"x\\ny\" at Query.user(id:)\n_v1 = \"x\\ny\\n\" at Query.user(id:)"
        );
    }

    // a string by what it stands for, however it's written
    #[test]
    fn escaped_and_block_strings_share_a_variable() {
        let out = run(
            r#"{ a: user(id: "\u0061b") { id } b: user(id: "ab") { id } c: user(id: """ab""") { id } d: user(id: "a") { id } }"#,
        );
        assert!(
            out.contains("a: user(id: $_v0)")
                && out.contains("b: user(id: $_v0)")
                && out.contains("c: user(id: $_v0)")
                && out.contains("d: user(id: $_v1)"),
            "{out}"
        );
    }

    // objects in any key order are one value, so the two fields still read as one
    #[test]
    fn objects_in_any_key_order_share_a_variable() {
        let out = run(
            r#"{ a: users(ids: [], filter: { status: ACTIVE, tags: ["t"] }) { id } b: users(ids: [], filter: { tags: ["t"], status: ACTIVE }) { id } }"#,
        );
        assert!(
            out.contains("a: users(ids: $_v0, filter: $_v1)")
                && out.contains("b: users(ids: $_v0, filter: $_v1)"),
            "{out}"
        );
    }

    // what isn't extracted is copied as written, never printed again
    #[test]
    fn arguments_left_inline_stay_as_written() {
        let query = "query($s: Status) { user(id: \"1\") { friends(first: 1, filter: { status: $s, tags: [\"\u{1F600}\", \"\"\"\n a\r\n\"\"\"] }) { id } } }";
        let out = run(query);
        assert!(
            out.contains("friends(first: $_v1, filter: { status: $s, tags: [\"\u{1F600}\", \"\"\"\n a\r\n\"\"\"] })"),
            "{out}"
        );
    }

    #[test]
    fn nothing_to_extract() {
        assert_eq!(run("query($id: ID!) { user(id: $id) { id } }"), "<nothing>");
    }
}
