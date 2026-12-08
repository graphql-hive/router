// How a plan reads for people: the variables it uses, every request with
// what it waits for, then each request with where its data goes and what it
// sends.
//
//   variables
//     $first: Int
//
//   fetches
//     fetch               after
//     [0] products        -
//     [1] inventory       [0]
//
//   [0] products
//     out
//       { topProducts(first: $first) { __typename upc } }
//     vars
//       $first
//
//   [1] inventory   after [0]
//     merge
//       topProducts.@
//     in
//       ... on Product { __typename upc }
//     out
//       ... on Product { inStock }
//
// Read straight off the operation text each request sends (so it shows what
// the subgraph gets), into one buffer: a selection set is written on one
// line, and only when that's too wide taken back and written again broken
// up. `--json` is the format for tools.

use std::fmt::Write;

use super::lex::{Lex, Tk};
use super::plan::Plan;
use super::print::{push_key, Request};
use super::schema::NONE;

/// A line longer than this gets its selection set broken up.
const WIDTH: usize = 100;
const STEP: &str = "  ";
const IND: &str = "  ";
const IND2: &str = "    ";
const IND3: &str = "      ";

pub fn render(p: &Plan, reqs: &[Request]) -> String {
    let size: usize = reqs.iter().map(|r| r.text.len()).sum();
    let mut d = Out {
        out: String::with_capacity(size * 2 + 256),
        tmp: String::new(),
        after: Vec::new(),
        req_of: vec![NONE; p.fetches.len()],
    };
    d.plan(p, reqs);
    d.out
}

struct Out {
    out: String,
    /// representations, written here before they're formatted into `out`
    tmp: String,
    after: Vec<u32>,
    req_of: Vec<u32>,
}

impl Out {
    fn plan(&mut self, p: &Plan, reqs: &[Request]) {
        if !p.spots.is_empty() {
            self.out.push_str(&super::print::summary(p));
            self.out.push_str("\n\n");
        }
        if reqs.is_empty() {
            self.out.push_str("fetches\n  none\n");
            return;
        }
        self.variables(p, reqs);
        for (i, r) in reqs.iter().enumerate() {
            for &f in r.aliases.iter().flat_map(|a| &a.fetches) {
                self.req_of[f as usize] = i as u32;
            }
        }
        // overview: names padded to one column
        let w = (0..reqs.len())
            .map(|i| name_len(p, i, &reqs[i]) + 2)
            .max()
            .unwrap_or(0)
            .max(20);
        self.out.push_str("fetches\n");
        let _ = writeln!(self.out, "{IND}{:w$}after", "fetch");
        for (i, r) in reqs.iter().enumerate() {
            self.out.push_str(IND);
            let at = self.out.len();
            self.name(p, i, r);
            let n = self.out.len() - at;
            self.out.extend(std::iter::repeat_n(' ', w - n));
            self.after(p, i, r);
            if self.after.is_empty() {
                self.out.push('-');
            }
            self.after_list();
            self.out.push('\n');
        }
        for (i, r) in reqs.iter().enumerate() {
            self.out.push('\n');
            self.name(p, i, r);
            self.after(p, i, r);
            if !self.after.is_empty() {
                self.out.push_str("   after ");
                self.after_list();
            }
            self.out.push('\n');
            self.request(p, r);
        }
    }

    /// The client's variables any request sends, typed as it declares them.
    fn variables(&mut self, p: &Plan, reqs: &[Request]) {
        let at = self.out.len();
        self.out.push_str("variables\n");
        let body = self.out.len();
        self.out.push_str(IND);
        let mut n = 0;
        for (name, _) in &p.op.vars {
            let name = p.op.text(*name).trim_start_matches('$');
            if let Some(r) = reqs.iter().find(|r| var_def(&r.text, name).is_some()) {
                if n > 0 {
                    self.out.push_str(", ");
                }
                write_decl(&mut self.out, &r.text, var_def(&r.text, name).unwrap());
                n += 1;
            }
        }
        if n == 0 {
            return self.out.truncate(at);
        }
        if self.out.len() - body > WIDTH {
            // one per line
            self.out.truncate(body);
            for (name, _) in &p.op.vars {
                let name = p.op.text(*name).trim_start_matches('$');
                if let Some(r) = reqs.iter().find(|r| var_def(&r.text, name).is_some()) {
                    self.out.push_str(IND);
                    write_decl(&mut self.out, &r.text, var_def(&r.text, name).unwrap());
                    self.out.push('\n');
                }
            }
        } else {
            self.out.push('\n');
        }
        self.out.push('\n');
    }

