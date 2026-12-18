// When a fetch runs: the `@include`/`@skip` around its fields, read off the
// planned selection (not the printed text).

use super::op::{Op, Span};
use super::plan::{cond_dirs, Plan, SelectionKind};
use super::schema::{TypeId, NONE};

/// The variable the router fills in for `SelectionKind::NoneOf(k)`
// ponytail: names are leaked once per index and kept for good, as many as the biggest plan
// ever needed
pub fn none_name(k: u32) -> &'static str {
    static NAMES: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    while names.len() <= k as usize {
        let name = format!("__none_{}", names.len());
        names.push(Box::leak(name.into_boxed_str()));
    }
    names[k as usize]
}

/// The name of the router's `k`-th variable in `op`: `none_name`, skipping the ones the client
/// declared (`query($__none_0: Boolean)`)
pub fn none_var(op: &Op, k: u32) -> &'static str {
    let taken = |name: &str| op.vars.iter().any(|&(n, _)| op.text(n) == name);
    if !op
        .vars
        .iter()
        .any(|&(n, _)| op.text(n).starts_with("__none_"))
    {
        return none_name(k);
    }
    let (mut i, mut left) = (0, k);
    loop {
        let name = none_name(i);
        if !taken(name) {
            if left == 0 {
                return name;
            }
            left -= 1;
        }
        i += 1;
    }
}

/// Holds when variable `var` is `want`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct Atom<'o> {
    pub var: &'o str,
    pub want: bool,
}

/// All of its atoms hold. Sorted, no duplicates, never `$a` and `!$a`.
pub type Chain<'o> = Vec<Atom<'o>>;

/// When something runs: `None` always, otherwise when any chain holds (an
/// empty list is never).
pub type RunsWhen<'o> = Option<Vec<Chain<'o>>>;

/// When any field under the selection node `n` is asked for.
pub fn runs_when<'o>(p: &Plan<'_, 'o>, n: u32) -> RunsWhen<'o> {
    let mut out = Vec::new();
    let mut chain = Vec::new();
    if walk(p, n, &mut chain, &mut out, &all) {
        return None;
    }
    Some(tidy(out))
}

/// When any of `nodes` runs.
pub fn any_of<'o>(p: &Plan<'_, 'o>, nodes: impl IntoIterator<Item = u32>) -> RunsWhen<'o> {
    let mut out = Vec::new();
    for n in nodes {
        let mut chain = Vec::new();
        if walk(p, n, &mut chain, &mut out, &all) {
            return None;
        }
    }
    Some(tidy(out))
}

/// When any of `nodes` runs for an entity of one of `objs`: an escaped field asked for only
/// on other object types (`Plan::unit_objs`) doesn't count.
pub fn any_of_for<'o>(
    p: &Plan<'_, 'o>,
    nodes: impl IntoIterator<Item = u32>,
    objs: &[TypeId],
) -> RunsWhen<'o> {
    let keep = |n: u32, unit: u32| match p.unit_objs.get(&(n, unit)) {
        Some(on) if !on.is_empty() => on.iter().any(|t| objs.contains(t)),
        _ => true,
    };
    let mut out = Vec::new();
    for n in nodes {
        let mut chain = Vec::new();
        if walk(p, n, &mut chain, &mut out, &keep) {
            return None;
        }
    }
    Some(tidy(out))
}

/// Is everything under `n` a field added for another fetch (a key, nothing the client asked
/// for)? Such a fetch only has to run when one that needs it does.
pub fn keys_only(p: &Plan<'_, '_>, n: u32) -> bool {
    p.children(n).all(|c| match p.nodes[c as usize].kind {
        // `Req` is a planner-added field too, just aliased or with arguments
        SelectionKind::Added(_) | SelectionKind::Req(_) => true,
        SelectionKind::Inline(_)
        | SelectionKind::On(_)
        | SelectionKind::Cond(_)
        | SelectionKind::Not(_)
        | SelectionKind::NoneOf(_) => keys_only(p, c),
        _ => false,
    })
}

#[inline(always)]
fn all(_: u32, _: u32) -> bool {
    true
}

/// Pushes a chain per way a field below `n` is asked for, under `chain`.
/// `true` as soon as one is asked for unconditionally (the whole thing always runs).
fn walk<'o, K: Fn(u32, u32) -> bool>(
    p: &Plan<'_, 'o>,
    n: u32,
    chain: &mut Chain<'o>,
    out: &mut Vec<Chain<'o>>,
    keep: &K,
) -> bool {
    let op = p.op;
    for c in p.children(n) {
        let mark = chain.len();
        let ok = match p.nodes[c as usize].kind {
            SelectionKind::Root => true,
            SelectionKind::Field(fid) | SelectionKind::Typed(fid, _) => {
                let f = &op.fields[fid as usize];
                push_dirs(op, f.dirs, false, chain) && leaf(chain, out)
            }
            SelectionKind::Added(_) | SelectionKind::Req(_) => leaf(chain, out),
            SelectionKind::Inline(iid) => {
                let inl = &op.inlines[iid as usize];
                push_dirs(op, inl.dirs, false, chain) && walk(p, c, chain, out, keep)
            }
            SelectionKind::On(_) => walk(p, c, chain, out, keep),
            SelectionKind::Cond(span) => {
                push_dirs(op, span, false, chain) && walk(p, c, chain, out, keep)
            }
            SelectionKind::Not(span) => {
                push_dirs(op, span, true, chain) && walk(p, c, chain, out, keep)
            }
            SelectionKind::NoneOf(k) => {
                chain.push(Atom {
                    var: none_var(p.op, k),
                    want: true,
                });
                walk(p, c, chain, out, keep)
            }
            SelectionKind::Spread(v, sid) => {
                let root = p.variants[v as usize].root;
                push_dirs(op, op.spreads[sid as usize].dirs, false, chain)
                    && piece(p, root, chain, out, keep)
            }
            SelectionKind::Shared(root, _) => piece(p, root, chain, out, keep),
            SelectionKind::Unit(root, _) => keep(n, root) && piece(p, root, chain, out, keep),
        };
        chain.truncate(mark);
        if ok {
            return true;
        }
    }
    false
}

