//! Texts worked out from the client's operation: the minified text (usage reporting, spans) and
//! the operation hash Hive's usage reporting expects.
//!
//! The hash is the same as the Hive SDK's: the document with its literals blanked and aliases dropped, then
//! sorted, minified and md5'd. Each step below keeps the SDK's quirks (what it sorts and what it
//! leaves alone), as the hash has to come out the same.

use std::cmp::Ordering;
use std::mem::size_of;

use crate::query_planner::planner::doc::{Def, Dir, Doc, OpKind, Range, Sel, Ty, Value};
use crate::query_planner::planner::lex::{Lex, Tk};

/// The text without comments and spaces it doesn't need, the same as graphql-tools'
/// `minify_query`: tokens as written, a space only between two that aren't punctuation
pub fn minify(text: &str) -> String {
    let mut out = TokenWriter {
        text: String::with_capacity(text.len()),
        previous_was_word: false,
    };
    let mut lexer = Lex::new(text);
    while lexer.tk != Tk::Eof {
        let token = &text[lexer.start..lexer.end];
        match lexer.tk {
            Tk::Punct(_) | Tk::Spread => out.punct(token),
            _ => out.word(token),
        }
        lexer.bump();
    }
    out.text
}

pub fn hive_operation_hash(doc: &Doc<'_>) -> String {
    format!("{:x}", md5::compute(hive_hash_input(doc)))
}

/// The text the hash is taken of
fn hive_hash_input(doc: &Doc<'_>) -> String {
    let mut out = TokenWriter::default();
    let mut defs: Vec<Slot<Def, DEF_PAD>> = doc.defs.iter().map(|&def| Slot::new(def)).collect();
    defs.sort_unstable_by(|a, b| match (&a.item, &b.item) {
        // operations keep their order
        (Def::Op(_), Def::Op(_)) => Ordering::Equal,
        (Def::Frag(a), Def::Frag(b)) => {
            doc.frags[*a as usize].name.cmp(doc.frags[*b as usize].name)
        }
        (Def::Op(_), Def::Frag(_)) => Ordering::Less,
        (Def::Frag(_), Def::Op(_)) => Ordering::Greater,
    });
    for def in defs {
        match def.item {
            Def::Op(i) => out.op(doc, i as usize),
            Def::Frag(i) => out.fragment(doc, i as usize),
        }
    }
    out.text
}

/// Writes tokens the way graphql-tools' minifier spaces them: a space only between two tokens
/// that aren't punctuation
#[derive(Default)]
struct TokenWriter {
    text: String,
    previous_was_word: bool,
}

impl TokenWriter {
    fn word(&mut self, word: &str) {
        if self.previous_was_word {
            self.text.push(' ');
        }
        self.text.push_str(word);
        self.previous_was_word = true;
    }

    fn punct(&mut self, punct: &str) {
        self.text.push_str(punct);
        self.previous_was_word = false;
    }

    fn op(&mut self, doc: &Doc<'_>, i: usize) {
        let op = &doc.ops[i];
        let keyword = match op.kind {
            OpKind::Shorthand => return self.set(doc, op.set),
            OpKind::Query => "query",
            OpKind::Mutation => "mutation",
            OpKind::Subscription => "subscription",
        };
        self.word(keyword);
        if let Some(name) = op.name {
            self.word(name);
        }
        // graphql-tools prints an anonymous subscription without its variables
        let anonymous_subscription = op.kind == OpKind::Subscription && op.name.is_none();
        let mut vars: Vec<_> = doc.vars(op.vars).iter().collect();
        if !vars.is_empty() && !anonymous_subscription {
            vars.sort_unstable_by(|a, b| a.name.cmp(b.name));
            self.punct("(");
            for var in vars {
                self.punct("$");
                self.word(var.name);
                self.punct(":");
                self.ty(&var.ty);
                if let Some(default) = &var.default {
                    self.punct("=");
                    self.value(default);
                }
            }
            self.punct(")");
        }
        self.directives(doc, op.dirs, true, true);
        self.set(doc, op.set);
    }