    fn name(&mut self, p: &Plan, i: usize, r: &Request) {
        let _ = write!(self.out, "[{i}] {}", p.s.sg_names[r.sg as usize]);
        if root_op(p, r) && p.op.subscription {
            self.out.push_str(" subscription");
        }
    }

    /// The requests `r` waits for, into `self.after`.
    fn after(&mut self, p: &Plan, i: usize, r: &Request) {
        self.after.clear();
        for &f in r.aliases.iter().flat_map(|a| &a.fetches) {
            let x = &p.fetches[f as usize];
            for d in std::iter::once(x.parent).chain(x.deps.iter().copied()) {
                if d != NONE && self.req_of[d as usize] != i as u32 {
                    self.after.push(self.req_of[d as usize]);
                }
            }
        }
        self.after.sort_unstable();
        self.after.dedup();
    }

    fn after_list(&mut self) {
        for (k, a) in self.after.iter().enumerate() {
            let _ = write!(self.out, "{}[{a}]", if k > 0 { ", " } else { "" });
        }
    }

    fn request(&mut self, p: &Plan, r: &Request) {
        let first = &p.fetches[r.aliases[0].fetches[0] as usize];
        let text = r.text.as_str();
        if r.defer != NONE {
            let d = &p.defers[r.defer as usize];
            let _ = write!(self.out, "{IND}defer\n{IND2}[{}] at ", r.defer);
            self.path(p, d.path);
            self.out.push('\n');
        }
        if !r.entity {
            if first.query {
                self.out.push_str(IND);
                self.out.push_str("merge\n");
                self.out.push_str(IND2);
                self.path(p, first.path);
                self.out.push('\n');
            }
            self.out.push_str(IND);
            self.out.push_str("out\n");
            if let Some(at) = body_at(text) {
                sel(&mut self.out, text, at, true, IND2, &[]);
            }
            fragments(&mut self.out, text, IND2);
            self.vars(p, text, IND);
            if p.op.mutation && !first.query {
                self.out.push_str(IND);
                self.out.push_str("mutation\n");
            }
            return;
        }
        if r.aliases.len() == 1 {
            self.alias(p, &r.aliases[0].fetches, text, entities_at(text, None), IND);
            fragments(&mut self.out, text, IND2);
            self.vars(p, text, IND);
            return;
        }
        for (j, a) in r.aliases.iter().enumerate() {
            let _ = writeln!(self.out, "{IND}alias _e{j}");
            self.alias(p, &a.fetches, text, entities_at(text, Some(j)), IND2);
        }
        if text.contains(" fragment ") {
            self.out.push_str(IND);
            self.out.push_str("fragments\n");
            fragments(&mut self.out, text, IND2);
        }
        self.vars(p, text, IND);
    }

    /// One `_entities` call: where its data goes, what it sends, what it asks for.
    fn alias(&mut self, p: &Plan, fetches: &[u32], text: &str, at: Option<usize>, ind: &str) {
        let inner = if ind == IND { IND2 } else { IND3 };
        let _ = writeln!(self.out, "{ind}merge");
        for (k, &f) in fetches.iter().enumerate() {
            let path = p.fetches[f as usize].path;
            if fetches[..k]
                .iter()
                .any(|&g| p.fetches[g as usize].path == path)
            {
                continue;
            }
            self.out.push_str(inner);
            self.path(p, path);
            self.out.push('\n');
        }
        // representations: the key, and what fields resolved here require
        self.tmp.clear();
        self.tmp.push('{');
        for &f in fetches {
            let x = &p.fetches[f as usize];
            for r in &x.reps {
                for &t in r.types() {
                    let at = self.tmp.len();
                    let _ = write!(self.tmp, " ...on {}{{__typename ", p.s.type_name(t));
                    push_key(&mut self.tmp, p, &p.s.ty(r.ty).keys[r.key as usize].sel);
                    for q in &r.reqs {
                        self.tmp.push(' ');
                        push_key(&mut self.tmp, p, &p.s.requires[&(*q, x.sg)]);
                    }
                    self.tmp.push('}');
                    // the same representation from another fetch of the alias
                    if self.tmp[..at].contains(&self.tmp[at..]) {
                        self.tmp.truncate(at);
                    }
                }
            }
        }
        self.tmp.push('}');
        let _ = writeln!(self.out, "{ind}in");
        sel(&mut self.out, &self.tmp, 0, false, inner, &[]);
        let _ = writeln!(self.out, "{ind}out");
        match at {
            Some(at) => sel(&mut self.out, text, at, false, inner, &[]),
            None => {
                self.out.push_str(inner);
                self.out.push_str("?\n");
            }
        }
        let mut head = false;
        for &f in fetches {
            let x = &p.fetches[f as usize];
            for (k, &(fd, j, anc)) in x.ctx.iter().enumerate() {
                if !head {
                    let _ = writeln!(self.out, "{ind}context");
                    head = true;
                }
                let a = &p.s.ctx_args[&(fd, x.sg)][j as usize];
                let _ = write!(self.out, "{inner}${} = ", p.ctx_name(f, k));
                self.path(p, anc);
                self.out.push_str(" { ");
                push_key(&mut self.out, p, &a.sel);
                self.out.push_str(" }\n");
            }
        }
    }