fn piece<'o, K: Fn(u32, u32) -> bool>(
    p: &Plan<'_, 'o>,
    root: u32,
    chain: &mut Chain<'o>,
    out: &mut Vec<Chain<'o>>,
    keep: &K,
) -> bool {
    // the printer skips a piece nothing in was needed
    if p.nodes[root as usize].first_child == NONE {
        return false;
    }
    walk(p, root, chain, out, keep)
}

/// A field is asked for under `chain`: `true` when that's always.
fn leaf<'o>(chain: &Chain<'o>, out: &mut Vec<Chain<'o>>) -> bool {
    let mut c = chain.clone();
    c.sort_unstable();
    c.dedup();
    if c.windows(2).any(|w| w[0].var == w[1].var) {
        return false; // `$a` and `!$a`: never
    }
    out.push(c);
    out.last().unwrap().is_empty()
}

/// Adds the conditions of the directives in `d` (flipped by `not`). `false`
/// when one of them never holds (`@include(if: false)`).
pub(crate) fn push_dirs<'o>(op: &Op<'o>, d: Span, not: bool, chain: &mut Chain<'o>) -> bool {
    if d.0 == d.1 {
        return true;
    }
    for span in cond_dirs(op, d) {
        let Some((include, value)) = parse_dir(op.text(span)) else {
            continue;
        };
        let include = include != not;
        match value {
            Value::Lit(v) => {
                if v != include {
                    return false;
                }
            }
            Value::Var(var) => chain.push(Atom { var, want: include }),
        }
    }
    true
}

#[derive(PartialEq)]
pub(crate) enum Value<'o> {
    Var(&'o str),
    Lit(bool),
}

/// Two directive lists with the same `@include` / `@skip`, however they're spelled
/// (`@skip( if: # c\n $x)`) or ordered. All of them count, not just the first: `@include(if: $a)
/// @skip(if: $b)` isn't `@include(if: $a)`
pub(crate) fn same_dir(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // one directive at most on each side, the usual case: no list to build
    if let (Some(x), Some(y)) = (lone_cond(a), lone_cond(b)) {
        return x == y;
    }
    let (Some(x), Some(y)) = (conds_of(a), conds_of(b)) else {
        return false;
    };
    x.iter().all(|d| y.contains(d)) && y.iter().all(|d| x.contains(d))
}

/// `text` with at most one directive: its `@include` / `@skip`, if it has one that can fail.
/// `None` when there may be more than one directive
fn lone_cond(text: &str) -> Option<Option<(bool, Value<'_>)>> {
    if text.bytes().filter(|&c| c == b'@').count() > 1 {
        return None;
    }
    Some(parse_dir(text).filter(|d| !matches!(d, (include, Value::Lit(v)) if v == include)))
}

/// Each `@include` / `@skip` in `text`, without the ones that always pass. `None` when one
/// can't be read
fn conds_of(text: &str) -> Option<Vec<(bool, Value<'_>)>> {
    let mut out = Vec::new();
    for (i, j) in super::plan::cond_dir_ranges(text) {
        let d = parse_dir(&text[i..j])?;
        if !matches!(d, (include, Value::Lit(v)) if v == include) {
            out.push(d);
        }
    }
    Some(out)
}

/// `@include(if: $x)` -> (true, $x), `@skip(if: false)` -> (false, false). Read token by token,
/// so a comment or comma anywhere is fine.
pub(crate) fn parse_dir(text: &str) -> Option<(bool, Value<'_>)> {
    use graphql_tools::lex::{Lex, Tk};
    let mut lx = Lex::new(text);
    if lx.tk != Tk::P(b'@') {
        return None;
    }
    lx.bump();
    let include = lx.is("include");
    if !include && !lx.is("skip") {
        return None;
    }
    lx.bump();
    if lx.tk != Tk::P(b'(') {
        return None;
    }
    lx.bump();
    while lx.tk == Tk::Name {
        let arg = lx.is("if");
        lx.bump();
        if lx.tk != Tk::P(b':') {
            return None;
        }
        lx.bump();
        if arg {
            return match lx.tk {
                Tk::P(b'$') => {
                    lx.bump();
                    (lx.tk == Tk::Name).then(|| (include, Value::Var(lx.text())))
                }
                Tk::Name if lx.is("true") => Some((include, Value::Lit(true))),
                Tk::Name if lx.is("false") => Some((include, Value::Lit(false))),
                _ => None,
            };
        }
        lx.skip_group();
    }
    None
}

/// Drops chains a shorter one covers (`$a || $a && $b` is `$a`), sorted.
fn tidy(mut chains: Vec<Chain<'_>>) -> Vec<Chain<'_>> {
    chains.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    let mut kept: Vec<Chain> = Vec::with_capacity(chains.len());
    for c in chains {
        if !kept.iter().any(|k| k.iter().all(|a| c.contains(a))) {
            kept.push(c);
        }
    }
    kept.sort_unstable();
    kept
}

/// Whether `when` holds for these variable values.
pub fn holds(when: &RunsWhen, is_true: impl Fn(&str) -> bool) -> bool {
    match when {
        None => true,
        Some(chains) => chains
            .iter()
            .any(|c| c.iter().all(|a| is_true(a.var) == a.want)),
    }
}
