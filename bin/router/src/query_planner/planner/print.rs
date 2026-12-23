// Turns a plan into requests (merged per subgraph + wave) and operation text.

use super::lex::{push_min, FxMap, Lex, Tk};
use super::plan::{cond_dir_ranges, FxSet, Plan, SelectionKind};
use super::schema::{KeySel, Kind, SubgraphId, TypeId, NONE};
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::fmt::Write as _;

pub struct Alias {
    pub fetches: Vec<u32>,
    /// content id of the body (`Classes`)
    pub body: u32,
    /// The keys its fetches write, as printed (`KeyStep`)
    pub keys: Vec<KeyStep>,
}

/// What the executor needs from a printed body to find the keys a fetch writes that the
/// client didn't ask for: the object fields it enters and the keys the planner added, in
/// print order. An enter right before its exit is dropped, so a part with nothing added
/// leaves nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyStep {
    /// into the object field at this node
    Enter(u32),
    /// a planner-added leaf (`Added`, `Req`) or an aliased client leaf (`Typed`) at this node
    Leaf(u32),
    Exit,
    /// a fragment of the request, by root node (`Request::pieces`)
    Piece(u32),
}

pub struct Request {
    pub sg: SubgraphId,
    pub wave: u32,
    /// deferred block (NONE: primary)
    pub defer: u32,
    pub entity: bool,
    pub aliases: Vec<Alias>,
    pub text: String,
    /// Where `text`'s selection set starts, after the variables
    pub body_at: u32,
    /// `KeyStep`s of each fragment the text defines, by root node
    pub pieces: Vec<(u32, Vec<KeyStep>)>,
    /// The variables the text uses: indexes into `Op::vars`, then the router's own
    /// (`Plan::nones`), numbered after them
    pub vars: Vec<u16>,
    /// a @fromContext argument in the text has no context value planned for it: its
    /// variable isn't declared or sent, the request can't go
    pub unlinked_ctx: bool,
}

/// Root fetches are their own request; entity fetches to the same subgraph in
/// the same wave become one request with aliased `_entities` calls. Aliases
/// with the same body (same types, same selection) share one representations
/// list, so the same fragment replayed at two paths costs one alias.
pub fn requests(p: &Plan) -> Vec<Request> {
    requests_capped(p, |_| usize::MAX)
}

/// `requests`, with at most `max_aliases(subgraph)` aliases in one entity request: a batch
/// that would have more goes in more requests.
pub fn requests_capped(p: &Plan, max_aliases: impl Fn(SubgraphId) -> usize) -> Vec<Request> {
    let mut order: Vec<u32> = (0..p.fetches.len() as u32).collect();
    order.sort_unstable_by_key(|&f| {
        let x = &p.fetches[f as usize];
        (x.wave, x.defer, x.is_entity(), x.sg, f)
    });
    let mut out: Vec<Request> = Vec::new();
    let cls = classes(p);
    for f in order {
        let x = &p.fetches[f as usize];
        // same content id = same body
        let body = cls.id[x.root as usize];
        // fetches with @fromContext values batch only with each other, and never share an
        // alias (each has its own variables), so the executor sends one request per group of values
        let batch = |r: &Request| {
            x.is_entity()
                && r.entity
                && r.sg == x.sg
                && r.wave == x.wave
                && r.defer == x.defer
                && x.ctx.is_empty() == p.fetches[r.aliases[0].fetches[0] as usize].ctx.is_empty()
        };
        // the requests of this batch are the last ones: one with an alias of the same body
        // takes it whatever the cap, else the last one with room
        let group = out.iter().rev().take_while(|r| batch(r)).count();
        let at = out.len() - group;
        // same body and same representations: a fetch keyed or requiring differently needs its
        // own list, the alias builds the representations of its first fetch only
        let same_alias = |a: &Alias| {
            a.body == body && x.ctx.is_empty() && p.fetches[a.fetches[0] as usize].reps == x.reps
        };
        let shared = out[at..]
            .iter()
            .position(|r| r.aliases.iter().any(same_alias));
        let room =
            (group > 0 && out[out.len() - 1].aliases.len() < max_aliases(x.sg)).then(|| group - 1);
        let same = shared.or(room).map(|i| &mut out[at + i]);
        let req = match same {
            Some(r) => r,
            None => {
                out.push(Request {
                    sg: x.sg,
                    wave: x.wave,
                    defer: x.defer,
                    entity: x.is_entity(),
                    aliases: Vec::new(),
                    text: String::new(),
                    body_at: 0,
                    pieces: Vec::new(),
                    vars: Vec::new(),
                    unlinked_ctx: false,
                });
                out.last_mut().unwrap()
            }
        };
        // each @fromContext fetch keeps its own alias: its own variables
        match req.aliases.iter_mut().find(|a| same_alias(a)) {
            Some(a) => a.fetches.push(f),
            None => req.aliases.push(Alias {
                fetches: vec![f],
                body,
                keys: Vec::new(),
            }),
        }
    }
    for r in out.iter_mut() {
        if !p.fetches[r.aliases[0].fetches[0] as usize].ctx.is_empty() {
            // the later fetch first
            r.aliases.reverse();
        }
        let printed = print_request(p, &cls, r);
        r.text = printed.text;
        r.body_at = printed.body_at;
        r.pieces = printed.pieces;
        r.vars = printed.vars;
        r.unlinked_ctx = printed.unlinked_ctx;
        for (alias, keys) in r.aliases.iter_mut().zip(printed.keys) {
            alias.keys = keys;
        }
    }
    out
}

fn root_type(p: &Plan, f: u32) -> TypeId {
    let x = &p.fetches[f as usize];
    if x.is_entity() {
        NONE
    } else if x.is_nested_query {
        p.s.query
    } else {
        p.root_ty()
    }
}

/// What printing works out for a `Request`; the fields go into the ones of the same name
struct PrintedRequest {
    text: String,
    body_at: u32,
    /// per alias
    keys: Vec<Vec<KeyStep>>,
    pieces: Vec<(u32, Vec<KeyStep>)>,
    vars: Vec<u16>,
    unlinked_ctx: bool,
}