    /// The client's variables this request sends.
    fn vars(&mut self, p: &Plan, text: &str, ind: &str) {
        let mut n = 0;
        for_var_defs(text, |name, _| {
            if !p
                .op
                .vars
                .iter()
                .any(|(m, _)| p.op.text(*m).trim_start_matches('$') == name)
            {
                return;
            }
            if n == 0 {
                let _ = write!(self.out, "{ind}vars\n{ind}{STEP}");
            } else {
                self.out.push_str(", ");
            }
            self.out.push('$');
            self.out.push_str(name);
            n += 1;
        });
        if n > 0 {
            self.out.push('\n');
        }
    }

    /// A response path: `.` between levels, `.@` into a list, `|[T]` after
    /// a level keeps only the objects of type T there.
    fn path(&mut self, p: &Plan, path: u32) {
        let at = self.out.len();
        self.path_in(p, path);
        if self.out.len() == at {
            self.out.push_str("(root)");
        }
    }

    fn path_in(&mut self, p: &Plan, path: u32) {
        if path == 0 {
            return;
        }
        let (parent, k, list, on) = p.paths.nodes[path as usize];
        self.path_in(p, parent);
        if on != NONE {
            self.out.push_str("|[");
            self.out.push_str(p.s.type_name(on));
            self.out.push(']');
        }
        if parent != 0 || on != NONE {
            self.out.push('.');
        }
        self.out.push_str(p.key_name(k));
        for _ in 0..list {
            self.out.push_str(".@");
        }
    }
}

fn root_op(p: &Plan, r: &Request) -> bool {
    !r.entity
        && r.aliases
            .iter()
            .flat_map(|a| &a.fetches)
            .all(|&f| !p.fetches[f as usize].query)
}

fn name_len(p: &Plan, i: usize, r: &Request) -> usize {
    let digits = i.checked_ilog10().unwrap_or(0) as usize + 1;
    digits
        + 3
        + p.s.sg_names[r.sg as usize].len()
        + if root_op(p, r) && p.op.subscription {
            13
        } else {
            0
        }
}

/// A lexer at byte `at` of `src`, and that offset to add to its positions.
fn lex_at(src: &str, at: usize) -> Lex<'_> {
    Lex::new(&src[at..])
}

/// Where the operation's selection set starts (past its variables).
fn body_at(text: &str) -> Option<usize> {
    let mut lx = Lex::new(text);
    while lx.tk != Tk::Eof {
        match lx.tk {
            Tk::P(b'(') => lx.skip_group(),
            Tk::P(b'{') => return Some(lx.start),
            _ => lx.bump(),
        }
    }
    None
}

/// Where the selection set of `_entities` (`_e{alias}:_entities`) starts.
fn entities_at(text: &str, alias: Option<usize>) -> Option<usize> {
    let body = body_at(text)?;
    let mut lx = lex_at(text, body);
    lx.bump(); // '{'
    let mut i = 0;
    while lx.tk == Tk::Name {
        lx.bump();
        if lx.tk == Tk::P(b':') {
            lx.bump();
            lx.bump();
        }
        if lx.tk == Tk::P(b'(') {
            lx.skip_group();
        }
        if alias.is_none_or(|a| a == i) {
            return (lx.tk == Tk::P(b'{')).then_some(body + lx.start);
        }
        skip_set(&mut lx);
        i += 1;
    }
    None
}