    fn fragment(&mut self, doc: &Doc<'_>, i: usize) {
        let fragment = &doc.frags[i];
        self.word("fragment");
        self.word(fragment.name);
        self.word("on");
        self.word(fragment.cond);
        // sorted by name, their arguments as written
        self.directives(doc, fragment.dirs, true, false);
        self.set(doc, fragment.set);
    }

    fn set(&mut self, doc: &Doc<'_>, set: Range) {
        let mut sels: Vec<Slot<Sel, SEL_PAD>> =
            doc.set(set).iter().map(|&sel| Slot::new(sel)).collect();
        sels.sort_unstable_by(|a, b| match (&a.item, &b.item) {
            (Sel::Field(a), Sel::Field(b)) => doc.fields[*a as usize]
                .name
                .cmp(doc.fields[*b as usize].name),
            (Sel::Spread(a), Sel::Spread(b)) => doc.spreads[*a as usize]
                .name
                .cmp(doc.spreads[*b as usize].name),
            (a, b) => kind(a).cmp(&kind(b)),
        });
        self.punct("{");
        for sel in sels {
            match sel.item {
                Sel::Field(i) => {
                    // the alias is dropped
                    let field = &doc.fields[i as usize];
                    self.word(field.name);
                    self.arguments(doc, field.args, true);
                    self.directives(doc, field.dirs, true, true);
                    if field.set.0 != field.set.1 {
                        self.set(doc, field.set);
                    }
                }
                Sel::Inline(i) => {
                    let inline = &doc.inlines[i as usize];
                    self.punct("...");
                    if let Some(cond) = inline.cond {
                        self.word("on");
                        self.word(cond);
                    }
                    self.directives(doc, inline.dirs, true, true);
                    self.set(doc, inline.set);
                }
                Sel::Spread(i) => {
                    // a spread's directives stay as written
                    let spread = &doc.spreads[i as usize];
                    self.punct("...");
                    self.word(spread.name);
                    self.directives(doc, spread.dirs, false, false);
                }
            }
        }
        self.punct("}");
    }

    fn directives(&mut self, doc: &Doc<'_>, dirs: Range, sort: bool, sort_args: bool) {
        let mut dirs: Vec<Slot<&Dir<'_>, DIR_PAD>> = doc.dirs(dirs).iter().map(Slot::new).collect();
        if sort {
            dirs.sort_unstable_by(|a, b| a.item.name.cmp(b.item.name));
        }
        for Slot { item: dir, .. } in dirs {
            self.punct("@");
            self.word(dir.name);
            self.arguments(doc, dir.args, sort_args);
        }
    }

    fn arguments(&mut self, doc: &Doc<'_>, args: Range, sort: bool) {
        let mut args: Vec<_> = doc.args(args).iter().collect();
        if args.is_empty() {
            return;
        }
        if sort {
            args.sort_unstable_by(|a, b| a.name.cmp(b.name));
        }
        self.punct("(");
        for arg in args {
            self.word(arg.name);
            self.punct(":");
            self.value(&arg.value);
        }
        self.punct(")");
    }

    /// Literals blanked: numbers are 0, strings empty; the rest as written
    fn value(&mut self, value: &Value<'_>) {
        match value {
            Value::Var(name) => {
                self.punct("$");
                self.word(name);
            }
            Value::Int(_) | Value::Float(_) => self.word("0"),
            Value::Str(_) => self.word("\"\""),
            Value::Bool(true) => self.word("true"),
            Value::Bool(false) => self.word("false"),
            Value::Null => self.word("null"),
            Value::Enum(name) => self.word(name),
            Value::List(items) => {
                self.punct("[");
                items.iter().for_each(|item| self.value(item));
                self.punct("]");
            }
            Value::Object(fields) => {
                self.punct("{");
                for (key, item) in fields {
                    self.word(key);
                    self.punct(":");
                    self.value(item);
                }
                self.punct("}");
            }
        }
    }

    fn ty(&mut self, ty: &Ty) {
        match ty {
            Ty::Named(name) => self.word(name),
            Ty::List(inner) => {
                self.punct("[");
                self.ty(inner);
                self.punct("]");
            }
            Ty::NonNull(inner) => {
                self.ty(inner);
                self.punct("!");
            }
        }
    }
}

