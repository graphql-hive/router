//! Turns hard-coded field argument values into variables, so `{ user(id: "1") }` and
//! `{ user(id: "2") }` both plan as `query($_v0: ID!) { user(id: $_v0) }` and share one plan.
//! See `query_planner.arguments_to_variables` in the config.
//!
//! Works on the client's text: each field's `(...)` is written again with the literals swapped
//! for variables, and the new variables go into the operation's header. Only field arguments are
//! touched; directive arguments stay, the planner reads `@skip`/`@include`/`@defer` as written.

use sonic_rs::Value as Json;

use super::doc::{Doc, Op, OpKind, Range, Sel, Ty, Value};
use super::lex::{Lex, Tk};
use crate::pipeline::validation::fast::fmt::{value as print_value, vars_in};
use crate::query_planner::state::supergraph_state::SupergraphState;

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
    let mut starts: Vec<usize> = (doc.ops.iter().map(|o| o.pos))
        .chain(doc.frags.iter().map(|f| f.pos))
        .map(|pos| pos as usize)
        .collect();
    starts.sort_unstable();
    for other in doc.ops.iter().filter(|o| !std::ptr::eq(*o, op)) {
        let start = other.pos as usize;
        let end = starts
            .iter()
            .find(|&&s| s > start)
            .copied()
            .unwrap_or(doc.src.len());
        extractor.edits.push((start, end, String::new()));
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

struct Found<'d> {
    name: String,
    ty: &'d Ty<'d>,
    /// the literal as printed, with `ty` what makes two of them share a variable
    printed: String,
    value: Json,
    argument: String,
}

struct Extractor<'d, 'a> {
    doc: &'d Doc<'a>,
    supergraph: &'d SupergraphState<'d>,
    client_variables: Vec<&'a str>,
    next_index: usize,
    found: Vec<Found<'d>>,
    /// (start, end, replacement) byte ranges of the text
    edits: Vec<(usize, usize, String)>,
    /// fragments already rewritten, a fragment's text is the same wherever it's spread
    seen: Vec<&'a str>,
}

impl<'d, 'a> Extractor<'d, 'a> {
    fn set(&mut self, set: Range, parent_type: &str) {
        let doc = self.doc;
        for &sel in doc.set(set) {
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
                    if let Some(fragment) = doc.frags.iter().find(|f| f.name == name) {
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
        let mut printed = String::from("(");
        let mut changed = false;
        for (n, arg) in args.iter().enumerate() {
            if n > 0 {
                printed.push_str(", ");
            }
            printed.push_str(arg.name);
            printed.push_str(": ");
            let mut vars = Vec::new();
            vars_in(&arg.value, &mut vars);
            let ty = definition.argument_type(arg.name);
            // `{ id: $id, name: "a" }` stays as it is, pulling out the literal parts one by one
            // isn't worth it
            let (Some(ty), true) = (ty, vars.is_empty()) else {
                print_value(&arg.value, &mut printed);
                continue;
            };
            let argument = || format!("{parent_type}.{}({}:)", field.name, arg.name);
            let name = self.variable_for(ty, &arg.value, argument);
            printed.push('$');
            printed.push_str(&name);
            changed = true;
        }
        printed.push(')');
        if changed {
            let (start, end) = field.args_span;
            self.edits.push((start as usize, end as usize, printed));
        }
        if field.set.0 != field.set.1 {
            self.set(field.set, definition.field_type.inner());
        }
    }

    /// Equal values of the same type share a variable, so two fields with the same arguments
    /// still read as the same field
    fn variable_for(
        &mut self,
        ty: &'d Ty<'d>,
        value: &Value<'_>,
        argument: impl FnOnce() -> String,
    ) -> String {
        let mut printed = String::new();
        print_value(value, &mut printed);
        if let Some(found) = self
            .found
            .iter()
            .find(|f| f.ty == ty && f.printed == printed)
        {
            return found.name.clone();
        }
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
            printed,
            value: json(self.doc, value),
            argument: argument(),
        });
        name
    }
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
    if lx.tk != Tk::P(b'(') {
        let end = at + lx.prev_end();
        return Some((end, end, format!("({definitions})")));
    }
    let mut depth = 0;
    loop {
        match lx.tk {
            Tk::P(b'(') => depth += 1,
            Tk::P(b')') if depth == 1 => {
                let close = at + lx.start;
                return Some((close, close, format!(", {definitions}")));
            }
            Tk::P(b')') => depth -= 1,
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
    fn nothing_to_extract() {
        assert_eq!(run("query($id: ID!) { user(id: $id) { id } }"), "<nothing>");
    }
}