/// Calls `f(name, offset of the `$`)` for each variable the operation declares.
fn for_var_defs<'t>(text: &'t str, mut f: impl FnMut(&'t str, usize)) {
    let mut lx = Lex::new(text);
    while lx.tk == Tk::Name {
        lx.bump();
    }
    if lx.tk != Tk::P(b'(') {
        return;
    }
    lx.bump();
    while lx.tk == Tk::P(b'$') {
        let at = lx.start;
        lx.bump();
        f(lx.text(), at);
        // past the type and default, to the next `$`
        while !matches!(lx.tk, Tk::P(b'$') | Tk::P(b')') | Tk::Eof) {
            if matches!(lx.tk, Tk::P(b'{') | Tk::P(b'[')) {
                lx.skip_group();
            } else {
                lx.bump();
            }
        }
    }
}

fn var_def(text: &str, name: &str) -> Option<usize> {
    let mut found = None;
    for_var_defs(text, |n, at| {
        if n == name && found.is_none() {
            found = Some(at);
        }
    });
    found
}

/// `$name: Type = default`, from the declaration at `at`.
fn write_decl(out: &mut String, text: &str, at: usize) {
    let mut lx = lex_at(text, at);
    lx.bump(); // '$'
    let _ = write!(out, "${}: ", lx.text());
    lx.bump();
    lx.bump(); // ':'
    while matches!(lx.tk, Tk::Name | Tk::P(b'[') | Tk::P(b']') | Tk::P(b'!')) {
        out.push_str(lx.text());
        lx.bump();
    }
    if lx.tk == Tk::P(b'=') {
        lx.bump();
        out.push_str(" = ");
        value(out, &mut lx);
    }
}

/// Each fragment of the operation, a line (or block) at `ind`.
fn fragments(out: &mut String, text: &str, ind: &str) {
    let mut lx = Lex::new(text);
    while lx.tk != Tk::Eof {
        if !lx.is("fragment") {
            if matches!(lx.tk, Tk::P(b'{') | Tk::P(b'(')) {
                lx.skip_group();
            } else {
                lx.bump();
            }
            continue;
        }
        lx.bump();
        let name = lx.text();
        lx.bump();
        lx.bump(); // on
        let cond = lx.text();
        lx.bump();
        sel(
            out,
            text,
            lx.start,
            true,
            ind,
            &["fragment ", name, " on ", cond, " "],
        );
        lx.skip_group();
    }
}

/// The selection set at byte `at` of `src`, each line at `ind`: on one line
/// when it fits (`lead` in front of it on the first line, counted too),
/// else its items on their own lines, each getting the same treatment.
/// `braces` keeps the `{ }` around it, for a root selection set.
fn sel(out: &mut String, src: &str, at: usize, braces: bool, ind: &str, lead: &[&str]) {
    let mark = out.len();
    out.push_str(ind);
    for l in lead {
        out.push_str(l);
    }
    let start = mark;
    let mut lx = lex_at(src, at);
    if braces {
        set_one(out, &mut lx);
    } else {
        inner_one(out, &mut lx);
    }
    if out.len() - start <= WIDTH {
        out.push('\n');
        return;
    }
    out.truncate(mark);
    if braces {
        out.push_str(ind);
        for l in lead {
            out.push_str(l);
        }
        out.push_str("{\n");
        children(out, src, at, ind, 1);
        out.push_str(ind);
        out.push_str("}\n");
    } else {
        children(out, src, at, ind, 0);
    }
}

/// The items of the set at `at`, each through `item_lines`.
fn children(out: &mut String, src: &str, at: usize, ind: &str, depth: usize) {
    let mut lx = lex_at(src, at);
    lx.bump(); // '{'
    while lx.tk != Tk::P(b'}') && lx.tk != Tk::Eof {
        let c = at + lx.start;
        skip_item(&mut lx);
        item_lines(out, src, c, ind, depth);
    }
}

fn item_lines(out: &mut String, src: &str, at: usize, ind: &str, depth: usize) {
    let mark = out.len();
    out.push_str(ind);
    for _ in 0..depth {
        out.push_str(STEP);
    }
    let line = out.len();
    let mut lx = lex_at(src, at);
    item_one(out, &mut lx);
    if out.len() - mark <= WIDTH {
        out.push('\n');
        return;
    }
    out.truncate(line);
    let mut lx = lex_at(src, at);
    head(out, &mut lx);
    if lx.tk != Tk::P(b'{') {
        out.push('\n');
        return;
    }
    out.push_str(" {\n");
    children(out, src, at + lx.start, ind, depth + 1);
    out.extend_from_within(mark..line);
    out.push_str("}\n");
}