/// An item padded to the size of the graphql-tools node the SDK sorts in its place. The SDK sorts
/// with `sort_unstable_by`, and two items it compares as equal (two inline fragments, a
/// repeated directive) come out in an order that depends on the sort routine, which std picks
/// by the element's size and whether it's `Copy`. Same size, not `Copy`: same order.
struct Slot<T, const PAD: usize> {
    item: T,
    _pad: [u8; PAD],
}

impl<T, const PAD: usize> Slot<T, PAD> {
    fn new(item: T) -> Self {
        Self {
            item,
            _pad: [0; PAD],
        }
    }
}

// `size_of` of graphql-tools 0.5's `Selection`, `Definition` and `Directive` (`String` text)
const SELECTION_SIZE: usize = 168;
const DEFINITION_SIZE: usize = 152;
const DIRECTIVE_SIZE: usize = 64;
const SEL_PAD: usize = SELECTION_SIZE - size_of::<Sel>();
const DEF_PAD: usize = DEFINITION_SIZE - size_of::<Def>();
const DIR_PAD: usize = DIRECTIVE_SIZE - size_of::<&Dir<'static>>();
const _: () = {
    assert!(size_of::<Slot<Sel, SEL_PAD>>() == SELECTION_SIZE);
    assert!(size_of::<Slot<Def, DEF_PAD>>() == DEFINITION_SIZE);
    assert!(size_of::<Slot<&Dir<'static>, DIR_PAD>>() == DIRECTIVE_SIZE);
};

/// graphql-tools' order between kinds of selections
fn kind(sel: &Sel) -> u8 {
    match sel {
        Sel::Spread(_) => 1,
        Sel::Inline(_) => 2,
        Sel::Field(_) => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::{hive_hash_input, minify};
    use crate::query_planner::planner::doc::parse;
    use hive_console_sdk::agent::utils::normalize_operation;

    fn sdk_normalized(text: &str) -> String {
        normalize_operation(&parse(text).unwrap())
    }

    fn same(text: &str) {
        assert_eq!(hive_hash_input(&parse(text).unwrap()), sdk_normalized(text));
    }

    #[test]
    fn minify_keeps_a_space_only_between_words() {
        assert_eq!(
            minify("# c\nquery Q($a: Int = 1) { a(x: $a, y: \"s t\") ...F ... on T { b } }"),
            "query Q($a:Int=1){a(x:$a y:\"s t\")...F...on T{b}}"
        );
    }

    #[test]
    fn same_hash_as_the_sdk() {
        for text in [
            "{ b a }",
            "query { b: a c(x: 1, a: \"s\") @skip(if: true) @include(if: $v) }",
            "query Q($b: Int = 3, $a: [String!]! = [\"x\"]) @z(b: 1, a: 2) @a { f(o: {z: 1.5, a: \"\\u0041\"}, l: [1, 2.0, null, ENUM, true]) }",
            "mutation M { b a(x: 1) { c } }",
            "subscription ($a: Int, $b: Int) { s(a: $a) }",
            "subscription S($b: Int, $a: Int) { s(a: $a) }",
            "query { ...B @d(b: 1, a: \"x\") ...A ... on T @z @a(b: 1, a: 2) { y x } ... { w } f }",
            "fragment B on T @z(b: 1, a: 2) @a { z a } fragment A on T { b } query { ...A ...B } { x }",
            "query A { a } query B { b } fragment F on T { f }",
            r#"{ f(a: """block
              string""") }"#,
            "# a comment\n{ f(a: -1.5e3, b: \"x\\\"y\", c: [ 1 , 2 ]) , g }",
        ] {
            same(text);
        }
    }

    /// Long runs of selections the SDK sorts as equal, past the small-sort sizes
    #[test]
    fn same_order_for_many_ties() {
        for count in [3, 9, 17, 33, 70] {
            let mut text = String::from("query Q @r @r(a: 1) @r(b: 2) { ");
            for i in (0..count).rev() {
                text.push_str(&format!(
                    "... on T{} @r(x: {i}) @r @q {{ f{} }} g{} ...F{} ",
                    i % 7,
                    i % 5,
                    i % 3,
                    i % 4
                ));
            }
            text.push_str("} ");
            for i in 0..4 {
                text.push_str(&format!(
                    "fragment F{i} on T @r @r(a: 1) {{ x }} query Q{i} {{ a }} "
                ));
            }
            same(&text);
        }
    }

    /// Made-up documents where items the sort treats as equal are past the small-sort sizes:
    /// same-named fields, inline fragments and same-named spreads in one selection set,
    /// repeated directives, and operations (which all compare equal), plus a few ordinary ones.
    /// The SDK's tests build the same documents and expect the same hashes.
    fn tie_documents() -> Vec<String> {
        let mut selections = String::from("query Q { ");
        for i in 0..30 {
            selections.push_str(&format!(
                "... on T{} {{ a{} }} f(x: $v{}) ...S @d(x: E{}) g ",
                i % 11,
                i % 7,
                i % 13,
                i % 5
            ));
        }
        selections.push('}');

        let mut directives = String::from("query Q { f");
        for i in 0..30 {
            directives.push_str(&format!(" @r(x: E{}) @q(y: $v{})", i % 9, i % 4));
        }
        directives.push_str(" } fragment F on T");
        for i in 0..25 {
            let name = if i % 3 == 0 { "s" } else { "r" };
            directives.push_str(&format!(" @{name}(x: E{})", (i * 7) % 25));
        }
        directives.push_str(" { x }");

        let mut operations = String::new();
        for i in 0..30 {
            operations.push_str(&format!(
                "query Q{} {{ a{} }} fragment F on T{} {{ b }} ",
                (i * 7) % 30,
                i % 3,
                i % 6
            ));
        }

        vec![
            selections,
            directives,
            operations,
            "{ b a }".to_string(),
            "query Q($b: Int = 3, $a: String) @z @a { f(y: 1, x: $a) { c b } ...F } fragment F on T { d }".to_string(),
            "mutation M { b a(x: 1) { c } }".to_string(),
        ]
    }

    /// The hashes the SDK has always reported for `tie_documents`. Items that compare equal come
    /// out of `sort_unstable_by` in whatever order std's sort routine leaves them, so a toolchain
    /// or sort change can quietly change these hashes, and every operation in Hive would show up
    /// as new. If this fails, that's what happened. Don't just update the constants: changing
    /// the reported hashes is a deliberate decision.
    const TIE_HASHES: [&str; 6] = [
        "6190c55ac29504252076bbf74510b8b4",
        "be99802c66e9e820a0a503b7c66f0fcd",
        "4f05d49c8d661fad831fed21bf70ecb3",
        "3ee388cd4efda1ab84875c74433b1555",
        "124ca7cda9617b8f0b37c77ff55c38c7",
        "cc600e7dada8dc0aa03df421869c475b",
    ];

    #[test]
    fn pinned_hashes_for_tied_items() {
        for (text, expected) in tie_documents().iter().zip(TIE_HASHES) {
            let doc = parse(text).unwrap();
            assert_eq!(hive_hash_input(&doc), sdk_normalized(text));
            assert_eq!(super::hive_operation_hash(&doc), expected, "{text}");
        }
        // the ordinary ones are short enough to check as text too
        let texts: Vec<_> = tie_documents()[3..]
            .iter()
            .map(|text| hive_hash_input(&parse(text).unwrap()))
            .collect();
        assert_eq!(
            texts,
            [
                "{a b}",
                "query Q($a:String$b:Int=0)@a@z{...F f(x:$a y:0){b c}}fragment F on T{d}",
                "mutation M{a(x:0){c}b}",
            ]
        );
    }

    /// Every operation file in the repo
    #[test]
    fn same_hash_for_the_repo_operations() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let mut stack = vec![std::path::PathBuf::from(root)];
        let mut checked = 0;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if path.is_dir() {
                    if !name.starts_with('.') && name != "target" && name != "node_modules" {
                        stack.push(path);
                    }
                    continue;
                }
                if !name.ends_with(".graphql") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                if parse(&text).is_err() {
                    continue;
                }
                same(&text);
                checked += 1;
            }
        }
        assert!(checked > 5, "only {checked} operation files");
    }
}