fn print_request(p: &Plan, cls: &Classes, r: &Request) -> PrintedRequest {
    let mut pr = Printer::new(p, cls);
    let mut keys = Vec::with_capacity(r.aliases.len());
    pr.sg = r.sg;
    // a shared piece used once is printed in place, twice or more as a fragment. With two
    // @fromContext fetches in it, theirs go in place too: each names its variables its own way
    let has_ctx = |a: &&Alias| !p.fetches[a.fetches[0] as usize].ctx.is_empty();
    let own_names = r.aliases.iter().filter(has_ctx).count() > 1;
    for a in &r.aliases {
        if own_names && has_ctx(&a) {
            continue;
        }
        pr.count(p.fetches[a.fetches[0] as usize].root);
    }
    let mut body = String::new();
    if !r.entity {
        let f = r.aliases[0].fetches[0];
        pr.set(p.fetches[f as usize].root, root_type(p, f));
        body = std::mem::take(&mut pr.out);
        keys.push(std::mem::take(&mut pr.keys));
    } else {
        let single = r.aliases.len() == 1;
        let mut numbers = p.op.free_vars("__batch_reps_");
        body.push('{');
        for (i, a) in r.aliases.iter().enumerate() {
            pr.out.clear();
            let f = a.fetches[0];
            pr.ctx.clear();
            pr.ctx.push(f);
            pr.set(p.fetches[f as usize].root, NONE);
            keys.push(std::mem::take(&mut pr.keys));
            if i > 0 {
                body.push(' ');
            }
            if single {
                body.push_str("_entities(representations:$");
                body.push_str(&p.reps_name());
                body.push(')');
            } else {
                let n = numbers.next().unwrap();
                write!(body, "_e{i}:_entities(representations:$__batch_reps_{n})").unwrap();
            }
            body.push_str(&pr.out);
        }
        body.push('}');
    }
    let mut frag_text = String::new();
    let mut pieces = Vec::new();
    // a fragment has a @fromContext fetch's names only when it's the request's one
    pr.ctx.clear();
    pr.ctx.extend(
        r.aliases
            .iter()
            .map(|a| a.fetches[0])
            .filter(|&f| !p.fetches[f as usize].ctx.is_empty()),
    );
    let mut i = 0;
    while i < pr.defs.len() {
        let (root, ty, _) = pr.defs[i];
        pr.out.clear();
        pr.set(root, ty);
        pieces.push((root, std::mem::take(&mut pr.keys)));
        frag_text.push_str(" fragment ");
        frag_text.push_str(&pr.defs[i].2);
        frag_text.push_str(" on ");
        frag_text.push_str(p.s.type_name(ty));
        frag_text.push_str(&pr.out);
        i += 1;
    }
    let mut vars: Vec<String> = Vec::new();
    if r.entity && r.aliases.len() == 1 {
        vars.push(format!("${}:[_Any!]!", p.reps_name()));
    } else if r.entity {
        let numbers = p.op.free_vars("__batch_reps_").take(r.aliases.len());
        vars.extend(numbers.map(|n| format!("$__batch_reps_{n}:[_Any!]!")));
    }
    let used = if p.op.vars.is_empty() && p.nones.is_empty() && p.s.ctx_args.is_empty() {
        Vec::new()
    } else {
        used_vars(&body, &frag_text)
    };
    let mut var_ids = Vec::new();
    for (i, (name, def)) in p.op.vars.iter().enumerate() {
        if used.iter().any(|u| *u == p.op.text(*name)) {
            let mut d = String::new();
            push_min(&mut d, p.op.text(*def));
            vars.push(d);
            var_ids.push(i as u16);
        }
    }
    // the ones the router works out (`SelectionKind::NoneOf`), numbered after the operation's own
    for k in 0..p.nones.len() as u32 {
        let name = super::cond::none_var(p.op, k);
        if used.contains(&name) {
            vars.push(format!("${name}:Boolean!"));
            var_ids.push((p.op.vars.len() as u32 + k) as u16);
        }
    }
    if !p.s.ctx_args.is_empty() {
        ctx_vars(p, r, &used, &mut vars);
    }
    // a root query merged in at a path is a query whatever the operation
    let at_root = !r.entity
        && r.aliases
            .iter()
            .flat_map(|a| &a.fetches)
            .all(|&f| !p.fetches[f as usize].is_nested_query);
    let kind = match () {
        _ if !at_root => "query",
        _ if p.op.mutation => "mutation",
        _ if p.op.subscription => "subscription",
        _ => "query",
    };
    let mut body_at = 0;
    let mut text = if vars.is_empty() && kind == "query" {
        body
    } else {
        let definitions = vars.join(",");
        let mut text = String::with_capacity(
            kind.len() + definitions.len() + 2 + body.len() + frag_text.len(),
        );
        text.push_str(kind);
        if !vars.is_empty() {
            text.push('(');
            text.push_str(&definitions);
            text.push(')');
        }
        body_at = text.len() as u32;
        text.push_str(&body);
        text
    };
    text.push_str(&frag_text);
    PrintedRequest {
        text,
        body_at,
        keys,
        pieces,
        vars: var_ids,
        unlinked_ctx: pr.unlinked,
    }
}

/// Whether `text` has a `@defer`, read token by token: `@ defer` counts, a string holding
/// "@defer" doesn't
pub(crate) fn has_defer(text: &str) -> bool {
    if !text.contains("defer") {
        return false;
    }
    let mut lx = Lex::new(text);
    while lx.tk != Tk::Eof {
        let at = lx.tk == Tk::Punct(b'@');
        lx.bump();
        if at && lx.is("defer") {
            return true;
        }
    }
    false
}

/// Directives without `@defer(...)`: deferring is the gateway's business,
/// subgraphs get the fragment plain (with a leading space when any are left).
#[cold]
pub(crate) fn no_defer(text: &str) -> String {
    let mut out = String::new();
    let mut lx = Lex::new(text);
    while lx.tk == Tk::Punct(b'@') {
        let start = lx.start;
        lx.bump();
        let name = lx.text();
        lx.bump();
        // `@ name` is legal: the name ends where its token does
        let mut end = lx.prev_end();
        if lx.tk == Tk::Punct(b'(') {
            end = lx.group_span().1 as usize;
        }
        if name != "defer" {
            out.push(' ');
            push_min(&mut out, &text[start..end]);
        }
    }
    out
}

/// Same return type, list shape and nullability
fn same_type(s: &super::schema::Schema, a: u32, b: u32) -> bool {
    let (a, b) = (&s.fields[a as usize], &s.fields[b as usize]);
    a.ret == b.ret && a.list_depth() == b.list_depth() && a.non_null == b.non_null
}