/// `{ a b { c } }`, read past its closing brace.
fn set_one(out: &mut String, lx: &mut Lex) {
    out.push_str("{ ");
    inner_one(out, lx);
    out.push_str(" }");
}

/// `a b { c }` of the set at the lexer, read past its closing brace.
fn inner_one(out: &mut String, lx: &mut Lex) {
    lx.bump(); // '{'
    let mut first = true;
    while lx.tk != Tk::P(b'}') && lx.tk != Tk::Eof {
        if !first {
            out.push(' ');
        }
        first = false;
        item_one(out, lx);
    }
    lx.bump();
}

fn item_one(out: &mut String, lx: &mut Lex) {
    head(out, lx);
    if lx.tk == Tk::P(b'{') {
        out.push(' ');
        set_one(out, lx);
    }
}

/// Past one item, writing nothing.
fn skip_item(lx: &mut Lex) {
    if lx.tk == Tk::Spread {
        lx.bump();
        if lx.is("on") {
            lx.bump();
        }
        if lx.tk == Tk::Name {
            lx.bump(); // the fragment or type name
        }
    } else if lx.tk == Tk::Name {
        lx.bump();
        if lx.tk == Tk::P(b':') {
            lx.bump();
            lx.bump();
        }
    }
    while lx.tk == Tk::P(b'(') || lx.tk == Tk::P(b'@') {
        if lx.tk == Tk::P(b'@') {
            lx.bump();
            lx.bump();
        } else {
            lx.skip_group();
        }
    }
    if lx.tk == Tk::P(b'{') {
        lx.skip_group();
    }
}

fn skip_set(lx: &mut Lex) {
    if lx.tk == Tk::P(b'{') {
        lx.skip_group();
    }
}

/// A field (`alias: name(args) @dir`) or spread, up to its selection set.
fn head(out: &mut String, lx: &mut Lex) {
    if lx.tk == Tk::Spread {
        lx.bump();
        if lx.is("on") {
            lx.bump();
            out.push_str("... on ");
            out.push_str(lx.text());
            lx.bump();
        } else if lx.tk == Tk::Name {
            out.push_str("...");
            out.push_str(lx.text());
            lx.bump();
        } else {
            out.push_str("...");
        }
    } else {
        out.push_str(lx.text());
        lx.bump();
        if lx.tk == Tk::P(b':') {
            lx.bump();
            out.push_str(": ");
            out.push_str(lx.text());
            lx.bump();
        }
        if lx.tk == Tk::P(b'(') {
            args(out, lx);
        }
    }
    while lx.tk == Tk::P(b'@') {
        lx.bump();
        out.push_str(" @");
        out.push_str(lx.text());
        lx.bump();
        if lx.tk == Tk::P(b'(') {
            args(out, lx);
        }
    }
}

/// `(a: 1, b: $x)`, read past `)`.
fn args(out: &mut String, lx: &mut Lex) {
    lx.bump(); // '('
    out.push('(');
    pairs(out, lx, b')');
    out.push(')');
}

/// `a: 1, b: 2` up to and past `close`.
fn pairs(out: &mut String, lx: &mut Lex, close: u8) {
    let mut first = true;
    while lx.tk != Tk::P(close) && lx.tk != Tk::Eof {
        if !first {
            out.push_str(", ");
        }
        first = false;
        out.push_str(lx.text());
        lx.bump();
        lx.bump(); // ':'
        out.push_str(": ");
        value(out, lx);
    }
    lx.bump();
}

fn value(out: &mut String, lx: &mut Lex) {
    match lx.tk {
        Tk::P(b'$') => {
            lx.bump();
            out.push('$');
            out.push_str(lx.text());
            lx.bump();
        }
        Tk::P(b'[') => {
            lx.bump();
            out.push('[');
            let mut first = true;
            while lx.tk != Tk::P(b']') && lx.tk != Tk::Eof {
                if !first {
                    out.push_str(", ");
                }
                first = false;
                value(out, lx);
            }
            lx.bump();
            out.push(']');
        }
        Tk::P(b'{') => {
            lx.bump();
            out.push('{');
            pairs(out, lx, b'}');
            out.push('}');
        }
        _ => {
            // strings as written, quotes and all
            out.push_str(&lx.src[lx.start..lx.end]);
            lx.bump();
        }
    }
}