/// The field names a printed selection (inside its braces) asks for right in it: `a:b(x:1){…}`
/// is `b`. Fragments and spreads are skipped, they were valid where they stood.
fn top_fields(sel: &str) -> Vec<&str> {
    let b = sel.as_bytes();
    let mut out = Vec::new();
    let (mut depth, mut i, mut item) = (0i32, 0, true);
    while i < b.len() {
        match b[i] {
            b'"' => i = crate::query_planner::planner::text::skip_string(b, i),
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth -= 1,
            // a directive belongs to the item before it
            b' ' if depth == 0 => item = b.get(i + 1) != Some(&b'@'),
            c if depth == 0 && item && c != b'.' && c != b' ' => {
                item = false;
                let len = sel[i..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(sel.len() - i);
                let mut name = &sel[i..i + len];
                // an alias: the name comes after the colon
                if b.get(i + len) == Some(&b':') {
                    let at = i + len + 1;
                    let len = sel[at..]
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(sel.len() - at);
                    name = &sel[at..at + len];
                    i = at + len;
                    out.push(name);
                    continue;
                }
                out.push(name);
                i += len;
                continue;
            }
            // `...on T` or `...F`: skip the head, the `{…}` after it is skipped by depth
            b'.' if depth == 0 && item => {
                item = false;
                i += 3;
                if sel[i..].starts_with("on ") {
                    i += 3;
                }
                i += sel[i..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(sel.len() - i);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// A printed fragment on an object type: the type, its directives, its selection
type Frag<'t> = (TypeId, &'t str, &'t str);

/// What's between the brackets of a printed selection
fn inner(set: &str) -> &str {
    &set[1..set.len() - 1]
}

/// The fields and fragments right in a printed selection, as written
fn top_items(sel: &str) -> Vec<&str> {
    let b = sel.as_bytes();
    let (mut out, mut depth, mut start, mut i) = (Vec::new(), 0i32, 0, 0);
    while i < b.len() {
        match b[i] {
            b'"' => i = crate::query_planner::planner::text::skip_string(b, i),
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth -= 1,
            // a directive belongs to the item before it, a type to its `...on`
            b' ' if depth == 0
                && b.get(i + 1) != Some(&b'@')
                && !sel[start..i].ends_with("...on") =>
            {
                out.push(&sel[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&sel[start..]);
    out
}

/// The variable for @fromContext argument `j` of field `fd`: the plan's `__context_<n>` of the
/// first fetch in `fetches` that reads it. Written straight away, never swapped in later by
/// text, so a client's own `$contextualArgument_...` or a string holding it stays as it is.
/// None when no fetch has a value for it.
fn ctx_var(p: &Plan, fetches: &[u32], fd: u32, j: usize) -> Option<String> {
    fetches.iter().find_map(|&f| {
        let k = p.fetches[f as usize]
            .ctx
            .iter()
            .position(|&(d, jj, _)| d == fd && jj as usize == j)?;
        Some(p.ctx_name(f, k))
    })
}

/// Adds a field's @fromContext arguments (as variables) to what's written. `unlinked` goes
/// up when one has no value planned for it.
#[cold]
fn ctx_args(
    p: &Plan,
    sg: SubgraphId,
    fetches: &[u32],
    ty: TypeId,
    name: u32,
    head: &mut String,
    unlinked: &mut bool,
) {
    let Some(fd) = p.s.field(ty, name) else {
        return;
    };
    let Some(args) = p.s.ctx_args.get(&(fd, sg)) else {
        return;
    };
    let mut more: Vec<String> = args
        .iter()
        .enumerate()
        .map(|(j, a)| {
            let var = ctx_var(p, fetches, fd, j).unwrap_or_else(|| {
                *unlinked = true;
                format!("contextualArgument_{fd}_{j}")
            });
            format!("{}:${var}", a.name)
        })
        .collect();
    if head.ends_with(')') {
        head.pop();
        more.insert(0, String::new());
        head.push_str(&more.join(","));
    } else {
        head.push('(');
        head.push_str(&more.join(","));
    }
    head.push(')');
}

/// Definitions of the @fromContext variables a request uses.
#[cold]
fn ctx_vars(p: &Plan, r: &Request, used: &[&str], vars: &mut Vec<String>) {
    let mut seen: Vec<String> = Vec::new();
    for a in &r.aliases {
        let x = &p.fetches[a.fetches[0] as usize];
        for (k, &(fd, j, _)) in x.ctx.iter().enumerate() {
            let name = p.ctx_name(a.fetches[0], k);
            if seen.contains(&name) || !used.contains(&name.as_str()) {
                continue;
            }
            if let Some(arg) =
                p.s.ctx_args
                    .get(&(fd, x.sg))
                    .and_then(|v| v.get(j as usize))
            {
                vars.push(format!("${name}:{}", arg.ty));
            }
            seen.push(name);
        }
    }
}

fn frag_name(p: &Plan, v: u32) -> String {
    let v = &p.variants[v as usize];
    let fr = &p.op.frags[v.frag as usize];
    let name = p.op.text(fr.name);
    let name = if p.op.text(fr.cond) == p.s.type_name(v.ty) {
        name.to_string()
    } else {
        format!("{name}_{}", p.s.type_name(v.ty))
    };
    if v.outer == v.ty {
        return name;
    }
    format!("{name}_in_{}", p.s.type_name(v.outer))
}

/// The variables `a` and `b` use; a `$` inside a string (`"$s"`) isn't one
fn used_vars<'t>(a: &'t str, b: &'t str) -> Vec<&'t str> {
    let mut v = Vec::new();
    for t in [a, b] {
        let bytes = t.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let Some(offset) = memchr::memchr2(b'"', b'$', &bytes[i..]) else {
                break;
            };
            i += offset;
            if bytes[i] == b'"' {
                i = crate::query_planner::planner::text::skip_string(bytes, i);
            } else {
                // `$ x` is legal too
                let rest = t[i + 1..].trim_start_matches([' ', '\t', '\n', '\r', ',', '\u{feff}']);
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                v.push(&rest[..end]);
            }
            i += 1;
        }
    }
    v
}

/// Same planned content = same piece. Every node gets a content id built from
/// its children's ids (field sig, kind, type, directive text), so pieces from
/// different written selections that planned to the same thing (e.g. a field
/// whose whole sub-selection escaped, leaving only the keys) share one
/// fragment. `rep[root]` is the first root seen with that content and type.
pub struct Classes {
    /// content id per node
    id: Vec<u32>,
    rep: Vec<u32>,
    /// the node kind that first referenced each representative root, for its name
    kind: FxMap<u32, SelectionKind>,
}

pub fn classes(p: &Plan) -> Classes {
    let mut b = ClassBuilder {
        p,
        id: vec![NONE; p.nodes.len()],
        cons: FxMap::default(),
        stack: Vec::new(),
        strs: FxMap::default(),
        reps: FxMap::default(),
        rep: vec![NONE; p.nodes.len()],
        rep_ty: vec![NONE; p.nodes.len()],
        kind: FxMap::default(),
    };
    // id 0: no children; text id 0: no text. Both are most of what's asked.
    b.cons.insert(Vec::new(), 0);
    b.strs.insert("", 0);
    // only what the fetches print: nodes no fetch reaches never need an id
    let mut roots: Vec<u32> = p.fetches.iter().map(|x| x.root).collect();
    roots.sort_unstable();
    for n in roots {
        b.class(n);
    }
    Classes {
        id: b.id,
        rep: b.rep,
        kind: b.kind,
    }
}

/// What a child adds to its parent's content: equal for two that print the same. `sub` is the
/// child's own content id, texts are `ClassBuilder::text` ids.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ChildClass {
    Root {
        sub: u32,
    },
    Field {
        signature: u32,
        sub: u32,
    },
    Typed {
        signature: u32,
        ty: TypeId,
        sub: u32,
    },
    /// a planner-added field, by name
    Added {
        name: u32,
        sub: u32,
    },
    /// by index into `Plan::reqf`
    Req {
        index: u32,
        sub: u32,
    },
    Inline {
        /// the type condition's text, `NONE` without one
        cond: u32,
        dirs: u32,
        sub: u32,
    },
    On {
        ty: TypeId,
        sub: u32,
    },
    Cond {
        dirs: u32,
        sub: u32,
    },
    Not {
        dirs: u32,
        sub: u32,
    },
    /// by index into `Plan::nones`
    NoneOf {
        index: u32,
        sub: u32,
    },
    /// a shared piece, by its representative root
    Piece {
        rep: u32,
        ty: TypeId,
        dirs: u32,
    },
}

struct ClassBuilder<'a, 'p> {
    p: &'a Plan<'p, 'p>,
    id: Vec<u32>,
    /// node content: its children's classes
    cons: FxMap<Vec<ChildClass>, u32>,
    /// children's classes of the nodes being classed, innermost last
    stack: Vec<ChildClass>,
    strs: FxMap<&'a str, u32>,
    reps: FxMap<(u32, TypeId), u32>,
    rep: Vec<u32>,
    /// the type `rep` was found for
    rep_ty: Vec<TypeId>,
    kind: FxMap<u32, SelectionKind>,
}

impl<'a, 'p> ClassBuilder<'a, 'p> {
    fn class(&mut self, n: u32) -> u32 {
        if self.id[n as usize] != NONE {
            return self.id[n as usize];
        }
        let p = self.p;
        if p.nodes[n as usize].first_child == NONE {
            self.id[n as usize] = 0;
            return 0;
        }
        let base = self.stack.len();
        for c in p.children(n) {
            let child = self.child_class(c);
            self.stack.push(child);
        }
        let key = &self.stack[base..];
        let id = match self.cons.get(key) {
            Some(&id) => id,
            None => {
                let id = self.cons.len() as u32;
                self.cons.insert(key.to_vec(), id);
                id
            }
        };
        self.stack.truncate(base);
        self.id[n as usize] = id;
        id
    }

    fn piece(&mut self, root: u32, ty: TypeId, kind: SelectionKind) -> u32 {
        // a piece referenced again: the same answer
        if self.rep[root as usize] != NONE && self.rep_ty[root as usize] == ty {
            return self.rep[root as usize];
        }
        self.rep_ty[root as usize] = ty;
        let id = self.class(root);
        let rep = *self.reps.entry((id, ty)).or_insert(root);
        self.kind.entry(rep).or_insert(kind);
        self.rep[root as usize] = rep;
        rep
    }

    /// Same id = same text, 0 for none
    fn text(&mut self, d: (u32, u32)) -> u32 {
        if d.0 == d.1 {
            return 0;
        }
        let t = self.p.op.text(d);
        let next = self.strs.len() as u32;
        *self.strs.entry(t).or_insert(next)
    }

    fn child_class(&mut self, c: u32) -> ChildClass {
        let p = self.p;
        let sub = self.class(c);
        let signature = |fid: u32| p.op.fields[fid as usize].field_signature;
        match p.nodes[c as usize].kind {
            SelectionKind::Root => ChildClass::Root { sub },
            SelectionKind::Field(fid) => ChildClass::Field {
                signature: signature(fid),
                sub,
            },
            SelectionKind::Typed(fid, ty) => ChildClass::Typed {
                signature: signature(fid),
                ty,
                sub,
            },
            SelectionKind::Added(name) => ChildClass::Added { name, sub },
            SelectionKind::Req(index) => ChildClass::Req { index, sub },
            SelectionKind::Inline(iid) => {
                let inl = &p.op.inlines[iid as usize];
                ChildClass::Inline {
                    cond: inl.cond.map_or(NONE, |cond| self.text(cond)),
                    dirs: self.text(inl.dirs),
                    sub,
                }
            }
            SelectionKind::On(ty) => ChildClass::On { ty, sub },
            SelectionKind::Cond(span) => ChildClass::Cond {
                dirs: self.text(span),
                sub,
            },
            SelectionKind::Not(span) => ChildClass::Not {
                dirs: self.text(span),
                sub,
            },
            SelectionKind::NoneOf(index) => ChildClass::NoneOf { index, sub },
            kind @ (SelectionKind::Spread(..)
            | SelectionKind::Shared(..)
            | SelectionKind::Unit(..)) => {
                let (root, ty, _, dirs) = shared_piece(p, kind).unwrap();
                ChildClass::Piece {
                    rep: self.piece(root, ty, kind),
                    ty,
                    dirs: self.text(dirs),
                }
            }
        }
    }
}

/// The leaves and fields printed in one selection, to print each only once
#[derive(Default)]
struct Leaves {
    /// by hash: a leaf's by its text, a field's with a selection by its head (`FIELD_HEAD`) or
    /// all of it (`FIELD_TEXT`). Two that share a hash keep the first: the second may print
    /// twice, which is still a valid selection.
    printed: FxMap<u64, Printed>,
    first_field: FirstField,
}

/// The first field with a selection written in a selection
#[derive(Default)]
enum FirstField {
    #[default]
    None,
    /// kept aside until a second one comes: most selections have one
    Unhashed {
        start: usize,
        head: usize,
        end: usize,
    },
    Hashed,
}

/// Keep the hashes of fields apart from the leaves' in `Leaves::printed`
const FIELD_HEAD: u64 = 0x9e37_79b9_7f4a_7c15;
const FIELD_TEXT: u64 = 0x6a09_e667_f3bc_c909;

fn text_hash(text: &str) -> u64 {
    use std::hash::BuildHasher;
    std::hash::BuildHasherDefault::<super::lex::FxHasher>::default().hash_one(text)
}

/// Where a leaf or field sits in the output
#[derive(Clone, Copy)]
struct Printed {
    start: u32,
    /// with `CLIENT` on top
    end: u32,
}

impl Printed {
    /// the client wrote that leaf
    const CLIENT: u32 = 1 << 31;

    fn new(start: usize, end: usize, client: bool) -> Self {
        debug_assert!(end < Self::CLIENT as usize);
        Printed {
            start: start as u32,
            end: end as u32 | if client { Self::CLIENT } else { 0 },
        }
    }

    fn client(self) -> bool {
        self.end & Self::CLIENT != 0
    }

    /// `None` when that part of the output was taken back since
    fn text(self, out: &str) -> Option<&str> {
        out.get(self.start as usize..(self.end & !Self::CLIENT) as usize)
    }
}

impl Leaves {
    /// Whether the leaf `out[start..]` repeats one printed before; remembered when it doesn't.
    /// `client`: a leaf the client wrote (`has` finds only those)
    fn repeated(&mut self, out: &str, start: usize, client: bool) -> bool {
        let hash = text_hash(&out[start..]);
        self.repeats(hash, out, Printed::new(start, out.len(), client))
    }

    /// Whether `out` has the same text at `at` as at the place remembered under `hash`; `at` is
    /// remembered when there's none
    fn repeats(&mut self, hash: u64, out: &str, at: Printed) -> bool {
        match self.printed.entry(hash) {
            Entry::Occupied(e) => e.get().text(out) == at.text(out),
            Entry::Vacant(v) => {
                v.insert(at);
                false
            }
        }
    }

    /// Whether the field written at `out[start..]` repeats one printed before, found by its
    /// head (`out[start..head]`, name to `{`): only a repeated head hashes the whole text.
    fn repeated_field(&mut self, out: &str, start: usize, head: usize) -> bool {
        let end = out.len();
        match self.first_field {
            FirstField::None => {
                self.first_field = FirstField::Unhashed { start, head, end };
                return false;
            }
            FirstField::Unhashed { start, head, end } => {
                self.first_field = FirstField::Hashed;
                self.repeats_field(out, start, head, end);
            }
            FirstField::Hashed => {}
        }
        self.repeats_field(out, start, head, end)
    }

    fn repeats_field(&mut self, out: &str, start: usize, head: usize, end: usize) -> bool {
        let at = Printed::new(start, end, false);
        let text = &out[start..end];
        match self
            .printed
            .entry(text_hash(&out[start..head]) ^ FIELD_HEAD)
        {
            Entry::Vacant(v) => {
                v.insert(at);
                false
            }
            Entry::Occupied(e) if e.get().text(out) == Some(text) => true,
            // the same head with another selection: by the whole text then, so a later copy of
            // this one is still found
            Entry::Occupied(_) => self.repeats(text_hash(text) ^ FIELD_TEXT, out, at),
        }
    }

    /// Whether the client leaf `text` was printed in this selection
    fn has(&self, out: &str, text: &str) -> bool {
        self.printed
            .get(&text_hash(text))
            .is_some_and(|at| at.client() && at.text(out) == Some(text))
    }
}

struct Printer<'a, 'p> {
    p: &'a Plan<'p, 'p>,
    cls: &'a Classes,
    out: String,
    /// uses of each shared piece (by root node) in this request
    uses: FxMap<u32, u32>,
    /// fragments to define: (root, type, name)
    defs: Vec<(u32, TypeId, String)>,
    /// root -> its place in `defs`
    defined: FxMap<u32, u32>,
    /// nodes with nothing left in them, see `prints_nothing`
    blank: FxSet<u32>,
    /// subgraph of the request (for @fromContext arguments)
    sg: SubgraphId,
    /// fetches whose @fromContext variable names go into what's printed
    ctx: Vec<u32>,
    /// `KeyStep`s of what's printed
    keys: Vec<KeyStep>,
    /// client leaves under `@include` / `@skip` of the selections being printed, innermost
    /// last: (mark, start, where its conditions start, end), for `drop_covered`
    leaves: Vec<(usize, usize, usize, usize)>,
    /// (type, length without its name) of each fragment on an object type right in the
    /// selections being printed, innermost last, for `may_merge`
    opened: smallvec::SmallVec<[(TypeId, u32); 8]>,
    /// a @fromContext argument was printed with no value for it (see `ctx_args`)
    unlinked: bool,
}

/// A planned piece referenced from several places: (root, type, the kind it's named after,
/// directives). The name itself is `piece_name`'s, made only when it's printed.
fn shared_piece(p: &Plan, kind: SelectionKind) -> Option<(u32, TypeId, SelectionKind, (u32, u32))> {
    match kind {
        SelectionKind::Spread(v, sid) => {
            let var = &p.variants[v as usize];
            Some((var.root, var.ty, kind, p.op.spreads[sid as usize].dirs))
        }
        SelectionKind::Shared(root, ty) => {
            // a piece that's just one other piece (`{ ...U }`) prints as that piece
            let mut kids = p.children(root);
            if let (Some(only), None) = (kids.next(), kids.next()) {
                if let Some(inner) = shared_piece(p, p.nodes[only as usize].kind) {
                    if inner.1 == ty {
                        return Some(inner);
                    }
                }
            }
            Some((root, ty, kind, (0, 0)))
        }
        SelectionKind::Unit(root, ty) => Some((root, ty, kind, (0, 0))),
        _ => None,
    }
}

/// The fragment name of a piece named after `kind` (`shared_piece`'s third)
fn piece_name(p: &Plan, kind: SelectionKind) -> String {
    match kind {
        SelectionKind::Spread(v, _) => frag_name(p, v),
        SelectionKind::Shared(root, _) => format!("_s{root}"),
        SelectionKind::Unit(root, _) => format!("_u{root}"),
        _ => unreachable!(),
    }
}

impl<'a, 'p> Printer<'a, 'p> {
    fn new(p: &'a Plan<'p, 'p>, cls: &'a Classes) -> Self {
        Printer {
            p,
            cls,
            out: String::new(),
            uses: FxMap::default(),
            defs: Vec::new(),
            defined: FxMap::default(),
            blank: FxSet::default(),
            sg: 0,
            ctx: Vec::new(),
            keys: Vec::new(),
            leaves: Vec::new(),
            opened: Default::default(),
            unlinked: false,
        }
    }

    /// The place in `defs` of piece `root`, added when it's new. Two pieces can get one
    /// name (two `@provides` variants of a fragment): the later one gets `_2`, `_3`…
    /// `None` when nothing is left in it: `fragment F on T {}` isn't valid
    fn define(&mut self, root: u32, ty: TypeId, kind: SelectionKind) -> Option<usize> {
        if let Some(&at) = self.defined.get(&root) {
            return Some(at as usize);
        }
        if self.prints_nothing(root) {
            return None;
        }
        let base = piece_name(self.p, kind);
        let mut name = base.clone();
        let mut n = 2;
        while self.defs.iter().any(|d| d.2 == name) {
            name = format!("{base}_{n}");
            n += 1;
        }
        self.defined.insert(root, self.defs.len() as u32);
        self.defs.push((root, ty, name));
        Some(self.defs.len() - 1)
    }

    fn count(&mut self, n: u32) {
        for c in self.p.children(n) {
            match shared_piece(self.p, self.p.nodes[c as usize].kind) {
                Some((root, ..)) => {
                    let root = self.cls.rep[root as usize];
                    let u = self.uses.entry(root).or_insert(0);
                    *u += 1;
                    if *u == 1 {
                        self.count(root);
                    }
                }
                None => self.count(c),
            }
        }
    }

    /// `{...}` for the children of `n`, at a position of type `ty`.
    /// False when nothing went in it (`{}`).
    fn set(&mut self, n: u32, ty: TypeId) -> bool {
        self.out.push('{');
        let start = self.out.len();
        let mut seen = Leaves::default();
        let mut first = true;
        let (mine, opened) = (self.leaves.len(), self.opened.len());
        self.items(n, ty, &mut seen, &mut first);
        self.drop_covered(start, mine, &seen);
        self.leaves.truncate(mine);
        if self.opened.len() > opened {
            if self.may_merge(opened, ty) {
                self.merge_members(start, ty);
            }
            self.opened.truncate(opened);
        }
        if self.p.s.fold {
            self.fold(start);
        }
        self.out.push('}');
        self.out.len() > start + 1
    }

    /// A client leaf under `@include` / `@skip` next to the same leaf without them: the plain
    /// one already fetches it. Leaves add no `KeyStep`s, so taking one back is safe.
    fn drop_covered(&mut self, start: usize, mine: usize, seen: &Leaves) {
        if self.leaves.len() == mine {
            return;
        }
        let out = &self.out;
        let mut cut: Vec<(usize, usize)> = (self.leaves[mine..].iter())
            .filter(|&&(_, s, c, _)| seen.has(out, &out[s..c]))
            .map(|&(m, s, _, e)| {
                // the first item takes the space after it instead of the one before
                if m == start && out.as_bytes().get(e) == Some(&b' ') {
                    (s, e + 1)
                } else {
                    (m, e)
                }
            })
            .collect();
        cut.sort_unstable();
        // two cut items in a row share the space between them
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(cut.len());
        for (a, b) in cut {
            match merged.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => merged.push((a, b)),
            }
        }
        for (a, b) in merged.into_iter().rev() {
            self.out.replace_range(a..b, "");
        }
    }

    /// `...on T` and the like over `{…}`, taken back (with the space before it) when nothing
    /// went in: `{}` isn't valid. A type node can end up empty when what's under it comes from
    /// other subgraphs (a `@requires` input of abstract type).
    fn fragment_set(
        &mut self,
        n: u32,
        ty: TypeId,
        (mark, was_first, keys): (usize, bool, usize),
        first: &mut bool,
    ) {
        if !self.set(n, ty) {
            self.out.truncate(mark);
            self.keys.truncate(keys);
            *first = was_first;
        } else if ty != NONE && self.p.s.is_object(ty) {
            let head = self.p.s.type_name(ty).len() + !was_first as usize;
            let len = self.out.len() - mark - head;
            self.opened.push((ty, len as u32));
        }
    }

    /// Could `merge_members` find something in the selection on `ty` whose fragments start at
    /// `self.opened[from]`: equally long ones on every object type `ty` has here?
    fn may_merge(&self, from: usize, ty: TypeId) -> bool {
        let (s, opened) = (self.p.s, &self.opened[from..]);
        if opened.len() < 2 || ty == NONE || s.ty(ty).kind != Kind::Interface {
            return false;
        }
        let has = |o, len| opened.contains(&(o, len));
        !s.ty(ty).iobj.contains(&self.sg)
            && opened.iter().any(|&(first, len)| {
                let members = s.ty(ty).possible.iter().filter(|p| p.1 == self.sg);
                let mut members = members.filter(|p| s.is_object(p.0)).peekable();
                members.next_if(|p| p.0 == first).is_some()
                    && members.peek().is_some()
                    && members.all(|p| has(p.0, len))
            })
    }

    /// `...on T{…}` fragments that ask for the same thing under the same directives, one per
    /// object type the interface `ty` has in this subgraph, become one selection on `ty`. Only
    /// the text changes: the subgraph sends the same keys back.
    fn merge_members(&mut self, start: usize, ty: TypeId) {
        let s = self.p.s;
        let text = &self.out[start..];
        let mut members = Vec::new();
        s.possible_in(ty, self.sg, &mut members);
        let items = top_items(text);
        let mut frags: Vec<Option<Frag>> = Vec::with_capacity(items.len());
        for item in &items {
            let frag = item
                .starts_with("...on ")
                .then(|| self.object_fragment(item, 0));
            frags.push(frag.flatten().map(|(_, ty, dirs, body)| (ty, dirs, body)));
        }
        let mut merged: Vec<(&str, &str)> = Vec::new();
        let mut out: Vec<Cow<str>> = Vec::with_capacity(items.len());
        for (&item, frag) in items.iter().zip(&frags) {
            let Some((_, dirs, body)) = *frag else {
                out.push(item.into());
                continue;
            };
            if merged.contains(&(dirs, body)) {
                continue;
            }
            let same = || (frags.iter().flatten()).filter(|f| (f.1, f.2) == (dirs, body));
            let all = members.iter().all(|&m| same().any(|f| f.0 == m))
                && same().all(|f| members.contains(&f.0));
            if !all || !self.declares(ty, &members, body) {
                out.push(item.into());
                continue;
            }
            merged.push((dirs, body));
            if dirs.is_empty() {
                for new in top_items(inner(body)) {
                    if !items.contains(&new) && !out.iter().any(|o| o == new) {
                        out.push(new.into());
                    }
                }
            } else {
                out.push(format!("...on {}{dirs}{body}", s.type_name(ty)).into());
            }
        }
        if merged.is_empty() {
            return;
        }
        let out = out.join(" ");
        self.out.truncate(start);
        self.out.push_str(&out);
    }

    /// `query_planner.experimental_abstract_type_folding`: the `...on T{…}` fragments written
    /// right in the selection at `start` that ask for the same thing under the same directives, on object types that are
    /// all of an interface's members in this subgraph, become one `...on I{…}`. Only the text
    /// changes: the subgraph sends the same keys back.
    fn fold(&mut self, start: usize) {
        let s = self.p.s;
        let text = &self.out[start..];
        let b = text.as_bytes();
        // (start, end, type, directives, body) of every `...on T{…}` on an object type of
        // this subgraph
        let mut frags: Vec<(usize, usize, TypeId, &str, &str)> = Vec::new();
        let (mut depth, mut i) = (0i32, 0);
        while i < b.len() {
            match b[i] {
                b'"' => i = crate::query_planner::planner::text::skip_string(b, i),
                b'(' | b'{' | b'[' => depth += 1,
                b')' | b'}' | b']' => depth -= 1,
                b'.' if depth == 0 && text[i..].starts_with("...on ") => {
                    if let Some((end, ty, dirs, body)) = self.object_fragment(text, i) {
                        frags.push((i, end, ty, dirs, body));
                        i = end;
                        continue;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        let mut done = vec![false; frags.len()];
        for a in 0..frags.len() {
            if done[a] {
                continue;
            }
            let group: Vec<usize> = (a..frags.len())
                .filter(|&x| !done[x] && frags[x].3 == frags[a].3 && frags[x].4 == frags[a].4)
                .collect();
            if group.len() < 2 {
                continue;
            }
            let mut types: Vec<TypeId> = group.iter().map(|&x| frags[x].2).collect();
            types.sort_unstable();
            types.dedup();
            let Some(iface) = self.interface_of(&types, frags[a].4) else {
                continue;
            };
            for (k, &x) in group.iter().enumerate() {
                done[x] = true;
                let (from, to, _, dirs, body) = frags[x];
                if k == 0 {
                    let name = s.type_name(iface);
                    edits.push((from, to, format!("...on {name}{dirs}{body}")));
                    continue;
                }
                // with the space before it
                edits.push((from.saturating_sub(1), to, String::new()));
            }
        }
        edits.sort_unstable_by_key(|e| std::cmp::Reverse(e.0));
        for (from, to, with) in edits {
            self.out.replace_range(start + from..start + to, &with);
        }
    }

    /// The `...on T@d{…}` at `at` of `text`, when `T` is an object type of this subgraph: its
    /// end, `T`, the directives as written, and the `{…}`
    fn object_fragment<'t>(
        &self,
        text: &'t str,
        at: usize,
    ) -> Option<(usize, TypeId, &'t str, &'t str)> {
        let s = self.p.s;
        let name_at = at + "...on ".len();
        let name_len = text[name_at..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
        let dirs_at = name_at + name_len;
        // the body's `{` is the first one outside the directives' arguments
        let b = text.as_bytes();
        let (mut body_at, mut parens) = (dirs_at, 0i32);
        while body_at < b.len() && !(b[body_at] == b'{' && parens == 0) {
            match b[body_at] {
                b'"' => body_at = crate::query_planner::planner::text::skip_string(b, body_at),
                b'(' => parens += 1,
                b')' => parens -= 1,
                b'}' if parens == 0 => return None,
                _ => {}
            }
            body_at += 1;
        }
        if body_at >= b.len() {
            return None;
        }
        let close =
            crate::query_planner::planner::text::matching(&text[body_at + 1..], b'{', b'}')?;
        let end = body_at + 1 + close + 1;
        let ty = s.type_by_name(&text[name_at..dirs_at])?;
        let def = s.ty(ty);
        (def.kind == Kind::Object && def.sgs.contains(&self.sg)).then_some((
            end,
            ty,
            &text[dirs_at..body_at],
            &text[body_at..end],
        ))
    }

    /// An interface whose members in this subgraph are exactly `types`, with every field
    /// `body` asks for typed on it as on each of them
    fn interface_of(&self, types: &[TypeId], body: &str) -> Option<TypeId> {
        let (s, sg) = (self.p.s, self.sg);
        (0..s.types.len() as TypeId).find(|&i| {
            let def = s.ty(i);
            if def.kind != Kind::Interface || !def.sgs.contains(&sg) || def.iobj.contains(&sg) {
                return false;
            }
            let mut members = Vec::new();
            s.possible_in(i, sg, &mut members);
            members == types && self.declares(i, types, body)
        })
    }

    /// Does interface `i` of this subgraph have every field `body` asks for, with the type and
    /// arguments it has on each of its members `types`?
    fn declares(&self, i: TypeId, types: &[TypeId], body: &str) -> bool {
        let (s, sg) = (self.p.s, self.sg);
        top_fields(inner(body)).iter().all(|&name| {
            if name == "__typename" {
                return true;
            }
            let Some(nm) = s.names.get(name) else {
                return false;
            };
            // the subgraph's own interface has to declare it too, not just the supergraph's
            let Some(fi) = s.field(i, nm).filter(|&fi| s.owns(fi, sg)) else {
                return false;
            };
            let own = |f| s.sg_typed.contains_key(&(f, sg)) || s.ctx_args.contains_key(&(f, sg));
            let same = |fo| same_type(s, fi, fo) && s.args(fi) == s.args(fo) && !own(fo);
            !own(fi) && types.iter().all(|&t| s.field(t, nm).is_some_and(same))
        })
    }

    /// Is nothing left of the piece or type condition at `n`: no children, or only ones nothing
    /// is left of
    fn prints_nothing(&mut self, n: u32) -> bool {
        let p = self.p;
        if self.blank.contains(&n) {
            return true;
        }
        let blank = p.children(n).all(|c| match p.nodes[c as usize].kind {
            SelectionKind::Field(_)
            | SelectionKind::Typed(..)
            | SelectionKind::Added(_)
            | SelectionKind::Req(_) => false,
            kind => self.prints_nothing(shared_piece(p, kind).map_or(c, |piece| piece.0)),
        });
        if blank {
            self.blank.insert(n);
        }
        blank
    }

    fn sep(&mut self, first: &mut bool) {
        if !*first {
            self.out.push(' ');
        }
        *first = false;
    }

    /// Prints the children of `n` into the current selection. Pieces used once
    /// are opened in place, so identical leaves from different fragments merge.
    fn items(&mut self, n: u32, ty: TypeId, seen: &mut Leaves, first: &mut bool) {
        let (p, op, s) = (self.p, self.p.op, self.p.s);
        for c in p.children(n) {
            let kind = p.nodes[c as usize].kind;
            let undo = (self.out.len(), *first, self.keys.len());
            if let Some((root, fty, name, dirs)) = shared_piece(p, kind) {
                let rep = self.cls.rep[root as usize];
                let name = if rep == root {
                    name
                } else {
                    shared_piece(p, self.cls.kind[&rep]).unwrap().2
                };
                let root = rep;
                if p.nodes[root as usize].first_child == NONE {
                    continue; // nothing in it was needed
                }
                let named = self.uses.get(&root).copied().unwrap_or(0) > 1;
                if named {
                    let Some(at) = self.define(root, fty, name) else {
                        continue; // only fragments with nothing in them
                    };
                    self.sep(first);
                    let start = self.out.len();
                    self.out.push_str("...");
                    self.out.push_str(&self.defs[at].2);
                    self.conds(dirs);
                    // the same spread twice in one selection: once is enough
                    if seen.repeated(&self.out, start, false) {
                        self.out.truncate(undo.0);
                        *first = undo.1;
                        continue;
                    }
                    self.keys.push(KeyStep::Piece(root));
                } else if dirs.0 == dirs.1 && fty == ty {
                    self.items(root, ty, seen, first);
                } else {
                    self.sep(first);
                    self.out.push_str("...");
                    if fty == ty {
                        self.on(ty);
                    } else {
                        self.out.push_str("on ");
                        self.out.push_str(s.type_name(fty));
                    }
                    self.conds(dirs);
                    self.fragment_set(root, fty, undo, first);
                }
                continue;
            }
            match kind {
                SelectionKind::Root => {}
                SelectionKind::Field(_)
                | SelectionKind::Added(_)
                | SelectionKind::Req(_)
                | SelectionKind::Typed(..) => {
                    // written straight out; a repeated leaf is taken back below
                    let was_first = *first;
                    let mut cond_at = usize::MAX;
                    let mark = self.out.len();
                    self.sep(first);
                    let start = self.out.len();
                    let head = &mut self.out;
                    let name = match kind {
                        SelectionKind::Field(fid) | SelectionKind::Typed(fid, _) => {
                            let f = &op.fields[fid as usize];
                            if let SelectionKind::Typed(_, t) = kind {
                                super::plan::push_typed_alias(
                                    head,
                                    &op.keys,
                                    s,
                                    op.keys.name(f.key),
                                    s.type_name(t),
                                );
                                head.push(':');
                            } else if let Some(a) = f.alias {
                                head.push_str(op.text(a));
                                head.push(':');
                            }
                            head.push_str(op.text(f.name_span));
                            push_min(head, op.text(f.args));
                            if !s.ctx_args.is_empty() && ty != NONE {
                                ctx_args(
                                    p,
                                    self.sg,
                                    &self.ctx,
                                    ty,
                                    f.name,
                                    head,
                                    &mut self.unlinked,
                                );
                            }
                            cond_at = head.len();
                            push_conds(head, op.text(f.dirs));
                            f.name
                        }
                        SelectionKind::Added(nm) => {
                            head.push_str(s.names.name(nm));
                            if !s.ctx_args.is_empty() && ty != NONE {
                                ctx_args(p, self.sg, &self.ctx, ty, nm, head, &mut self.unlinked);
                            }
                            nm
                        }
                        SelectionKind::Req(i) => {
                            let (nm, args, tag) = &p.reqf[i as usize];
                            let name = s.names.name(*nm);
                            p.push_req_alias(head, name, args, *tag);
                            head.push(':');
                            head.push_str(name);
                            push_min(head, args);
                            if !s.ctx_args.is_empty() && ty != NONE {
                                ctx_args(p, self.sg, &self.ctx, ty, *nm, head, &mut self.unlinked);
                            }
                            *nm
                        }
                        _ => unreachable!(),
                    };
                    if p.nodes[c as usize].first_child == NONE {
                        if matches!(
                            kind,
                            SelectionKind::Added(_)
                                | SelectionKind::Req(_)
                                | SelectionKind::Typed(..)
                        ) {
                            self.keys.push(KeyStep::Leaf(c));
                        }
                        // same leaf twice in one selection: once is enough
                        if seen.repeated(&self.out, start, matches!(kind, SelectionKind::Field(_)))
                        {
                            self.out.truncate(mark);
                            *first = was_first;
                        } else if cond_at < self.out.len()
                            && matches!(kind, SelectionKind::Field(_))
                        {
                            self.leaves.push((mark, start, cond_at, self.out.len()));
                        }
                        continue;
                    }
                    let child = if ty == NONE {
                        NONE
                    } else {
                        s.field(ty, name).map_or(NONE, |f| s.fields[f as usize].ret)
                    };
                    self.keys.push(KeyStep::Enter(c));
                    let head = self.out.len();
                    self.set(c, child);
                    // a client field with nothing added inside: no need to go in (an aliased one
                    // goes in, the reader needs its alias)
                    let client = matches!(kind, SelectionKind::Field(_));
                    if client && self.keys.last() == Some(&KeyStep::Enter(c)) {
                        self.keys.pop();
                    } else {
                        self.keys.push(KeyStep::Exit);
                    }
                    // the same field with the same selection twice: once is enough
                    if seen.repeated_field(&self.out, start, head) {
                        self.out.truncate(mark);
                        *first = was_first;
                        self.keys.truncate(undo.2);
                    }
                }
                SelectionKind::Inline(iid) => {
                    let inl = &op.inlines[iid as usize];
                    let cty = inl
                        .cond
                        .and_then(|cs| s.type_by_name(op.text(cs)))
                        .unwrap_or(ty);
                    let dirs = op.text(inl.dirs);
                    let conds = cond_dir_ranges(dirs);
                    if conds.is_empty() && cty == ty {
                        self.items(c, ty, seen, first);
                        continue;
                    }
                    self.sep(first);
                    self.out.push_str("...");
                    match inl.cond {
                        Some(cs) if cty != ty => {
                            self.out.push_str("on ");
                            self.out.push_str(op.text(cs));
                        }
                        _ => self.on(ty),
                    }
                    push_ranges(&mut self.out, dirs, &conds);
                    self.fragment_set(c, cty, undo, first);
                }
                SelectionKind::On(t) => {
                    if t == ty {
                        self.items(c, ty, seen, first);
                        continue;
                    }
                    self.sep(first);
                    self.out.push_str("...on ");
                    self.out.push_str(s.type_name(t));
                    self.fragment_set(c, t, undo, first);
                }
                SelectionKind::Cond(span) => {
                    let dirs = op.text(span);
                    let conds = cond_dir_ranges(dirs);
                    if conds.is_empty() {
                        self.items(c, ty, seen, first);
                        continue;
                    }
                    self.sep(first);
                    self.out.push_str("...");
                    self.on(ty);
                    push_ranges(&mut self.out, dirs, &conds);
                    self.fragment_set(c, ty, undo, first);
                }
                SelectionKind::Not(span) => {
                    self.sep(first);
                    // read the name with the lexer: `@`, the name and the args can have
                    // spaces and comments between them
                    let t = self.p.op.text(span);
                    let mut lx = graphql_tools::lex::Lex::new(t);
                    lx.bump(); // past `@`
                    let to = if lx.is("include") {
                        " @skip"
                    } else {
                        " @include"
                    };
                    let rest = &t[lx.end..];
                    self.out.push_str("...");
                    self.on(ty);
                    self.out.push_str(to);
                    push_min(&mut self.out, rest);
                    self.fragment_set(c, ty, undo, first);
                }
                SelectionKind::NoneOf(k) => {
                    self.sep(first);
                    self.out.push_str("...");
                    self.on(ty);
                    self.out.push_str(" @include(if:$");
                    self.out.push_str(super::cond::none_var(self.p.op, k));
                    self.out.push(')');
                    self.fragment_set(c, ty, undo, first);
                }
                _ => unreachable!(),
            }
        }
    }

    /// `on T` for a fragment that only adds directives: some readers want every inline
    /// fragment typed. Left out where the type isn't known, and on a root type: a subgraph
    /// can name its root something else than the supergraph does.
    fn on(&mut self, ty: TypeId) {
        let s = self.p.s;
        if ty != NONE && ty != s.query && ty != s.mutation && ty != s.subscription {
            self.out.push_str("on ");
            self.out.push_str(self.p.s.type_name(ty));
        }
    }

    /// Only the `@include`/`@skip` of directives `d`
    fn conds(&mut self, d: (u32, u32)) {
        push_conds(&mut self.out, self.p.op.text(d));
    }
}

/// Only the `@include`/`@skip` of directive text: the others (`@defer`, the client's own
/// ones) mean nothing to a subgraph, or it may not even define them
fn push_conds(out: &mut String, text: &str) {
    // most fields have no directives: skip the lexer
    if !text.contains('@') {
        return;
    }
    push_ranges(out, text, &cond_dir_ranges(text));
}

/// `ranges` of directive text `text`, each after a space
fn push_ranges(out: &mut String, text: &str, ranges: &[(usize, usize)]) {
    for &(a, b) in ranges {
        out.push(' ');
        push_min(out, &text[a..b]);
    }
}

/// Counts selected field names in operation text (aliases, args, fragment
/// names and type conditions don't count). Fragment bodies are counted once.
pub fn count_fields(text: &str) -> usize {
    let mut lx = Lex::new(text);
    let (mut paren, mut brace, mut count) = (0i32, 0i32, 0usize);
    let mut prev = Tk::Eof;
    let mut prev_text = "";
    while lx.tk != Tk::Eof {
        let (tk, t) = (lx.tk, lx.text());
        lx.bump();
        match tk {
            Tk::Punct(b'(') => paren += 1,
            Tk::Punct(b')') => paren -= 1,
            Tk::Punct(b'{') if paren == 0 => brace += 1,
            Tk::Punct(b'}') if paren == 0 => brace -= 1,
            Tk::Name if paren == 0 && brace > 0 => {
                let after_spread = prev == Tk::Spread || (prev == Tk::Name && prev_text == "on");
                let directive = prev == Tk::Punct(b'@');
                if !after_spread && !directive && lx.tk != Tk::Punct(b':') {
                    count += 1;
                }
            }
            _ => {}
        }
        prev = tk;
        prev_text = t;
    }
    count
}

pub fn path_string(p: &Plan, path: u32) -> String {
    let mut s = String::new();
    for (k, list, on) in p.paths.segments(path) {
        if !s.is_empty() {
            s.push('.');
        }
        // `|T.` keeps only objects of type T before going into the field
        if on != NONE {
            s.push('|');
            s.push_str(p.s.type_name(on));
            s.push('.');
        }
        s.push_str(p.key_name(k));
        for _ in 0..list {
            s.push_str(".@");
        }
    }
    s
}

/// A field set as the representation is built from it: fields with
/// arguments under the alias the planner selected them with.
pub fn key_string(p: &Plan, sel: &KeySel) -> String {
    let mut out = String::new();
    push_key(&mut out, p, sel);
    out
}

/// `key_string` into `out`.
pub fn push_key(out: &mut String, p: &Plan, sel: &KeySel) {
    let at = out.len();
    for (i, (n, sub)) in sel.fields.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let name = p.s.names.name(*n);
        let args = sel.fargs.get(i).map_or("", |a| a.as_str());
        if !args.is_empty() || p.is_alias(*n) {
            out.push_str(&p.added_key(*n, args));
            out.push(':');
        }
        out.push_str(name);
        push_min(out, args);
        if !sub.fields.is_empty() || !sub.on.is_empty() {
            out.push('{');
            push_key(out, p, sub);
            out.push('}');
        }
    }
    if !sel.on.is_empty() {
        if out.len() != at {
            out.push(' ');
        }
        // under the planner's own key, like every `__typename` it adds
        if p.is_alias(p.s.typename) {
            out.push_str(&p.added_key(p.s.typename, ""));
            out.push(':');
        }
        out.push_str("__typename");
    }
    for (t, sub) in &sel.on {
        out.push_str(" ...on ");
        out.push_str(p.s.names.name(*t));
        out.push('{');
        push_key(out, p, sub);
        out.push('}');
    }
}

/// `,"context":[{variable, path, selection}]`: the value of each variable is
/// read at the ancestor at `path`, above each representation.
fn ctx_json(p: &Plan, f: u32, x: &super::plan::Fetch) -> String {
    if x.ctx.is_empty() {
        return String::new();
    }
    let items: Vec<String> = x
        .ctx
        .iter()
        .enumerate()
        .map(|(k, &(fd, j, anc))| {
            let a = &p.s.ctx_args[&(fd, x.sg)][j as usize];
            format!(
                "{{\"variable\":{},\"path\":{},\"selection\":{}}}",
                json_str(&p.ctx_name(f, k)),
                json_str(&path_string(p, anc)),
                json_str(&key_string(p, &a.sel))
            )
        })
        .collect();
    format!(",\"context\":[{}]", items.join(","))
}

/// `label:` of a `... @defer` fragment, as JSON (null if none).
fn defer_label(p: &Plan, id: u32) -> String {
    let dirs = super::plan::FragRef::unpack(id).dirs(p.op);
    let text = p.op.text(dirs);
    let mut lx = Lex::new(text);
    while lx.tk != Tk::Eof {
        if lx.is("label") {
            lx.bump();
            lx.bump();
            return json_str(lx.text());
        }
        lx.bump();
    }
    "null".into()
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

pub fn summary(p: &Plan) -> String {
    if p.spots.is_empty() {
        return "planned fully".into();
    }
    let mut kinds: Vec<(&str, String)> = p
        .spots
        .iter()
        .map(|s| {
            let f = if s.field == NONE {
                ""
            } else {
                p.s.names.name(s.field)
            };
            let t = if s.ty == NONE {
                "?"
            } else {
                p.s.type_name(s.ty)
            };
            (s.kind.as_str(), format!("{t}.{f}"))
        })
        .collect();
    kinds.sort();
    let total = kinds.len();
    kinds.dedup();
    let mut out = format!(
        "needs the full planner: {total} spots ({} distinct)",
        kinds.len()
    );
    for (k, at) in kinds.iter().take(20) {
        out.push_str(&format!("\n  {k} at {at}"));
    }
    out
}

pub fn render(p: &Plan, reqs: &[Request], json: bool) -> String {
    let mut out = String::new();
    if !json {
        return super::display::render(p, reqs);
    }
    out.push_str(&format!(
        "{{\"status\":{},\"fetches\":[",
        json_str(&summary(p))
    ));
    for (i, x) in p.fetches.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let reps: Vec<String> = x
            .reps
            .iter()
            .flat_map(|r| {
                let mut f = key_string(p, &p.s.ty(r.ty).keys[r.key as usize].sel);
                for q in &r.requiring_fields {
                    f.push(' ');
                    f.push_str(&key_string(p, &p.s.requires[&(*q, x.sg)]));
                }
                r.types()
                    .iter()
                    .map(move |&t| format!("...on {}{{__typename {f}}}", p.s.type_name(t)))
            })
            .collect();
        let keys: Vec<String> = x
            .reps
            .iter()
            .flat_map(|r| {
                r.types().iter().map(move |&t| {
                    format!(
                        "...on {}{{{}}}",
                        p.s.type_name(t),
                        key_string(p, &p.s.ty(r.ty).keys[r.key as usize].sel)
                    )
                })
            })
            .collect();
        out.push_str(&format!(
            "{{\"id\":{i},\"subgraph\":{},\"wave\":{},\"dependsOn\":[{}],\"kind\":\"{}\",\"path\":{},\"requires\":{},\"keys\":{}{}{}}}",
            json_str(p.s.sg_names[x.sg as usize]),
            x.wave,
            std::iter::once(x.parent).chain(x.extra_dependencies.iter().copied()).filter(|&d| d != NONE).map(|d| d.to_string()).collect::<Vec<_>>().join(","),
            if x.is_entity() { "entity" } else { "root" },
            json_str(&path_string(p, x.path)),
            json_str(&reps.join(" ")),
            json_str(&keys.join(" ")),
            ctx_json(p, i as u32, x),
            if x.defer == NONE { String::new() } else { format!(",\"defer\":{}", x.defer) }
        ));
    }
    out.push_str("],\"defers\":[");
    out.push_str(
        &p.defers
            .iter()
            .map(|d| {
                format!(
                    "{{\"path\":{},\"parent\":{},\"label\":{}}}",
                    json_str(&path_string(p, d.path)),
                    if d.parent == NONE {
                        "null".to_string()
                    } else {
                        d.parent.to_string()
                    },
                    defer_label(p, d.inline)
                )
            })
            .collect::<Vec<_>>()
            .join(","),
    );
    out.push_str("],\"renames\":[");
    out.push_str(
        &p.renames
            .iter()
            .map(|(a, k)| format!("[{},{}]", json_str(a), json_str(k)))
            .collect::<Vec<_>>()
            .join(","),
    );
    out.push_str("],\"requests\":[");
    for (i, r) in reqs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let aliases: Vec<String> = r
            .aliases
            .iter()
            .map(|a| {
                format!(
                    "[{}]",
                    a.fetches
                        .iter()
                        .map(|f| f.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            })
            .collect();
        out.push_str(&format!(
            "{{\"subgraph\":{},\"wave\":{},{}\"aliases\":[{}],\"operation\":{}}}",
            json_str(p.s.sg_names[r.sg as usize]),
            r.wave,
            if r.defer == NONE {
                String::new()
            } else {
                format!("\"defer\":{},", r.defer)
            },
            aliases.join(","),
            json_str(&r.text)
        ));
    }
    out.push_str("]}\n");
    out
}

#[cfg(test)]
mod tests {
    // the lexer skips a byte order mark, so `$<BOM>x` is `$x`
    #[test]
    fn used_vars_skips_a_byte_order_mark() {
        assert_eq!(super::used_vars("f(a:$\u{feff}x)", ""), ["x"]);
    }

    #[test]
    fn top_fields_reads_names_not_aliases() {
        assert_eq!(
            super::top_fields(r#"id a:name(x:"b c") ...on T{z} nested{inner} __typename"#),
            ["id", "name", "nested", "__typename"]
        );
    }

    const CTX_SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { stores: [Store] @join__field(graph: A) }
type Store @join__type(graph: A, key: "id") @context(name: "s") {
  id: ID!
  currency: String @join__field(graph: A)
  product: Product @join__field(graph: A)
}
type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  offer: Offer @join__field(graph: B)
}
type Offer @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  price(display: String): Int @join__field(graph: C, contextArguments: [{context: "s", name: "cur", type: "String", selection: "{ currency }"}])
}
"#;

    /// The body sent for `Offer.price` when `query` runs against `CTX_SDL`
    fn price_request(query: &str) -> String {
        use crate::query_planner::{PlannerSchemas, PlanningInput};
        let planner = PlannerSchemas::new(CTX_SDL).unwrap();
        let parsed = crate::query_planner::planner::doc::Parsed::new(query.into()).unwrap();
        let input = PlanningInput {
            parsed: &parsed,
            name: None,
            labels: 0,
            rejected: &[],
            reuse: false,
            defer: false,
        };
        let program = planner.program(&input, None, |_| usize::MAX, None).unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut out = Vec::new();
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                if body.contains("price") {
                    return body;
                }
                let reply = if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"offer":{"__typename":"Offer","id":"7"}}]}}"#
                } else {
                    r#"{"data":{"stores":[{"__typename":"Store","id":"s1","currency":"USD","product":{"__typename":"Product","id":"1"}}]}}"#
                };
                run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
            }
        }
        panic!("no request for price");
    }

    // a client variable named like the router's @fromContext ones is left alone
    #[test]
    fn client_variable_named_like_a_context_one() {
        let body = price_request(
            "query($contextualArgument_7_0:String){ stores { product { offer { price(display:$contextualArgument_7_0) } } } }",
        );
        assert!(
            body.contains("price(display:$contextualArgument_7_0,cur:$__context_0)")
                && body.contains("$contextualArgument_7_0:String"),
            "{body}"
        );
    }

    // `$ x` is a use of `x`, so it's declared and sent
    #[test]
    fn space_after_dollar() {
        let body = price_request(
            "query($x:String){ stores { product { offer { price(display:$ x) } } } }",
        );
        assert!(body.contains("$x:String"), "{body}");
    }
}
