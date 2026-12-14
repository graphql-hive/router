// The planner: one walk over the query as written.
//
// A fetch's selection is a small tree of PNodes. Most nodes just point at a
// written field / inline fragment; the planner only adds keys, __typename and
// `... on T` wrappers. Fragments are planned once per (fragment, subgraph): the
// local part becomes a fragment "variant" printed as a named fragment, and the
// parts that need another subgraph ("escapes") get replayed at each spread.

use super::cond;
use super::lex::FxMap;
use super::op::{Op, Sel, Span};
use super::schema::{KeySel, Schema, SubgraphId, TypeId, F_LIST, F_REQUIRES, LIST_SHIFT, NONE};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SelectionKind {
    Root,
    Field(u32),
    Inline(u32),
    On(TypeId),
    Spread(u32, u32),    // (variant, written spread)
    Added(u32),          // planner-added field, schema name id
    Cond(Span),          // `... @include(..)` wrapper carried into another subgraph
    Shared(u32, TypeId), // sub-selection planned once, shared by several object types
    Unit(u32, TypeId),   // an escaped field planned once (root, entity type)
    Req(u32),            // planner-added field with arguments (index into `reqf`), aliased
    Typed(u32, TypeId), // written field aliased `key__Type` (the subgraph types it differently), renamed back
    Not(Span),          // `... @skip(..)` for a written `@include(..)` and back: one directive
    NoneOf(u32),        // `... @include(if: $__none_k)`: on unless every atom of `nones[k]` holds
}

/// Alias of a written field a subgraph types differently, under `... on ty`.
/// Where each written field and selection set sits, for `key_shared`
pub(crate) struct SetLinks {
    /// field -> the set it's written in
    field_in: Vec<u32>,
    /// set -> the set an inline fragment with it is written in (NONE when not an inline's)
    inline_in: Vec<u32>,
    /// set -> the fragment it's the selection of (NONE when not a fragment's)
    frag_of: Vec<u32>,
    /// set -> a field's sub-selection (or the root)
    field_level: Vec<bool>,
    /// (fragment, set a spread of it is written in), sorted
    spread_in: Vec<(u32, u32)>,
}

impl SetLinks {
    fn new(op: &Op) -> Self {
        let n = op.sets.len();
        let mut l = SetLinks {
            field_in: vec![NONE; op.fields.len()],
            inline_in: vec![NONE; n],
            frag_of: vec![NONE; n],
            field_level: vec![false; n],
            spread_in: Vec::new(),
        };
        for set in 0..n as u32 {
            for sel in op.set(set) {
                match *sel {
                    Sel::Field(f) => l.field_in[f as usize] = set,
                    Sel::Inline(i) => l.inline_in[op.inlines[i as usize].set as usize] = set,
                    Sel::Spread(sp) => l.spread_in.push((op.spreads[sp as usize].frag, set)),
                }
            }
        }
        l.spread_in.sort_unstable();
        for (i, f) in op.frags.iter().enumerate() {
            if f.set != NONE {
                l.frag_of[f.set as usize] = i as u32;
            }
        }
        for f in &op.fields {
            if f.set != NONE {
                l.field_level[f.set as usize] = true;
            }
        }
        if op.root != NONE {
            l.field_level[op.root as usize] = true;
        }
        l
    }

    /// The field-level sets `set` ends up in, through inline fragments and spreads
    fn up(&self, set: u32, frags: &mut Vec<u32>, out: &mut Vec<u32>) {
        if set == NONE {
            return;
        }
        if self.field_level[set as usize] {
            out.push(set);
        }
        let inline_in = self.inline_in[set as usize];
        if inline_in != NONE {
            return self.up(inline_in, frags, out);
        }
        let frag = self.frag_of[set as usize];
        // a cycle is invalid anyway, just don't loop on one
        if frag == NONE || frags.contains(&frag) {
            return;
        }
        frags.push(frag);
        let at = self.spread_in.partition_point(|&(f, _)| f < frag);
        for &(f, s) in &self.spread_in[at..] {
            if f != frag {
                break;
            }
            self.up(s, frags, out);
        }
        frags.pop();
    }
}

/// How many written fields of `set` (inline fragments and spreads flattened) have `key`
fn key_count(op: &Op, set: u32, key: u32, frags: &mut Vec<u32>) -> usize {
    let mut n = 0;
    for sel in op.set(set) {
        n += match *sel {
            Sel::Field(f) => (op.fields[f as usize].key == key) as usize,
            Sel::Inline(i) => key_count(op, op.inlines[i as usize].set, key, frags),
            Sel::Spread(sp) => {
                let frag = op.spreads[sp as usize].frag;
                if frags.contains(&frag) {
                    continue;
                }
                frags.push(frag);
                let n = key_count(op, op.frags[frag as usize].set, key, frags);
                frags.pop();
                n
            }
        };
    }
    n
}

pub fn typed_alias(key: &str, ty: &str) -> String {
    format!("{key}__{ty}")
}

/// Response key of a planner-added field with arguments: its name and a hash
/// of the arguments, so two of them (or a written one) never clash.
pub fn req_alias(name: &str, args: &str, tag: u32) -> String {
    let mut out = String::new();
    push_req_alias(&mut out, name, args, tag);
    out
}

/// `req_alias` written onto `out`. `tag`: which type a field typed differently by sibling
/// types is aliased for (see `check_apart`), 0 for none
pub fn push_req_alias(out: &mut String, name: &str, args: &str, tag: u32) {
    use std::fmt::Write;
    let mut h: u32 = 0x811c9dc5;
    let mut buf = [0u8; 4];
    // the bytes of `bare_args(args)`, without building it
    for c in args.chars().filter(|c| !c.is_whitespace() && *c != ',') {
        for &b in c.encode_utf8(&mut buf).as_bytes() {
            h = (h ^ b as u32).wrapping_mul(0x01000193);
        }
    }
    let _ = write!(out, "{name}_{h:08x}");
    if tag != 0 {
        let _ = write!(out, "_{tag}");
    }
}

/// Arguments without whitespace and commas (outside of what we compare, they don't matter).
pub fn bare_args(args: &str) -> String {
    args.chars()
        .filter(|c| !c.is_whitespace() && *c != ',')
        .collect()
}

#[derive(Clone, Copy)]
pub struct SelectionNode {
    pub kind: SelectionKind,
    pub first_child: u32,
    pub last_child: u32,
    pub next_sibling: u32,
}

pub struct Fetch {
    pub sg: SubgraphId,
    pub root: u32,
    pub parent: u32,
    pub path: u32,
    pub wave: u32,
    /// representation shape per type
    pub reps: Vec<RepresentationPlan>,
    /// fetches other than the parent this one waits for (they provide @requires fields)
    pub extra_dependencies: Vec<u32>,
    /// holds fields with @requires: kept apart from the plain fetch at the same path
    pub has_requires: bool,
    /// a root query merged in at `path` (a field returning the query type
    /// there): has a parent, sends no representations
    pub is_nested_query: bool,
    /// @fromContext arguments of fields resolved here: (field, argument
    /// index, path of the ancestor the value is read from)
    pub ctx: Vec<(u32, u32, u32)>,
    /// deferred block it belongs to (index into `defers`), NONE: primary
    pub defer: u32,
}

/// A `... @defer` fragment placed at a path.
pub struct Defer {
    pub inline: u32,
    pub path: u32,
    /// the block it's nested in (NONE: primary)
    pub parent: u32,
}

#[derive(Clone)]
pub struct RepresentationPlan {
    pub ty: TypeId,
    /// key index in the schema
    pub key: u32,
    /// fields resolved here whose @requires fields ride along in the representation
    pub requiring_fields: Vec<u32>,
    /// the objects it's sent for, when `ty` is abstract and only some of its
    /// objects need it here (empty: all of them)
    pub objs: Vec<TypeId>,
}

impl RepresentationPlan {
    /// The types the representation is written for: `ty`, or each of `objs`.
    pub fn types(&self) -> &[TypeId] {
        if self.objs.is_empty() {
            std::slice::from_ref(&self.ty)
        } else {
            &self.objs
        }
    }
}

impl Fetch {
    pub fn is_entity(&self) -> bool {
        self.parent != NONE && !self.is_nested_query
    }
}

pub struct FragmentVariant {
    pub frag: u32,
    pub sg: SubgraphId,
    pub ty: TypeId,
    /// the spread site's type when it rules out some of `ty`'s objects; the
    /// body is planned under it so branches that can't match there drop out
    pub outer: TypeId,
    pub root: u32,
    pub esc: (u32, u32),
    pub empty: bool,
}

#[derive(Clone, Copy)]
pub struct Escape {
    rel: u32,
    ty: TypeId,
    sg: SubgraphId,
    /// NONE: a reference to another escape list (a nested fragment / unit);
    /// else a written field, or an inline fragment / spread tagged INL / SPR
    field: u32,
    conds: u32,
    key: u32,
    outer: TypeId,
    range: (u32, u32),
    req: bool,
    /// the key's fields come from other subgraphs first (`hop_key`)
    hop: bool,
    /// a field of the root query type below the root: a root query of its
    /// own owner, merged in at the path (`query_fetch`)
    query: bool,
    /// keys to add at the escape's position (index into `pends`), added only
    /// when the escape is actually planned somewhere
    pend: u32,
    /// object type the escape sits on, to drop it at spreads where that type
    /// can't show up (NONE: an abstract position, never dropped that way)
    at: TypeId,
    root_obj: TypeId,
    /// several owners, none is the subgraph it escapes from: the owner is
    /// picked when it's planned in a fetch (see `pick_owners`)
    multi: bool,
    /// for a reference to a fragment's list: the type condition its spread
    /// adds to the first segment of the paths in it (NONE if none)
    on: TypeId,
    /// the `... @defer` fragment (inline fragment index) it's fetched for, NONE if none
    defer: u32,
}

/// Response paths as a trie of (parent, type condition, response key). The
/// type condition is the one the field was selected under (NONE if none), so
/// `... on A { x }` and `... on B { x }` are different paths: what's fetched
/// below them can't mix, even when both hold the same type.
#[derive(Default)]
pub struct Paths {
    /// (parent, response key, lists deep, type condition)
    pub nodes: Vec<(u32, u32, u8, TypeId)>,
    map: FxMap<(u32, u32, TypeId), u32>,
    /// the same path with every type condition left out
    pub plain: Vec<u32>,
}

impl Paths {
    fn new(n: usize) -> Self {
        let mut p = Paths {
            nodes: Vec::with_capacity(n),
            map: map_for(n),
            plain: Vec::with_capacity(n),
        };
        p.nodes.push((NONE, NONE, 0, NONE));
        p.plain.push(0);
        p
    }
    pub fn child(&mut self, parent: u32, key: u32, list: u8, on: TypeId) -> u32 {
        if let Some(&id) = self.map.get(&(parent, key, on)) {
            return id;
        }
        let pp = self.plain[parent as usize];
        let plain = if on == NONE && pp == parent {
            NONE
        } else {
            self.child(pp, key, list, NONE)
        };
        let id = self.nodes.len() as u32;
        self.nodes.push((parent, key, list, on));
        self.plain.push(if plain == NONE { id } else { plain });
        self.map.insert((parent, key, on), id);
        id
    }
    pub fn concat(&mut self, base: u32, rel: u32) -> u32 {
        if rel == 0 {
            return base;
        }
        let (p, k, l, on) = self.nodes[rel as usize];
        let b = self.concat(base, p);
        self.child(b, k, l, on)
    }
    /// (response key, list, type condition) from the root down
    /// `concat`, with type condition `on` on the first segment of `rel`
    /// unless it has one of its own.
    pub fn concat_on(&mut self, base: u32, rel: u32, on: TypeId) -> u32 {
        if rel == 0 || on == NONE {
            return self.concat(base, rel);
        }
        let (p, k, l, o) = self.nodes[rel as usize];
        if p == 0 {
            return self.child(base, k, l, if o == NONE { on } else { o });
        }
        let b = self.concat_on(base, p, on);
        self.child(b, k, l, o)
    }
    pub fn segments(&self, mut p: u32) -> Vec<(u32, u8, TypeId)> {
        let mut v = Vec::new();
        while p != 0 {
            let (parent, k, l, on) = self.nodes[p as usize];
            v.push((k, l, on));
            p = parent;
        }
        v.reverse();
        v
    }
}

/// An escaped inline fragment / fragment spread (index tagged into `Escape::field`).
const INL: u32 = 1 << 30;
const SPR: u32 = 1 << 29;
/// A field fetched through its parent (index into `chains`): the parent's
/// position has a key the owner can use, the field's own doesn't.
const CHN: u32 = 1 << 28;
const TAGS: u32 = INL | SPR | CHN;
/// Response key ids past the operation's own (see `key_id`).
const EXTRA_KEY: u32 = 1 << 30;
/// `PendingKeySelection::req` for a key whose fields come from other subgraphs
const HOP: u32 = u32::MAX - 1;
/// subgraph of a lifted escape nobody can fetch
const NOBODY: SubgraphId = SubgraphId::MAX;

enum Apply {
    Skip,
    Plain(TypeId),
    Direct(TypeId),
    Split(Vec<TypeId>),
}

/// Same field name with other arguments, at any depth.
fn sels_clash(a: &KeySel, b: &KeySel) -> bool {
    a.fields.iter().enumerate().any(|(i, (n, sa))| {
        b.fields.iter().enumerate().any(|(j, (m, sb))| {
            n == m && (bare_args(&a.fargs[i]) != bare_args(&b.fargs[j]) || sels_clash(sa, sb))
        })
    })
}

/// Every field of `want` (nested) is in `have`.
fn covers(have: &KeySel, want: &KeySel) -> bool {
    want.fields
        .iter()
        .all(|(n, w)| have.fields.iter().any(|(m, h)| m == n && covers(h, w)))
}

fn has_type(possible: &[(TypeId, SubgraphId)], o: TypeId) -> bool {
    possible
        .get(possible.partition_point(|e| e.0 < o))
        .is_some_and(|e| e.0 == o)
}

/// A deep escape `split_deep` could move to a root request: the owners
/// that could take it there, and those that could take it by an entity
/// fetch with nothing escaping further (empty: it must move).
struct DeepCand {
    roots: Vec<SubgraphId>,
    entity: Vec<SubgraphId>,
}

/// What waits on each fetch (`delay_to_batch`), flat.
struct FetchDependents {
    start: Vec<u32>,
    list: Vec<u32>,
}

impl FetchDependents {
    fn of(&self, f: u32) -> &[u32] {
        &self.list[self.start[f as usize] as usize..self.start[f as usize + 1] as usize]
    }
}

/// What an entity fetch asks for, as entity reuse compares it (`delay_to_batch`
/// with reuse on).
struct ReuseCandidate {
    /// the first wave it can run in
    wave: u32,
    sg: SubgraphId,
    defer: u32,
    ty: TypeId,
    /// a bit per field, for quick misses
    mask: u64,
    /// the fields, sorted
    ids: Vec<u32>,
    /// the first wave of a fetch it could copy from (`u32::MAX`: none)
    first: u32,
    /// right below a root fetch: only those count as sources
    top: bool,
}

/// `ReuseCandidate` per fetch, `None` for one without a `conflict` (or more types, object
/// fields), then the entity fetches per (subgraph, block) of those that have one.
struct ReuseIndex(
    Vec<Option<ReuseCandidate>>,
    FxMap<(SubgraphId, u32), Vec<u32>>,
);

impl ReuseIndex {
    /// Does `src` ask for everything `copier` does, on the same type?
    fn covers(src: &ReuseCandidate, copier: &ReuseCandidate) -> bool {
        src.sg == copier.sg
            && src.defer == copier.defer
            && src.ty == copier.ty
            && copier.mask & !src.mask == 0
            && copier.ids.iter().all(|f| src.ids.binary_search(f).is_ok())
    }

    /// Is the one of `a` and `b` ready first the first fetch the other could
    /// copy from, right below a root fetch? Then they never share a request.
    /// Fetches ready in the same wave can't copy from each other: neither is
    /// in the response before the other goes.
    fn conflict(&self, a: u32, b: u32) -> bool {
        let (Some(x), Some(y)) = (&self.0[a as usize], &self.0[b as usize]) else {
            return false;
        };
        let (src, copier) = if x.wave < y.wave { (x, y) } else { (y, x) };
        src.top && src.wave < copier.wave && src.wave <= copier.first && Self::covers(src, copier)
    }
}

/// Keys (and @requires fields) to select under `node` once its selection is walked.
#[derive(Clone, Copy)]
struct PendingKeySelection {
    node: u32,
    node_ty: TypeId,
    o: TypeId,
    /// type the key belongs to: `o`, or an interface `o` is fetched as
    key_type: TypeId,
    key: u32,
    /// field with @requires in `target` (NONE if none)
    req: u32,
    target: SubgraphId,
    from: SubgraphId,
    /// what a parent field's @provides gives at `node` (see `Ctx::prov`)
    prov: u32,
    /// the key's fields come from other subgraphs first (with `req` a field
    /// of the target: required fields too)
    hop: bool,
    /// the field's own directives: its `@include`/`@skip` go over required fields
    dirs: Span,
}

pub struct PlanningIssue {
    pub kind: &'static str,
    pub ty: TypeId,
    pub field: u32,
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub visited: usize,
    pub frag_computed: usize,
    pub frag_reused: usize,
    pub splits: usize,
    pub object_variants: usize,
    pub replays: usize,
    pub recorded: usize,
    pub pieces: usize,
    pub pieces_reused: usize,
    /// planned twice: some entity paths needed their type conditions
    pub second_pass: bool,
}

#[derive(Clone, Copy)]
struct SelectionContext {
    sg: SubgraphId,
    fetch: u32, // NONE while recording a fragment variant
    node: u32,
    ty: TypeId,
    path: u32,
    conds: u32,
    /// type of the field this selection set belongs to; an inline fragment on
    /// another abstract type narrows `ty` but objects must still fit `outer`
    outer: TypeId,
    /// object type picked by a type condition right at the fragment's root,
    /// so deeper escapes can be dropped at spreads where it can't show up
    root_obj: TypeId,
    /// what a parent field's @provides says this subgraph can resolve here
    /// (index into `provs`), NONE when nothing is provided
    prov: u32,
    /// written type condition this selection is under, relative to its
    /// field (NONE if none); goes into the paths of fields selected here
    on: TypeId,
    /// right inside a `... @defer` fragment (its index): every field goes
    /// to an entity fetch of its own, in a deferred block
    defer: u32,
    /// which other subgraphs could fetch the object here too, and below a union field the
    /// members they all have (index into `scopes`, NONE for none), see `child_scope`
    scope: u32,
}

#[allow(clippy::type_complexity)] // memo keys
pub struct Plan<'s, 'o> {
    pub s: &'s Schema<'s>,
    pub op: &'o Op<'o>,
    pub nodes: Vec<SelectionNode>,
    pub fetches: Vec<Fetch>,
    pub variants: Vec<FragmentVariant>,
    pub escapes: Vec<Escape>,
    pub paths: Paths,
    pub spots: Vec<PlanningIssue>,
    pub stats: Stats,
    pub conds: Vec<(Span, u32)>,
    /// What `SelectionKind::NoneOf(k)` waits on: on unless all of `nones[k]` hold. The router works
    /// each one out per request and sends it as the `Boolean!` variable `cond::none_name(k)`
    pub nones: Vec<Vec<cond::Atom<'o>>>,
    /// planner-added fields with arguments: (name, arguments as written)
    /// (name, arguments, tag) of each `SelectionKind::Req`, see `req_alias`
    pub reqf: Vec<(u32, String, u32)>,
    /// (name, tag) of planner-added fields aliased per type in a selection set where sibling
    /// types type them differently (`check_apart`). The executor reads their values there too
    pub apart_tags: Vec<(u32, u32)>,
    /// (name, type signature) per tag - 1, see `alias_apart`
    apart_sigs: Vec<(u32, (TypeId, u16, u8))>,
    req_ids: FxMap<(u32, String, u32), u32>,
    pub extra_keys: Vec<String>,
    /// (alias, response key) to rename back in responses (see `SelectionKind::Typed`)
    pub renames: Vec<(String, String)>,
    alias_next: bool,
    /// built on first use, see `key_shared`
    set_links: Option<SetLinks>,
    /// the field an escape unit is being planned for (see `split_off`)
    unit_root: u32,
    extra_ids: FxMap<String, u32>,
    same_field: FxMap<(u32, u32), u32>,
    query_memo: FxMap<(SubgraphId, u32, u32), u32>,
    replayed: FxMap<(u32, u32, u32, u32, TypeId, TypeId), ()>,
    unit_memo: FxMap<(u32, SubgraphId, TypeId), (u32, (u32, u32))>,
    /// (node, unit) of an escaped field on an abstract entity type: the object types it was
    /// asked for there, empty for all of them. Entities of other types don't need its
    /// conditions to hold (see `cond::any_of_for`).
    pub unit_objs: FxMap<(u32, u32), Vec<TypeId>>,
    /// (written parent field, keyless escape it lifts)
    chains: Vec<(u32, u32)>,
    chain_memo: FxMap<(u32, u32, SubgraphId), u32>,
    /// spots of units planned only to compare owners (see `unkeyed`)
    stashed: FxMap<u32, Vec<PlanningIssue>>,
    /// parent's node at a requires fetch's position (`requires_fetch`):
    /// required leaves already selected there need no provider
    req_at: u32,
    /// and what the parent's @provides gives there: provided required
    /// fields are selected in the parent instead (`select_sel`)
    req_prov: u32,
    /// `@include`/`@skip` over the field a requires fetch is for: what's fetched only for
    /// it (its providers) goes under them too, so nothing's fetched when it's off
    req_conds: u32,
    /// the directives of that field itself
    req_dirs: Span,
    /// escapes recorded with no key: lifted onto their parent field (`lift`)
    keyless: usize,
    /// `split_deep`: a dry pass records each deep escape that could move
    /// (`deep_cands`), then the moves picked (`deep_pick`, in the same order)
    deep_dry: bool,
    deep_other: bool,
    deep_cands: Vec<DeepCand>,
    deep_pick: Option<Vec<Option<SubgraphId>>>,
    deep_at: usize,
    piece_memo: FxMap<(u32, SubgraphId, TypeId, u32, u32), (u32, (u32, u32))>,
    same_spread: FxMap<(u32, u32, u32), ()>,
    variant_memo: FxMap<(u32, SubgraphId, TypeId, TypeId, u32, u32), u32>,
    /// (other subgraphs that could fetch the object, members left at a union field), see
    /// `child_scope`
    scopes: Vec<(Vec<SubgraphId>, Option<Vec<TypeId>>)>,
    narrow_memo: FxMap<(TypeId, SubgraphId, TypeId, TypeId), TypeId>,
    branch_memo: FxMap<u32, bool>,
    provs: Vec<&'s KeySel>,
    prov_ids: FxMap<usize, u32>,
    fetch_memo: FxMap<(SubgraphId, u32, u32), u32>,
    root_memo: FxMap<SubgraphId, u32>,
    /// Subgraphs a root field can only come from: a root field with a choice goes to one
    root_need: Vec<SubgraphId>,
    /// The first root fetch of a root-level `... @defer` block, per subgraph
    defer_roots: FxMap<(SubgraphId, u32), u32>,
    /// Root-level `... @defer` fragments, planned after the rest of the root: (fragment id,
    /// selection, wrapping directives, conditions, block it's written in)
    root_later: Vec<(u32, u32, Vec<Span>, u32, u32)>,
    possible: FxMap<(TypeId, SubgraphId), (u32, u32)>,
    possible_pool: Vec<TypeId>,
    pending: Vec<PendingKeySelection>,
    multi_q: Vec<(SelectionContext, Escape)>,
    pends: Vec<PendingKeySelection>,
    rec: Vec<Escape>,
    tmp: Vec<TypeId>,
    pub max_wave: u32,
    /// mutation root response keys: (key, @include/@skip of each occurrence,
    /// places it may run: (fetch, node, the field's own directives))
    mut_keys: Vec<(u32, Vec<Vec<Span>>, Vec<(u32, u32, Span)>)>,
    /// plain paths whose entity fetches keep their type conditions (second
    /// pass), and all their prefixes
    typed: FxMap<u32, ()>,
    /// path -> the path entity fetches and replays are keyed by (see `fpath`)
    canon: Vec<u32>,
    /// plain paths where two fields that can't merge met in one entity
    /// selection, and all their prefixes
    pub clashed: FxMap<u32, ()>,
    /// (selection node, response key) -> unit planned there
    unit_keys: FxMap<(u32, u32), u32>,
    /// plain paths that clashed (no prefixes): entity
    /// fetches there are keyed by their full typed path
    typed_exact: FxMap<u32, ()>,
    clashed_exact: FxMap<u32, ()>,
    /// path -> entity fetch key path, once `typed_exact` is set
    fetch_canon: Vec<u32>,
    /// first pass: every escape placed into an entity fetch, and every
    /// nested replay skipped as already done, so `again` can redo the part
    /// under clashed paths without walking everything again
    placed: Vec<(u32, SelectionContext, Escape)>,
    /// plain escapes into entity fetches: (fetch, typed path, response key, unit, type,
    /// conditions), what `split_branches` rebuilds a fetch from
    unit_at: Vec<(u32, u32, u32, u32, TypeId, u32)>,
    /// entity fetches with more than units in them: never split
    unsplit: FxMap<u32, ()>,
    /// unit whose escapes are being replayed, and (fetch, parent fetch, unit) for each
    /// fetch placed from one: a split moves the fetch under the branch holding the unit
    cur_unit: u32,
    from_unit: Vec<(u32, u32, u32)>,
    skipped: Vec<(SelectionContext, Escape, u32, u32)>,
    /// replay filters, as a stack (see `replay`)
    filters: Vec<(TypeId, TypeId)>,
    clash_memo: FxMap<(u32, u32), bool>,
    /// (context, selection) of the @fromContext arguments the operation may
    /// use: selected wherever a type sets that context
    ctx_sels: Vec<(u32, &'s KeySel)>,
    /// by op selection set: a @fromContext reader below reads its context here (the nearest
    /// position that sets it), so `ctx_select` goes in. Empty without `ctx_sels`
    ctx_sets: Vec<bool>,
    /// names the operation uses as a response key for something else:
    /// planner-added fields of that name go under an alias (`added_key`)
    alias_bits: Vec<u64>,
    /// by field: it has @include/@skip and its response key is written elsewhere too
    cond_twins: Vec<bool>,
    /// where planner-added fields went whose names some sibling types type differently: see
    /// `check_apart`
    apart_at: Vec<u32>,
    /// the selection set the fields being added go in, through `... on` (NONE: where they go)
    apart_owner: u32,
    /// the selection set `walk_set` is in (`fetch_real` looks at the fields next to it)
    cur_set: u32,
    /// The `... @defer(if: $v)` being walked as its "off" copy, in the first part (`defer_if`)
    defer_off: u32,
    defer_ifs: bool,
    pub defers: Vec<Defer>,
    /// (inline fragment, plain path) -> block; (block, subgraph, path) -> fetch
    defer_ids: FxMap<(u32, u32), u32>,
    defer_memo: FxMap<(u32, SubgraphId, u32, u32), u32>,
    /// block the entity fetches made right now go to (see `defer_fetch`)
    cur_defer: u32,
    /// selecting only, keys for hops below included (a context selection:
    /// no `below_parent` comes after it, see `ctx_select`)
    sel_keys: bool,
}

/// Entity fetches are merged by response path alone, type conditions left
/// out: that's what keeps their number small. When that puts two fields that
/// can't merge (same response key, different field or arguments) into one
/// selection, the operation is planned again with type conditions kept in
/// those paths only. Costs a second pass, only for operations that need it.
pub fn plan<'s, 'o>(s: &'s Schema<'s>, op: &'o Op<'o>) -> Plan<'s, 'o> {
    plan_with(s, op, false)
}

/// `plan`, for a router with entity reuse on (`traffic_shaping.entity_reuse`):
/// an entity fetch right below a root fetch isn't moved into a later request
/// with fetches that could copy from it, so they can (`ReuseIndex::conflict`).
pub fn plan_with<'s, 'o>(s: &'s Schema<'s>, op: &'o Op<'o>, entity_reuse: bool) -> Plan<'s, 'o> {
    let mut p = Plan {
        typed: FxMap::default(),
        canon: Vec::new(),
        clashed: FxMap::default(),
        unit_keys: map_for(op.fields.len() * 6),
        filters: Vec::new(),
        clash_memo: FxMap::default(),
        defers: Vec::new(),
        defer_ids: FxMap::default(),
        defer_memo: FxMap::default(),
        cur_defer: NONE,
        sel_keys: false,
        ctx_sels: if s.ctx_args.is_empty() {
            Vec::new()
        } else {
            ctx_sels(s, op)
        },
        ctx_sets: Vec::new(),
        typed_exact: FxMap::default(),
        clashed_exact: FxMap::default(),
        fetch_canon: Vec::new(),
        placed: Vec::new(),
        unit_at: Vec::new(),
        unsplit: FxMap::default(),
        cur_unit: NONE,
        from_unit: Vec::new(),
        skipped: Vec::new(),
        s,
        op,
        nodes: Vec::with_capacity(op.fields.len() * 16),
        fetches: Vec::new(),
        variants: Vec::new(),
        escapes: Vec::new(),
        paths: Paths::new(op.fields.len() * 2),
        spots: Vec::new(),
        stats: Stats::default(),
        conds: Vec::new(),
        reqf: Vec::new(),
        apart_tags: Vec::new(),
        apart_sigs: Vec::new(),
        req_ids: FxMap::default(),
        extra_keys: Vec::new(),
        renames: Vec::new(),
        alias_next: false,
        set_links: None,
        unit_root: NONE,
        extra_ids: FxMap::default(),
        variant_memo: FxMap::default(),
        scopes: Vec::new(),
        narrow_memo: FxMap::default(),
        branch_memo: FxMap::default(),
        provs: Vec::new(),
        prov_ids: FxMap::default(),
        // sized from the operation: these grow with every replay
        same_field: map_for(op.fields.len() * 12),
        replayed: map_for(op.fields.len() * 4),
        unit_memo: FxMap::default(),
        unit_objs: FxMap::default(),
        chains: Vec::new(),
        chain_memo: FxMap::default(),
        stashed: FxMap::default(),
        req_at: NONE,
        req_prov: NONE,
        req_conds: NONE,
        req_dirs: (0, 0),
        keyless: 0,
        deep_dry: false,
        deep_other: false,
        deep_cands: Vec::new(),
        deep_pick: None,
        deep_at: 0,
        piece_memo: FxMap::default(),
        same_spread: FxMap::default(),
        fetch_memo: FxMap::default(),
        query_memo: FxMap::default(),
        root_memo: FxMap::default(),
        root_need: Vec::new(),
        defer_roots: FxMap::default(),
        root_later: Vec::new(),
        possible: FxMap::default(),
        possible_pool: Vec::new(),
        pending: Vec::new(),
        multi_q: Vec::new(),
        pends: Vec::new(),
        rec: Vec::new(),
        tmp: Vec::new(),
        max_wave: 0,
        mut_keys: Vec::new(),
        nones: Vec::new(),
        alias_bits: alias_bits(s, op),
        cond_twins: cond_twins(op),
        apart_at: Vec::new(),
        apart_owner: NONE,
        cur_set: NONE,
        defer_off: NONE,
        defer_ifs: false,
    };
    if !p.ctx_sels.is_empty() {
        p.mark_ctx_sets();
    }
    p.plan_root();
    if !p.clashed.is_empty() {
        p.again();
    }
    p.split_branches();
    if !p.apart_at.is_empty() {
        p.check_apart();
    }
    p.compute_waves();
    p.join_same_place();
    p.delay_to_batch(entity_reuse);
    p.join_same_place();
    p
}

/// Selections of the @fromContext arguments of fields the operation names.
#[cold]
fn ctx_sels<'s>(s: &'s Schema<'s>, op: &Op) -> Vec<(u32, &'s KeySel)> {
    let mut out: Vec<(u32, &'s KeySel)> = Vec::new();
    let mut keys: Vec<&(u32, SubgraphId)> = s.ctx_args.keys().collect();
    keys.sort_unstable();
    // the fields a @requires of a written field selects read contexts too
    let mut required: Vec<u32> = Vec::new();
    for (&(fd, _), sel) in &s.requires {
        if op
            .fields
            .iter()
            .any(|f| f.name == s.fields[fd as usize].name)
        {
            key_sel_names(sel, &mut required);
        }
    }
    for k in keys {
        let name = s.fields[k.0 as usize].name;
        if !op.fields.iter().any(|f| f.name == name) && !required.contains(&name) {
            continue;
        }
        for a in &s.ctx_args[k] {
            if !out
                .iter()
                .any(|(c, sel)| *c == a.ctx && std::ptr::eq(*sel, &a.sel))
            {
                out.push((a.ctx, &a.sel));
            }
        }
    }
    out
}

/// Every field name in `sel`, at any depth
fn key_sel_names(sel: &KeySel, out: &mut Vec<u32>) {
    for (n, sub) in sel.fields.iter().chain(&sel.on) {
        out.push(*n);
        key_sel_names(sub, out);
    }
}

/// Names written as an alias of another field (or with arguments) where the planner may add
/// a field of that name too (`Schema::may_add`), as bits by name id.
fn alias_bits(s: &Schema, op: &Op) -> Vec<u64> {
    let mut out = Vec::new();
    let mut parents: Option<Vec<TypeId>> = None;
    for (i, f) in op.fields.iter().enumerate() {
        // `x(a: 1)` takes key `x` too: an added `x` without them can't merge with it
        let key = op.text(f.alias.unwrap_or(f.name_span));
        if key == op.text(f.name_span) && f.args.0 == f.args.1 {
            continue;
        }
        let Some(n) = s.names.get(key) else { continue };
        if !s.may_add_somewhere(n) {
            continue; // most names: no key or @requires has them, no walk needed
        }
        let parent = parents.get_or_insert_with(|| parent_types(s, op))[i];
        if !s.may_add(n, parent) {
            continue;
        }
        let w = n as usize / 64;
        if out.len() <= w {
            out.resize(w + 1, 0);
        }
        out[w] |= 1 << (n % 64);
    }
    out
}

/// Per written field: the type of the selection set it's in (NONE when we can't tell).
fn parent_types(s: &Schema, op: &Op) -> Vec<TypeId> {
    let mut out = vec![NONE; op.fields.len()];
    let root = if op.mutation {
        s.mutation
    } else if op.subscription {
        s.subscription
    } else {
        s.query
    };
    let mut todo = vec![(op.root, root)];
    for fr in &op.frags {
        todo.push((fr.set, s.type_by_name(op.text(fr.cond)).unwrap_or(NONE)));
    }
    while let Some((set, ty)) = todo.pop() {
        let (a, b) = op.sets[set as usize];
        for item in &op.items[a as usize..b as usize] {
            match *item {
                Sel::Field(f) => {
                    out[f as usize] = ty;
                    let fl = &op.fields[f as usize];
                    if fl.set != NONE {
                        let ret = s
                            .field(ty, fl.name)
                            .filter(|_| ty != NONE)
                            .map_or(NONE, |fd| s.fields[fd as usize].ret);
                        todo.push((fl.set, ret));
                    }
                }
                Sel::Inline(i) => {
                    let inl = &op.inlines[i as usize];
                    let t = inl
                        .cond
                        .map_or(ty, |c| s.type_by_name(op.text(c)).unwrap_or(NONE));
                    todo.push((inl.set, t));
                }
                Sel::Spread(_) => {} // the fragment's own set, from its type condition
            }
        }
    }
    out
}

/// Fields with @include/@skip whose response key another written field takes too.
fn cond_twins(op: &Op) -> Vec<bool> {
    if op.fields.iter().all(|f| f.dirs.0 == f.dirs.1) {
        return Vec::new();
    }
    // key -> its first sig, and whether another sig takes it too
    let mut by_key: FxMap<u32, (u32, bool)> = FxMap::default();
    for f in &op.fields {
        let e = by_key.entry(f.key).or_insert((f.field_signature, false));
        e.1 |= e.0 != f.field_signature;
    }
    op.fields
        .iter()
        .map(|f| f.dirs.0 != f.dirs.1 && by_key[&f.key].1)
        .collect()
}

/// The `@include` / `@skip` directives in `d`, one span each.
pub(crate) fn cond_dirs(op: &Op, d: Span) -> Vec<Span> {
    let base = d.0;
    cond_dir_ranges(op.text(d))
        .into_iter()
        .map(|(a, b)| (base + a as u32, base + b as u32))
        .collect()
}

/// Byte ranges of the `@include` / `@skip` directives in `text`, read token by token: comments,
/// commas and strings anywhere in them are fine, and `@includeIf` isn't one.
pub(crate) fn cond_dir_ranges(text: &str) -> Vec<(usize, usize)> {
    use graphql_tools::lex::{Lex, Tk};
    let mut lx = Lex::new(text);
    let mut out = Vec::new();
    while lx.tk != Tk::Eof {
        if lx.tk != Tk::P(b'@') {
            lx.bump();
            continue;
        }
        let start = lx.start;
        lx.bump();
        let cond = lx.is("include") || lx.is("skip");
        lx.bump();
        if lx.tk == Tk::P(b'(') {
            lx.skip_group();
        }
        if cond {
            out.push((start, lx.prev_end()));
        }
    }
    out
}

fn map_for<K, V>(n: usize) -> FxMap<K, V> {
    FxMap::with_capacity_and_hasher(n, Default::default())
}

impl<'s, 'o> Plan<'s, 'o> {
    pub fn children(&self, n: u32) -> Children<'_> {
        Children {
            nodes: &self.nodes,
            cur: self.nodes[n as usize].first_child,
        }
    }

    fn append_node(&mut self, parent: u32, kind: SelectionKind) -> u32 {
        let id = self.nodes.len() as u32;
        self.nodes.push(SelectionNode {
            kind,
            first_child: NONE,
            last_child: NONE,
            next_sibling: NONE,
        });
        if parent == NONE {
            return id;
        }
        let last = self.nodes[parent as usize].last_child;
        if last == NONE {
            self.nodes[parent as usize].first_child = id;
        } else {
            self.nodes[last as usize].next_sibling = id;
        }
        self.nodes[parent as usize].last_child = id;
        id
    }

    fn get_or_append_child(&mut self, parent: u32, kind: SelectionKind) -> u32 {
        let mut child_id = self.nodes[parent as usize].first_child;
        while child_id != NONE {
            if self.nodes[child_id as usize].kind == kind {
                return child_id;
            }
            child_id = self.nodes[child_id as usize].next_sibling;
        }
        self.append_node(parent, kind)
    }

    fn record_issue(&mut self, kind: &'static str, ty: TypeId, field: u32) {
        // the second pass can meet the same spot again
        if self.stats.second_pass
            && self
                .spots
                .iter()
                .any(|x| x.kind == kind && x.ty == ty && x.field == field)
        {
            return;
        }
        self.spots.push(PlanningIssue { kind, ty, field });
    }

    /// Name of the variable carrying @fromContext value `k` of fetch `f`: `__context_<n>`.
    /// One number per (field, argument, ancestor), counted over the fetches in order and
    /// skipping names the operation already declares.
    #[cold]
    pub fn ctx_name(&self, f: u32, k: usize) -> String {
        let mut keys: Vec<(u32, u32, u32)> = Vec::new();
        for x in &self.fetches {
            for key in &x.ctx {
                if !keys.contains(key) {
                    keys.push(*key);
                }
            }
        }
        let Some(at) = keys
            .iter()
            .position(|key| *key == self.fetches[f as usize].ctx[k])
        else {
            return String::new();
        };
        let mut c = 0usize;
        let mut name = String::new();
        for _ in 0..=at {
            loop {
                name = format!("__context_{c}");
                c += 1;
                if !self.op.vars.iter().any(|(v, _)| self.op.text(*v) == name) {
                    break;
                }
            }
        }
        name
    }

    /// Whether the operation declares a `__batch_reps_*` variable of its own, so the batch
    /// names have to go around it (see `batch_reps_name`)
    pub fn batch_reps_taken(&self) -> bool {
        self.op
            .vars
            .iter()
            .any(|v| self.op.text(v.0).starts_with("__batch_reps_"))
    }

    /// Name of the representations variable of alias `i` in a batched entity request:
    /// `__batch_reps_<n>`, the `i`-th such name the operation doesn't declare itself.
    pub fn batch_reps_name(&self, i: usize) -> String {
        if !self.batch_reps_taken() {
            return format!("__batch_reps_{i}");
        }
        let mut left = i;
        for c in 0.. {
            let name = format!("__batch_reps_{c}");
            if self.op.vars.iter().any(|(v, _)| self.op.text(*v) == name) {
                continue;
            }
            if left == 0 {
                return name;
            }
            left -= 1;
        }
        unreachable!()
    }

    /// The operation's root type.
    pub fn root_ty(&self) -> TypeId {
        let s = self.s;
        if self.op.mutation {
            s.mutation
        } else if self.op.subscription {
            s.subscription
        } else {
            s.query
        }
    }

    fn plan_root(&mut self) {
        let op = self.op;
        let root_ty = self.root_ty();
        let mut last_root = NONE;
        if !op.mutation {
            self.root_needs(op.root, root_ty);
        }
        self.root_set(op.root, root_ty, &mut Vec::new(), NONE, &mut last_root);
        // root-level `... @defer` once the primary root fetches are known, to reuse them
        let mut i = 0;
        while i < self.root_later.len() {
            let (id, set, mut wraps, conds, parent) = self.root_later[i].clone();
            self.cur_defer = parent;
            let b = self.root_block(id);
            self.cur_defer = b;
            self.root_set(set, root_ty, &mut wraps, conds, &mut last_root);
            self.cur_defer = NONE;
            i += 1;
        }
        // owners of multi-owner fields once every root field made its
        // fetches: one that gets a request anyway is free
        self.pick_owners();
    }

    /// `root_need`: the subgraphs of root fields with one owner, through fragments
    fn root_needs(&mut self, set: u32, root_ty: TypeId) {
        let (s, op) = (self.s, self.op);
        for &sel in op.set(set) {
            let inner = match sel {
                Sel::Field(fid) => {
                    let fd = s.field(root_ty, op.fields[fid as usize].name);
                    if let Some(&[g]) = fd.map(|fd| s.owners(fd)) {
                        if !self.root_need.contains(&g) {
                            self.root_need.push(g);
                        }
                    }
                    continue;
                }
                Sel::Inline(i) => op.inlines[i as usize].set,
                Sel::Spread(sid) => op.frags[op.spreads[sid as usize].frag as usize].set,
            };
            self.root_needs(inner, root_ty);
        }
    }

    /// Root selections; fragments at the root just wrap the fields below
    /// them in their directives, in whichever fetch each field lands.
    fn root_set(
        &mut self,
        set: u32,
        root_ty: TypeId,
        wraps: &mut Vec<Span>,
        conds: u32,
        last_root: &mut u32,
    ) {
        let (s, op) = (self.s, self.op);
        for &sel in op.set(set) {
            let (cond, dirs, inner) = match sel {
                Sel::Field(fid) => {
                    self.root_field(fid, root_ty, wraps, conds, last_root);
                    continue;
                }
                Sel::Inline(i) => {
                    let inl = &op.inlines[i as usize];
                    (inl.cond, inl.dirs, inl.set)
                }
                Sel::Spread(sid) => {
                    let sp = &op.spreads[sid as usize];
                    let fr = &op.frags[sp.frag as usize];
                    (Some(fr.cond), sp.dirs, fr.set)
                }
            };
            // `on Query`, or on an interface / union the root type is in
            let fits = |t: TypeId| t == root_ty || has_type(&s.ty(t).possible, root_ty);
            if cond.is_some_and(|cs| !s.type_by_name(op.text(cs)).is_some_and(fits)) {
                self.record_issue("fragment at the root", root_ty, NONE);
                continue;
            }
            if dirs.0 == dirs.1 {
                self.root_set(inner, root_ty, wraps, conds, last_root);
                continue;
            }
            // a query's root-level `... @defer`: its fields get root fetches of their own, under
            // the fragment's other directives
            if !op.mutation && !op.subscription && self.is_defer(dirs) {
                let id = match sel {
                    Sel::Spread(sid) => sid | SPR,
                    Sel::Inline(i) => i,
                    Sel::Field(_) => unreachable!(),
                };
                let mut wraps = wraps.clone();
                let conds = if self.bare_defer(dirs) {
                    conds
                } else {
                    wraps.push(dirs);
                    self.push_cond(dirs, conds)
                };
                self.root_later
                    .push((id, inner, wraps, conds, self.cur_defer));
                continue;
            }
            let conds = self.push_cond(dirs, conds);
            wraps.push(dirs);
            self.root_set(inner, root_ty, wraps, conds, last_root);
            wraps.pop();
        }
    }

    fn root_field(
        &mut self,
        fid: u32,
        root_ty: TypeId,
        wraps: &[Span],
        conds: u32,
        last_root: &mut u32,
    ) {
        let (s, op) = (self.s, self.op);
        let name = op.fields[fid as usize].name;
        if name == s.typename || op.masked(fid) {
            return; // answered by the gateway itself
        }
        let Some(fd) = s.field(root_ty, name) else {
            // introspection: answered by the router next to the subgraphs' data
            let written = op.text(op.fields[fid as usize].name_span);
            if matches!(written, "__schema" | "__type") {
                return;
            }
            self.record_issue("unknown field", root_ty, name);
            return;
        };
        let owners = s.owners(fd);
        if owners.is_empty() {
            self.record_issue("no owner", root_ty, name);
            return;
        }
        // a mutation root key runs once, where it's first included
        let seen = if op.mutation {
            self.mut_keys
                .iter()
                .position(|m| m.0 == op.fields[fid as usize].key)
        } else {
            None
        };
        if let Some(i) = seen {
            // merged into each place it may run already...
            for (sf, sn, sd) in self.mut_keys[i].2.clone() {
                let mut node = sn;
                for d in cond_dirs(op, sd).into_iter().chain(wraps.iter().copied()) {
                    node = self.get_or_append_child(node, SelectionKind::Cond(d));
                }
                self.root_walk(sf, node, root_ty, conds, fid);
            }
            // ...and here only when none of those is included
            if self.mut_keys[i].1.iter().any(|o| o.is_empty()) {
                return;
            }
        }
        // a root fetch of another part: what can be fetched apart from here is deferred
        let mut defer = NONE;
        let fetch = if op.mutation {
            // a field joins the request before it only when nothing was planned
            // after that request: a field's whole value is done before the next
            // field starts, and a later fetch under the earlier field would run
            // after this one (deferred ones run after every field anyway)
            let last = (*last_root != NONE
                && self.fetches[*last_root as usize + 1..]
                    .iter()
                    .all(|x| x.defer != NONE))
            .then(|| self.fetches[*last_root as usize].sg)
            .filter(|g| owners.contains(g));
            let pref = match last {
                Some(g) => g,
                None => self.next_root_pick(fid, owners).unwrap_or(owners[0]),
            };
            let g = self.root_owner(fid, fd, pref);
            if last != Some(g) {
                *last_root = self.new_fetch(g, NONE, 0, false);
            }
            *last_root
        } else if self.cur_defer != NONE {
            let (f, reused) = self.defer_root(fid, fd);
            if reused {
                defer = self.defers[self.cur_defer as usize].inline;
            }
            f
        } else {
            // an owner with a request already, or one that gets one anyway
            let pref = owners
                .iter()
                .copied()
                .find(|g| self.root_memo.contains_key(g))
                .or_else(|| owners.iter().copied().find(|g| self.root_need.contains(g)))
                .unwrap_or(owners[0]);
            let g = self.root_owner(fid, fd, pref);
            match self.root_memo.get(&g) {
                Some(&f) => f,
                None => {
                    let f = self.new_fetch(g, NONE, 0, false);
                    self.root_memo.insert(g, f);
                    f
                }
            }
        };
        let mut node = self.fetches[fetch as usize].root;
        for &d in wraps {
            node = self.get_or_append_child(node, SelectionKind::Cond(d));
        }
        if !op.mutation {
            return self.root_walk_in(fetch, node, root_ty, conds, fid, defer);
        }
        let dirs = op.fields[fid as usize].dirs;
        let mine: Vec<Span> = wraps
            .iter()
            .chain([&dirs])
            .flat_map(|&d| cond_dirs(op, d))
            .collect();
        let Some(i) = seen else {
            self.mut_keys.push((
                op.fields[fid as usize].key,
                vec![mine],
                vec![(fetch, node, dirs)],
            ));
            return self.root_walk(fetch, node, root_ty, conds, fid);
        };
        // not (a and b) as exclusive branches: !a, a !b; for every earlier occurrence. Two
        // directives or more would double the copies per occurrence, so those are one
        // condition the router works out per request (`SelectionKind::NoneOf`)
        let mut leaves = vec![node];
        for o in self.mut_keys[i].1.clone() {
            if o.len() >= 2 {
                let mut atoms = Vec::new();
                // a literal `if:` that never holds: the earlier one is never on
                if !o.iter().all(|&d| cond::push_dirs(op, d, false, &mut atoms)) {
                    continue;
                }
                // every directive a literal that holds: the earlier one is always on
                if atoms.is_empty() {
                    leaves.clear();
                    break;
                }
                let k = self.none_of(atoms);
                for l in leaves.iter_mut() {
                    *l = self.get_or_append_child(*l, SelectionKind::NoneOf(k));
                }
                continue;
            }
            let mut next = Vec::new();
            for &l in &leaves {
                for j in 0..o.len() {
                    let mut n = l;
                    for &d in &o[..j] {
                        n = self.get_or_append_child(n, SelectionKind::Cond(d));
                    }
                    next.push(self.get_or_append_child(n, SelectionKind::Not(o[j])));
                }
            }
            leaves = next;
        }
        for n in leaves {
            self.root_walk(fetch, n, root_ty, conds, fid);
            self.mut_keys[i].2.push((fetch, n, dirs));
        }
        self.mut_keys[i].1.push(mine);
    }

    /// Was a `... @defer(if: $v)` walked both ways (`defer_if`)?
    pub fn has_defer_if(&self) -> bool {
        self.defer_ifs
    }

    /// The `nones` entry for `atoms`, shared by equal ones
    fn none_of(&mut self, mut atoms: Vec<cond::Atom<'o>>) -> u32 {
        atoms.sort_unstable();
        atoms.dedup();
        if let Some(k) = self.nones.iter().position(|a| *a == atoms) {
            return k as u32;
        }
        self.nones.push(atoms);
        (self.nones.len() - 1) as u32
    }

    fn root_walk(&mut self, fetch: u32, node: u32, root_ty: TypeId, conds: u32, fid: u32) {
        self.root_walk_in(fetch, node, root_ty, conds, fid, NONE)
    }

    /// `root_walk`, in `... @defer` fragment `defer`
    fn root_walk_in(
        &mut self,
        fetch: u32,
        node: u32,
        root_ty: TypeId,
        conds: u32,
        fid: u32,
        defer: u32,
    ) {
        let sg = self.fetches[fetch as usize].sg;
        let c = SelectionContext {
            sg,
            fetch,
            node,
            ty: root_ty,
            path: 0,
            conds,
            outer: root_ty,
            root_obj: NONE,
            prov: NONE,
            on: NONE,
            defer,
            scope: NONE,
        };
        let mark = self.pending.len();
        if defer == NONE || !self.defer_below(c, fid) {
            self.walk_field(c, fid);
        }
        self.finish_pending(mark);
    }

    /// Root field `fid` of a `... @defer` fragment in another part's root fetch: planned as
    /// `fid { ... @defer { … } }`, the field here and what's below it fetched apart where it
    /// can be keyed. False for a leaf
    #[cold]
    #[inline(never)]
    fn defer_below(&mut self, c: SelectionContext, fid: u32) -> bool {
        let (s, op) = (self.s, self.op);
        let f = &op.fields[fid as usize];
        if f.set == NONE || f.name == s.typename || op.masked(fid) {
            return false;
        }
        let Some(fd) = s.field(c.ty, f.name) else {
            return false;
        };
        let Some(node) = self.field_node(c, fid, fd) else {
            return true;
        };
        let (path, ty) = self.child_pos(c, fid, fd);
        let prov = self.child_prov(c, fd);
        let set = f.set;
        self.walk_set(
            SelectionContext {
                node,
                ty,
                path,
                outer: ty,
                prov,
                on: NONE,
                ..c
            },
            set,
        );
        true
    }

    /// Of a mutation field's `owners`, one the next fields at the root go to as cheaply as
    /// anywhere: those then join its request. `None` when nothing after it decides.
    #[cold]
    #[inline(never)]
    fn next_root_pick(&mut self, fid: u32, owners: &[SubgraphId]) -> Option<SubgraphId> {
        if owners.len() < 2 {
            return None;
        }
        let (s, op) = (self.s, self.op);
        let set = op.set(op.root);
        let at = set
            .iter()
            .position(|&x| matches!(x, Sel::Field(f) if f == fid))?;
        let root_ty = self.root_ty();
        let mut cand = owners.to_vec();
        for &sel in &set[at + 1..] {
            let Sel::Field(next) = sel else { break };
            let Some(fd) = s.field(root_ty, op.fields[next as usize].name) else {
                break;
            };
            let theirs = s.owners(fd);
            let shared: Vec<SubgraphId> = cand
                .iter()
                .copied()
                .filter(|g| theirs.contains(g))
                .collect();
            if shared.is_empty() {
                break;
            }
            if op.fields[next as usize].set == NONE {
                cand = shared;
                continue;
            }
            // the cheapest of all its owners, when one we share is that cheap
            let cost: Vec<usize> = theirs
                .iter()
                .map(|&g| self.root_cost(next, fd, g))
                .collect();
            let best = *cost.iter().min()?;
            return theirs
                .iter()
                .zip(&cost)
                .find(|(g, &c)| c == best && shared.contains(g))
                .map(|(&g, _)| g)
                .or(Some(cand[0]));
        }
        (cand.len() < owners.len()).then(|| cand[0])
    }

    /// The owner a root field is fetched from: `pref` (already fetched from,
    /// or first), unless what's below it would miss keys there and another
    /// owner does better.
    #[cold]
    #[inline(never)]
    fn root_owner(&mut self, fid: u32, fd: u32, pref: SubgraphId) -> SubgraphId {
        let owners = self.s.owners(fd);
        if owners.len() == 1
            || self.op.fields[fid as usize].set == NONE
            || self.root_cost(fid, fd, pref) == 0
        {
            return pref;
        }
        let mut best = (self.root_cost(fid, fd, pref), pref);
        for &g in owners {
            let cost = self.root_cost(fid, fd, g);
            if cost < best.0 {
                best = (cost, g);
            }
        }
        best.1
    }

    /// Fields below root field `fid` planned in `g` that can't be keyed
    /// from there (and spots, worth a lot more).
    fn root_cost(&mut self, fid: u32, fd: u32, g: SubgraphId) -> usize {
        let s = self.s;
        let root_ty = self.root_ty();
        let c = SelectionContext {
            sg: g,
            fetch: NONE,
            node: NONE,
            ty: root_ty,
            path: 0,
            conds: NONE,
            outer: root_ty,
            root_obj: NONE,
            prov: NONE,
            on: NONE,
            defer: NONE,
            scope: NONE,
        };
        let prov = self.child_prov(c, fd);
        let scope = self.child_scope(c, fd);
        let before = self.spots.len();
        let (root, range) = self.set_piece(
            self.op.fields[fid as usize].set,
            g,
            s.fields[fd as usize].ret,
            prov,
            scope,
        );
        // missing keys first, then an owner that resolves nothing below (a
        // request only to get in), then how many fields go elsewhere
        let idle = if self.has_local(root) { 0 } else { 1000 };
        // then how many subgraphs the whole tree goes to, each a request
        let mut used = vec![g];
        self.tree_sgs(range, g, &mut used);
        let n = (self.keyless_cost(range) + (self.spots.len() - before) * 1000) * 1_000_000
            + used.len() * 10_000
            + idle
            + self.deep_escapes(range);
        let new: Vec<PlanningIssue> = self.spots.drain(before..).collect();
        if !new.is_empty() {
            self.stashed.entry(root).or_default().extend(new);
        }
        n
    }

    /// Does the planned selection resolve anything itself (not just
    /// `__typename`, which any subgraph answers)?
    fn has_local(&self, node: u32) -> bool {
        let mut c = self.nodes[node as usize].first_child;
        while c != NONE {
            let n = &self.nodes[c as usize];
            match n.kind {
                SelectionKind::Field(fid)
                    if self.op.fields[fid as usize].name == self.s.typename => {}
                SelectionKind::Added(_) => {}
                _ => return true,
            }
            c = n.next_sibling;
        }
        false
    }

    /// Subgraphs the escapes in a list (and what they escape in turn) go
    /// to, added to `used`: of several owners, one already in it.
    fn tree_sgs(&mut self, (a, b): (u32, u32), from: SubgraphId, used: &mut Vec<SubgraphId>) {
        for i in a..b {
            let e = self.escapes[i as usize];
            if e.field == NONE {
                self.tree_sgs(e.range, from, used);
                continue;
            }
            if e.hop {
                // the key's fields come from other subgraphs first: requests too
                let sel = &self.s.ty(e.ty).keys[e.key as usize].sel;
                let o = if e.at != NONE { e.at } else { e.ty };
                for (n, sub) in &sel.fields {
                    if let Ok(Some((h, _))) = self.provider_in(o, *n, sub, from, &mut Vec::new()) {
                        if !used.contains(&h) {
                            used.push(h);
                        }
                    }
                }
            }
            let g = if e.multi && e.field & TAGS == 0 {
                let owners = self
                    .s
                    .field(e.ty, self.op.fields[e.field as usize].name)
                    .map_or(&[][..], |fd| self.s.owners(fd));
                owners
                    .iter()
                    .copied()
                    .find(|g| used.contains(g))
                    .unwrap_or(e.sg)
            } else {
                e.sg
            };
            if g == NOBODY {
                continue;
            }
            if !used.contains(&g) {
                used.push(g);
            }
            if e.field & TAGS == 0 && e.key != NONE && self.op.fields[e.field as usize].set != NONE
            {
                let (r, _) = self.quiet_unit(e.field, g, e.ty);
                self.tree_sgs(r, g, used);
            }
        }
    }

    /// Escaped fields in a list, and in turn what each of them escapes.
    fn deep_escapes(&mut self, (a, b): (u32, u32)) -> usize {
        let mut n = 0;
        for i in a..b {
            let e = self.escapes[i as usize];
            if e.field == NONE {
                n += self.deep_escapes(e.range);
                continue;
            }
            n += 1;
            if e.field & TAGS == 0
                && e.key != NONE
                && !e.multi
                && self.op.fields[e.field as usize].set != NONE
            {
                let (r, _) = self.quiet_unit(e.field, e.sg, e.ty);
                n += self.deep_escapes(r);
            }
        }
        n
    }

    /// About how many fetches the escapes of a list make: per relative path,
    /// the fewest subgraphs that cover what escapes there (greedy).
    fn escape_fetches(&self, range: (u32, u32), g: SubgraphId) -> usize {
        let mut at: Vec<(u32, Vec<SubgraphId>)> = Vec::new();
        let mut providers = 0;
        self.escape_owners(range, g, &mut at, &mut providers);
        at.sort_unstable_by_key(|x| x.0);
        let mut n = 0;
        let mut i = 0;
        while i < at.len() {
            let j = i + at[i..].iter().take_while(|x| x.0 == at[i].0).count();
            let mut left: Vec<&Vec<SubgraphId>> = at[i..j].iter().map(|x| &x.1).collect();
            while !left.is_empty() {
                // the owner most of what's left can go to
                let mut best = (0, NOBODY);
                for os in &left {
                    for &g in os.iter() {
                        let k = left.iter().filter(|o| o.contains(&g)).count();
                        if k > best.0 || k == best.0 && g < best.1 {
                            best = (k, g);
                        }
                    }
                }
                left.retain(|o| !o.contains(&best.1));
                n += 1;
            }
            i = j;
        }
        n + providers
    }

    /// Owners per escape, and how many required fields need something `g`
    /// can't resolve fetched first (a provider fetch each).
    fn escape_owners(
        &self,
        (a, b): (u32, u32),
        g: SubgraphId,
        out: &mut Vec<(u32, Vec<SubgraphId>)>,
        providers: &mut usize,
    ) {
        let s = self.s;
        for i in a..b {
            let e = &self.escapes[i as usize];
            if e.field == NONE {
                self.escape_owners(e.range, g, out, providers);
                continue;
            }
            if e.req && e.field & TAGS == 0 {
                let fd = s.field(e.ty, self.op.fields[e.field as usize].name);
                let mine = fd
                    .and_then(|fd| s.requires.get(&(fd, e.sg)))
                    .is_some_and(|r| {
                        r.fields
                            .iter()
                            .all(|(n, _)| s.field(e.ty, *n).is_some_and(|f| s.owns(f, g)))
                    });
                if !mine {
                    *providers += 1;
                }
            }
            let multi = e.multi && e.field & (TAGS | CHN) == 0;
            let owners = match multi
                .then(|| s.field(e.ty, self.op.fields[e.field as usize].name))
                .flatten()
            {
                Some(fd) => s.owners(fd).to_vec(),
                None => vec![e.sg],
            };
            out.push((e.rel, owners));
        }
    }

    /// Keyless escapes at the root of a list, those nobody can fetch worth more.
    fn keyless_cost(&self, range: (u32, u32)) -> usize {
        if self.keyless == 0 {
            return 0;
        }
        let mut found = Vec::new();
        self.keyless_in(range, &mut found);
        found
            .iter()
            .map(|&k| {
                if self.escapes[k as usize].sg == NOBODY {
                    1000
                } else {
                    1
                }
            })
            .sum()
    }

    /// An entity fetch merged from branches under different type conditions that want
    /// different fields asks every entity for all of them. Each branch gets a fetch of its
    /// own instead, keyed by its typed path, with only its units (aliases of one request,
    /// no more waves). Done in place, from what the first pass placed: no second walk.
    fn split_branches(&mut self) {
        // only needed here
        let from_unit = std::mem::take(&mut self.from_unit);
        let unsplit = std::mem::take(&mut self.unsplit);
        if self.unit_at.len() < 2 {
            self.unit_at = Vec::new();
            return;
        }
        let at = std::mem::take(&mut self.unit_at);
        // bucketed by fetch (counting sort), then only fetches with branches sorted
        let n = self.fetches.len();
        let mut start = vec![0u32; n + 1];
        for x in &at {
            start[x.0 as usize + 1] += 1;
        }
        for i in 0..n {
            start[i + 1] += start[i];
        }
        let mut fill = start.clone();
        let mut by = vec![(0, 0, 0, 0, NONE, 0); at.len()];
        for x in &at {
            let i = &mut fill[x.0 as usize];
            by[*i as usize] = *x;
            *i += 1;
        }
        drop(at);
        let mut made: Vec<(u32, Vec<u32>)> = Vec::new();
        let mut held: FxMap<(u32, u32), u32> = FxMap::default();
        for ef in 0..n {
            let group = &mut by[start[ef] as usize..start[ef + 1] as usize];
            let Some(first) = group.first().map(|x| x.1) else {
                continue;
            };
            if group.iter().all(|x| x.1 == first) {
                continue;
            }
            group.sort_unstable_by_key(|x| (x.1 as u64) << 32 | x.2 as u64);
            let group = &*group;
            if !unsplit.contains_key(&(ef as u32)) && self.splits(ef as u32, group) {
                let m = self.split(ef as u32, group, &mut held);
                made.push((ef as u32, m));
            }
        }
        if made.is_empty() {
            return;
        }
        // what came after a split fetch may read what any of its branches fetched
        let mut of = vec![NONE; self.fetches.len()];
        for (i, (ef, _)) in made.iter().enumerate() {
            of[*ef as usize] = i as u32;
        }
        let mut add: Vec<u32> = Vec::new();
        for x in 0..self.fetches.len() {
            if of[x] != NONE {
                continue;
            }
            add.clear();
            let f = &self.fetches[x];
            for &d in std::iter::once(&f.parent).chain(f.extra_dependencies.iter()) {
                if d == NONE || (d as usize) >= of.len() || of[d as usize] == NONE {
                    continue;
                }
                let m = &made[of[d as usize] as usize].1;
                if !m.contains(&(x as u32)) {
                    add.extend_from_slice(m);
                }
            }
            if !add.is_empty() {
                self.fetches[x].extra_dependencies.extend_from_slice(&add);
            }
        }
        // a fetch planned from a unit hangs under the branch that holds it (its keys are there)
        for &(f, p, u) in &from_unit {
            if let Some(&b) = held.get(&(p, u)) {
                if self.fetches[f as usize].parent == p {
                    self.fetches[f as usize].parent = b;
                }
            }
        }
    }

    /// Do the branches in `group` (sorted by typed path) want different fields, and is
    /// `ef` nothing but their units?
    fn splits(&self, ef: u32, group: &[(u32, u32, u32, u32, TypeId, u32)]) -> bool {
        // sorted by typed path, then response key
        let first = group[0].1;
        if group[group.len() - 1].1 == first {
            return false;
        }
        // each branch's keys (deduped) next to the first one's
        let keys_of = |from: usize| {
            let rel = group[from].1;
            let n = group[from..].iter().take_while(|x| x.1 == rel).count();
            (n, &group[from..from + n])
        };
        let same = |a: &[(u32, u32, u32, u32, TypeId, u32)],
                    b: &[(u32, u32, u32, u32, TypeId, u32)]| {
            let mut ka = a.iter().map(|x| x.2);
            let mut kb = b.iter().map(|x| x.2);
            let (mut pa, mut pb) = (NONE, NONE);
            loop {
                let na = ka.find(|&k| k != pa);
                let nb = kb.find(|&k| k != pb);
                if na != nb {
                    return false;
                }
                let Some(k) = na else { return true };
                (pa, pb) = (k, k);
            }
        };
        let (n0, k0) = keys_of(0);
        let mut at = n0;
        let mut differ = false;
        while at < group.len() {
            let (n, k) = keys_of(at);
            if !same(k0, k) {
                differ = true;
                break;
            }
            at += n;
        }
        if !differ {
            return false;
        }
        let f = &self.fetches[ef as usize];
        if f.has_requires
            || f.is_nested_query
            || !f.ctx.is_empty()
            || f.defer != NONE
            || !f.is_entity()
        {
            return false;
        }
        // on / conditions / units only, and every unit one of the group's
        let mut units = Vec::new();
        if !self.only_units(f.root, &mut units) {
            return false;
        }
        units.sort_unstable();
        units.dedup();
        let mut want: Vec<u32> = group.iter().map(|x| x.3).collect();
        want.sort_unstable();
        want.dedup();
        units == want
    }

    fn only_units(&self, n: u32, units: &mut Vec<u32>) -> bool {
        self.children(n).all(|c| match self.nodes[c as usize].kind {
            SelectionKind::Unit(u, _) => {
                units.push(u);
                true
            }
            SelectionKind::On(_) | SelectionKind::Cond(_) => self.only_units(c, units),
            _ => false,
        })
    }

    #[cold]
    #[inline(never)]
    fn split(
        &mut self,
        ef: u32,
        group: &[(u32, u32, u32, u32, TypeId, u32)],
        held: &mut FxMap<(u32, u32), u32>,
    ) -> Vec<u32> {
        let (sg, parent) = (
            self.fetches[ef as usize].sg,
            self.fetches[ef as usize].parent,
        );
        let mut made = Vec::new();
        let mut j = 0;
        while j < group.len() {
            let rel = group[j].1;
            let end = j + group[j..].iter().take_while(|x| x.1 == rel).count();
            let f = if j == 0 {
                let root = self.append_node(NONE, SelectionKind::Root);
                let x = &mut self.fetches[ef as usize];
                x.root = root;
                x.path = rel;
                ef
            } else {
                let f = self.new_fetch(sg, parent, rel, false);
                self.fetches[f as usize].reps = self.fetches[ef as usize].reps.clone();
                self.fetches[f as usize].extra_dependencies =
                    self.fetches[ef as usize].extra_dependencies.clone();
                made.push(f);
                f
            };
            for &(_, _, _, unit, ty, conds) in &group[j..end] {
                held.entry((ef, unit)).or_insert(f);
                let root = self.fetches[f as usize].root;
                let mut node = self.get_or_append_child(root, SelectionKind::On(ty));
                for span in self.cond_list(conds) {
                    node = self.find_cond(node, span);
                }
                if !self
                    .children(node)
                    .any(|c| matches!(self.nodes[c as usize].kind, SelectionKind::Unit(u, _) if u == unit))
                {
                    self.append_node(node, SelectionKind::Unit(unit, ty));
                }
            }
            j = end;
        }
        made
    }

    /// Second pass: the fetches again, with type conditions kept in the paths
    /// that clashed. Planned pieces, fragments and units don't depend on how
    /// fetches are keyed, so they're all reused; only the fetch walk reruns.
    fn again(&mut self) {
        self.stats.second_pass = true;
        self.typed = std::mem::take(&mut self.clashed);
        self.typed_exact = std::mem::take(&mut self.clashed_exact);
        // drop the fetches at clashed paths and everything below them
        let n = self.fetches.len();
        let mut dead: Vec<bool> = self
            .fetches
            .iter()
            .map(|x| {
                x.is_entity()
                    && self
                        .typed_exact
                        .contains_key(&self.paths.plain[x.path as usize])
            })
            .collect();
        // and what hangs under them or reads from them (a @requires input from another
        // branch): those are placed again too, so they read from the new fetches
        let mut changed = true;
        while changed {
            changed = false;
            for f in 0..n {
                if dead[f] {
                    continue;
                }
                let x = &self.fetches[f];
                if (x.parent != NONE && dead[x.parent as usize])
                    || x.extra_dependencies.iter().any(|&d| dead[d as usize])
                {
                    dead[f] = true;
                    changed = true;
                }
            }
        }
        self.fetch_memo.retain(|_, f| !dead[*f as usize]);
        self.unit_keys.clear();
        // place again what went into them, now keyed by typed paths
        let placed = std::mem::take(&mut self.placed);
        for &(ef, c, e) in &placed {
            if dead[ef as usize] && !dead[c.fetch as usize] {
                self.escape_at(c, e);
            }
        }
        // and the replays skipped as done, that lead to a clashed path: done
        // for one branch only, which may now be a different fetch
        let skipped = std::mem::take(&mut self.skipped);
        for &(c, e, path, econds) in &skipped {
            if !dead[c.fetch as usize] && self.typed.contains_key(&self.paths.plain[path as usize])
            {
                let fp = self.fpath(path);
                if self
                    .replayed
                    .insert((e.range.0, fp, c.fetch, econds, e.ty, e.outer), ())
                    .is_none()
                {
                    self.replay_one(c, e.range, path, econds, (e.ty, e.outer), e.on);
                }
            }
        }
        self.pick_owners();
        self.drop_fetches(&dead);
    }

    /// Removes the marked fetches, renumbering the rest.
    fn drop_fetches(&mut self, dead: &[bool]) {
        let mut id = vec![NONE; self.fetches.len()];
        let mut next = 0;
        for (f, d) in id.iter_mut().enumerate() {
            if !dead.get(f).copied().unwrap_or(false) {
                *d = next;
                next += 1;
            }
        }
        self.unit_at.retain_mut(|x| {
            x.0 = id[x.0 as usize];
            x.0 != NONE
        });
        self.from_unit.retain_mut(|x| {
            (x.0, x.1) = (id[x.0 as usize], id[x.1 as usize]);
            x.0 != NONE && x.1 != NONE
        });
        if !self.unsplit.is_empty() {
            self.unsplit = self
                .unsplit
                .keys()
                .filter(|&&f| id[f as usize] != NONE)
                .map(|&f| (id[f as usize], ()))
                .collect();
        }
        let mut f = 0;
        self.fetches.retain(|_| {
            f += 1;
            !dead.get(f - 1).copied().unwrap_or(false)
        });
        for x in &mut self.fetches {
            if x.parent != NONE {
                x.parent = id[x.parent as usize];
            }
            for d in &mut x.extra_dependencies {
                *d = id[*d as usize];
            }
        }
        self.fetch_memo.clear();
        self.defer_memo.clear();
    }

    fn new_fetch(&mut self, sg: SubgraphId, parent: u32, path: u32, req: bool) -> u32 {
        let root = self.append_node(NONE, SelectionKind::Root);
        let defer = if parent == NONE {
            NONE
        } else {
            self.fetches[parent as usize].defer
        };
        self.fetches.push(Fetch {
            sg,
            root,
            parent,
            path,
            wave: 0,
            reps: Vec::new(),
            extra_dependencies: Vec::new(),
            has_requires: req,
            is_nested_query: false,
            ctx: Vec::new(),
            defer,
        });
        self.fetches.len() as u32 - 1
    }

    /// The path entity fetches (and replays) are keyed by: type conditions
    /// left out, except on the way to a path that needs them.
    fn fpath(&mut self, path: u32) -> u32 {
        if self.typed.is_empty() {
            return self.paths.plain[path as usize];
        }
        if let Some(&c) = self.canon.get(path as usize).filter(|&&c| c != NONE) {
            return c;
        }
        let (parent, key, list, on) = self.paths.nodes[path as usize];
        let c = if path == 0 {
            0
        } else {
            let cp = self.fpath(parent);
            let keep = on != NONE && self.typed.contains_key(&self.paths.plain[path as usize]);
            self.paths
                .child(cp, key, list, if keep { on } else { NONE })
        };
        if self.canon.len() <= path as usize {
            self.canon.resize(path as usize + 1, NONE);
        }
        self.canon[path as usize] = c;
        c
    }

    /// The path an entity fetch is keyed by: plain, or fully typed at a
    /// path that clashed.
    fn fetch_path(&mut self, path: u32) -> u32 {
        let plain = self.paths.plain[path as usize];
        if self.typed_exact.is_empty() {
            return plain;
        }
        if let Some(&c) = self.fetch_canon.get(path as usize).filter(|&&c| c != NONE) {
            return c;
        }
        let c = if self.typed_exact.contains_key(&plain) {
            path
        } else {
            plain
        };
        if self.fetch_canon.len() <= path as usize {
            self.fetch_canon.resize(path as usize + 1, NONE);
        }
        self.fetch_canon[path as usize] = c;
        c
    }

    fn entity_fetch(&mut self, sg: SubgraphId, path: u32, parent: u32, req: bool) -> u32 {
        self.entity_fetch_v(sg, path, parent, req, 0)
    }

    /// `v`: another fetch for the same place (see `requires_fetch`)
    fn entity_fetch_v(&mut self, sg: SubgraphId, path: u32, parent: u32, req: bool, v: u32) -> u32 {
        if self.cur_defer != NONE && self.fetches[parent as usize].defer != self.cur_defer {
            return self.block_fetch(sg, path, parent, req, v);
        }
        let typed = path;
        let path = self.fetch_path(path);
        let key = (sg, path, parent | if req { 1 << 31 } else { 0 } | v << 26);
        if let Some(&f) = self.fetch_memo.get(&key) {
            // reached through another type condition too: the plain path takes both
            if self.fetches[f as usize].path != typed {
                self.fetches[f as usize].path = path;
            }
            return f;
        }
        // keyed by the plain path, but while only one branch is in it the type conditions
        // stay: entities under another branch's same field aren't sent for
        let f = self.new_fetch(sg, parent, typed, req);
        self.fetch_memo.insert(key, f);
        f
    }

    /// A root query to `sg` merged in at `path`, below `parent`.
    fn query_fetch(&mut self, sg: SubgraphId, path: u32, parent: u32) -> u32 {
        let path = self.fetch_path(path);
        if let Some(&f) = self.query_memo.get(&(sg, path, parent)) {
            return f;
        }
        let f = self.new_fetch(sg, parent, path, false);
        self.fetches[f as usize].is_nested_query = true;
        self.query_memo.insert((sg, path, parent), f);
        f
    }

    /// `at`: the object the representation is for (NONE: any of `ty`'s).
    fn add_rep(&mut self, f: u32, ty: TypeId, key: u32, req: u32, at: TypeId) {
        let at = if at == ty { NONE } else { at };
        let reps = &mut self.fetches[f as usize].reps;
        let i = match reps.iter().position(|r| r.ty == ty) {
            Some(i) => {
                // narrowed only while every caller is
                let r = &mut reps[i];
                if at == NONE {
                    r.objs.clear();
                } else if !r.objs.is_empty() && !r.objs.contains(&at) {
                    r.objs.push(at);
                }
                i
            }
            None => {
                reps.push(RepresentationPlan {
                    ty,
                    key,
                    requiring_fields: Vec::new(),
                    objs: if at == NONE { Vec::new() } else { vec![at] },
                });
                reps.len() - 1
            }
        };
        if req != NONE && !reps[i].requiring_fields.contains(&req) {
            reps[i].requiring_fields.push(req);
        }
    }

    /// wave = 1 + latest of parent and deps. Mutation root fields run one
    /// after another: each root fetch starts after everything planned before it.
    pub fn compute_waves(&mut self) {
        loop {
            let mut changed = false;
            let mut running = 0;
            for i in 0..self.fetches.len() {
                let f = &self.fetches[i];
                let w = if f.parent != NONE {
                    let mut w = self.fetches[f.parent as usize].wave;
                    for &d in &f.extra_dependencies {
                        w = w.max(self.fetches[d as usize].wave);
                    }
                    w + 1
                } else if self.op.mutation && i > 0 {
                    running + 1
                } else {
                    0
                };
                running = running.max(w);
                if self.fetches[i].wave != w {
                    self.fetches[i].wave = w;
                    changed = true;
                }
            }
            self.max_wave = running;
            if !changed {
                return;
            }
            // waves only grow past the fetch count when fetches wait on each
            // other in a circle (fields that @require each other)
            if running as usize > self.fetches.len() {
                self.record_issue("@requires cycle", self.s.query, NONE);
                return;
            }
        }
    }

    pub fn has_req(&self, fd: u32, sg: SubgraphId) -> bool {
        self.s.fields[fd as usize].flags & F_REQUIRES != 0
            && self.s.requires.contains_key(&(fd, sg))
    }

    /// Does field `fd` read @fromContext arguments in `sg`? A planner-added one is then fetched
    /// apart, through an entity fetch that gets the context value (`req_field`)
    #[inline]
    fn reads_ctx(&self, fd: u32, sg: SubgraphId) -> bool {
        !self.s.ctx_args.is_empty() && self.s.ctx_args.contains_key(&(fd, sg))
    }

    /// Who provides required field `n` of `o` to a fetch whose parent is in
    /// `from`: Ok(None) when `from` has it, else (owner, key).
    /// `sub`: what's required below the field; when `from` has the field but
    /// not all of that, the field is fetched again (from `from` too) so the
    /// rest can be fetched below it (`req_field`).
    fn provider(
        &self,
        o: TypeId,
        n: u32,
        sub: &KeySel,
        from: SubgraphId,
    ) -> Result<Option<(SubgraphId, u32)>, ()> {
        self.provider_in(o, n, sub, from, &mut Vec::new())
    }

    /// `provider`, with the owners already being hopped to (`seen`): an
    /// owner `from` can't key directly may still be keyed by a hop key,
    /// whose fields come from other providers first (`providers_of`).
    fn provider_in(
        &self,
        o: TypeId,
        n: u32,
        sub: &KeySel,
        from: SubgraphId,
        seen: &mut Vec<SubgraphId>,
    ) -> Result<Option<(SubgraphId, u32)>, ()> {
        let s = self.s;
        let f = s.field(o, n).ok_or(())?;
        let ret = s.fields[f as usize].ret;
        // with its own @requires here it's fetched like any other provider:
        // through an entity call with those fields first
        let here = s.owns(f, from)
            && !self.has_req(f, from)
            && !self.reads_ctx(f, from)
            && self.objects_have(o, n, from);
        if here
            && (sub.fields.is_empty() && sub.on.is_empty() || self.key_selectable(ret, sub, from))
        {
            return Ok(None);
        }
        // owned here: what's below comes by hops from the parent fetch
        // (`below_parent`)
        if here && self.reachable(ret, sub, from) {
            return Ok(None);
        }
        // owned here but external on some objects: those hop from the parent
        // by their own keys (`req_split`)
        if s.owns(f, from)
            && !self.has_req(f, from)
            && !here
            && self.split_ok(o, n, from)
            && (sub.fields.is_empty() && sub.on.is_empty() || self.reachable(ret, sub, from))
        {
            return Ok(None);
        }
        // an owner that has what's required below the field, else any
        let below = |h: SubgraphId| {
            sub.fields.is_empty() && sub.on.is_empty()
                || self.key_selectable(ret, sub, h)
                || self.reachable(ret, sub, h)
        };
        let keyed = |h: SubgraphId| self.key_for(o, h, from).map(|k| (h, k));
        if let Some(p) = s
            .owners(f)
            .iter()
            .filter(|&&h| below(h))
            .find_map(|&h| keyed(h))
            .or_else(|| s.owners(f).iter().find_map(|&h| keyed(h)))
        {
            return Ok(Some(p));
        }
        // resolved only by an interface object: keyed as the interface there
        // (the key is the interface's, see `prov_ty`)
        if s.owners(f).is_empty() {
            let (i, fi) = self.via_iobj(o, n).ok_or(())?;
            return s
                .owners(fi)
                .iter()
                .filter(|&&h| s.is_iobj(i, h))
                .find_map(|&h| self.key_for(i, h, from).map(|k| Some((h, k))))
                .ok_or(());
        }
        if !s.is_object(o) {
            return Err(());
        }
        for &h in s.owners(f) {
            if seen.contains(&h) || self.has_req(f, h) {
                continue;
            }
            seen.push(h);
            // not a key that needs `n` itself
            let k = self.hop_key_in(o, o, &[h], from, n, seen);
            seen.pop();
            if k.is_some() {
                return Ok(k);
            }
        }
        Err(())
    }

    /// Another owner as good as `p` with a fetch here already: the provider
    /// rides along with it instead of a request of its own.
    fn provider_here(
        &mut self,
        c: SelectionContext,
        o: TypeId,
        n: u32,
        sub: &KeySel,
        rel: u32,
        p: (SubgraphId, u32),
    ) -> (SubgraphId, u32) {
        let s = self.s;
        let path = self.fetch_path(rel);
        if self.fetch_memo.contains_key(&(p.0, path, c.fetch)) {
            return p;
        }
        let Some(f) = s.field(o, n) else { return p };
        if s.owners(f).len() < 2 {
            return p;
        }
        let ret = s.fields[f as usize].ret;
        let below = |h: SubgraphId| {
            sub.fields.is_empty() && sub.on.is_empty()
                || self.key_selectable(ret, sub, h)
                || self.reachable(ret, sub, h)
        };
        s.owners(f)
            .iter()
            .filter(|&&h| {
                h != p.0
                    && !self.has_req(f, h)
                    && self.fetch_memo.contains_key(&(h, path, c.fetch))
                    && below(h)
            })
            .find_map(|&h| self.key_for(o, h, c.sg).map(|k| (h, k)))
            .unwrap_or(p)
    }

    /// The type a provider of field `n` of `o` is keyed and fetched as: the
    /// interface when only an interface object resolves it (`provider_in`).
    fn prov_ty(&self, o: TypeId, n: u32) -> (TypeId, u32) {
        let f = self.s.field(o, n).unwrap();
        if !self.s.owners(f).is_empty() {
            return (o, f);
        }
        self.via_iobj(o, n).unwrap_or((o, f))
    }

    /// Do all of abstract `o`'s objects in `sg` resolve field `n` there too
    /// (none has it external)? Always for an object type.
    fn objects_have(&self, o: TypeId, n: u32, sg: SubgraphId) -> bool {
        let s = self.s;
        if s.is_object(o) {
            return true;
        }
        s.ty(o)
            .possible
            .iter()
            .filter(|&&(_, g)| g == sg)
            .all(|&(x, _)| {
                s.field(x, n)
                    .is_some_and(|f| s.owns(f, sg) && !self.has_req(f, sg))
            })
    }

    /// Abstract `o`: every object in `sg` has `n` there, or can be keyed to
    /// an owner of it.
    fn split_ok(&self, o: TypeId, n: u32, sg: SubgraphId) -> bool {
        let s = self.s;
        !s.is_object(o)
            && s.ty(o)
                .possible
                .iter()
                .filter(|&&(_, g)| g == sg)
                .all(|&(x, _)| {
                    s.field(x, n).is_some_and(|f| {
                        (s.owns(f, sg) && !self.has_req(f, sg))
                            || s.owners(f)
                                .iter()
                                .any(|&g| !self.has_req(f, g) && self.key_for(x, g, sg).is_some())
                    })
                })
    }

    /// A key of object `t` in one of `owners` whose fields `sg` has, or gets
    /// from an owner it can key directly: one hop.
    fn find_key_within_one_hop(
        &self,
        t: TypeId,
        owners: &[SubgraphId],
        sg: SubgraphId,
    ) -> Option<(SubgraphId, u32)> {
        let s = self.s;
        owners.iter().find_map(|&g| {
            let i = s.ty(t).keys.iter().position(|k| {
                k.sg == g
                    && k.resolvable
                    && k.sel.plain()
                    && k.sel.fields.iter().all(|(n, _)| {
                        let Some(f) = s.field(t, *n) else {
                            return false;
                        };
                        s.owns(f, sg)
                            || s.owners(f)
                                .iter()
                                .any(|&h| !self.has_req(f, h) && self.key_for(t, h, sg).is_some())
                    })
            })?;
            Some((g, i as u32))
        })
    }

    /// Can `sel` on `t` be fetched starting in `sg`, hopping through keys?
    fn reachable(&self, t: TypeId, sel: &KeySel, sg: SubgraphId) -> bool {
        let s = self.s;
        sel.fields
            .iter()
            .all(|(n, sub)| self.field_reachable(t, *n, sub, sg))
            && sel.on.iter().all(|(tn, sub)| {
                s.type_of_name
                    .get(tn)
                    .is_some_and(|&u| self.reachable(u, sub, sg))
            })
    }

    /// `reachable` for one field `n { sub }` on `t`.
    fn field_reachable(&self, t: TypeId, n: u32, sub: &KeySel, sg: SubgraphId) -> bool {
        let s = self.s;
        if n == s.typename {
            return true;
        }
        let Some(f) = s.field(t, n) else {
            return false;
        };
        let ret = s.fields[f as usize].ret;
        let trivial = sub.fields.is_empty() && sub.on.is_empty();
        if s.owns(f, sg) && !self.reads_ctx(f, sg) {
            return trivial || self.reachable(ret, sub, sg);
        }
        // abstract: only to an interface object, which takes the interface
        let keyed = (s.is_object(t) || s.owners(f).iter().any(|&g| s.is_iobj(t, g)))
            && s.owners(f).iter().any(|&g| {
                self.key_for(t, g, sg).is_some() && (trivial || self.reachable(ret, sub, g))
            });
        if keyed {
            return true;
        }
        if s.is_object(t) {
            return self
                .find_key_within_one_hop(t, s.owners(f), sg)
                .is_some_and(|(g, _)| trivial || self.reachable(ret, sub, g));
        }
        // else each of its objects here, by its own keys (`req_split`)
        s.ty(t)
            .possible
            .iter()
            .filter(|&&(_, g)| g == sg)
            .all(|&(x, _)| self.field_reachable(x, n, sub, sg))
    }

    fn walk_set(&mut self, c: SelectionContext, set: u32) {
        let mark = self.pending.len();
        let outer_set = std::mem::replace(&mut self.cur_set, set);
        for &sel in self.op.set(set) {
            match sel {
                Sel::Field(fid) => self.walk_field(c, fid),
                Sel::Inline(iid) => self.walk_inline(c, iid),
                Sel::Spread(sid) => self.walk_spread(c, sid),
            }
        }
        self.cur_set = outer_set;
        self.finish_pending(mark);
        let n = &self.nodes[c.node as usize];
        if n.first_child == NONE && !matches!(n.kind, SelectionKind::Root) {
            self.append_node(c.node, SelectionKind::Added(self.s.typename));
        }
    }

    /// Can object type `o` show up at a `cur` position in `sg`?
    fn can_be(&mut self, cur: TypeId, sg: SubgraphId, o: TypeId) -> bool {
        if self.s.is_object(cur) {
            return cur == o;
        }
        let (a, b) = self.possible_in(cur, sg);
        self.possible_pool[a as usize..b as usize].contains(&o)
    }

    /// How a fragment with type condition `cond` applies at a `cur` position in `sg`.
    fn applies(&mut self, c: SelectionContext, cond: TypeId) -> Apply {
        let (s, cur, outer, sg) = (self.s, c.ty, c.outer, c.sg);
        if cond == cur {
            return Apply::Plain(cond);
        }
        if s.is_object(cond) {
            if s.is_object(cur) {
                return if cur == cond {
                    Apply::Plain(cond)
                } else {
                    Apply::Skip
                };
            }
            let ok = s.ty(cur).possible.binary_search(&(cond, sg)).is_ok()
                && (outer == cur || self.can_be(outer, sg, cond))
                && self.in_scope(c, cond);
            return if ok { Apply::Plain(cond) } else { Apply::Skip };
        }
        let in_sg = s.in_sg(cond, sg);
        if s.is_object(cur) {
            if !has_type(&s.ty(cond).possible, cur) {
                return Apply::Skip;
            }
            // The subgraph must also know `cur` implements `cond`, or we can't
            // write the condition there and just select the fields directly.
            let known = in_sg && s.ty(cond).possible.binary_search(&(cur, sg)).is_ok();
            return if known {
                Apply::Plain(cur)
            } else {
                Apply::Direct(cur)
            };
        }
        let (a, b) = self.possible_in(cur, sg);
        let mut objs = Vec::new();
        let mut known = in_sg;
        for i in a..b {
            let o = self.possible_pool[i as usize];
            if !has_type(&s.ty(cond).possible, o) || (outer != cur && !self.can_be(outer, sg, o)) {
                continue;
            }
            if !self.in_scope(c, o) {
                known = false;
                continue;
            }
            known &= s.ty(cond).possible.binary_search(&(o, sg)).is_ok();
            objs.push(o);
        }
        if objs.is_empty() {
            return Apply::Skip;
        }
        if known {
            return Apply::Plain(cond);
        }
        Apply::Split(objs)
    }

    fn walk_inline(&mut self, c: SelectionContext, iid: u32) {
        let inl = &self.op.inlines[iid as usize];
        let deferred =
            inl.dirs.0 != inl.dirs.1 && self.defer_off != iid && self.deferrable(c, inl.dirs);
        let c = if deferred {
            let c = self.defer_if(c, iid, inl.dirs, |p, c| p.walk_inline(c, iid));
            SelectionContext { defer: iid, ..c }
        } else {
            c
        };
        let conds = if inl.dirs.0 == inl.dirs.1 || deferred && self.bare_defer(inl.dirs) {
            c.conds
        } else {
            self.push_cond(inl.dirs, c.conds)
        };
        let Some(cs) = inl.cond else {
            if deferred {
                return self.walk_set(SelectionContext { conds, ..c }, inl.set);
            }
            let node = self.inline_node(c.node, iid);
            return self.walk_set(SelectionContext { node, conds, ..c }, inl.set);
        };
        let Some(t) = self.s.type_by_name(self.op.text(cs)) else {
            return self.record_issue("unknown type", c.ty, NONE);
        };
        if t != c.ty && self.s.is_iobj(c.ty, c.sg) {
            return self.fetch_real(c, iid | INL);
        }
        match self.applies(c, t) {
            Apply::Skip => {}
            Apply::Plain(ty) => {
                let node = self.inline_node(c.node, iid);
                let root_obj = self.root_of(c, ty);
                let on = self.branch_on(c, t);
                self.walk_set(
                    SelectionContext {
                        node,
                        ty,
                        conds,
                        root_obj,
                        on,
                        ..c
                    },
                    inl.set,
                );
            }
            Apply::Direct(ty) => {
                let node = self.wrap(c.node, inl.dirs);
                let root_obj = self.root_of(c, ty);
                self.walk_set(
                    SelectionContext {
                        node,
                        ty,
                        outer: ty,
                        conds,
                        root_obj,
                        ..c
                    },
                    inl.set,
                );
            }
            Apply::Split(objs) => {
                self.stats.splits += 1;
                let on = self.branch_on(c, t);
                for o in objs {
                    let at = self.get_or_append_child(c.node, SelectionKind::On(o));
                    let node = self.wrap(at, inl.dirs);
                    let root_obj = self.root_of(c, o);
                    self.walk_set(
                        SelectionContext {
                            node,
                            ty: o,
                            outer: o,
                            conds,
                            root_obj,
                            on,
                            ..c
                        },
                        inl.set,
                    );
                }
            }
        }
    }

    /// `... @defer` (no `if: false`; other directives on it go along) with no other type
    /// condition at an object position the subgraph can key itself at:
    /// its fields are fetched again from here, in a deferred block. Anywhere
    /// else it's planned like any fragment (deferring is only a hint).
    #[cold]
    #[inline(never)]
    fn deferrable(&self, c: SelectionContext, dirs: Span) -> bool {
        let s = self.s;
        self.is_defer(dirs) && c.ty != s.query && c.ty != s.mutation && c.ty != s.subscription
    }

    /// `... @defer(if: $v)`: walked once more, not deferred, into the first part on unless `$v`
    /// (`walk`), and the deferred copy goes on under on unless `!$v`: the same request runs
    /// whichever way `$v` goes, never both
    #[cold]
    #[inline(never)]
    fn defer_if(
        &mut self,
        c: SelectionContext,
        id: u32,
        dirs: Span,
        walk: impl Fn(&mut Self, SelectionContext),
    ) -> SelectionContext {
        let Some((_, Some(v))) = crate::fast_exec::program::defer_dir(self.op.text(dirs)) else {
            return c;
        };
        self.defer_ifs = true;
        let atom = |want| cond::Atom { var: v, want };
        let (off, on) = (
            self.none_of(vec![atom(true)]),
            self.none_of(vec![atom(false)]),
        );
        let prev = std::mem::replace(&mut self.defer_off, id);
        let node = self.get_or_append_child(c.node, SelectionKind::NoneOf(off));
        let conds = self.push_cond((NONE, off), c.conds);
        walk(self, SelectionContext { node, conds, ..c });
        self.defer_off = prev;
        let conds = self.push_cond((NONE, on), c.conds);
        SelectionContext { conds, ..c }
    }

    /// `@defer` on it, without `if: false`
    fn is_defer(&self, dirs: Span) -> bool {
        crate::fast_exec::program::defer_dir(self.op.text(dirs)).is_some()
    }

    /// Only `@defer` on it, without `if: false`
    fn bare_defer(&self, dirs: Span) -> bool {
        crate::fast_exec::program::bare_defer(self.op.text(dirs))
    }

    /// The block of root-level `... @defer` `id`, in the block it's written in
    #[cold]
    #[inline(never)]
    fn root_block(&mut self, id: u32) -> u32 {
        let next = self.defers.len() as u32;
        let b = *self.defer_ids.entry((id, 0)).or_insert(next);
        if b == next {
            self.defers.push(Defer {
                inline: id,
                path: 0,
                parent: self.cur_defer,
            });
        }
        b
    }

    /// The root fetch for root field `fid` in the current root-level block, and whether it's
    /// the primary part's: that one only when it has this very field already (anything new in
    /// it would hold the first part back), else one per subgraph and block
    #[cold]
    #[inline(never)]
    fn defer_root(&mut self, fid: u32, fd: u32) -> (u32, bool) {
        let b = self.cur_defer;
        if let Some(f) = self.primary_with(fid) {
            return (f, true);
        }
        let owners = self.s.owners(fd);
        let pref = owners
            .iter()
            .copied()
            .find(|&g| self.defer_roots.contains_key(&(g, b)))
            .unwrap_or(owners[0]);
        let g = self.root_owner(fid, fd, pref);
        if let Some(&f) = self.defer_roots.get(&(g, b)) {
            return (f, false);
        }
        let f = self.new_fetch(g, NONE, 0, false);
        self.fetches[f as usize].defer = b;
        self.defer_roots.insert((g, b), f);
        (f, false)
    }

    /// The primary part's root fetch with root field `fid` (same alias, name, arguments and
    /// directives) right at its root
    fn primary_with(&self, fid: u32) -> Option<u32> {
        let sig = self.op.fields[fid as usize].field_signature;
        self.root_memo.values().copied().find(|&f| {
            self.children(self.fetches[f as usize].root).any(|n| {
                matches!(self.nodes[n as usize].kind,
                    SelectionKind::Field(x) if self.op.fields[x as usize].field_signature == sig)
            })
        })
    }

    /// Is a field of a `... @defer` fragment fetched again, apart: when
    /// this subgraph can key the position, and the primary doesn't have it
    /// anyway (`stays`). Positions it can't key keep their fields.
    #[cold]
    #[inline(never)]
    fn forced(&self, c: SelectionContext, fid: u32, fd: u32) -> bool {
        c.defer != NONE
            && !self.stays(c, fid, fd)
            && !self.has_here(c.node, fid)
            && self.key_here(c, c.ty, c.sg).is_some()
    }

    /// Does `node` hold field `fid` already, its whole selection the same (written outside a
    /// `... @defer` before it)? Then the deferred copy is in the first part anyway.
    // ponytail: only one written before the fragment; one after it is fetched twice
    fn has_here(&self, node: u32, fid: u32) -> bool {
        let full = self.op.fields[fid as usize].subtree_signature;
        self.children(node).any(|n| {
            matches!(self.nodes[n as usize].kind,
                SelectionKind::Field(x) if self.op.fields[x as usize].subtree_signature == full)
        })
    }

    /// A spread in a `... @defer` fragment (or deferred itself): its body is
    /// walked right here, so its fields are fetched apart too. False when
    /// its condition picks between abstract types (planned as usual).
    #[cold]
    #[inline(never)]
    fn defer_spread(&mut self, c: SelectionContext, sid: u32, t: TypeId) -> bool {
        let set = self.op.frags[self.op.spreads[sid as usize].frag as usize].set;
        match self.applies(c, t) {
            Apply::Skip => {}
            Apply::Plain(_) if t != c.ty => return false,
            Apply::Plain(_) => self.walk_set(c, set),
            Apply::Direct(o) => {
                let node = if o == c.ty {
                    c.node
                } else {
                    self.get_or_append_child(c.node, SelectionKind::On(o))
                };
                self.walk_set(
                    SelectionContext {
                        node,
                        ty: o,
                        outer: o,
                        ..c
                    },
                    set,
                );
            }
            Apply::Split(objs) => {
                for o in objs {
                    let node = self.get_or_append_child(c.node, SelectionKind::On(o));
                    self.walk_set(
                        SelectionContext {
                            node,
                            ty: o,
                            outer: o,
                            ..c
                        },
                        set,
                    );
                }
            }
        }
        true
    }

    /// A field of a `... @defer` fragment the primary fetch has anyway (a
    /// field of the key it's fetched again by), or only through @provides
    /// (fetching it again wouldn't resolve it): selected right here.
    #[cold]
    #[inline(never)]
    fn stays(&self, c: SelectionContext, fid: u32, fd: u32) -> bool {
        let s = self.s;
        if !s.owns(fd, c.sg) {
            return true;
        }
        let f = &self.op.fields[fid as usize];
        if f.set != NONE && self.all_elsewhere(c.sg, s.fields[fd as usize].ret, f.set) {
            return true;
        }
        let Some(k) = self.key_here(c, c.ty, c.sg) else {
            return false;
        };
        f.set == NONE
            && f.args.0 == f.args.1
            && s.ty(c.ty).keys[k as usize]
                .sel
                .fields
                .iter()
                .any(|(n, sub)| *n == f.name && sub.fields.is_empty())
    }

    /// Is nothing in `set` on object `t` for `sg` but its key? Then the field
    /// stays for the keys and what's below is fetched in the block anyway.
    fn all_elsewhere(&self, sg: SubgraphId, t: TypeId, set: u32) -> bool {
        let s = self.s;
        if !s.is_object(t) {
            return false;
        }
        let Some(k) = self.key_for(t, sg, sg) else {
            return false;
        };
        let key = &s.ty(t).keys[k as usize].sel;
        self.op.set(set).iter().all(|sel| {
            let Sel::Field(fid) = *sel else { return false };
            let f = &self.op.fields[fid as usize];
            f.name == s.typename
                || s.field(t, f.name).is_some_and(|x| !s.owns(x, sg))
                || (f.set == NONE
                    && key
                        .fields
                        .iter()
                        .any(|(n, sub)| *n == f.name && sub.fields.is_empty()))
        })
    }

    /// The type condition paths below a written `... on t` carry: `t` when
    /// it picks a branch at an abstract position, else what's already there.
    /// Planner-made splits per object don't count: they share one content.
    fn branch_on(&self, c: SelectionContext, t: TypeId) -> TypeId {
        if t != c.ty && !self.s.is_object(c.ty) {
            t
        } else {
            c.on
        }
    }

    fn root_of(&self, c: SelectionContext, t: TypeId) -> TypeId {
        if c.path == 0 && self.s.is_object(t) {
            t
        } else {
            c.root_obj
        }
    }

    /// Can object type `o` show up where every filter allows?
    fn passes(&mut self, from: usize, sg: SubgraphId, o: TypeId) -> bool {
        for i in from..self.filters.len() {
            let (t, outer) = self.filters[i];
            if !self.can_be(t, sg, o) || !self.can_be(outer, sg, o) {
                return false;
            }
        }
        true
    }

    /// `replay` with one fresh filter.
    fn replay_one(
        &mut self,
        c: SelectionContext,
        range: (u32, u32),
        base: u32,
        conds: u32,
        filter: (TypeId, TypeId),
        on: TypeId,
    ) {
        let mark = self.filters.len();
        self.filters.push(filter);
        self.replay(c, range, base, conds, mark, on);
        self.filters.truncate(mark);
    }

    fn inline_node(&mut self, parent: u32, iid: u32) -> u32 {
        let key = (parent, iid | 1 << 31);
        if let Some(&n) = self.same_field.get(&key) {
            return n;
        }
        let n = self.append_node(parent, SelectionKind::Inline(iid));
        self.same_field.insert(key, n);
        n
    }

    /// `... @include(..) { }` wrapper when there are directives to keep.
    fn wrap(&mut self, node: u32, dirs: Span) -> u32 {
        if dirs.0 == dirs.1 {
            return node;
        }
        self.append_node(node, SelectionKind::Cond(dirs))
    }

    fn walk_spread(&mut self, c: SelectionContext, sid: u32) {
        let (s, op) = (self.s, self.op);
        let sp = &op.spreads[sid as usize];
        let fr = &op.frags[sp.frag as usize];
        let Some(t) = s.type_by_name(op.text(fr.cond)) else {
            self.record_issue("unknown type", c.ty, NONE);
            return;
        };
        if t != c.ty && s.is_iobj(c.ty, c.sg) {
            return self.fetch_real(c, sid | SPR);
        }
        let deferred =
            sp.dirs.0 != sp.dirs.1 && self.defer_off != sid | SPR && self.deferrable(c, sp.dirs);
        let c = if deferred {
            let c = self.defer_if(c, sid | SPR, sp.dirs, |p, c| p.walk_spread(c, sid));
            SelectionContext {
                defer: sid | SPR,
                ..c
            }
        } else {
            c
        };
        let conds = if sp.dirs.0 == sp.dirs.1 {
            c.conds
        } else {
            self.push_cond(sp.dirs, c.conds)
        };
        if c.defer != NONE {
            // its @skip / @include go along into the block
            let dc = if deferred && self.bare_defer(sp.dirs) {
                c
            } else {
                SelectionContext { conds, ..c }
            };
            if self.defer_spread(dc, sid, t) {
                return;
            }
        }
        match self.applies(c, t) {
            Apply::Skip => {}
            Apply::Plain(_) => {
                // a spread right at its own type keeps what the site was narrowed to
                let outer = if self.branches(sp.frag) {
                    self.narrowest(c, t)
                } else if t == c.ty {
                    c.outer
                } else {
                    t
                };
                self.spread_variant(c, sid, t, outer, conds)
            }
            // The subgraph can't take the fragment's condition here, so we use
            // a copy of the fragment on the object type(s) instead.
            Apply::Direct(o) => self.spread_variant(c, sid, o, o, conds),
            Apply::Split(objs) => {
                for o in objs {
                    self.spread_variant(c, sid, o, o, conds);
                }
            }
        }
    }

    /// Does the fragment pick between object types at its top level (an
    /// inline fragment or spread with another condition, here or nested, or
    /// a field some object returns a narrower type for)? Only then can a
    /// spread site's type cut something out of it.
    // ponytail: fields that split per object at the top level still keep keys
    // for objects the site rules out; narrow on those too if that shows up
    fn branches(&mut self, frag: u32) -> bool {
        if let Some(&b) = self.branch_memo.get(&frag) {
            return b;
        }
        let op = self.op;
        let own = op.text(op.frags[frag as usize].cond);
        let b = self.set_branches(op.frags[frag as usize].set, own);
        self.branch_memo.insert(frag, b);
        b
    }

    fn set_branches(&mut self, set: u32, own: &str) -> bool {
        let (op, s) = (self.op, self.s);
        op.set(set).iter().any(|&sel| match sel {
            Sel::Field(fid) => {
                let f = &op.fields[fid as usize];
                let Some(t) = s.type_by_name(own) else {
                    return false;
                };
                let Some(fd) = s.field(t, f.name) else {
                    return false;
                };
                f.set != NONE && !s.is_object(t) && {
                    let r = s.fields[fd as usize].ret;
                    s.possible_all(t).iter().any(|&o| {
                        s.field(o, f.name)
                            .is_some_and(|g| s.fields[g as usize].ret != r)
                    })
                }
            }
            Sel::Inline(i) => {
                let inl = &op.inlines[i as usize];
                inl.cond.is_some_and(|c| op.text(c) != own) || self.set_branches(inl.set, own)
            }
            Sel::Spread(sid) => {
                let f = op.spreads[sid as usize].frag;
                op.text(op.frags[f as usize].cond) != own || self.branches(f)
            }
        })
    }

    /// Which of the site's types (its own, the field's) rules out the most of
    /// `t`'s objects in this subgraph; `t` itself when neither rules any out.
    fn narrowest(&mut self, c: SelectionContext, t: TypeId) -> TypeId {
        if self.s.is_object(t) {
            return t;
        }
        let key = (t, c.sg, c.ty, c.outer);
        if let Some(&n) = self.narrow_memo.get(&key) {
            return n;
        }
        let (a, b) = self.possible_in(t, c.sg);
        let (mut best, mut best_n) = (t, b - a);
        for site in [c.ty, c.outer] {
            let mut n = 0;
            for i in a..b {
                let o = self.possible_pool[i as usize];
                n += self.can_be(site, c.sg, o) as u32;
            }
            if n < best_n {
                (best, best_n) = (site, n);
            }
        }
        self.narrow_memo.insert(key, best);
        best
    }

    fn spread_variant(
        &mut self,
        c: SelectionContext,
        sid: u32,
        ty: TypeId,
        outer: TypeId,
        conds: u32,
    ) {
        let s = self.s;
        let frag = self.op.spreads[sid as usize].frag;
        let v = self.variant(frag, c.sg, ty, outer, c.prov, c.scope);
        // the spread's type condition (or the one the site is already under)
        // goes onto the paths of what the fragment plans below its root
        let written = s
            .type_by_name(self.op.text(self.op.frags[frag as usize].cond))
            .unwrap();
        let on = self.branch_on(c, written);
        // Same fragment spread twice into one selection: once is enough, its
        // escapes were replayed for this exact path already.
        if self.same_spread.insert((c.node, v, conds), ()).is_some() {
            return;
        }
        let range = self.variants[v as usize].esc;
        if !self.variants[v as usize].empty || range.0 != range.1 {
            self.append_node(c.node, SelectionKind::Spread(v, sid));
        }
        if range.0 == range.1 {
            return;
        }
        if c.fetch == NONE {
            // inside another fragment: keep a reference, don't copy the list
            self.stats.recorded += 1;
            self.rec.push(Escape {
                rel: c.path,
                ty: c.ty,
                sg: c.sg,
                field: NONE,
                conds,
                key: NONE,
                outer: c.outer,
                range,
                req: false,
                hop: false,
                query: false,
                pend: NONE,
                at: NONE,
                root_obj: c.root_obj,
                multi: false,
                on,
                defer: NONE,
            });
            return;
        }
        self.replay_one(c, range, c.path, conds, (c.ty, c.outer), on);
        let _ = s;
    }

    /// Plans the escapes of a fragment / unit at `base`. Escapes right at the
    /// root are dropped when their type can't show up there (`filters[from..]`).
    /// `on`: type condition for the first segment of paths in the list.
    fn replay(
        &mut self,
        c: SelectionContext,
        (a, b): (u32, u32),
        base: u32,
        conds: u32,
        from: usize,
        on: TypeId,
    ) {
        // fields with @requires, and keys whose fields come from other
        // subgraphs, go last: their providers can then ride along with
        // fetches the plain fields made (`provider_here`)
        let late = |e: &Escape| (e.req || e.hop) && e.field != NONE;
        let mut reqs = false;
        for i in a..b {
            if late(&self.escapes[i as usize]) {
                reqs = true;
                continue;
            }
            self.replay_at(c, i, base, conds, from, on);
        }
        if !reqs {
            return;
        }
        for i in a..b {
            if late(&self.escapes[i as usize]) {
                self.replay_at(c, i, base, conds, from, on);
            }
        }
    }

    #[inline(always)]
    fn replay_at(
        &mut self,
        c: SelectionContext,
        i: u32,
        base: u32,
        conds: u32,
        from: usize,
        on: TypeId,
    ) {
        {
            let e = self.escapes[i as usize];
            let at_root = e.rel == 0;
            let path = self.paths.concat_on(base, e.rel, on);
            let econds = self.chain_onto(e.conds, conds);
            // drop escapes for types that can't show up here: at the root by
            // their own type, deeper by the branch's root object type
            let probe = if at_root { e.at } else { e.root_obj };
            if probe != NONE && !self.passes(from, c.sg, probe) {
                return;
            }
            if e.field != NONE {
                if e.key == NONE {
                    return; // fetched through its parent, see `lift`
                }
                if e.pend != NONE && !e.multi {
                    let p = self.pends[e.pend as usize];
                    self.add_keys(p);
                }
                let defer = if e.defer != NONE { e.defer } else { c.defer };
                self.escape_at(
                    c,
                    Escape {
                        rel: path,
                        conds: econds,
                        defer,
                        ..e
                    },
                );
                return;
            }
            // below a `... @defer` fragment: its escapes are deferred too
            let c = if e.defer != NONE {
                SelectionContext {
                    defer: e.defer,
                    ..c
                }
            } else {
                c
            };
            // The same nested list at the same place was planned already. Only
            // for lists below the root, where the filter is fully in the key.
            if !at_root && {
                let fp = self.fpath(path);
                self.replayed
                    .insert((e.range.0, fp, c.fetch, econds, e.ty, e.outer), ())
                    .is_some()
            } {
                if !self.stats.second_pass {
                    self.skipped.push((c, e, path, econds));
                }
                return;
            }
            if at_root {
                let mark = self.filters.len();
                self.filters.push((e.ty, e.outer));
                self.replay(
                    c,
                    e.range,
                    path,
                    econds,
                    from,
                    if e.on != NONE { e.on } else { on },
                );
                self.filters.truncate(mark);
            } else {
                self.replay_one(c, e.range, path, econds, (e.ty, e.outer), e.on);
            }
        }
    }

    /// Plans a fragment body once per (subgraph, type it's planned on). The
    /// type is the fragment's own condition, unless the subgraph can't use it
    /// at a spread; then it's an object type and the copy prints as `F_Type`.
    fn variant(
        &mut self,
        frag: u32,
        sg: SubgraphId,
        ty: TypeId,
        outer: TypeId,
        prov: u32,
        scope: u32,
    ) -> u32 {
        let on = NONE;
        if let Some(&v) = self.variant_memo.get(&(frag, sg, ty, outer, prov, scope)) {
            self.stats.frag_reused += 1;
            return v;
        }
        self.stats.frag_computed += 1;
        if self.s.type_name(ty) != self.op.text(self.op.frags[frag as usize].cond) {
            self.stats.object_variants += 1;
        }
        let root = self.append_node(NONE, SelectionKind::Root);
        let mark = self.rec.len();
        let c = SelectionContext {
            sg,
            fetch: NONE,
            node: root,
            ty,
            path: 0,
            conds: NONE,
            outer,
            root_obj: NONE,
            prov,
            on,
            defer: NONE,
            scope,
        };
        self.walk_set(c, self.op.frags[frag as usize].set);
        let start = self.escapes.len() as u32;
        self.escapes.extend(self.rec.drain(mark..));
        let empty = self.nodes[root as usize].first_child == NONE;
        self.variants.push(FragmentVariant {
            frag,
            sg,
            ty,
            outer,
            root,
            esc: (start, self.escapes.len() as u32),
            empty,
        });
        let v = self.variants.len() as u32 - 1;
        self.variant_memo
            .insert((frag, sg, ty, outer, prov, scope), v);
        v
    }

    fn walk_field(&mut self, c: SelectionContext, fid: u32) {
        self.stats.visited += 1;
        if self.op.masked(fid) {
            return;
        }
        let s = self.s;
        let name = self.op.fields[fid as usize].name;
        if name == s.typename {
            // an interface object doesn't know the real type: ask a subgraph that does
            if s.is_iobj(c.ty, c.sg) {
                return self.fetch_real(c, fid);
            }
            let sig = self.op.fields[fid as usize].field_signature;
            if !self.same_field.contains_key(&(c.node, sig)) {
                let n = self.append_node(c.node, SelectionKind::Field(fid));
                self.same_field.insert((c.node, sig), n);
            }
            return;
        }
        let Some(fd) = s.field(c.ty, name) else {
            self.record_issue("unknown field", c.ty, name);
            return;
        };
        if s.is_object(c.ty) {
            // @requires needs an entity fetch (even back into this subgraph)
            if (c.defer == NONE || !self.forced(c, fid, fd)) && self.resolves(c, c.ty, fd) {
                if c.outer != c.ty {
                    self.typed_here(c.sg, fid, fd);
                }
                self.local(c, fid, fd);
            } else if c.prov != NONE && self.has_req(fd, c.sg) && self.req_provided(c, fd) {
                self.local_provided(c, fid, fd);
            } else {
                self.escape(c, fid, c.ty, fd);
            }
            return;
        }
        // an entity interface in a `... @defer` fragment: fetched again as the interface
        if c.defer != NONE && self.forced(c, fid, fd) {
            return self.escape(c, fid, c.ty, fd);
        }
        // Abstract position: stay abstract unless the object types disagree.
        let (a, b) = self.possible_in(c.ty, c.sg);
        let mut objs = std::mem::take(&mut self.tmp);
        objs.clear();
        for i in a..b {
            let o = self.possible_pool[i as usize];
            if c.outer == c.ty || self.can_be(c.outer, c.sg, o) {
                objs.push(o);
            }
        }
        let all_local = self.resolves(c, c.ty, fd)
            && objs
                .iter()
                .all(|&o| s.field(o, name).is_some_and(|f| self.resolves(c, o, f)));
        // an interface object on either side: fetch the field as the interface
        // (its objects have no keys there, or no objects here at all)
        if !all_local
            && !self.resolves(c, c.ty, fd)
            && (s.is_iobj(c.ty, c.sg) || s.owners(fd).iter().any(|&g| s.is_iobj(c.ty, g)))
        {
            self.tmp = objs;
            return self.escape(c, fid, c.ty, fd);
        }
        if all_local {
            // the objects that can be here may all return a narrower type than
            // the interface field does: plan the sub-selection on that one
            let narrow = objs.first().and_then(|&o| s.field(o, name)).filter(|&f| {
                let r = s.fields[f as usize].ret;
                r != s.fields[fd as usize].ret
                    && objs.iter().all(|&o| {
                        s.field(o, name)
                            .is_some_and(|g| s.fields[g as usize].ret == r)
                    })
            });
            self.tmp = objs;
            self.local(c, fid, narrow.unwrap_or(fd));
            return;
        }
        self.stats.splits += 1;
        let objs_owned = objs.clone();
        self.tmp = objs;
        for o in objs_owned {
            let Some(fo) = s.field(o, name) else { continue };
            if self.resolves(c, o, fo) {
                self.typed_here(c.sg, fid, fo);
                let on = self.get_or_append_child(c.node, SelectionKind::On(o));
                let mark = self.pending.len();
                self.local(
                    SelectionContext {
                        node: on,
                        ty: o,
                        outer: o,
                        ..c
                    },
                    fid,
                    fo,
                );
                self.finish_pending(mark);
            } else if c.prov != NONE
                && self.has_req(fo, c.sg)
                && self.req_provided(SelectionContext { ty: o, ..c }, fo)
            {
                // what it requires is provided right here
                let on = self.get_or_append_child(c.node, SelectionKind::On(o));
                let mark = self.pending.len();
                self.local_provided(
                    SelectionContext {
                        node: on,
                        ty: o,
                        outer: o,
                        ..c
                    },
                    fid,
                    fo,
                );
                self.finish_pending(mark);
            } else {
                self.escape(c, fid, o, fo);
            }
        }
    }

    /// A field this subgraph resolves. Its sub-selection is a shared piece:
    /// planned once per (written content, subgraph, type), referenced here, and
    /// its escapes replayed for this path.
    fn local(&mut self, c: SelectionContext, fid: u32, fd: u32) {
        let Some(node) = self.field_node(c, fid, fd) else {
            return;
        };
        let (path, ty) = self.child_pos(c, fid, fd);
        let prov = self.child_prov(c, fd);
        let scope = self.child_scope(c, fd);
        let set = self.op.fields[fid as usize].set;
        let (root, range) = self.set_piece(set, c.sg, ty, prov, scope);
        // planned on the subgraph's narrower type, but the response's is abstract: it needs
        // the object types
        let sup = self.s.fields[fd as usize].ret;
        if ty != sup && !self.s.is_object(sup) {
            self.ensure(root, self.s.typename, &KeySel::default());
        }
        if self
            .same_field
            .insert((node, root | 1 << 29), root)
            .is_some()
        {
            return; // same piece at the same node: escapes already planned
        }
        // fetches below go under the field's own @include/@skip too when the same path can be
        // there without them (another `t { u }`): they mustn't run then. Otherwise nothing's
        // there to fetch for anyway
        let c = if !self.cond_twins.is_empty() && self.cond_twins[fid as usize] {
            self.under_dirs(c, self.op.fields[fid as usize].dirs)
        } else {
            c
        };
        if !self.stashed.is_empty() {
            if let Some(sp) = self.stashed.remove(&root) {
                self.spots.extend(sp);
            }
        }
        self.append_node(node, SelectionKind::Shared(root, ty));
        if range.0 == range.1 {
            return;
        }
        let range = self.split_off(c, fid, fd, range);
        if self.keyless > 0 {
            self.lift(c, fid, fd, range);
        }
        if c.fetch == NONE {
            self.stats.recorded += 1;
            // `key`: the field the list is below (see `split_list`)
            self.rec.push(Escape {
                rel: path,
                ty,
                sg: c.sg,
                field: NONE,
                conds: c.conds,
                key: fid,
                outer: ty,
                range,
                req: false,
                hop: false,
                query: false,
                pend: NONE,
                at: NONE,
                root_obj: c.root_obj,
                multi: false,
                on: NONE,
                defer: c.defer,
            });
            return;
        }
        // in a `... @defer` fragment at a position nobody can key: what's below
        // escapes from here is still deferred
        let pc = SelectionContext {
            node,
            ty,
            path,
            outer: ty,
            prov,
            on: NONE,
            ..c
        };
        self.replay_one(pc, range, path, c.conds, (ty, ty), NONE);
    }

    /// Children of `fid` that would be fetched by a key from inside it: when
    /// their subgraph owns `fid` too, fetch `fid` from there as well, next to
    /// this fetch rather than after it (one wave less). Only where that's
    /// next to: a query root field, or the root of an escaped field's unit
    /// (carried to the escape site keyless, see `unlifted`).
    #[cold]
    #[inline(never)]
    fn split_off(
        &mut self,
        c: SelectionContext,
        fid: u32,
        fd: u32,
        range: (u32, u32),
    ) -> (u32, u32) {
        let s = self.s;
        let root = c.fetch != NONE && c.ty == s.query && !self.op.mutation;
        let unit_root = self.unit_root == fid && c.path == 0 && c.fetch == NONE;
        if !root && !unit_root {
            return range;
        }
        let range = if root {
            self.split_deep(c.sg, fid, fd, range)
        } else {
            range
        };
        let op = self.op;
        let req_free = |g: SubgraphId| {
            !(s.fields[fd as usize].flags & F_REQUIRES != 0 && s.requires.contains_key(&(fd, g)))
        };
        // where the child goes instead: a subgraph that owns it and `fid`
        let target = |e: &Escape| -> Option<SubgraphId> {
            // a chain (a deeper child lifted to here) too, at a root field
            let chained = root && e.field != NONE && e.field & TAGS == CHN;
            if e.rel != 0
                || e.field == NONE
                || (e.field & TAGS != 0 && !chained)
                || e.key == NONE
                || e.req
                || e.hop
                || e.query
                || e.defer != NONE
            {
                return None;
            }
            if root && e.ty != s.fields[fd as usize].ret {
                return None; // not to tell the root field's types apart, see `lift`
            }
            let fits = |g: SubgraphId| g != c.sg && s.owns(fd, g) && req_free(g);
            if !e.multi || chained {
                return fits(e.sg).then_some(e.sg);
            }
            let x = s.field(e.ty, op.fields[e.field as usize].name)?;
            s.owners(x).iter().copied().find(|&g| fits(g))
        };
        // at a unit's root the chain is keyed to its subgraph from the unit's
        // own one when the escape site can't (`keyed_after`): no key, no chain
        let keyed = |g: SubgraphId| !unit_root || self.key_for(c.ty, g, c.sg).is_some();
        let list = &self.escapes[range.0 as usize..range.1 as usize];
        if !list.iter().any(|e| target(e).is_some_and(keyed)) {
            return range;
        }
        // at a unit's root, something left below needs the later wave anyway:
        // the split would only add a request
        if unit_root && list.iter().any(|e| !target(e).is_some_and(keyed)) {
            return range;
        }
        let start = self.escapes.len() as u32;
        let at = if s.is_object(c.ty) { c.ty } else { NONE };
        for i in range.0..range.1 {
            let e = self.escapes[i as usize];
            let Some(g) = target(&e).filter(|&g| !root || !self.joins_stay(range, &e, g, fd))
            else {
                self.escapes.push(e);
                continue;
            };
            self.keyless += 1;
            if root {
                // keyless here: `lift` takes it to the root field from its owner
                self.escapes.push(Escape {
                    key: NONE,
                    pend: NONE,
                    multi: false,
                    ..e
                });
                continue;
            }
            let ci = self.chain(fid, i, g);
            self.rec.push(Escape {
                rel: 0,
                ty: c.ty,
                sg: g,
                field: ci | CHN,
                conds: c.conds,
                key: NONE,
                outer: c.ty,
                range: (0, 0),
                req: false,
                hop: false,
                query: false,
                pend: NONE,
                at,
                root_obj: c.root_obj,
                multi: false,
                on: NONE,
                defer: NONE,
            });
        }
        (start, self.escapes.len() as u32)
    }

    /// Deeper down a query root field: an escape keyed from inside the field
    /// whose subgraph owns every field on the way up to the root field too
    /// is fetched with the root field from there instead (chains, one per
    /// level, see `chain_unit`), next to this fetch. The lists on the way
    /// are copied without it (they're shared).
    fn split_deep(&mut self, sg: SubgraphId, fid: u32, fd: u32, range: (u32, u32)) -> (u32, u32) {
        let s = self.s;
        if !self.others_own(sg, fd) {
            return range;
        }
        let mut tops = Vec::new();
        self.deep_pick = self.deep_choose(sg, fid, fd, range);
        self.deep_at = 0;
        let list = self.split_list(
            sg,
            s.fields[fd as usize].ret,
            range,
            &mut vec![(fid, s.query)],
            &mut tops,
        );
        self.deep_pick = None;
        if tops.is_empty() {
            return range;
        }
        let (a, b) = list.unwrap_or(range);
        let start = self.escapes.len() as u32;
        for i in a..b {
            let e = self.escapes[i as usize];
            self.escapes.push(e);
        }
        // keyless here: `lift` takes each to the root field from its owner
        self.keyless += tops.len();
        for (_, k, g) in tops {
            let e = self.escapes[k as usize];
            self.escapes.push(Escape {
                sg: g,
                key: NONE,
                pend: NONE,
                multi: false,
                ..e
            });
        }
        (start, self.escapes.len() as u32)
    }

    /// Which deep escapes move to root requests, when something below the
    /// root field needs an entity fetch anyway: a greedy cover of the
    /// escapes by root requests (free where one is made already) and entity
    /// requests, so ones local in an owner can share an entity request
    /// instead of each opening a root request. None: move what can move.
    #[cold]
    #[inline(never)]
    fn deep_choose(
        &mut self,
        sg: SubgraphId,
        fid: u32,
        fd: u32,
        range: (u32, u32),
    ) -> Option<Vec<Option<SubgraphId>>> {
        let s = self.s;
        self.deep_dry = true;
        self.deep_other = false;
        self.deep_cands.clear();
        self.split_list(
            sg,
            s.fields[fd as usize].ret,
            range,
            &mut vec![(fid, s.query)],
            &mut Vec::new(),
        );
        self.deep_dry = false;
        let cands = std::mem::take(&mut self.deep_cands);
        let stays = self.deep_other || cands.iter().any(|c| c.roots.is_empty());
        if !stays
            || !cands
                .iter()
                .any(|c| !c.roots.is_empty() && !c.entity.is_empty())
        {
            self.deep_cands = cands;
            self.deep_cands.clear();
            return None;
        }
        // resources: (entity?, subgraph); greedy, made root requests first
        let mut pick: Vec<Option<Option<SubgraphId>>> = vec![None; cands.len()];
        let free: Vec<SubgraphId> = cands
            .iter()
            .flat_map(|c| c.roots.iter().copied())
            .filter(|g| self.root_memo.contains_key(g))
            .collect();
        for (i, c) in cands.iter().enumerate() {
            if let Some(&g) = c.roots.iter().find(|g| free.contains(g)) {
                pick[i] = Some(Some(g));
            }
        }
        loop {
            let mut count: FxMap<(bool, SubgraphId), usize> = FxMap::default();
            for (i, c) in cands.iter().enumerate() {
                if pick[i].is_some() {
                    continue;
                }
                for &g in &c.roots {
                    *count.entry((false, g)).or_default() += 1;
                }
                for &g in &c.entity {
                    *count.entry((true, g)).or_default() += 1;
                }
            }
            // most covered; an entity request on a tie (no new root request)
            let Some((&(ent, g), _)) = count
                .iter()
                .max_by_key(|&(&(ent, g), &n)| (n, ent, std::cmp::Reverse(g)))
            else {
                break;
            };
            for (i, c) in cands.iter().enumerate() {
                if pick[i].is_none()
                    && (if ent {
                        c.entity.contains(&g)
                    } else {
                        c.roots.contains(&g)
                    })
                {
                    pick[i] = Some(if ent { None } else { Some(g) });
                }
            }
        }
        self.deep_cands = cands;
        self.deep_cands.clear();
        Some(pick.into_iter().map(Option::flatten).collect())
    }

    /// Right below a root field: escape `e` (several owners) would move to
    /// a new root request from `g`, but a sibling that stays goes to one of
    /// its owners anyway. It joins that fetch instead, a request less.
    fn joins_stay(&self, (a, b): (u32, u32), e: &Escape, g: SubgraphId, rf: u32) -> bool {
        let s = self.s;
        if !e.multi || e.field & TAGS != 0 || self.root_memo.contains_key(&g) {
            return false;
        }
        let Some(f) = s.field(e.ty, self.op.fields[e.field as usize].name) else {
            return false;
        };
        let owners = s.owners(f);
        self.escapes[a as usize..b as usize].iter().any(|x| {
            x.rel == 0
                && x.field != NONE
                && x.field & TAGS == 0
                && x.key != NONE
                && !x.multi
                && !x.req
                && x.ty == e.ty
                && owners.contains(&x.sg)
                && !s.owns(rf, x.sg)
        })
    }

    /// Does a subgraph other than `sg` own root field `fd` (no @requires)?
    fn others_own(&self, sg: SubgraphId, fd: u32) -> bool {
        let s = self.s;
        s.owners(fd).iter().any(|&g| {
            g != sg
                && !(s.fields[fd as usize].flags & F_REQUIRES != 0
                    && s.requires.contains_key(&(fd, g)))
        })
    }

    /// `split_deep` for one list on `ty` planned in `sg`, `up`: the fields
    /// above it (field, type it's on), from the root field down. New range
    /// when something moved; what moved in `tops`: (root field, escape right
    /// below it, subgraph).
    fn split_list(
        &mut self,
        sg: SubgraphId,
        ty: TypeId,
        (a, b): (u32, u32),
        up: &mut Vec<(u32, TypeId)>,
        tops: &mut Vec<(u32, u32, SubgraphId)>,
    ) -> Option<(u32, u32)> {
        let s = self.s;
        let mut out: Vec<Escape> = Vec::with_capacity((b - a) as usize);
        let mut changed = false;
        for i in a..b {
            let e = self.escapes[i as usize];
            // a list below a written field of this type, not narrowed
            // a fragment spread right here: its escapes are at this level too
            if e.field == NONE
                && e.key == NONE
                && e.rel == 0
                && e.conds == NONE
                && e.on == NONE
                && e.ty == ty
                && !up.is_empty()
            {
                if let Some(r) = self.split_list(sg, ty, e.range, up, tops) {
                    changed = true;
                    out.push(Escape { range: r, ..e });
                    continue;
                }
                out.push(e);
                continue;
            }
            if e.field == NONE {
                let f = e.key;
                let below = f != NONE
                    && e.conds == NONE
                    && e.on == NONE
                    && s.field(ty, self.op.fields[f as usize].name)
                        .is_some_and(|x| s.fields[x as usize].ret == e.ty);
                if below {
                    up.push((f, ty));
                    let r = self.split_list(sg, e.ty, e.range, up, tops);
                    up.pop();
                    if let Some(r) = r {
                        changed = true;
                        out.push(Escape { range: r, ..e });
                        continue;
                    }
                }
                out.push(e);
                continue;
            }
            if up.is_empty()
                || e.rel != 0
                || e.field & TAGS != 0
                || e.key == NONE
                || e.req
                || e.hop
                || e.query
                || e.defer != NONE
                || e.ty != ty
            {
                // an entity fetch below the root fetch all the same
                if e.key != NONE && !e.query && e.defer == NONE {
                    self.deep_other = true;
                }
                out.push(e);
                continue;
            }
            let Some(lf) = s.field(ty, self.op.fields[e.field as usize].name) else {
                out.push(e);
                continue;
            };
            let free = |g: SubgraphId, f: u32| {
                s.owns(f, g)
                    && !(s.fields[f as usize].flags & F_REQUIRES != 0
                        && s.requires.contains_key(&(f, g)))
            };
            let path_owned = |g: SubgraphId| {
                g != sg
                    && up.iter().all(|&(f, t)| {
                        s.field(t, self.op.fields[f as usize].name)
                            .is_some_and(|x| free(g, x))
                    })
            };
            // an owner with a root request already (or one moved to here) first
            let used =
                |g: SubgraphId| self.root_memo.contains_key(&g) || tops.iter().any(|t| t.2 == g);
            if self.deep_dry {
                let roots: Vec<SubgraphId> = if e.multi {
                    s.owners(lf)
                        .iter()
                        .copied()
                        .filter(|&g| path_owned(g))
                        .collect()
                } else {
                    Some(e.sg).filter(|&g| path_owned(g)).into_iter().collect()
                };
                let owners: Vec<SubgraphId> = if e.multi {
                    s.owners(lf).to_vec()
                } else {
                    vec![e.sg]
                };
                let fid = e.field;
                let entity: Vec<SubgraphId> = owners
                    .into_iter()
                    .filter(|&h| {
                        h != sg
                            && (self.op.fields[fid as usize].set == NONE || {
                                let (r, n) = self.quiet_unit(fid, h, e.ty);
                                n == 0 && r.0 == r.1
                            })
                    })
                    .collect();
                self.deep_cands.push(DeepCand { roots, entity });
                out.push(e);
                continue;
            }
            let g = if let Some(pick) = &self.deep_pick {
                self.deep_at += 1;
                pick[self.deep_at - 1]
            } else if e.multi {
                s.owners(lf)
                    .iter()
                    .copied()
                    .filter(|&g| path_owned(g))
                    .max_by_key(|&g| (used(g), std::cmp::Reverse(g)))
            } else {
                Some(e.sg).filter(|&g| path_owned(g))
            };
            let Some(g) = g.filter(|&g| {
                up.len() > 1
                    || !s
                        .field(s.query, self.op.fields[up[0].0 as usize].name)
                        .is_some_and(|rf| self.joins_stay((a, b), &e, g, rf))
            }) else {
                out.push(e);
                continue;
            };
            // chains from the deepest level up: each is its field with only
            // the one below it
            let mut k = i;
            for &(f, t) in up[1..].iter().rev() {
                let ci = self.chain(f, k, g);
                self.escapes.push(Escape {
                    rel: 0,
                    ty: t,
                    sg: g,
                    field: ci | CHN,
                    conds: NONE,
                    key: NONE,
                    outer: t,
                    range: (0, 0),
                    req: false,
                    hop: false,
                    query: false,
                    pend: NONE,
                    at: if s.is_object(t) { t } else { NONE },
                    root_obj: NONE,
                    multi: false,
                    on: NONE,
                    defer: NONE,
                });
                k = self.escapes.len() as u32 - 1;
            }
            tops.push((up[0].0, k, g));
            changed = true;
        }
        if !changed {
            return None;
        }
        let start = self.escapes.len() as u32;
        self.escapes.extend(out);
        Some((start, self.escapes.len() as u32))
    }

    /// A field the subgraph types differently (say nullable) selected under a
    /// type condition: next to the same response key on a sibling type the
    /// subgraph may reject the operation unless one of them is aliased.
    /// So it's aliased (`typed_alias`), and the response renamed back. Same for a field
    /// typed unlike its sibling type's one in the supergraph already (`JSON` vs `String`),
    /// when another written field has its response key.
    fn typed_here(&mut self, sg: SubgraphId, fid: u32, fd: u32) {
        self.alias_next = self.s.sg_typed.contains_key(&(fd, sg))
            || self.s.field_apart(fd) && self.key_shared(fid);
    }

    /// Does another written field of `fid`'s selection set (through fragments) have its
    /// response key?
    #[cold]
    fn key_shared(&mut self, fid: u32) -> bool {
        let op = self.op;
        let links = self.set_links.get_or_insert_with(|| SetLinks::new(op));
        let key = op.fields[fid as usize].key;
        let (mut frags, mut sets) = (Vec::new(), Vec::new());
        links.up(links.field_in[fid as usize], &mut frags, &mut sets);
        sets.iter()
            .any(|&set| key_count(op, set, key, &mut frags) > 1)
    }

    /// Can this subgraph resolve `fd` on `o` here: it owns it (and there's no
    /// @requires to satisfy), or a parent field's @provides says so.
    fn resolves(&self, c: SelectionContext, o: TypeId, fd: u32) -> bool {
        (self.s.owns(fd, c.sg) && !self.has_req(fd, c.sg))
            || self
                .provided(c.prov, o, self.s.fields[fd as usize].name)
                .is_some()
    }

    /// Does a parent field's @provides give every field `fd` requires here?
    /// Then it's resolved right here, its required fields selected next to it.
    #[cold]
    #[inline(never)]
    fn req_provided(&self, c: SelectionContext, fd: u32) -> bool {
        let r = &self.s.requires[&(fd, c.sg)];
        r.on.is_empty()
            && !r.args
            && !r.fields.is_empty()
            && r.fields.iter().all(|(n, sub)| {
                self.provided(c.prov, c.ty, *n)
                    .is_some_and(|k| covers(k, sub) || self.prov_covers(k, sub, c.ty, *n, c.sg))
            })
    }

    /// `covers`, and below a provided field what `sg` resolves itself on
    /// the type it returns counts too.
    fn prov_covers(&self, have: &KeySel, want: &KeySel, o: TypeId, n: u32, sg: SubgraphId) -> bool {
        let s = self.s;
        let Some(f) = s.field(o, n) else { return false };
        let t = s.fields[f as usize].ret;
        want.on.is_empty()
            && want
                .fields
                .iter()
                .all(|(m, w)| match have.fields.iter().find(|(x, _)| x == m) {
                    Some((_, h)) => self.prov_covers(h, w, t, *m, sg),
                    None => {
                        s.field(t, *m)
                            .is_some_and(|mf| s.owns(mf, sg) && !self.has_req(mf, sg))
                            && (w.fields.is_empty() && w.on.is_empty()
                                || self.key_selectable(
                                    s.fields[s.field(t, *m).unwrap() as usize].ret,
                                    w,
                                    sg,
                                ))
                    }
                })
    }

    #[cold]
    #[inline(never)]
    fn local_provided(&mut self, c: SelectionContext, fid: u32, fd: u32) {
        self.ensure_sub(c.node, &self.s.requires[&(fd, c.sg)]);
        self.local(c, fid, fd);
    }

    /// The provided sub-selection for field `name` on `o`, if it's provided.
    fn provided(&self, prov: u32, o: TypeId, name: u32) -> Option<&'s KeySel> {
        if prov == NONE {
            return None;
        }
        let k = self.provs[prov as usize];
        let tname = self.s.ty(o).name;
        let under =
            k.on.iter()
                .filter(|(t, _)| *t == tname)
                .flat_map(|(_, sub)| &sub.fields);
        k.fields
            .iter()
            .chain(under)
            .find(|(n, _)| *n == name)
            .map(|(_, sub)| sub)
    }

    /// Under field `fd` resolved here: which other subgraphs could fetch the same object (they
    /// own `fd` and get to its parent too: a key, the query type, or the same way down), and
    /// for a union they all return the members they all have. `@shareable` is the same data
    /// whoever answers, so a member one of them can't return isn't there.
    #[inline]
    fn child_scope(&mut self, c: SelectionContext, fd: u32) -> u32 {
        if self.s.partial_unions.is_empty() {
            return NONE;
        }
        self.scope_of(c, fd)
    }

    #[cold]
    #[inline(never)]
    fn scope_of(&mut self, c: SelectionContext, fd: u32) -> u32 {
        let s = self.s;
        let from_parent =
            |h: SubgraphId| c.scope != NONE && self.scopes[c.scope as usize].0.contains(&h);
        let keyed = !s.ty(c.ty).keys.is_empty();
        let others: Vec<SubgraphId> = s
            .owners(fd)
            .iter()
            .copied()
            .filter(|&h| {
                h != c.sg
                    && (c.ty == s.query
                        || from_parent(h)
                        || keyed && self.key_for(c.ty, h, c.sg).is_some())
            })
            .collect();
        if others.is_empty() {
            return NONE;
        }
        let ret = s.fields[fd as usize].ret;
        let members = if s.partial_unions.binary_search(&ret).is_ok() {
            let (a, b) = self.possible_in(ret, c.sg);
            let possible = &s.ty(ret).possible;
            Some(
                self.possible_pool[a as usize..b as usize]
                    .iter()
                    .copied()
                    .filter(|&o| {
                        others
                            .iter()
                            .all(|&h| possible.binary_search(&(o, h)).is_ok())
                    })
                    .collect(),
            )
        } else {
            None
        };
        let scope = (others, members);
        if let Some(i) = self.scopes.iter().position(|x| *x == scope) {
            return i as u32;
        }
        self.scopes.push(scope);
        self.scopes.len() as u32 - 1
    }

    /// The object types a union position can be after `child_scope`: false for one the other
    /// subgraphs that could answer don't have.
    fn in_scope(&self, c: SelectionContext, o: TypeId) -> bool {
        if c.scope == NONE || c.path != 0 {
            return true;
        }
        match &self.scopes[c.scope as usize].1 {
            Some(members) => members.contains(&o),
            None => true,
        }
    }

    /// What's provided under field `fd` resolved here: its own @provides,
    /// else what the parent's @provides lists below it.
    fn child_prov(&mut self, c: SelectionContext, fd: u32) -> u32 {
        let s = self.s;
        let own = s.provides.get(&(fd, c.sg));
        let k = own
            .or_else(|| self.provided(c.prov, c.ty, s.fields[fd as usize].name))
            .filter(|k| !k.fields.is_empty() || !k.on.is_empty());
        let Some(k) = k else { return NONE };
        let addr = k as *const KeySel as usize;
        if let Some(&id) = self.prov_ids.get(&addr) {
            return id;
        }
        self.provs.push(k);
        let id = self.provs.len() as u32 - 1;
        self.prov_ids.insert(addr, id);
        id
    }

    fn set_piece(
        &mut self,
        set: u32,
        sg: SubgraphId,
        ty: TypeId,
        prov: u32,
        scope: u32,
    ) -> (u32, (u32, u32)) {
        let on = NONE;
        let ctx = !self.ctx_sets.is_empty() && self.ctx_sets[set as usize];
        // the same written content can be a context position in one place and not another
        let key = (
            self.op.set_sig[set as usize] | (ctx as u32) << 31,
            sg,
            ty,
            prov,
            scope,
        );
        if let Some(&p) = self.piece_memo.get(&key) {
            self.stats.pieces_reused += 1;
            return p;
        }
        self.stats.pieces += 1;
        let root = self.append_node(NONE, SelectionKind::Root);
        let mark = self.rec.len();
        let c = SelectionContext {
            sg,
            fetch: NONE,
            node: root,
            ty,
            path: 0,
            conds: NONE,
            outer: ty,
            root_obj: NONE,
            prov,
            on,
            defer: NONE,
            scope,
        };
        self.walk_set(c, set);
        if ctx {
            self.ctx_select(root, ty, sg);
        }
        // whoever reads the response needs the object type at an abstract position
        if self.nodes[root as usize].first_child == NONE || !self.s.is_object(ty) {
            self.ensure(root, self.s.typename, &KeySel::default());
        }
        let start = self.escapes.len() as u32;
        self.escapes.extend(self.rec.drain(mark..));
        let p = (root, (start, self.escapes.len() as u32));
        self.piece_memo.insert(key, p);
        p
    }

    /// The (deduplicated) node for a written field; None when it has no sub-selection.
    fn field_node(&mut self, c: SelectionContext, fid: u32, fd: u32) -> Option<u32> {
        let _ = fd;
        // The same written field can reach one selection several times (many
        // fragments on one object, or escapes replayed into one entity fetch).
        // Select it once and merge the sub-selections.
        let alias = std::mem::take(&mut self.alias_next);
        let f = &self.op.fields[fid as usize];
        let node = match self.same_field.get(&(c.node, f.field_signature)) {
            Some(&n) => n,
            None => {
                let kind = if alias {
                    self.renamed(fid, c.ty)
                } else {
                    SelectionKind::Field(fid)
                };
                let n = self.append_node(c.node, kind);
                self.same_field.insert((c.node, f.field_signature), n);
                n
            }
        };
        (f.set != NONE).then_some(node)
    }

    fn renamed(&mut self, fid: u32, ty: TypeId) -> SelectionKind {
        let key = self.op.keys.name(self.op.fields[fid as usize].key);
        let pair = (typed_alias(key, self.s.type_name(ty)), key.to_string());
        if !self.renames.contains(&pair) {
            self.renames.push(pair);
        }
        SelectionKind::Typed(fid, ty)
    }

    fn child_pos(&mut self, c: SelectionContext, fid: u32, fd: u32) -> (u32, TypeId) {
        let fdef = &self.s.fields[fd as usize];
        let path = self.paths.child(
            c.path,
            self.op.fields[fid as usize].key,
            fdef.flags >> LIST_SHIFT,
            c.on,
        );
        // a subgraph that returns its own type (`[Book]` where the supergraph has `[Media]`):
        // what's under the field is planned on that one there
        let narrowed = if self.s.sg_ret.is_empty() {
            None
        } else {
            self.s.sg_ret.get(&(fd, c.sg))
        };
        let ret = narrowed.copied().unwrap_or(fdef.ret);
        (path, ret)
    }

    /// Field `fd` on object type `o` lives in another subgraph.
    fn escape(&mut self, c: SelectionContext, fid: u32, o: TypeId, fd: u32) {
        let s = self.s;
        let name = s.fields[fd as usize].name;
        // resolved only by an interface object: fetched as that interface
        let (et, fd) = if s.owners(fd).is_empty() {
            self.via_iobj(o, name).unwrap_or((o, fd))
        } else {
            (o, fd)
        };
        // through an interface object: only its subgraphs, a subgraph with
        // the real interface would split it back onto `o` and come back here
        let iobj_owners: Vec<SubgraphId>;
        let owners = if et == o {
            s.owners(fd)
        } else {
            iobj_owners = s
                .owners(fd)
                .iter()
                .copied()
                .filter(|&g| s.is_iobj(et, g))
                .collect();
            &iobj_owners[..]
        };
        if owners.is_empty() {
            self.record_issue("no owner", o, name);
            return;
        }
        // owned here but has @requires: back into this subgraph through _entities
        // (or another owner when this subgraph can't key itself)
        let back = if owners.contains(&c.sg) {
            self.key_here(c, et, c.sg).map(|k| (c.sg, k))
        } else {
            None
        };
        // a leaf another owner has with nothing required: one call instead of two
        let back = match back {
            Some((g, _)) if self.op.fields[fid as usize].set == NONE && self.has_req(fd, g) => {
                owners
                    .iter()
                    .filter(|&&h| h != g && !self.has_req(fd, h))
                    .find_map(|&h| self.key_here(c, et, h).map(|k| (h, k)))
                    .or(back)
            }
            _ => back,
        };
        let picked = back.or_else(|| {
            owners
                .iter()
                .filter(|&&g| g != c.sg)
                .find_map(|&g| self.key_here(c, et, g).map(|k| (g, k)))
        });
        // no key with fields here: one whose fields other subgraphs can give
        let hop = if picked.is_none() {
            self.hop_key(et, if s.is_object(o) { o } else { et }, owners, c.sg)
        } else {
            None
        };
        if let Some((g, key)) = hop {
            // with @requires there: the required fields come first too
            let req = self.has_req(fd, g);
            if req {
                self.check_required(o, fd, g, c.sg);
            }
            let pend = PendingKeySelection {
                node: c.node,
                node_ty: c.ty,
                o,
                key_type: et,
                key,
                req: if req { fd } else { HOP },
                target: g,
                from: c.sg,
                prov: c.prov,
                hop: true,
                dirs: self.op.fields[fid as usize].dirs,
            };
            let at = if s.is_object(o) { o } else { NONE };
            let mut e = Escape {
                rel: c.path,
                ty: et,
                sg: g,
                field: fid,
                conds: c.conds,
                key,
                outer: et,
                range: (0, 0),
                req,
                hop: true,
                query: false,
                pend: NONE,
                at,
                root_obj: if c.path == 0 { NONE } else { c.root_obj },
                multi: false,
                on: NONE,
                defer: c.defer,
            };
            if c.fetch == NONE {
                self.pends.push(pend);
                e.pend = self.pends.len() as u32 - 1;
            } else {
                self.pending.push(pend);
            }
            return self.escape_at(c, e);
        }
        let Some((g, key)) = picked else {
            // a field of the query type below the root: the owner's own root. Under root
            // fields only (no fetch yet), it goes with the parent field from its owner instead,
            // next to the others and not a wave later
            // (never under a mutation: that would run it again elsewhere)
            let by_parent = c.fetch == NONE
                && !self.op.mutation
                && !self.op.subscription
                && !self.has_req(fd, owners[0]);
            if o == s.query && !by_parent {
                let e = Escape {
                    rel: c.path,
                    ty: o,
                    sg: owners[0],
                    field: fid,
                    conds: c.conds,
                    key: 0,
                    outer: o,
                    range: (0, 0),
                    req: false,
                    hop: false,
                    query: true,
                    pend: NONE,
                    at: o,
                    root_obj: c.root_obj,
                    multi: false,
                    on: NONE,
                    defer: c.defer,
                };
                return self.escape_at(c, e);
            }
            // no key to get there from here: maybe through the parent field
            if c.fetch == NONE && !self.has_req(fd, owners[0]) {
                let at = if s.is_object(o) { o } else { NONE };
                self.keyless += 1;
                self.rec.push(Escape {
                    rel: c.path,
                    ty: et,
                    sg: owners[0],
                    field: fid,
                    conds: c.conds,
                    key: NONE,
                    outer: et,
                    range: (0, 0),
                    req: false,
                    hop: false,
                    query: false,
                    pend: NONE,
                    at,
                    root_obj: c.root_obj,
                    multi: false,
                    on: NONE,
                    defer: NONE,
                });
            } else {
                self.record_issue("no usable key", o, name);
            }
            return;
        };
        let req = self.has_req(fd, g);
        if req {
            self.check_required(o, fd, g, c.sg);
        }
        let req_fd = if req { fd } else { NONE };
        let pend = PendingKeySelection {
            node: c.node,
            node_ty: c.ty,
            o,
            key_type: et,
            key,
            req: req_fd,
            target: g,
            from: c.sg,
            prov: c.prov,
            hop: false,
            dirs: self.op.fields[fid as usize].dirs,
        };
        // in a `... @defer` fragment it's leaving this fetch anyway: no owner is preferred
        let multi = !req
            && owners.len() > 1
            && (c.defer != NONE || !owners.contains(&c.sg))
            && owners.iter().all(|&h| !self.has_req(fd, h));
        let at = if s.is_object(o) { o } else { NONE };
        let mut e = Escape {
            rel: c.path,
            ty: et,
            sg: g,
            field: fid,
            conds: c.conds,
            key,
            outer: et,
            range: (0, 0),
            req,
            hop: false,
            query: false,
            pend: NONE,
            at,
            root_obj: if c.path == 0 { NONE } else { c.root_obj },
            multi,
            on: NONE,
            defer: c.defer,
        };
        if c.fetch == NONE || multi {
            // inside a fragment: keys go in when some spread really needs them
            self.pends.push(pend);
            e.pend = self.pends.len() as u32 - 1;
        } else {
            // here and now: added after the selection is walked, so written key fields win
            self.pending.push(pend);
        }
        self.escape_at(c, e);
    }

    /// A resolvable key of `o` in one of `owners` whose fields `from` has or
    /// can get from a subgraph it can key.
    /// `kt`: the type whose keys are used (an interface object's interface),
    /// `o`: the type their fields are fetched on (the object at the position).
    fn hop_key(
        &self,
        kt: TypeId,
        o: TypeId,
        owners: &[SubgraphId],
        from: SubgraphId,
    ) -> Option<(SubgraphId, u32)> {
        let mut seen = owners.to_vec();
        self.hop_key_in(kt, o, owners, from, NONE, &mut seen)
    }

    #[allow(clippy::too_many_arguments)]
    fn hop_key_in(
        &self,
        kt: TypeId,
        o: TypeId,
        owners: &[SubgraphId],
        from: SubgraphId,
        not: u32,
        seen: &mut Vec<SubgraphId>,
    ) -> Option<(SubgraphId, u32)> {
        let s = self.s;
        owners.iter().find_map(|&g| {
            let keys = &s.ty(kt).keys;
            let i = keys.iter().position(|k| {
                k.sg == g
                    && k.resolvable
                    && k.sel.plain()
                    && k.sel.fields.iter().all(|(n, _)| *n != not)
                    && k.sel.fields.iter().all(|(n, sub)| {
                        let Some(f) = s.field(o, *n) else {
                            return false;
                        };
                        let h = match self.provider_in(o, *n, sub, from, seen) {
                            Ok(None) => from,
                            Ok(Some((h, _))) if !self.has_req(f, h) => h,
                            _ => return false,
                        };
                        sub.fields.is_empty() || self.reachable(s.fields[f as usize].ret, sub, h)
                    })
            })?;
            Some((g, i as u32))
        })
    }

    /// An interface object `o` implements whose field `name` some subgraph
    /// resolves, with that field.
    fn via_iobj(&self, o: TypeId, name: u32) -> Option<(TypeId, u32)> {
        let s = self.s;
        s.iobjs.iter().find_map(|&i| {
            let f = s
                .field(i, name)
                .filter(|_| has_type(&s.ty(i).possible, o))?;
            (!s.owners(f).is_empty()).then_some((i, f))
        })
    }

    /// Something at an interface object position that needs the real object
    /// type (`__typename`, a condition on another type): fetched as an entity
    /// of the interface from a subgraph that knows its objects.
    fn fetch_real(&mut self, c: SelectionContext, unit: u32) {
        let s = self.s;
        let i = c.ty;
        // the one most of the fields next to it go to anyway, so it's no fetch of its own
        let siblings = |g: SubgraphId| {
            if self.cur_set == NONE {
                return 0;
            }
            let op = self.op;
            op.set(self.cur_set)
                .iter()
                .filter(|sel| match **sel {
                    Sel::Field(f) => s
                        .field(i, op.fields[f as usize].name)
                        .is_some_and(|fd| s.owns(fd, g)),
                    _ => false,
                })
                .count()
        };
        // the fragment's own fields first: the one that has them answers it in one go
        let op = self.op;
        let fragment = match unit {
            u if u & INL != 0 => {
                let inl = &op.inlines[(u & !INL) as usize];
                inl.cond
                    .and_then(|t| s.type_by_name(op.text(t)))
                    .map(|t| (t, inl.set))
            }
            u if u & SPR != 0 => {
                let fr = &op.frags[op.spreads[(u & !SPR) as usize].frag as usize];
                s.type_by_name(op.text(fr.cond)).map(|t| (t, fr.set))
            }
            _ => None,
        };
        let own = |g: SubgraphId| {
            let Some((t, set)) = fragment else {
                return 0;
            };
            op.set(set)
                .iter()
                .filter(|sel| match **sel {
                    Sel::Field(f) => s
                        .field(t, op.fields[f as usize].name)
                        .is_some_and(|fd| s.owns(fd, g)),
                    _ => false,
                })
                .count()
        };
        let mut real: Option<(SubgraphId, u32)> = None;
        let mut best = 0;
        for &g in s.ty(i).sgs.iter().filter(|&&g| !s.is_iobj(i, g)) {
            let Some(k) = self.key_for(i, g, c.sg) else {
                continue;
            };
            let n = own(g) * 1024 + siblings(g);
            if real.is_none() || n > best {
                real = Some((g, k));
                best = n;
            }
        }
        let Some((g, key)) = real else {
            self.record_issue(
                "interface object no subgraph can resolve the object type of",
                i,
                NONE,
            );
            return;
        };
        let pend = PendingKeySelection {
            node: c.node,
            node_ty: i,
            o: i,
            key_type: i,
            key,
            req: NONE,
            target: g,
            from: c.sg,
            prov: NONE,
            hop: false,
            dirs: (0, 0),
        };
        let root_obj = if c.path == 0 { NONE } else { c.root_obj };
        let mut e = Escape {
            rel: c.path,
            ty: i,
            sg: g,
            field: unit,
            conds: c.conds,
            key,
            outer: i,
            range: (0, 0),
            req: false,
            hop: false,
            query: false,
            pend: NONE,
            at: NONE,
            root_obj,
            multi: false,
            on: NONE,
            defer: NONE,
        };
        if c.fetch == NONE {
            self.pends.push(pend);
            e.pend = self.pends.len() as u32 - 1;
        } else {
            self.pending.push(pend);
        }
        self.escape_at(c, e);
    }

    /// Widens what object types the unit at `node` is asked for by an escape sitting on
    /// `at` (NONE: an abstract position, all of them). Only narrowed units get an entry: one
    /// placed here before without an entry was asked for on all types.
    #[inline]
    fn note_unit_objs(&mut self, node: u32, unit: u32, at: TypeId) {
        if let Some(objs) = self.unit_objs.get_mut(&(node, unit)) {
            if at == NONE {
                objs.clear();
            } else if !objs.is_empty() && !objs.contains(&at) {
                objs.push(at);
            }
            return;
        }
        if at == NONE {
            return;
        }
        let before = self.same_field.contains_key(&(node, unit | 1 << 30));
        self.unit_objs
            .insert((node, unit), if before { Vec::new() } else { vec![at] });
    }

    /// Records the escape (inside a fragment) or plans it now (in a fetch).
    fn escape_at(&mut self, c: SelectionContext, e: Escape) {
        if c.fetch == NONE {
            self.stats.recorded += 1;
            self.rec.push(e);
            return;
        }
        if e.multi {
            self.multi_q.push((c, e));
            return;
        }
        self.stats.replays += 1;
        let at = if e.req && !self.s.ctx_args.is_empty() {
            self.ctx_here(c, &e)
        } else {
            NONE
        };
        let here = at != NONE;
        // a deferred field the part it's in fetches already, at the same place
        if !here && e.defer != NONE && !e.query && self.fetched_apart(c, &e) {
            return;
        }
        let ef = if here {
            c.fetch
        } else if e.defer != NONE && !e.query {
            self.defer_fetch(c, &e)
        } else if e.query {
            self.query_fetch(e.sg, e.rel, c.fetch)
        } else if e.req {
            self.requires_fetch(c, &e)
        } else if e.hop {
            self.hop_fetch(c, &e)
        } else {
            self.entity_fetch(e.sg, e.rel, c.fetch, false)
        };
        if !self.stats.second_pass {
            self.placed.push((ef, c, e));
        }
        if self.cur_unit != NONE && ef != c.fetch {
            self.from_unit.push((ef, c.fetch, self.cur_unit));
        }
        if !e.req && !e.hop && !e.query {
            self.add_rep(ef, e.ty, e.key, NONE, e.at);
        }
        let root = self.fetches[ef as usize].root;
        let mut node = match () {
            _ if here && self.path_ty_is(e.rel, c, e.ty) => at,
            _ if here => self.get_or_append_child(at, SelectionKind::On(e.ty)),
            _ if e.query => root,
            _ => self.get_or_append_child(root, SelectionKind::On(e.ty)),
        };
        for span in if here {
            Vec::new()
        } else {
            self.cond_list(e.conds)
        } {
            node = self.find_cond(node, span);
        }
        // The escaped field is planned once per (field, subgraph, type) like a
        // fragment; here we only point at it and replay its own escapes.
        let (unit, (a, b)) = self.escape_unit(e.field, e.sg, e.ty);
        if (e.at != NONE || !self.unit_objs.is_empty()) && self.s.is_abstract(e.ty) {
            self.note_unit_objs(node, unit, e.at);
        }
        if here || e.req || e.hop || e.query || e.defer != NONE {
            self.unsplit.insert(ef, ());
        } else {
            let key = if e.field & TAGS == 0 {
                self.op.fields[e.field as usize].key
            } else {
                e.field
            };
            self.unit_at.push((ef, e.rel, key, unit, e.ty, e.conds));
        }
        if !self.stashed.is_empty() {
            if let Some(sp) = self.stashed.remove(&unit) {
                self.spots.extend(sp);
            }
        }
        if self.keyless > 0 {
            self.unlifted(c, &e, a, b, ef, node);
        }
        if self
            .same_field
            .insert((node, unit | 1 << 30), unit)
            .is_some()
        {
            return; // already here, escapes already replayed for this path
        }
        let key = match e.field {
            f if f & CHN != 0 => self.op.fields[self.chains[(f & !CHN) as usize].0 as usize].key,
            f if f & TAGS != 0 => NONE,
            f => self.op.fields[f as usize].key,
        };
        match if key == NONE {
            None
        } else {
            self.unit_keys.get(&(node, key)).copied()
        } {
            Some(other) if other != unit && self.units_clash(other, unit) => {
                let plain = self.paths.plain[self.fetches[ef as usize].path as usize];
                if self.typed_exact.contains_key(&plain) {
                    // same type conditions, still can't merge: would need aliases
                    self.record_issue(
                        "fields that can't merge in one entity selection",
                        e.ty,
                        self.op.fields[e.field as usize].name,
                    );
                }
                self.clashed_exact.insert(plain, ());
                // the path and every prefix
                let mut p = plain;
                while p != 0 && self.clashed.insert(p, ()).is_none() {
                    p = self.paths.nodes[p as usize].0;
                }
            }
            Some(_) => {}
            None if key != NONE => {
                self.unit_keys.insert((node, key), unit);
            }
            None => {}
        }
        self.append_node(node, SelectionKind::Unit(unit, e.ty));
        let ec = SelectionContext {
            sg: e.sg,
            fetch: ef,
            node,
            ty: e.ty,
            path: e.rel,
            conds: NONE,
            outer: e.ty,
            root_obj: NONE,
            prov: NONE,
            on: NONE,
            defer: NONE,
            scope: NONE,
        };
        let prev = std::mem::replace(&mut self.cur_unit, unit);
        // escapes below keep the conditions this one is under
        self.replay_one(ec, (a, b), e.rel, e.conds, (e.ty, e.ty), NONE);
        self.cur_unit = prev;
    }

    /// Escapes right under field `fid` with no key from here: fetched with
    /// the field from a subgraph that can key the parent (`c`), or with the
    /// whole root field from its owner. Else lifted again, one level up.
    #[cold]
    #[inline(never)]
    fn lift(&mut self, c: SelectionContext, fid: u32, fd: u32, range: (u32, u32)) {
        let s = self.s;
        let mut found = Vec::new();
        self.keyless_in(range, &mut found);
        for k in found {
            let child = self.escapes[k as usize];
            let cands: Vec<SubgraphId> = if child.field & CHN != 0 {
                vec![child.sg]
            } else {
                let cf = s
                    .field(child.ty, self.op.fields[child.field as usize].name)
                    .unwrap();
                s.owners(cf).to_vec()
            };
            let owned: Vec<SubgraphId> = cands.iter().copied().filter(|&g| s.owns(fd, g)).collect();
            let root = c.ty == s.query || c.ty == s.mutation || c.ty == s.subscription;
            if root && c.fetch != NONE && !self.op.mutation && !self.op.subscription {
                // the same root field from another subgraph, but only for
                // another field of the object: not to tell its types apart
                let split = child.ty != s.fields[fd as usize].ret;
                match owned.first().filter(|_| !split) {
                    Some(&g) => self.root_chain(c, fid, k, g),
                    None if self.reenter(c, fid, fd, child) => {}
                    None => self.record_issue("no usable key", child.ty, NONE),
                }
                continue;
            }
            // at the root of an escaped field's unit: carried to the escape
            // site, keyed from there next to this fetch (see `unlifted`)
            let unit_root =
                self.unit_root == fid && c.path == 0 && c.fetch == NONE && !owned.is_empty();
            let picked = if unit_root {
                None
            } else {
                owned
                    .iter()
                    .find_map(|&g| self.key_for(c.ty, g, c.sg).map(|key| (g, key)))
            };
            // nobody owns both: a field of the query type goes back to the root right there
            if owned.is_empty() && self.reenter(c, fid, fd, child) {
                continue;
            }
            // nobody owns both: carried up all the same, reported at the top
            let g0 = owned.first().copied().unwrap_or(NOBODY);
            // abstract with no key: each object by its own key
            if picked.is_none()
                && !unit_root
                && !s.is_object(c.ty)
                && c.fetch == NONE
                && self.lift_split(c, fid, k, &cands)
            {
                continue;
            }
            let ci = self.chain(fid, k, picked.map_or(g0, |p| p.0));
            let at = if s.is_object(c.ty) { c.ty } else { NONE };
            let mut e = Escape {
                rel: c.path,
                ty: c.ty,
                sg: g0,
                field: ci | CHN,
                conds: c.conds,
                key: NONE,
                outer: c.ty,
                range: (0, 0),
                req: false,
                hop: false,
                query: false,
                pend: NONE,
                at,
                root_obj: if c.path == 0 { NONE } else { c.root_obj },
                multi: false,
                on: NONE,
                defer: NONE,
            };
            let Some((g, key)) = picked else {
                if c.fetch == NONE {
                    self.keyless += 1;
                    self.rec.push(e);
                } else {
                    self.record_issue("no usable key", child.ty, NONE);
                }
                continue;
            };
            e.sg = g;
            e.key = key;
            let pend = PendingKeySelection {
                node: c.node,
                node_ty: c.ty,
                o: c.ty,
                key_type: c.ty,
                key,
                req: NONE,
                target: g,
                from: c.sg,
                prov: NONE,
                hop: false,
                dirs: (0, 0),
            };
            if c.fetch == NONE {
                self.pends.push(pend);
                e.pend = self.pends.len() as u32 - 1;
            } else {
                self.pending.push(pend);
            }
            self.escape_at(c, e);
        }
    }

    /// A field of the query type that couldn't go with its parent field (`escape`): a root
    /// query of its owner merged in where it is, below field `fid`. False for any other
    /// escape.
    #[cold]
    fn reenter(&mut self, c: SelectionContext, fid: u32, fd: u32, child: Escape) -> bool {
        let q = self.s.query;
        if child.ty != q || child.field & CHN != 0 || child.query || child.rel != 0 {
            return false;
        }
        let (rel, _) = self.child_pos(c, fid, fd);
        let e = Escape {
            rel,
            ty: q,
            sg: child.sg,
            field: child.field,
            conds: child.conds,
            key: 0,
            outer: q,
            range: (0, 0),
            req: false,
            hop: false,
            query: true,
            pend: NONE,
            at: q,
            root_obj: c.root_obj,
            multi: false,
            on: NONE,
            defer: child.defer,
        };
        self.escape_at(c, e);
        true
    }

    /// `lift` at an abstract position: the parent field from an owner of
    /// both, per object that can show up here. False when some object
    /// can't (nothing recorded then).
    fn lift_split(&mut self, c: SelectionContext, fid: u32, k: u32, cands: &[SubgraphId]) -> bool {
        let s = self.s;
        let name = self.op.fields[fid as usize].name;
        let (a, b) = self.possible_in(c.ty, c.sg);
        let mut picks = Vec::new();
        for &o in &self.possible_pool[a as usize..b as usize] {
            let Some(of) = s.field(o, name) else {
                return false;
            };
            let Some((g, key)) = cands
                .iter()
                .filter(|&&g| s.owns(of, g))
                .find_map(|&g| self.key_for(o, g, c.sg).map(|key| (g, key)))
            else {
                return false;
            };
            picks.push((o, g, key));
        }
        if picks.is_empty() {
            return false;
        }
        for (o, g, key) in picks {
            let ci = self.chain(fid, k, g);
            let e = Escape {
                rel: c.path,
                ty: o,
                sg: g,
                field: ci | CHN,
                conds: c.conds,
                key,
                outer: o,
                range: (0, 0),
                req: false,
                hop: false,
                query: false,
                pend: NONE,
                at: o,
                root_obj: if c.path == 0 { NONE } else { c.root_obj },
                multi: false,
                on: NONE,
                defer: NONE,
            };
            let pend = PendingKeySelection {
                node: c.node,
                node_ty: c.ty,
                o,
                key_type: o,
                key,
                req: NONE,
                target: g,
                from: c.sg,
                prov: NONE,
                hop: false,
                dirs: (0, 0),
            };
            self.pends.push(pend);
            self.rec.push(Escape {
                pend: self.pends.len() as u32 - 1,
                ..e
            });
        }
        true
    }

    fn chain(&mut self, fid: u32, k: u32, g: SubgraphId) -> u32 {
        if let Some(&ci) = self.chain_memo.get(&(fid, k, g)) {
            return ci;
        }
        self.chains.push((fid, k));
        let ci = self.chains.len() as u32 - 1;
        self.chain_memo.insert((fid, k, g), ci);
        ci
    }

    /// Keyless escapes right at the root of an escape list.
    fn keyless_in(&self, (a, b): (u32, u32), out: &mut Vec<u32>) {
        for i in a..b {
            let e = &self.escapes[i as usize];
            if e.rel != 0 {
                continue;
            }
            if e.field == NONE {
                self.keyless_in(e.range, out);
            } else if e.key == NONE {
                out.push(i);
            }
        }
    }

    /// Keyless escapes at the root of escaped field `e`'s unit: fetched
    /// with `e`'s field from the position it escaped from (in `c.fetch`).
    #[cold]
    #[inline(never)]
    fn unlifted(&mut self, c: SelectionContext, e: &Escape, a: u32, b: u32, ef: u32, node: u32) {
        let s = self.s;
        let mut found = Vec::new();
        self.keyless_in((a, b), &mut found);
        for k in found {
            let child = self.escapes[k as usize];
            let fid = e.field;
            let pfd = (fid & TAGS == 0 && e.pend != NONE)
                .then(|| s.field(e.ty, self.op.fields[fid as usize].name))
                .flatten();
            let cands: Vec<SubgraphId> = if child.field & CHN != 0 {
                vec![child.sg]
            } else {
                s.owners(
                    s.field(child.ty, self.op.fields[child.field as usize].name)
                        .unwrap(),
                )
                .to_vec()
            };
            let picked = pfd.and_then(|pfd| {
                cands
                    .iter()
                    .filter(|&&g| s.owns(pfd, g))
                    .find_map(|&g| self.key_for(e.ty, g, c.sg).map(|key| (g, key)))
            });
            let Some((g, key)) = picked else {
                self.keyed_after(e, k, child, ef, node);
                continue;
            };
            let p = self.pends[e.pend as usize];
            self.add_keys(PendingKeySelection {
                key_type: e.ty,
                key,
                target: g,
                req: NONE,
                hop: false,
                ..p
            });
            // lifted inside the unit already: that chain is `e`'s field with it
            let ci = if child.field & CHN != 0 {
                child.field & !CHN
            } else {
                self.chain(fid, k, g)
            };
            self.escape_at(
                c,
                Escape {
                    sg: g,
                    field: ci | CHN,
                    key,
                    req: false,
                    hop: false,
                    query: false,
                    pend: NONE,
                    multi: false,
                    ..*e
                },
            );
        }
    }

    /// A chain at the root of `e`'s unit the escape site can't key: keyed
    /// from `e`'s own fetch instead, one wave later.
    #[cold]
    #[inline(never)]
    fn keyed_after(&mut self, e: &Escape, k: u32, child: Escape, ef: u32, node: u32) {
        let s = self.s;
        let fid = e.field;
        let pfd = (fid & TAGS == 0)
            .then(|| s.field(e.ty, self.op.fields[fid as usize].name))
            .flatten();
        let cands: Vec<SubgraphId> = if child.field & CHN != 0 {
            vec![child.sg]
        } else {
            s.owners(
                s.field(child.ty, self.op.fields[child.field as usize].name)
                    .unwrap(),
            )
            .to_vec()
        };
        let picked = pfd.and_then(|pfd| {
            cands
                .iter()
                .filter(|&&g| g != e.sg && s.owns(pfd, g))
                .find_map(|&g| self.key_for(e.ty, g, e.sg).map(|key| (g, key)))
        });
        let Some((g, key)) = picked else {
            self.record_issue("no usable key", child.ty, NONE);
            return;
        };
        let ec = SelectionContext {
            sg: e.sg,
            fetch: ef,
            node,
            ty: e.ty,
            path: e.rel,
            conds: NONE,
            outer: e.ty,
            root_obj: NONE,
            prov: NONE,
            on: NONE,
            defer: NONE,
            scope: NONE,
        };
        self.add_keys(PendingKeySelection {
            node,
            node_ty: e.ty,
            o: e.ty,
            key_type: e.ty,
            key,
            req: NONE,
            target: g,
            from: e.sg,
            prov: NONE,
            hop: false,
            dirs: (0, 0),
        });
        let ci = if child.field & CHN != 0 {
            child.field & !CHN
        } else {
            self.chain(fid, k, g)
        };
        self.escape_at(
            ec,
            Escape {
                sg: g,
                field: ci | CHN,
                key,
                req: false,
                hop: false,
                query: false,
                pend: NONE,
                multi: false,
                conds: NONE,
                ..*e
            },
        );
    }

    /// The parent field `fid` with only the lifted escape under it, planned
    /// in the escape's subgraph at the parent's type.
    #[cold]
    #[inline(never)]
    fn chain_unit(&mut self, c: SelectionContext, ci: u32) {
        let s = self.s;
        let (pfid, k) = self.chains[ci as usize];
        let child = self.escapes[k as usize];
        let Some(pfd) = s.field(c.ty, self.op.fields[pfid as usize].name) else {
            return;
        };
        let fnode = self.append_node(c.node, SelectionKind::Field(pfid));
        let (path, rty) = self.child_pos(c, pfid, pfd);
        let mut n = fnode;
        if child.ty != rty {
            self.ensure(fnode, s.typename, &KeySel::default());
            n = self.append_node(fnode, SelectionKind::On(child.ty));
        }
        for span in self.cond_list(child.conds) {
            n = self.find_cond(n, span);
        }
        let (u, range) = self.unit(child.field, c.sg, child.ty, false);
        self.append_node(n, SelectionKind::Unit(u, child.ty));
        if range.0 != range.1 {
            self.rec.push(Escape {
                rel: path,
                ty: child.ty,
                sg: c.sg,
                field: NONE,
                conds: NONE,
                key: pfid,
                outer: child.ty,
                range,
                req: false,
                hop: false,
                query: false,
                pend: NONE,
                at: NONE,
                root_obj: NONE,
                multi: false,
                on: NONE,
                defer: NONE,
            });
        }
    }

    /// A lifted escape that reached a root field: the root field again, from
    /// a subgraph that owns both.
    #[cold]
    #[inline(never)]
    fn root_chain(&mut self, c: SelectionContext, fid: u32, k: u32, g: SubgraphId) {
        let ci = self.chain(fid, k, g);
        self.root_unit(c, ci, g);
    }

    fn root_unit(&mut self, c: SelectionContext, ci: u32, g: SubgraphId) {
        let f = match self.root_memo.get(&g) {
            Some(&f) => f,
            None => {
                let f = self.new_fetch(g, NONE, 0, false);
                self.root_memo.insert(g, f);
                f
            }
        };
        let (u, range) = self.escape_unit(ci | CHN, g, c.ty);
        let root = self.fetches[f as usize].root;
        if self.same_field.insert((root, u | 1 << 30), u).is_some() {
            return;
        }
        self.append_node(root, SelectionKind::Unit(u, c.ty));
        let rc = SelectionContext {
            sg: g,
            fetch: f,
            node: root,
            ty: c.ty,
            path: 0,
            conds: NONE,
            outer: c.ty,
            root_obj: NONE,
            prov: NONE,
            on: NONE,
            defer: NONE,
            scope: NONE,
        };
        // deeper down, what another owner of the whole path has: from its root
        let mut tops = Vec::new();
        let split = self.split_list(g, c.ty, range, &mut Vec::new(), &mut tops);
        self.replay_one(rc, split.unwrap_or(range), 0, NONE, (c.ty, c.ty), NONE);
        for (rf, k, g2) in tops {
            self.root_chain(c, rf, k, g2);
        }
        if self.keyless == 0 {
            return;
        }
        // split again below: the same root field from yet another owner
        let fid = self.chains[ci as usize].0;
        let mut found = Vec::new();
        self.keyless_in(range, &mut found);
        for k in found {
            let child = self.escapes[k as usize];
            match child.sg != NOBODY
                && child.field & CHN != 0
                && self.chains[(child.field & !CHN) as usize].0 == fid
            {
                true => self.root_unit(c, child.field & !CHN, child.sg),
                false => self.record_issue("no usable key", child.ty, NONE),
            }
        }
    }

    fn units_clash(&mut self, a: u32, b: u32) -> bool {
        let k = (a.min(b), a.max(b));
        if let Some(&r) = self.clash_memo.get(&k) {
            return r;
        }
        let r = self.clashes(a, b);
        self.clash_memo.insert(k, r);
        r
    }

    /// Can't the two planned selections share one selection set: some
    /// response key is used by different fields (name, arguments, directives),
    /// here or below fields both select?
    fn clashes(&self, a: u32, b: u32) -> bool {
        let (mut fa, mut fb) = (Vec::new(), Vec::new());
        self.fields_of(a, &mut fa);
        self.fields_of(b, &mut fb);
        for &(ka, na) in &fa {
            for &(kb, nb) in &fb {
                if ka != kb {
                    continue;
                }
                if !self.same_field(na, nb) || self.clashes(na, nb) {
                    return true;
                }
            }
        }
        false
    }

    /// (response key, node) for the fields selected right under `n`, through
    /// shared pieces, fragments and type conditions.
    fn fields_of(&self, n: u32, out: &mut Vec<(u32, u32)>) {
        for c in self.children(n) {
            match self.nodes[c as usize].kind {
                SelectionKind::Field(fid) => out.push((self.op.fields[fid as usize].key, c)),
                SelectionKind::Typed(..) => {} // its own response key
                SelectionKind::Added(_) | SelectionKind::Req(_) => {}
                SelectionKind::Shared(r, _) | SelectionKind::Unit(r, _) => self.fields_of(r, out),
                SelectionKind::Spread(v, _) => self.fields_of(self.variants[v as usize].root, out),
                _ => self.fields_of(c, out),
            }
        }
    }

    /// Same field and arguments (directives may differ: they still merge).
    fn same_field(&self, a: u32, b: u32) -> bool {
        let (SelectionKind::Field(x), SelectionKind::Field(y)) =
            (self.nodes[a as usize].kind, self.nodes[b as usize].kind)
        else {
            return true;
        };
        let (op, fx, fy) = (
            self.op,
            &self.op.fields[x as usize],
            &self.op.fields[y as usize],
        );
        if fx.field_signature == fy.field_signature {
            return true;
        }
        let bare = |t: &'o str| t.chars().filter(|c| !c.is_whitespace() && *c != ',');
        fx.name == fy.name && bare(op.text(fx.args)).eq(bare(op.text(fy.args)))
    }

    /// Escaped fields with several owners, once everything else under the root
    /// field is planned. Pick the owner already fetched at that position, then
    /// one already fetched in that wave (no new request), then the first.
    #[cold]
    #[inline(never)]
    fn pick_owners(&mut self) {
        if self.multi_q.is_empty() {
            return;
        }
        // fields with selections first: where what's below stays local pins
        // their owner, leaves then follow them there
        let op = self.op;
        self.multi_q
            .sort_by_key(|(_, e)| op.fields[e.field as usize].set == NONE);
        let mut takes: FxMap<(u32, u32, SubgraphId), u32> = FxMap::default();
        let mut i = 0;
        while i < self.multi_q.len() {
            let (c, e) = self.multi_q[i];
            i += 1;
            let fd = self
                .s
                .field(e.ty, self.op.fields[e.field as usize].name)
                .unwrap();
            self.count_takes(i - 1, &mut takes);
            let Some((g, key)) = self.cheapest_owner(c, e.ty, e.rel, fd, e.field, &takes) else {
                self.record_issue("no usable key", e.ty, self.op.fields[e.field as usize].name);
                continue;
            };
            let mut p = self.pends[e.pend as usize];
            p.key = key;
            p.target = g;
            self.add_keys(p);
            self.escape_at(
                c,
                Escape {
                    sg: g,
                    key,
                    multi: false,
                    ..e
                },
            );
        }
        self.multi_q.clear();
    }

    /// How many of the fields still queued at item `i`'s position each
    /// owner could take, leaving out those that join a fetch already there:
    /// the owner that takes the most makes one fetch instead of several.
    fn count_takes(&mut self, i: usize, takes: &mut FxMap<(u32, u32, SubgraphId), u32>) {
        takes.clear();
        let (c, e) = self.multi_q[i];
        let path = self.fetch_path(e.rel);
        for j in i..self.multi_q.len() {
            let (cj, ej) = self.multi_q[j];
            if cj.fetch != c.fetch || ej.rel != e.rel {
                continue;
            }
            let fd = self
                .s
                .field(ej.ty, self.op.fields[ej.field as usize].name)
                .unwrap();
            let owners = self.s.owners(fd);
            if j != i
                && owners
                    .iter()
                    .any(|&g| self.fetch_memo.contains_key(&(g, path, c.fetch)))
            {
                continue;
            }
            for &g in owners {
                *takes.entry((c.fetch, e.rel, g)).or_default() += 1;
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn cheapest_owner(
        &mut self,
        c: SelectionContext,
        o: TypeId,
        path: u32,
        fd: u32,
        fid: u32,
        takes: &FxMap<(u32, u32, SubgraphId), u32>,
    ) -> Option<(SubgraphId, u32)> {
        let rel = path;
        let mut owners: Vec<(SubgraphId, u32)> = self
            .s
            .owners(fd)
            .iter()
            .filter_map(|&g| self.key_here(c, o, g).map(|k| (g, k)))
            .collect();
        // some fields below can't be keyed from one owner: take the owners
        // that leave the fewest of those (looked at only when the first does)
        if owners.len() > 1 && self.unkeyed(fid, owners[0].0, o) > 0 {
            let counts: Vec<usize> = owners
                .iter()
                .map(|&(g, _)| self.unkeyed(fid, g, o))
                .collect();
            let min = counts.iter().copied().min().unwrap_or(0);
            let mut i = 0;
            owners.retain(|_| {
                i += 1;
                counts[i - 1] == min
            });
        }
        // the owners that leave the least below for other fetches (none: it
        // all stays local)
        if owners.len() > 1 && self.op.fields[fid as usize].set != NONE {
            let left: Vec<usize> = owners
                .iter()
                .map(|&(g, _)| {
                    let (r, spots) = self.quiet_unit(fid, g, o);
                    spots * 1000 + self.escape_fetches(r, g)
                })
                .collect();
            let min = left.iter().copied().min().unwrap_or(0);
            let mut i = 0;
            owners.retain(|_| {
                i += 1;
                left[i - 1] == min
            });
        }
        let path = self.fetch_path(path);
        let here = owners
            .iter()
            .find(|(g, _)| self.fetch_memo.contains_key(&(*g, path, c.fetch)));
        let depth = self.depth(c.fetch) + 1;
        let same_wave = || {
            owners.iter().find(|(g, _)| {
                self.fetches
                    .iter()
                    .enumerate()
                    .any(|(f, x)| x.sg == *g && x.is_entity() && self.depth(f as u32) == depth)
            })
        };
        // a request to it later on: moved there to share it (`delay_to_batch`)
        let later = || {
            owners.iter().find(|(g, _)| {
                self.fetches
                    .iter()
                    .enumerate()
                    .any(|(f, x)| x.sg == *g && x.is_entity() && self.depth(f as u32) > depth)
            })
        };
        let most = || {
            owners.iter().max_by_key(|(g, _)| {
                (
                    takes.get(&(c.fetch, rel, *g)).copied().unwrap_or(0),
                    std::cmp::Reverse(*g),
                )
            })
        };
        here.or_else(same_wave)
            .or_else(later)
            .or_else(most)
            .copied()
    }

    /// How badly escaped field `fid` planned in `g` on `o` misses keys: the
    /// fields below it that can't be keyed (spots count a lot more).
    fn unkeyed(&mut self, fid: u32, g: SubgraphId, o: TypeId) -> usize {
        let (r, spots) = self.quiet_unit(fid, g, o);
        self.keyless_cost(r) + spots * 1000
    }

    /// The unit's escapes, planning it if needed. Spots of a unit that may
    /// never be used wait in `stashed` until it is.
    fn quiet_unit(&mut self, fid: u32, g: SubgraphId, o: TypeId) -> ((u32, u32), usize) {
        let before = self.spots.len();
        let (root, r) = self.escape_unit(fid, g, o);
        let n = self.spots.len() - before;
        if n > 0 {
            let new: Vec<PlanningIssue> = self.spots.drain(before..).collect();
            self.stashed.entry(root).or_default().extend(new);
        }
        (r, n)
    }

    /// Wave by parents only (deps come later in compute_waves).
    fn depth(&self, mut f: u32) -> u32 {
        let mut d = 0;
        while self.fetches[f as usize].parent != NONE {
            f = self.fetches[f as usize].parent;
            d += 1;
        }
        d
    }

    /// Moves an entity fetch to a later wave when another request to the same
    /// subgraph runs there, so the two merge. Never past the last wave, never
    /// past anything waiting on it.
    // ponytail: skipped for mutations (keeping root order is simpler that way)
    /// Entity fetches to one subgraph at the same place, in the same wave: one
    /// `_entities` call, not two (mostly a field kept apart for its @requires
    /// and the plain fetch next to it).
    fn join_same_place(&mut self) {
        let mut keys: Vec<(SubgraphId, u32, u32, u32, u32, u32)> = self
            .fetches
            .iter()
            .enumerate()
            .filter(|(_, x)| x.is_entity() && x.ctx.is_empty())
            .map(|(i, x)| (x.sg, x.path, x.parent, x.defer, x.wave, i as u32))
            .collect();
        if keys.len() < 2 {
            return;
        }
        keys.sort_unstable();
        let mut dead: Vec<bool> = Vec::new();
        let mut a = 0;
        for i in 1..keys.len() {
            let (k, f) = (
                (keys[i].0, keys[i].1, keys[i].2, keys[i].3, keys[i].4),
                keys[i].5,
            );
            let ka = (keys[a].0, keys[a].1, keys[a].2, keys[a].3, keys[a].4);
            if k != ka {
                a = i;
                continue;
            }
            let to = keys[a].5;
            if !self.can_join(to, f) {
                continue;
            }
            self.join(to, f);
            if dead.is_empty() {
                dead = vec![false; self.fetches.len()];
            }
            dead[f as usize] = true;
        }
        if !dead.is_empty() {
            self.drop_fetches(&dead);
        }
    }

    /// Representations that can go as one: same key per type, sent for the same
    /// objects, and @requires fields that don't need one field two ways. One that
    /// waits on other fetches may read fields those got only under @skip/@include:
    /// an entity missing one isn't sent at all, so that's only safe without them.
    fn can_join(&self, a: u32, b: u32) -> bool {
        let (x, y) = (&self.fetches[a as usize], &self.fetches[b as usize]);
        let same_deps = x.extra_dependencies.len() == y.extra_dependencies.len()
            && x.extra_dependencies
                .iter()
                .all(|d| y.extra_dependencies.contains(d));
        if !same_deps && self.op_has_dirs() {
            return false;
        }
        y.reps.iter().all(|rb| {
            let Some(ra) = x.reps.iter().find(|r| r.ty == rb.ty) else {
                return true;
            };
            ra.key == rb.key
                && ra.objs == rb.objs
                && !rb.requiring_fields.iter().any(|&q| {
                    ra.requiring_fields.iter().any(|&p| {
                        p != q
                            && sels_clash(
                                &self.s.requires[&(p, x.sg)],
                                &self.s.requires[&(q, x.sg)],
                            )
                    })
                })
        })
    }

    /// Any directive written in the operation (@skip/@include, mostly).
    fn op_has_dirs(&self) -> bool {
        let op = self.op;
        op.fields.iter().any(|f| f.dirs.0 != f.dirs.1)
            || op.inlines.iter().any(|f| f.dirs.0 != f.dirs.1)
            || op.spreads.iter().any(|f| f.dirs.0 != f.dirs.1)
    }

    /// Fetch `b` into `a`: its representations, waits, selection and
    /// everything that pointed at it.
    fn join(&mut self, a: u32, b: u32) {
        for r in std::mem::take(&mut self.fetches[b as usize].reps) {
            let reps = &mut self.fetches[a as usize].reps;
            match reps.iter_mut().find(|x| x.ty == r.ty) {
                Some(x) => {
                    for q in r.requiring_fields {
                        if !x.requiring_fields.contains(&q) {
                            x.requiring_fields.push(q);
                        }
                    }
                }
                None => reps.push(r),
            }
        }
        let deps = std::mem::take(&mut self.fetches[b as usize].extra_dependencies);
        self.add_deps(a, deps);
        self.fetches[a as usize].has_requires |= self.fetches[b as usize].has_requires;
        let (ra, rb) = (self.fetches[a as usize].root, self.fetches[b as usize].root);
        self.graft(ra, rb);
        for x in &mut self.fetches {
            if x.parent == b {
                x.parent = a;
            }
            if let Some(i) = x.extra_dependencies.iter().position(|&d| d == b) {
                if x.extra_dependencies.contains(&a) {
                    x.extra_dependencies.remove(i);
                } else {
                    x.extra_dependencies[i] = a;
                }
            }
        }
    }

    /// The children of `src` into `dst`, the same selection merged.
    fn graft(&mut self, dst: u32, src: u32) {
        let mut c = self.nodes[src as usize].first_child;
        while c != NONE {
            let next = self.nodes[c as usize].next_sibling;
            let kind = self.nodes[c as usize].kind;
            match self
                .children(dst)
                .find(|&d| self.nodes[d as usize].kind == kind)
            {
                Some(d) => self.graft(d, c),
                None => {
                    self.nodes[c as usize].next_sibling = NONE;
                    let last = self.nodes[dst as usize].last_child;
                    if last == NONE {
                        self.nodes[dst as usize].first_child = c;
                    } else {
                        self.nodes[last as usize].next_sibling = c;
                    }
                    self.nodes[dst as usize].last_child = c;
                }
            }
            c = next;
        }
    }

    fn delay_to_batch(&mut self, entity_reuse: bool) {
        // mutation fields run one after another: nothing moves past the next one
        if self.op.mutation && self.fetches.iter().filter(|x| !x.is_entity()).count() > 1 {
            return;
        }
        let n = self.fetches.len();
        // what waits on each fetch: `waiting[start[f]..start[f + 1]]`
        let mut start = vec![0u32; n + 1];
        for x in &self.fetches {
            for &d in x
                .extra_dependencies
                .iter()
                .chain((x.parent != NONE).then_some(&x.parent))
            {
                start[d as usize + 1] += 1;
            }
        }
        for i in 0..n {
            start[i + 1] += start[i];
        }
        let mut waiting = vec![0u32; start[n] as usize];
        let mut fill = start.clone();
        for (i, x) in self.fetches.iter().enumerate() {
            for &d in x
                .extra_dependencies
                .iter()
                .chain((x.parent != NONE).then_some(&x.parent))
            {
                waiting[fill[d as usize] as usize] = i as u32;
                fill[d as usize] += 1;
            }
        }
        let waiting = FetchDependents {
            start,
            list: waiting,
        };
        let copies = entity_reuse.then(|| self.copies());
        // waves with an entity request per subgraph (and deferred block: requests
        // never merge across blocks), as they were before any move
        let mut waves: Vec<(SubgraphId, u32, u32)> = self
            .fetches
            .iter()
            .filter(|x| x.is_entity())
            .map(|x| (x.sg, x.defer, x.wave))
            .collect();
        waves.sort_unstable();
        waves.dedup();
        // latest first: a fetch moved later lets what it waits on move too
        let mut order: Vec<u32> = (0..n as u32)
            .filter(|&f| self.fetches[f as usize].is_entity())
            .collect();
        order.sort_by_key(|&f| (std::cmp::Reverse(self.fetches[f as usize].wave), f));
        for f in order {
            let limit = waiting
                .of(f)
                .iter()
                .map(|&w| self.fetches[w as usize].wave)
                .min()
                .unwrap_or(self.max_wave + 1);
            let x = &self.fetches[f as usize];
            // the last wave after this one, before anything waits on it, with
            // a request to the same subgraph (they all end up in that one)
            let i = waves.partition_point(|&(g, d, w)| (g, d, w) <= (x.sg, x.defer, x.wave));
            let mut to = waves[i..]
                .iter()
                .take_while(|&&(g, d, w)| g == x.sg && d == x.defer && w < limit)
                .last()
                .map(|&(_, _, w)| w);
            if let Some(c) = copies.as_ref().filter(|c| c.0[f as usize].is_some()) {
                to = self.reuse_target(c, f, &waves[i..], limit);
            }
            let Some(w) = to else { continue };
            self.fetches[f as usize].wave = w;
        }
        self.merge_groups(&waiting, copies.as_ref());
    }

    /// With entity reuse on: the last wave `f` can move to, in `waves` (those
    /// after it, see `delay_to_batch`), that has a request to its subgraph it
    /// can join. It stops at one with a fetch it could copy from or give to:
    /// run apart, the later one copies what the earlier one got.
    #[cold]
    #[inline(never)]
    fn reuse_target(
        &self,
        c: &ReuseIndex,
        f: u32,
        waves: &[(SubgraphId, u32, u32)],
        limit: u32,
    ) -> Option<u32> {
        let x = &self.fetches[f as usize];
        let mut to = None;
        for &(g, d, w) in waves {
            if g != x.sg || d != x.defer || w >= limit {
                break;
            }
            let mut there = false;
            for &i in &c.1[&(x.sg, x.defer)] {
                if self.fetches[i as usize].wave != w || i == f {
                    continue;
                }
                if c.conflict(f, i) {
                    return to;
                }
                there = true;
            }
            // (a wave the others moved out of is left alone)
            if there {
                to = Some(w);
            }
        }
        to
    }

    /// With entity reuse on: whether `f` moved to wave `to` (waves by `w`)
    /// would share a request with a fetch it conflicts with (`ReuseIndex::conflict`).
    #[cold]
    #[inline(never)]
    fn clash_at(&self, c: &ReuseIndex, f: u32, to: u32, w: &[u32]) -> bool {
        if c.0[f as usize].is_none() {
            return false;
        }
        let x = &self.fetches[f as usize];
        c.1[&(x.sg, x.defer)]
            .iter()
            .any(|&i| i != f && w[i as usize] == to && c.conflict(f, i))
    }

    /// `ReuseIndex` of every fetch.
    #[cold]
    #[inline(never)]
    fn copies(&self) -> ReuseIndex {
        let typename = self.s.names.get("__typename").map(|t| t | 1 << 31);
        // groups (subgraph, block, type) where one fetch right below a root fetch
        // is ready before another: only their fetches can have a `conflict`
        let mut cand: Vec<(SubgraphId, u32, TypeId, u32, bool, u32)> = Vec::new();
        for (i, x) in self.fetches.iter().enumerate() {
            if !x.is_entity() || x.reps.len() != 1 || !x.reps[0].objs.is_empty() {
                continue;
            }
            if !x.ctx.is_empty() {
                continue;
            }
            let top = !self.fetches[x.parent as usize].is_entity();
            cand.push((x.sg, x.defer, x.reps[0].ty, x.wave, top, i as u32));
        }
        cand.sort_unstable();
        let mut keep = vec![false; self.fetches.len()];
        for run in cand.chunk_by(|a, b| (a.0, a.1, a.2) == (b.0, b.1, b.2)) {
            let last = run[run.len() - 1].3;
            if run.iter().any(|c| c.4 && c.3 < last) {
                for c in run {
                    keep[c.5 as usize] = true;
                }
            }
        }
        let mut all: Vec<Option<ReuseCandidate>> = self
            .fetches
            .iter()
            .enumerate()
            .map(|(i, x)| {
                if !keep[i] {
                    return None;
                }
                let mut ids = Vec::new();
                if !self.leaves(self.nodes[x.root as usize].first_child, &mut ids) {
                    return None;
                }
                ids.retain(|&n| Some(n) != typename);
                ids.sort_unstable();
                ids.dedup();
                let mask = ids
                    .iter()
                    .fold(0u64, |m, &n| m | 1 << (n.wrapping_mul(2654435761) >> 26));
                Some(ReuseCandidate {
                    wave: x.wave,
                    sg: x.sg,
                    defer: x.defer,
                    ty: x.reps[0].ty,
                    mask,
                    ids,
                    first: u32::MAX,
                    top: !self.fetches[x.parent as usize].is_entity(),
                })
            })
            .collect();
        // the first source of each, among fetches of its subgraph and type right
        // below a root fetch; only fetches with a `conflict` keep theirs, the
        // rest move as without reuse
        let mut idx: Vec<usize> = (0..all.len()).filter(|&i| all[i].is_some()).collect();
        let group = |c: &ReuseCandidate| (c.sg, c.defer, c.ty);
        idx.sort_by_key(|&i| group(all[i].as_ref().unwrap()));
        let mut linked = vec![false; all.len()];
        let mut firsts = vec![u32::MAX; all.len()];
        let mut tops = Vec::new();
        for run in idx
            .chunk_by(|&a, &b| group(all[a].as_ref().unwrap()) == group(all[b].as_ref().unwrap()))
        {
            tops.clear();
            tops.extend(
                run.iter()
                    .copied()
                    .filter(|&i| all[i].as_ref().unwrap().top),
            );
            for &g in run {
                let copier = all[g].as_ref().unwrap();
                let covering = |&&s: &&usize| {
                    let src = all[s].as_ref().unwrap();
                    src.wave < copier.wave && ReuseIndex::covers(src, copier)
                };
                let Some(first) = tops
                    .iter()
                    .filter(covering)
                    .map(|&s| all[s].as_ref().unwrap().wave)
                    .min()
                else {
                    continue;
                };
                linked[g] = true;
                for &s in tops.iter().filter(covering) {
                    if all[s].as_ref().unwrap().wave == first {
                        linked[s] = true;
                    }
                }
                firsts[g] = first;
            }
        }
        for (c, first) in all.iter_mut().zip(firsts) {
            if let Some(c) = c {
                c.first = first;
            }
        }
        let mut peers: FxMap<(SubgraphId, u32), Vec<u32>> = FxMap::default();
        for (c, &l) in all.iter_mut().zip(&linked) {
            if !l {
                *c = None;
            } else if let Some(c) = c {
                peers.entry((c.sg, c.defer)).or_default();
            }
        }
        for (i, x) in self.fetches.iter().enumerate() {
            if !x.is_entity() {
                continue;
            }
            if let Some(v) = peers.get_mut(&(x.sg, x.defer)) {
                v.push(i as u32);
            }
        }
        ReuseIndex(all, peers)
    }

    /// The leaf fields from `n` on, through type conditions and selections
    /// planned once: a plain field by its name (top bit set), anything else by
    /// its signature. `false` when there's an object field or a condition.
    fn leaves(&self, mut n: u32, out: &mut Vec<u32>) -> bool {
        while n != NONE {
            let node = &self.nodes[n as usize];
            let ok = match node.kind {
                SelectionKind::On(_) => self.leaves(node.first_child, out),
                SelectionKind::Unit(root, _) | SelectionKind::Shared(root, _) => {
                    self.leaves(self.nodes[root as usize].first_child, out)
                }
                SelectionKind::Spread(v, _) => {
                    let root = self.variants[v as usize].root;
                    self.leaves(self.nodes[root as usize].first_child, out)
                }
                _ if node.first_child != NONE => false,
                SelectionKind::Field(fid) => {
                    let f = &self.op.fields[fid as usize];
                    let plain = f.alias.is_none() && f.args.0 == f.args.1 && f.dirs.0 == f.dirs.1;
                    out.push(if plain {
                        f.name | 1 << 31
                    } else {
                        f.field_signature
                    });
                    true
                }
                SelectionKind::Added(name) => {
                    out.push(name | 1 << 31);
                    true
                }
                _ => false,
            };
            if !ok {
                return false;
            }
            n = node.next_sibling;
        }
        true
    }

    /// What `delay_to_batch` can't do one fetch at a time: move every request
    /// to a subgraph in one wave into a later one to it, pushing what waits on
    /// them later too (only where that adds no request, never past the last
    /// wave).
    #[cold]
    #[inline(never)]
    fn merge_groups(&mut self, waiting: &FetchDependents, copies: Option<&ReuseIndex>) {
        let n = self.fetches.len();
        let mut groups: FxMap<(SubgraphId, u32, u32), u32> = FxMap::default();
        for x in self.fetches.iter().filter(|x| x.is_entity()) {
            *groups.entry((x.sg, x.defer, x.wave)).or_default() += 1;
        }
        let mut sgs: Vec<(SubgraphId, u32)> = groups.keys().map(|&(g, d, _)| (g, d)).collect();
        sgs.sort_unstable();
        sgs.dedup();
        if groups.len() == sgs.len() {
            return; // one request per subgraph already
        }
        let mut waves: Vec<u32> = self.fetches.iter().map(|x| x.wave).collect();
        loop {
            let mut keys: Vec<(SubgraphId, u32, u32)> = groups.keys().copied().collect();
            keys.sort_unstable();
            let mut done = false;
            for i in 0..keys.len() {
                let (g, d, from) = keys[i];
                // the later waves with a request to the same subgraph, latest first
                for j in (i + 1..keys.len()).rev() {
                    let (g2, d2, to) = keys[j];
                    if g2 != g || d2 != d {
                        continue;
                    }
                    let mut w = waves.clone();
                    let mut gr = groups.clone();
                    let members: Vec<u32> = (0..n as u32)
                        .filter(|&f| {
                            let x = &self.fetches[f as usize];
                            x.is_entity() && x.sg == g && x.defer == d && w[f as usize] == from
                        })
                        .collect();
                    if members
                        .iter()
                        .all(|&f| self.push_to(f, to, waiting, &mut w, &mut gr, copies))
                    {
                        waves = w;
                        groups = gr;
                        done = true;
                        break;
                    }
                }
                if done {
                    break;
                }
            }
            if !done {
                break;
            }
        }
        for (f, w) in waves.into_iter().enumerate() {
            self.fetches[f].wave = w;
        }
    }

    /// Fetch `f` to wave `to`, what waits on it pushed later as needed.
    fn push_to(
        &self,
        f: u32,
        to: u32,
        waiting: &FetchDependents,
        w: &mut Vec<u32>,
        groups: &mut FxMap<(SubgraphId, u32, u32), u32>,
        copies: Option<&ReuseIndex>,
    ) -> bool {
        let x = &self.fetches[f as usize];
        if to > self.max_wave {
            return false;
        }
        if copies.is_some_and(|c| self.clash_at(c, f, to, w)) {
            return false;
        }
        let old = (x.sg, x.defer, w[f as usize]);
        if let Some(c) = groups.get_mut(&old) {
            *c -= 1;
            if *c == 0 {
                groups.remove(&old);
            }
        }
        *groups.entry((x.sg, x.defer, to)).or_default() += 1;
        w[f as usize] = to;
        for &d in waiting.of(f) {
            if w[d as usize] > to {
                continue;
            }
            let y = &self.fetches[d as usize];
            let at = w[d as usize];
            let alone = groups.get(&(y.sg, y.defer, at)).copied() == Some(1);
            // the first wave after `to` where it adds no request; else its
            // whole request moves along (still one request)
            let t = (to + 1..=self.max_wave)
                .find(|&t| alone || groups.contains_key(&(y.sg, y.defer, t)));
            let ok = match t {
                Some(t) => self.push_to(d, t, waiting, w, groups, copies),
                None => {
                    let (g, df) = (y.sg, y.defer);
                    let members: Vec<u32> = (0..self.fetches.len() as u32)
                        .filter(|&f| {
                            let x = &self.fetches[f as usize];
                            x.is_entity() && x.sg == g && x.defer == df && w[f as usize] == at
                        })
                        .collect();
                    // a fetch that isn't in a group (a query back at the root) isn't moved
                    // along: it'd run before the one it waits on
                    members.contains(&d)
                        && members.into_iter().all(|m| {
                            w[m as usize] > to
                                || self.push_to(m, to + 1, waiting, w, groups, copies)
                        })
                }
            };
            if !ok {
                return false;
            }
        }
        true
    }

    /// The fetch for a field with @requires: its required fields come from the
    /// parent (added there by finish_pending) or from their owners first; the
    /// fetch waits for those and carries them in the representation.
    fn requires_fetch(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let s = self.s;
        let fd = s
            .field(e.ty, self.op.fields[e.field as usize].name)
            .unwrap();
        let mut seen = vec![(fd, e.sg)];
        if e.pend != NONE && !e.multi {
            let p = self.pends[e.pend as usize];
            self.req_at = if p.node_ty == p.o {
                p.node
            } else {
                self.get_or_append_child(p.node, SelectionKind::On(p.o))
            };
            self.req_prov = p.prov;
        }
        let outer = self.apart_owner;
        if e.pend != NONE && !e.multi {
            self.apart_owner = self.pends[e.pend as usize].node;
        }
        self.req_conds = e.conds;
        self.req_dirs = self.op.fields[e.field as usize].dirs;
        let mut deps = self.providers(c, e.ty, e.rel, fd, e.sg, &mut seen);
        self.req_at = NONE;
        self.req_prov = NONE;
        self.below_parent(c, e, &s.requires[&(fd, e.sg)], &mut deps);
        self.apart_owner = outer;
        self.req_conds = NONE;
        self.req_dirs = (0, 0);
        if e.hop {
            // keyed by a hop key: its fields from their providers too
            let sel = &s.ty(e.ty).keys[e.key as usize].sel;
            let ft = if e.at != NONE { e.at } else { e.ty };
            let more = self.providers_of(c, ft, e.rel, sel, &mut Vec::new());
            deps.extend(more);
            self.below_parent(c, e, sel, &mut deps);
        }
        // all it needs comes from the parent fetch: it can go with the plain
        // fields here, not wait with requires fields that need later fetches
        let plain = !e.hop && deps.iter().all(|&d| d == c.fetch);
        let rf = self.req_fetch(e.sg, e.rel, c.fetch, e.ty, fd, &deps, plain);
        self.add_deps(rf, deps);
        self.add_rep(rf, e.ty, e.key, fd, e.at);
        if !s.ctx_args.is_empty() && s.ctx_args.contains_key(&(fd, e.sg)) {
            self.ctx_link(c, e, fd, rf);
        }
        rf
    }

    /// Marks the selection sets @fromContext readers read from: for each reader, the nearest
    /// position above its object whose type sets the context (what `ctx_anc` picks).
    /// Farther ones that set it too get nothing selected.
    #[cold]
    #[inline(never)]
    fn mark_ctx_sets(&mut self) {
        self.ctx_sets = vec![false; self.op.sets.len()];
        let mut cxs: Vec<u32> = self.ctx_sels.iter().map(|x| x.0).collect();
        cxs.sort_unstable();
        cxs.dedup();
        let ty = self.root_ty();
        let above = vec![NONE; cxs.len()];
        self.mark_ctx_in(self.op.root, self.op.root, ty, ty, &cxs, &above);
    }

    /// `set` is (part of) position `pos` of type `pos_ty`, read as `ty`; `above` has, per
    /// context, the nearest position strictly above `pos` that sets it.
    fn mark_ctx_in(
        &mut self,
        set: u32,
        pos: u32,
        pos_ty: TypeId,
        ty: TypeId,
        cxs: &[u32],
        above: &[u32],
    ) {
        // ponytail: walks the operation as written, fragments expanded at every spread
        let s = self.s;
        let op = self.op;
        // what children of `pos` see above them
        let here: Vec<u32> = cxs
            .iter()
            .zip(above)
            .map(|(&cx, &a)| {
                if self.ctx_objs(pos_ty, cx).is_empty() {
                    a
                } else {
                    pos
                }
            })
            .collect();
        for item in op.set(set) {
            match *item {
                Sel::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    let Some(fd) = s.field(ty, f.name) else {
                        continue;
                    };
                    for ((_, _), args) in s.ctx_args.iter().filter(|((d, _), _)| *d == fd) {
                        for a in args {
                            let Ok(k) = cxs.binary_search(&a.ctx) else {
                                continue;
                            };
                            if above[k] != NONE {
                                self.ctx_sets[above[k] as usize] = true;
                            }
                        }
                    }
                    // what its @requires selects can read a context too
                    if s.fields[fd as usize].flags & F_REQUIRES != 0 {
                        for ((_, _), sel) in s.requires.iter().filter(|((d, _), _)| *d == fd) {
                            self.mark_req_ctx(ty, sel, cxs, above, &here);
                        }
                    }
                    if f.set != NONE {
                        let ret = s.fields[fd as usize].ret;
                        self.mark_ctx_in(f.set, f.set, ret, ret, cxs, &here);
                    }
                }
                Sel::Inline(iid) => {
                    let inl = &op.inlines[iid as usize];
                    let t = inl
                        .cond
                        .and_then(|c| s.type_by_name(op.text(c)))
                        .unwrap_or(ty);
                    self.mark_ctx_in(inl.set, pos, pos_ty, t, cxs, above);
                }
                Sel::Spread(sid) => {
                    let fr = &op.frags[op.spreads[sid as usize].frag as usize];
                    let t = s.type_by_name(op.text(fr.cond)).unwrap_or(ty);
                    self.mark_ctx_in(fr.set, pos, pos_ty, t, cxs, above);
                }
            }
        }
    }

    /// `mark_ctx_in` for a @requires selection `sel` on `ty`: a field in it that reads a context
    /// reads it from the nearest position that sets it, above `ty`'s for a field right on `ty`
    /// (`above`), from `ty`'s own position on for one deeper (`here`)
    #[cold]
    #[inline(never)]
    fn mark_req_ctx(&mut self, ty: TypeId, sel: &KeySel, cxs: &[u32], at: &[u32], below: &[u32]) {
        let s = self.s;
        for (n, sub) in &sel.fields {
            let Some(fd) = s.field(ty, *n) else { continue };
            for ((_, _), args) in s.ctx_args.iter().filter(|((d, _), _)| *d == fd) {
                for a in args {
                    let Ok(k) = cxs.binary_search(&a.ctx) else {
                        continue;
                    };
                    if at[k] != NONE {
                        self.ctx_sets[at[k] as usize] = true;
                    }
                }
            }
            if !sub.fields.is_empty() || !sub.on.is_empty() {
                self.mark_req_ctx(s.fields[fd as usize].ret, sub, cxs, below, below);
            }
        }
        for (tn, sub) in &sel.on {
            if let Some(&t) = s.type_of_name.get(tn) {
                self.mark_req_ctx(t, sub, cxs, at, below);
            }
        }
    }

    /// A type that sets a context the operation reads: its selection goes
    /// right here (what this subgraph has, keys of whoever has the rest).
    #[cold]
    #[inline(never)]
    fn ctx_select(&mut self, root: u32, ty: TypeId, sg: SubgraphId) {
        let s = self.s;
        if s.is_object(ty) || s.ctx_of.contains_key(&ty) {
            return self.ctx_select_at(root, ty, sg);
        }
        // abstract: the objects here that set it, each under its own condition
        let (a, b) = self.possible_in(ty, sg);
        let objs: Vec<TypeId> = self.possible_pool[a as usize..b as usize]
            .iter()
            .copied()
            .filter(|o| s.ctx_of.contains_key(o))
            .collect();
        for o in objs {
            self.ensure(root, s.typename, &KeySel::default());
            let node = self.get_or_append_child(root, SelectionKind::On(o));
            self.ctx_select_at(node, o, sg);
        }
    }

    fn ctx_select_at(&mut self, root: u32, ty: TypeId, sg: SubgraphId) {
        let s = self.s;
        let Some(cs) = s.ctx_of.get(&ty) else { return };
        for i in 0..self.ctx_sels.len() {
            let (cx, sel) = self.ctx_sels[i];
            if !cs.contains(&cx) {
                continue;
            }
            // __typename for representations, if a provider has some of it
            self.ensure(root, s.typename, &KeySel::default());
            self.sel_keys = true;
            self.select_sel(root, ty, sel, sg, 0);
            for (tn, sub) in &sel.on {
                let Some(&t) = s.type_of_name.get(tn) else {
                    continue;
                };
                if t != ty && !s.possible_all(ty).contains(&t) {
                    continue;
                }
                let node = if t == ty {
                    root
                } else {
                    self.get_or_append_child(root, SelectionKind::On(t))
                };
                self.select_sel(node, t, sub, sg, 0);
            }
            self.sel_keys = false;
        }
    }

    /// The entity fetch for a field of a `... @defer` fragment: in the block
    /// for that fragment at this path, apart from the fetches outside it.
    #[cold]
    #[inline(never)]
    fn defer_fetch(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let parent = self.fetches[c.fetch as usize].defer;
        // ponytail: one block per fragment, the same fragment at two paths
        // shares it; key by (fragment, path of the `... @defer`) if that matters
        let b = *self
            .defer_ids
            .entry((e.defer, 0))
            .or_insert(self.defers.len() as u32);
        if b as usize == self.defers.len() {
            self.defers.push(Defer {
                inline: e.defer,
                path: e.rel,
                parent,
            });
        }
        // fetches made for it (providers of required fields too) go to the block
        let prev = std::mem::replace(&mut self.cur_defer, b);
        let f = if e.req {
            self.requires_fetch(c, e)
        } else if e.hop {
            self.hop_fetch(c, e)
        } else {
            self.entity_fetch(e.sg, e.rel, c.fetch, false)
        };
        self.cur_defer = prev;
        f
    }

    /// Does the entity fetch of `c`'s part at `e`'s place have `e`'s field already (written
    /// outside the `... @defer` too)? Then the deferred copy needs no fetch of its own
    #[cold]
    #[inline(never)]
    fn fetched_apart(&mut self, c: SelectionContext, e: &Escape) -> bool {
        if e.req || e.hop || e.multi || e.conds != NONE {
            return false;
        }
        let path = self.fetch_path(e.rel);
        let Some(&f) = self.fetch_memo.get(&(e.sg, path, c.fetch)) else {
            return false;
        };
        if self.fetches[f as usize].defer != self.fetches[c.fetch as usize].defer {
            return false;
        }
        let (unit, _) = self.escape_unit(e.field, e.sg, e.ty);
        let mut n = self.nodes[self.fetches[f as usize].root as usize].first_child;
        while n != NONE {
            let node = &self.nodes[n as usize];
            if matches!(node.kind, SelectionKind::On(t) if t == e.ty) {
                return self.same_field.contains_key(&(n, unit | 1 << 30));
            }
            n = node.next_sibling;
        }
        false
    }

    /// `entity_fetch_v` in the current deferred block, from a fetch outside it.
    #[cold]
    #[inline(never)]
    fn block_fetch(&mut self, sg: SubgraphId, path: u32, parent: u32, req: bool, v: u32) -> u32 {
        let path = self.fetch_path(path);
        let key = (self.cur_defer, sg, path, v << 1 | req as u32);
        if let Some(&f) = self.defer_memo.get(&key) {
            return f;
        }
        let f = self.new_fetch(sg, parent, path, req);
        self.fetches[f as usize].defer = self.cur_defer;
        self.defer_memo.insert(key, f);
        f
    }

    /// A field with only @fromContext arguments, in its own subgraph's entity
    /// fetch whose representations are at or below every ancestor it reads
    /// from: each representation has one value, so it's resolved right here.
    #[cold]
    #[inline(never)]
    fn ctx_here(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let s = self.s;
        let x = &self.fetches[c.fetch as usize];
        if e.sg != c.sg
            || !x.is_entity()
            || e.field & TAGS != 0
            || (e.rel != c.path && !self.above(c.path, e.rel))
        {
            return NONE;
        }
        let Some(fd) = s.field(e.ty, self.op.fields[e.field as usize].name) else {
            return NONE;
        };
        let Some(args) = s.ctx_args.get(&(fd, e.sg)) else {
            return NONE;
        };
        if !s.requires[&(fd, e.sg)].fields.is_empty() {
            return NONE;
        }
        let fp = self.paths.plain[x.path as usize];
        for a in args {
            let (anc, t) = self.ctx_anc(e.rel, a.ctx);
            if anc == NONE {
                return NONE;
            }
            let pa = self.paths.plain[anc as usize];
            if pa != fp && !self.above(pa, fp) {
                return NONE;
            }
            // the ancestor is this fetch's base and its value would come from here
            // the ancestor is this fetch's base: what its parent can't give
            // would be fetched by this very fetch
            let psg = self.fetches[x.parent as usize].sg;
            if pa == fp
                && self
                    .ctx_objs(t, a.ctx)
                    .into_iter()
                    .any(|o| self.ctx_from_self(o, &a.sel, psg, e.sg))
            {
                return NONE;
            }
        }
        let at = self.ctx_node(c, e.rel);
        if at != NONE {
            self.ctx_link(c, e, fd, c.fetch);
        }
        at
    }

    /// Is some top-level field of `sel` on `t` (or its `on` parts) not
    /// resolved by `parent` but by `sg`?
    fn ctx_from_self(&self, t: TypeId, sel: &KeySel, parent: SubgraphId, sg: SubgraphId) -> bool {
        let s = self.s;
        let any = |t: TypeId, sel: &KeySel| {
            sel.fields.iter().any(|&(n, _)| {
                s.field(t, n)
                    .is_some_and(|f| !s.owns(f, parent) && s.owns(f, sg))
            })
        };
        any(t, sel)
            || sel
                .on
                .iter()
                .any(|(tn, sub)| s.type_of_name.get(tn).is_some_and(|&o| any(o, sub)))
    }

    /// The node at `rel` below the replay's base. `c.node` may hold a shared
    /// piece, so the fields on the way are selected again next to it (the
    /// subgraph merges them) and the piece stays as it is.
    fn ctx_node(&mut self, c: SelectionContext, rel: u32) -> u32 {
        if rel == c.path {
            return c.node;
        }
        let segs = self.paths.segments(rel);
        let skip = self.paths.segments(c.path).len();
        let (mut find, mut node) = (c.node, c.node);
        let mut seen = Vec::new();
        for &(k, _, on) in &segs[skip..] {
            if on != NONE {
                node = self.get_or_append_child(node, SelectionKind::On(on));
            }
            seen.clear();
            self.fields_of(find, &mut seen);
            let Some(&(_, n)) = seen.iter().find(|x| x.0 == k) else {
                return NONE;
            };
            node = self.get_or_append_child(node, self.nodes[n as usize].kind);
            find = n;
        }
        node
    }

    /// Is `ty` the type at `rel` (the replay's base type when it's the base)?
    fn path_ty_is(&self, rel: u32, c: SelectionContext, ty: TypeId) -> bool {
        if rel == c.path {
            return c.ty == ty;
        }
        self.path_type(rel) == ty
    }

    /// The types that set context `cx` at a `t` position: `t` itself, or
    /// the objects of abstract `t` that do.
    fn ctx_objs(&self, t: TypeId, cx: u32) -> Vec<TypeId> {
        let s = self.s;
        let sets = |t: &TypeId| s.ctx_of.get(t).is_some_and(|v| v.contains(&cx));
        if sets(&t) {
            return vec![t];
        }
        if s.is_object(t) {
            return Vec::new();
        }
        s.possible_all(t).iter().copied().filter(sets).collect()
    }

    /// Nearest ancestor above `rel` whose type sets context `cx`, and its type.
    fn ctx_anc(&self, rel: u32, cx: u32) -> (u32, TypeId) {
        let mut p = rel;
        while p != 0 {
            p = self.paths.nodes[p as usize].0;
            let t = self.path_type(p);
            if t != NONE && !self.ctx_objs(t, cx).is_empty() {
                return (p, t);
            }
        }
        (NONE, NONE)
    }

    /// The ancestor each @fromContext argument of `fd` reads from: the
    /// nearest one above the entity whose type sets the context. Its value
    /// is selected there (`ctx_select`); what the ancestor's fetch can't
    /// resolve comes from providers first, and this fetch waits for them.
    #[cold]
    #[inline(never)]
    fn ctx_link(&mut self, c: SelectionContext, e: &Escape, fd: u32, rf: u32) {
        self.ctx_link_at(c.fetch, e.rel, e.sg, e.ty, fd, rf);
    }

    /// `ctx_link` for field `fd` on `ty` at `rel` in `sg`, planned from fetch `from`
    fn ctx_link_at(&mut self, from: u32, rel: u32, sg: SubgraphId, ty: TypeId, fd: u32, rf: u32) {
        let s = self.s;
        for (j, a) in s.ctx_args[&(fd, sg)].iter().enumerate() {
            let (anc, t) = self.ctx_anc(rel, a.ctx);
            if anc == NONE {
                self.record_issue(
                    "@fromContext with no ancestor that sets the context",
                    ty,
                    s.fields[fd as usize].name,
                );
                continue;
            }
            if !self.fetches[rf as usize]
                .ctx
                .iter()
                .any(|x| x.0 == fd && x.1 == j as u32)
            {
                self.fetches[rf as usize].ctx.push((fd, j as u32, anc));
            }
            if anc == 0 {
                self.ctx_root(from, t, &a.sel, rf);
                continue;
            }
            // the fetch that selected the ancestor's field
            let pa = self.paths.plain[anc as usize];
            let mut f = from;
            while f != NONE
                && !self.above(self.paths.plain[self.fetches[f as usize].path as usize], pa)
            {
                f = self.fetches[f as usize].parent;
            }
            if f == NONE {
                continue;
            }
            let mut deps = Vec::new();
            for o in self.ctx_objs(t, a.ctx) {
                self.ctx_deps(f, o, anc, &a.sel, &mut deps);
            }
            self.add_deps(rf, deps);
        }
    }

    /// The root type sets the context: its selection comes from root fetches
    /// (the one at the top of `f`'s chain when it can), before `rf`.
    #[cold]
    #[inline(never)]
    fn ctx_root(&mut self, mut f: u32, t: TypeId, sel: &'s KeySel, rf: u32) {
        let s = self.s;
        while self.fetches[f as usize].parent != NONE {
            f = self.fetches[f as usize].parent;
        }
        let mut deps = Vec::new();
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            let Some(fd) = s.field(t, *n) else { continue };
            let top = self.fetches[f as usize].sg;
            let g = if s.owns(fd, top) || self.op.mutation {
                top
            } else {
                s.owners(fd).first().copied().unwrap_or(top)
            };
            let rf0 = match self.root_memo.get(&g) {
                _ if g == top => f,
                Some(&x) => x,
                None => {
                    let x = self.new_fetch(g, NONE, 0, false);
                    self.root_memo.insert(g, x);
                    x
                }
            };
            let root = self.fetches[rf0 as usize].root;
            self.req_field(rf0, g, root, 0, t, *n, &sel.fargs[i], sub, &mut deps);
            deps.push(rf0);
        }
        self.add_deps(rf, deps);
    }

    /// Fetches the context selection `sel` at `anc` (type `t`, selected in
    /// fetch `f`) waits for: providers of what `f` can't resolve there, and
    /// hops below fields it can (like `below_parent`).
    fn ctx_deps(&mut self, f: u32, t: TypeId, anc: u32, sel: &'s KeySel, deps: &mut Vec<u32>) {
        let s = self.s;
        let x = &self.fetches[f as usize];
        let sg = x.sg;
        let at = SelectionContext {
            sg,
            fetch: f,
            node: x.root,
            ty: t,
            path: anc,
            conds: NONE,
            outer: t,
            root_obj: NONE,
            prov: NONE,
            on: NONE,
            defer: NONE,
            scope: NONE,
        };
        deps.extend(self.providers_of(at, t, anc, sel, &mut Vec::new()));
        // the selection itself is already in `f` (`ctx_select`): this node only collects
        let scratch = self.append_node(NONE, SelectionKind::Root);
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            let Some(fd) = s.field(t, *n) else { continue };
            if !s.owns(fd, sg)
                || (sub.fields.is_empty() && sub.on.is_empty())
                || self.key_selectable(s.fields[fd as usize].ret, sub, sg)
            {
                continue;
            }
            if self.provider(t, *n, sub, sg) != Ok(None) {
                continue;
            }
            self.req_field(f, sg, scratch, anc, t, *n, &sel.fargs[i], sub, deps);
        }
        for (tn, sub) in &sel.on {
            let Some(&o) = s.type_of_name.get(tn) else {
                continue;
            };
            self.ctx_deps(f, o, anc, sub, deps);
        }
    }

    /// Is path `a` strictly above path `b` (both plain)?
    fn above(&self, a: u32, mut b: u32) -> bool {
        while b != 0 {
            b = self.paths.nodes[b as usize].0;
            if b == a {
                return true;
            }
        }
        false
    }

    /// Type at a response path, from the operation's fields.
    pub fn path_type(&self, p: u32) -> TypeId {
        if p == 0 {
            return self.root_ty();
        }
        let (parent, key, _, on) = self.paths.nodes[p as usize];
        let pt = if on != NONE {
            on
        } else {
            self.path_type(parent)
        };
        if pt == NONE || key >= EXTRA_KEY {
            return NONE;
        }
        let s = self.s;
        let fd = self
            .op
            .fields
            .iter()
            .filter(|f| f.key == key)
            .find_map(|f| s.field(pt, f.name));
        fd.map_or(NONE, |f| s.fields[f as usize].ret)
    }

    /// Would `fd`'s required fields need another value under the same name
    /// than what `f`'s representation of `ty` already carries?
    fn rep_clash(&self, f: u32, ty: TypeId, fd: u32) -> bool {
        let x = &self.fetches[f as usize];
        let Some(r) = x.reps.iter().find(|r| r.ty == ty) else {
            return false;
        };
        let mine = &self.s.requires[&(fd, x.sg)];
        r.requiring_fields
            .iter()
            .any(|&q| q != fd && sels_clash(&self.s.requires[&(q, x.sg)], mine))
    }

    /// The entity fetch in `g` at `rel` below `parent` for field `fd` of `ty` with
    /// @requires, waiting on `deps`: with the plain fields when the parent has all
    /// it needs (`plain`), else with the other requires fields there.
    #[allow(clippy::too_many_arguments)]
    fn req_fetch(
        &mut self,
        g: SubgraphId,
        rel: u32,
        parent: u32,
        ty: TypeId,
        fd: u32,
        deps: &[u32],
        plain: bool,
    ) -> u32 {
        let mut v: u32 = 0;
        loop {
            let rf = self.entity_fetch_v(
                g,
                rel,
                parent,
                !plain || v > 0,
                if plain { v.saturating_sub(1) } else { v },
            );
            // one representation per object: fields that need the same field with
            // other arguments go apart, and never the fetch of one of its own
            // providers (it'd wait on itself)
            if !self.rep_clash(rf, ty, fd) && !deps.contains(&rf) {
                return rf;
            }
            v += 1;
        }
    }

    fn add_deps(&mut self, f: u32, deps: Vec<u32>) {
        for d in deps {
            if d != f && !self.fetches[f as usize].extra_dependencies.contains(&d) {
                self.fetches[f as usize].extra_dependencies.push(d);
            }
        }
    }

    /// Reports required field sets the planner can't fetch.
    fn check_required(&mut self, o: TypeId, fd: u32, g: SubgraphId, from: SubgraphId) {
        let s = self.s;
        let sel = &s.requires[&(fd, g)];
        for (n, sub) in &sel.fields {
            if self.provider(o, *n, sub, from).is_err() {
                self.record_issue("@requires field nobody can provide", o, *n);
            }
        }
    }

    /// Fetches that provide the fields `fd` in `g` requires and the parent
    /// doesn't have. A provided field can have @requires of its own: then its
    /// fetch is a requires fetch too, waiting for its own providers.
    fn providers(
        &mut self,
        c: SelectionContext,
        ty: TypeId,
        rel: u32,
        fd: u32,
        g: SubgraphId,
        seen: &mut Vec<(u32, SubgraphId)>,
    ) -> Vec<u32> {
        self.providers_of(c, ty, rel, &self.s.requires[&(fd, g)], seen)
    }

    /// Fields of `sel` the parent fetch has, whose own fields it doesn't
    /// all have: those come from hops below the parent's selection.
    fn below_parent(&mut self, c: SelectionContext, e: &Escape, sel: &KeySel, deps: &mut Vec<u32>) {
        let target = (e.pend != NONE).then(|| {
            let p = self.pends[e.pend as usize];
            if p.node_ty == p.o {
                p.node
            } else {
                self.get_or_append_child(p.node, SelectionKind::On(p.o))
            }
        });
        self.below_parent_at(c, e.ty, e.at, e.rel, target, sel, deps);
    }

    /// `below_parent` for fields of `sel` on `ty` (`at`: an object at the
    /// position) selected under `target` in the parent.
    #[allow(clippy::too_many_arguments)]
    fn below_parent_at(
        &mut self,
        c: SelectionContext,
        ty: TypeId,
        at: TypeId,
        rel: u32,
        target: Option<u32>,
        sel: &KeySel,
        deps: &mut Vec<u32>,
    ) {
        let s = self.s;
        // an object at the position (an interface object's entity): only it splits
        let t = if at != NONE && s.is_object(at) {
            at
        } else {
            ty
        };
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            let Some(f) = s.field(ty, *n) else { continue };
            let split = !self.objects_have(t, *n, c.sg);
            if !s.owns(f, c.sg)
                || !split
                    && ((sub.fields.is_empty() && sub.on.is_empty())
                        || self.key_selectable(s.fields[f as usize].ret, sub, c.sg))
            {
                continue;
            }
            if self.provider(ty, *n, sub, c.sg) != Ok(None) {
                continue; // fetched again by a provider, hops from there
            }
            let Some(target) = target else {
                self.record_issue("@requires field nobody can provide", ty, *n);
                continue;
            };
            self.req_field(c.fetch, c.sg, target, rel, ty, *n, &sel.fargs[i], sub, deps);
        }
    }

    /// The fetch for a key whose fields come from other subgraphs first.
    fn hop_fetch(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let sel = &self.s.ty(e.ty).keys[e.key as usize].sel;
        // an interface object's key: its fields come for the object here
        let ft = if e.at != NONE { e.at } else { e.ty };
        let mut deps = self.providers_of(c, ft, e.rel, sel, &mut Vec::new());
        self.below_parent(c, e, sel, &mut deps);
        let rf = self.entity_fetch(e.sg, e.rel, c.fetch, true);
        self.add_deps(rf, deps);
        self.add_rep(rf, e.ty, e.key, NONE, e.at);
        rf
    }

    fn providers_of(
        &mut self,
        c: SelectionContext,
        ty: TypeId,
        rel: u32,
        sel: &'s KeySel,
        seen: &mut Vec<(u32, SubgraphId)>,
    ) -> Vec<u32> {
        let s = self.s;
        let mut deps = Vec::new();
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            // owners being hopped to further up (NONE in `seen`) aren't picked again
            let mut hopping: Vec<SubgraphId> =
                seen.iter().filter(|x| x.0 == NONE).map(|x| x.1).collect();
            let Ok(Some((h, k))) = self.provider_in(ty, *n, sub, c.sg, &mut hopping) else {
                continue;
            };
            if self.req_at != NONE
                && sel.fargs[i].is_empty()
                && (sub.fields.is_empty()
                    && sub.on.is_empty()
                    && self.selected_plain(self.req_at, *n)
                    || self
                        .provided(self.req_prov, ty, *n)
                        .is_some_and(|k| covers(k, sub)))
            {
                continue; // the parent has it (through @provides)
            }
            let (h, k) = self.provider_here(c, ty, *n, sub, rel, (h, k));
            // through an interface object: sent for this object only
            let obj = if s.is_object(ty) { ty } else { NONE };
            let (ty, nfd) = self.prov_ty(ty, *n);
            let chained = self.has_req(nfd, h);
            if chained && seen.contains(&(nfd, h)) {
                self.record_issue("@requires that loops back on itself", ty, *n);
                continue;
            }
            // keyed by a hop key: its fields come from their providers first
            let hop = !self.key_selectable(ty, &s.ty(ty).keys[k as usize].sel, c.sg);
            // its own requirements first: they pick the fetch it goes in
            let mut more = Vec::new();
            if chained {
                self.check_required(ty, nfd, h, c.sg);
                seen.push((nfd, h));
                more = self.providers(c, ty, rel, nfd, h, seen);
                seen.pop();
            }
            let hf = if chained && !hop {
                let plain = more.iter().all(|&d| d == c.fetch);
                self.req_fetch(h, rel, c.fetch, ty, nfd, &more, plain)
            } else {
                self.entity_fetch(h, rel, c.fetch, chained || hop)
            };
            if hop {
                seen.push((NONE, h));
                let ksel = &s.ty(ty).keys[k as usize].sel;
                let mut more = self.providers_of(c, ty, rel, ksel, seen);
                seen.pop();
                // and what's below the parent's key fields, hopped from there
                if self.req_at != NONE {
                    let at = self.req_at;
                    self.below_parent_at(c, ty, NONE, rel, Some(at), ksel, &mut more);
                }
                self.add_deps(hf, more);
            }
            if chained {
                self.add_deps(hf, more);
                self.add_rep(hf, ty, k, nfd, obj);
            } else {
                self.add_rep(hf, ty, k, NONE, obj);
            }
            let on =
                self.get_or_append_child(self.fetches[hf as usize].root, SelectionKind::On(ty));
            let on = self.under_req_conds(on);
            // the provider fetch resolves it (its own requirements come in the representation)
            if !self.req_split(hf, h, on, rel, ty, *n, &sel.fargs[i], sub, &mut deps) {
                self.req_here(hf, h, on, rel, nfd, *n, &sel.fargs[i], sub, &mut deps);
            }
            deps.push(hf);
        }
        for (tn, sub) in &sel.on {
            let Some(&t) = s.type_of_name.get(tn) else {
                continue;
            };
            let on = if t == ty || s.is_object(ty) && s.possible_all(t).contains(&ty) {
                ty
            } else if !s.is_object(ty) && s.possible_all(ty).contains(&t) {
                t
            } else {
                continue;
            };
            let more = self.providers_of(c, on, rel, sub, seen);
            deps.extend(more);
        }
        deps
    }

    /// Required field `n(args) { sub }` on `t` selected under `node` in fetch
    /// `f` (subgraph `sg`, at `path`): what `sg` doesn't own below it comes
    /// from entity fetches at the nested path, added to `extra_dependencies`.
    #[allow(clippy::too_many_arguments)]
    fn req_field(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        n: u32,
        args: &str,
        sub: &KeySel,
        deps: &mut Vec<u32>,
    ) {
        let s = self.s;
        let Some(fd) = s.field(t, n) else { return };
        if self.req_split(f, sg, node, path, t, n, args, sub, deps) {
            return;
        }
        // owned with its own @requires or @fromContext arguments: fetched like it's not here
        if !s.owns(fd, sg) || self.has_req(fd, sg) || self.reads_ctx(fd, sg) {
            if f == NONE && !self.sel_keys {
                return; // selecting only, the hops come later
            }
            // not here: hop to an owner keyed from here (resolved only by an
            // interface object: to that, as the interface, for this object only)
            let obj = if s.is_object(t) { t } else { NONE };
            let (t, fd) = if s.owners(fd).is_empty() {
                self.via_iobj(t, n).unwrap_or((t, fd))
            } else {
                (t, fd)
            };
            let hop = if s.is_object(t) || s.owners(fd).iter().any(|&g| s.is_iobj(t, g)) {
                s.owners(fd)
                    .iter()
                    .find_map(|&g| self.key_for(t, g, sg).map(|k| (g, k)))
            } else {
                None
            };
            if hop.is_none() && s.is_object(t) {
                if let Some((g, k)) = self.find_key_within_one_hop(t, s.owners(fd), sg) {
                    return self.req_hop(f, sg, node, path, t, fd, n, args, sub, deps, g, k);
                }
            }
            let Some((g, k)) = hop else {
                if f != NONE {
                    self.record_issue("@requires field nobody can provide", t, n);
                }
                return;
            };
            self.ensure(node, s.typename, &KeySel::default());
            for (kn, ks) in &s.ty(t).keys[k as usize].sel.fields {
                self.ensure(node, *kn, ks);
            }
            if f == NONE {
                // selecting only, the hops come later; what the owner requires goes in the
                // representation too, so it's selected here with the key
                if self.has_req(fd, g) {
                    self.select_required(node, t, fd, g, sg, 1);
                }
                return;
            }
            let chained = self.has_req(fd, g);
            let ef = self.entity_fetch(g, path, f, chained);
            if chained {
                // its own required fields first, into the representation
                self.check_required(t, fd, g, sg);
                let c = SelectionContext {
                    sg,
                    fetch: f,
                    node,
                    ty: t,
                    path,
                    conds: NONE,
                    outer: t,
                    root_obj: NONE,
                    prov: NONE,
                    on: NONE,
                    defer: NONE,
                    scope: NONE,
                };
                let more = self.providers(c, t, path, fd, g, &mut vec![(fd, g)]);
                self.add_deps(ef, more);
            }
            self.add_rep(ef, t, k, if chained { fd } else { NONE }, obj);
            let on = self.get_or_append_child(self.fetches[ef as usize].root, SelectionKind::On(t));
            let on = self.under_req_conds(on);
            self.req_here(ef, g, on, path, fd, n, args, sub, deps);
            if self.reads_ctx(fd, g) {
                self.ctx_link_at(f, path, g, t, fd, ef);
            }
            deps.push(ef);
            return;
        }
        self.req_here(f, sg, node, path, fd, n, args, sub, deps);
    }

    /// `req_field` through a key `sg` doesn't have (`find_key_within_one_hop`): its fields
    /// come first, from where they're owned.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn req_hop(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        fd: u32,
        n: u32,
        args: &str,
        sub: &KeySel,
        deps: &mut Vec<u32>,
        g: SubgraphId,
        k: u32,
    ) {
        let s = self.s;
        self.ensure(node, s.typename, &KeySel::default());
        let mut kdeps = Vec::new();
        for (kn, ks) in &s.ty(t).keys[k as usize].sel.fields {
            self.req_field(f, sg, node, path, t, *kn, "", ks, &mut kdeps);
        }
        if f == NONE {
            return; // selecting only, the hops come later
        }
        let ef = self.entity_fetch(g, path, f, true);
        self.add_deps(ef, kdeps.clone());
        self.add_rep(ef, t, k, NONE, NONE);
        let on = self.get_or_append_child(self.fetches[ef as usize].root, SelectionKind::On(t));
        let on = self.under_req_conds(on);
        self.req_here(ef, g, on, path, fd, n, args, sub, deps);
        deps.extend(kdeps);
        deps.push(ef);
    }

    /// Required field `n` on abstract `t` that some of its objects in `sg`
    /// don't resolve there (external on the object): selected per object,
    /// the others hop by their own keys (`req_field`). False: not needed.
    #[allow(clippy::too_many_arguments)]
    fn req_split(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        n: u32,
        args: &str,
        sub: &KeySel,
        deps: &mut Vec<u32>,
    ) -> bool {
        let s = self.s;
        if s.is_object(t) {
            return false;
        }
        let (a, b) = self.possible_in(t, sg);
        let all = self.possible_pool[a as usize..b as usize].iter().all(|&o| {
            s.field(o, n)
                .is_some_and(|of| s.owns(of, sg) && !self.has_req(of, sg))
        });
        if all {
            return false;
        }
        let objs: Vec<TypeId> = self.possible_pool[a as usize..b as usize].to_vec();
        self.ensure(node, s.typename, &KeySel::default());
        for o in objs {
            let on = self.get_or_append_child(node, SelectionKind::On(o));
            self.req_field(f, sg, on, path, o, n, args, sub, deps);
        }
        true
    }

    /// Required field `n` selected in `sg` (it resolves it there), and
    /// what's below it.
    #[allow(clippy::too_many_arguments)]
    fn req_here(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        fd: u32,
        n: u32,
        args: &str,
        sub: &KeySel,
        deps: &mut Vec<u32>,
    ) {
        let s = self.s;
        let c = self.field_here(node, n, args);
        if sub.fields.is_empty() && sub.on.is_empty() {
            return;
        }
        let fdef = &s.fields[fd as usize];
        let (ret, list) = (fdef.ret, fdef.flags >> LIST_SHIFT);
        let cp = if f == NONE {
            NONE
        } else {
            let key = self.key_id(n, args);
            self.paths.child(path, key, list, NONE)
        };
        self.req_sel(f, sg, c, cp, ret, sub, deps);
    }

    #[allow(clippy::too_many_arguments)]
    fn req_sel(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        sel: &KeySel,
        deps: &mut Vec<u32>,
    ) {
        for (i, (m, sm)) in sel.fields.iter().enumerate() {
            self.req_field(f, sg, node, path, t, *m, &sel.fargs[i], sm, deps);
        }
        if sel.on.is_empty() {
            return;
        }
        self.ensure(node, self.s.typename, &KeySel::default());
        for (tn, s2) in &sel.on {
            let Some(&u) = self.s.type_of_name.get(tn) else {
                continue;
            };
            let on = self.get_or_append_child(node, SelectionKind::On(u));
            self.req_sel(f, sg, on, path, u, s2, deps);
        }
    }

    /// A planner-added field object types side by side type differently: may need an
    /// alias next to its sibling, which it doesn't get, so the plan isn't run
    #[inline]
    fn typed_apart(&mut self, name: u32, node: u32) {
        if self.s.typed_apart(name) {
            let owner = if self.apart_owner != NONE {
                self.apart_owner
            } else {
                node
            };
            self.apart_at.push(owner);
        }
    }

    /// A planner-added field merging with a same-named one of another type in its selection
    /// set (`n: Int!` under `... on A`, `n: Int` under `... on B`) makes an invalid operation.
    /// Those planner-added fields go under an alias per type instead (`n_<hash>_<tag>`).
    #[cold]
    #[inline(never)]
    fn check_apart(&mut self) {
        let mut owners = std::mem::take(&mut self.apart_at);
        owners.sort_unstable();
        owners.dedup();
        for n in owners.iter_mut() {
            // up through `... on` and conditions, to what holds the selection set
            while matches!(
                self.nodes[*n as usize].kind,
                SelectionKind::On(_)
                    | SelectionKind::Cond(_)
                    | SelectionKind::Not(_)
                    | SelectionKind::NoneOf(_)
                    | SelectionKind::Inline(_)
            ) {
                let Some(up) = self.parent_of(*n) else { break };
                *n = up;
            }
        }
        owners.sort_unstable();
        owners.dedup();
        let mut seen = Vec::new();
        let mut clashed = Vec::new();
        for n in owners {
            seen.clear();
            clashed.clear();
            self.apart_level(n, NONE, &mut seen, &mut clashed);
            for &(name, sig, node) in &seen {
                if node != NONE && clashed.contains(&name) {
                    self.alias_apart(node, name, sig);
                }
            }
        }
    }

    /// Planner-added `name` at `node` gets an alias for its type's signature `sig`.
    fn alias_apart(&mut self, node: u32, name: u32, sig: (TypeId, u16, u8)) {
        if !matches!(self.nodes[node as usize].kind, SelectionKind::Added(_)) {
            return; // aliased already (a piece reached from two places)
        }
        let tag = match self.apart_sigs.iter().position(|&x| x == (name, sig)) {
            Some(i) => i as u32 + 1,
            None => {
                self.apart_sigs.push((name, sig));
                self.apart_sigs.len() as u32
            }
        };
        if !self.apart_tags.contains(&(name, tag)) {
            self.apart_tags.push((name, tag));
        }
        let id = self.req_id(name, "", tag);
        self.nodes[node as usize].kind = SelectionKind::Req(id);
    }

    /// `n`'s parent: made before it, with `n` among its children (which are in id order).
    /// ponytail: a scan back, short since a parent is usually made just before; keep parents
    /// if this shows up
    fn parent_of(&self, n: u32) -> Option<u32> {
        (0..n).rev().find(|&m| {
            let x = &self.nodes[m as usize];
            if x.first_child == NONE || x.first_child > n || x.last_child < n {
                return false;
            }
            let mut c = x.first_child;
            while c != NONE && c < n {
                c = self.nodes[c as usize].next_sibling;
            }
            c == n
        })
    }

    /// The fields at `n`'s level, through `... on`, conditions and pieces: (name, type, the node
    /// when planner-added). Names an added field clashes on go to `clashed`.
    fn apart_level(
        &mut self,
        n: u32,
        ty: TypeId,
        seen: &mut Vec<(u32, (TypeId, u16, u8), u32)>,
        clashed: &mut Vec<u32>,
    ) {
        let (s, op) = (self.s, self.op);
        let mut c = self.nodes[n as usize].first_child;
        while c != NONE {
            let (name, added) = match self.nodes[c as usize].kind {
                SelectionKind::Field(fid) | SelectionKind::Typed(fid, _) => {
                    let f = &op.fields[fid as usize];
                    // an aliased one has its own response key
                    let name = if f.alias.is_none() { f.name } else { NONE };
                    (name, false)
                }
                SelectionKind::Added(name) => (name, true),
                SelectionKind::Req(_) => (NONE, false),
                SelectionKind::On(t) => {
                    self.apart_level(c, t, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Inline(iid) => {
                    let t = op.inlines[iid as usize]
                        .cond
                        .and_then(|cs| s.type_by_name(op.text(cs)))
                        .unwrap_or(ty);
                    self.apart_level(c, t, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Cond(_) | SelectionKind::Not(_) | SelectionKind::NoneOf(_) => {
                    self.apart_level(c, ty, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Spread(v, _) => {
                    let (root, t) = (self.variants[v as usize].root, self.variants[v as usize].ty);
                    self.apart_level(root, t, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Shared(root, t) | SelectionKind::Unit(root, t) => {
                    self.apart_level(root, t, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Root => (NONE, false),
            };
            // only names some sibling types type differently can clash
            if name != NONE && ty != NONE && s.typed_apart(name) {
                if let Some(fd) = s.field(ty, name) {
                    let x = &s.fields[fd as usize];
                    let sig = (x.ret, x.non_null, x.flags & F_LIST);
                    let clash = seen
                        .iter()
                        .any(|&(m, g, a)| m == name && g != sig && (a != NONE || added));
                    if clash && !clashed.contains(&name) {
                        clashed.push(name);
                    }
                    seen.push((name, sig, if added { c } else { NONE }));
                }
            }
            c = self.nodes[c as usize].next_sibling;
        }
    }

    /// The node for planner-added field `n(args)` under `node`.
    fn field_here(&mut self, node: u32, n: u32, args: &str) -> u32 {
        self.typed_apart(n, node);
        if !args.is_empty() || self.is_alias(n) {
            let id = self.req_id(n, args, 0);
            return self.get_or_append_child(node, SelectionKind::Req(id));
        }
        self.get_or_append_child(node, SelectionKind::Added(n))
    }

    /// Response key id for a planner-added field (in paths): the operation's
    /// own key when it has one, else one of ours past it.
    fn key_id(&mut self, n: u32, args: &str) -> u32 {
        let name = self.added_key(n, args);
        if let Some(k) = self.op.keys.get(&name) {
            return k;
        }
        if let Some(&k) = self.extra_ids.get(&name) {
            return k;
        }
        let k = EXTRA_KEY + self.extra_keys.len() as u32;
        self.extra_keys.push(name.clone());
        self.extra_ids.insert(name, k);
        k
    }

    pub fn key_name(&self, k: u32) -> &str {
        if k >= EXTRA_KEY {
            return &self.extra_keys[(k - EXTRA_KEY) as usize];
        }
        self.op.keys.name(k)
    }

    /// Keyed by the field's whole written content, so the same field escaping
    /// from many spread sites is one unit.
    fn escape_unit(&mut self, fid: u32, sg: SubgraphId, ty: TypeId) -> (u32, (u32, u32)) {
        self.unit(fid, sg, ty, true)
    }

    /// `split`: children another owner of the field has can come from there
    /// (`split_off`), only for units placed by `escape_at` (see `unlifted`).
    fn unit(&mut self, fid: u32, sg: SubgraphId, ty: TypeId, split: bool) -> (u32, (u32, u32)) {
        let tagged = fid & (INL | SPR) != 0;
        let full = if fid & TAGS != 0 {
            fid
        } else {
            self.op.fields[fid as usize].subtree_signature
        } | if split { 0 } else { 1 << 31 };
        if let Some(&u) = self.unit_memo.get(&(full, sg, ty)) {
            return u;
        }
        let root = self.append_node(NONE, SelectionKind::Root);
        let mark = self.rec.len();
        let pmark = self.pending.len();
        let c = SelectionContext {
            sg,
            fetch: NONE,
            node: root,
            ty,
            path: 0,
            conds: NONE,
            outer: ty,
            root_obj: NONE,
            prov: NONE,
            on: NONE,
            defer: NONE,
            scope: NONE,
        };
        if fid & CHN != 0 {
            self.chain_unit(c, fid & !CHN);
        } else if fid & INL != 0 {
            self.walk_inline(c, fid & !INL);
        } else if fid & SPR != 0 {
            self.walk_spread(c, fid & !SPR);
        } else {
            // a field with @requires is resolved right here, at the entity root
            let fd = self.s.field(ty, self.op.fields[fid as usize].name);
            let prev = std::mem::replace(&mut self.unit_root, if split { fid } else { NONE });
            match fd {
                Some(fd) if self.has_req(fd, sg) => self.local(c, fid, fd),
                _ => self.walk_field(c, fid),
            }
            self.unit_root = prev;
        }
        // escaped for its type condition: the real type comes along
        if tagged {
            self.ensure(root, self.s.typename, &KeySel::default());
        }
        self.finish_pending(pmark);
        let start = self.escapes.len() as u32;
        self.escapes.extend(self.rec.drain(mark..));
        let u = (root, (start, self.escapes.len() as u32));
        self.unit_memo.insert((full, sg, ty), u);
        u
    }

    #[cold]
    #[inline(never)]
    fn under_dirs(&mut self, c: SelectionContext, dirs: Span) -> SelectionContext {
        let mut conds = c.conds;
        for span in cond_dirs(self.op, dirs) {
            conds = self.push_cond(span, conds);
        }
        SelectionContext { conds, ..c }
    }

    fn find_cond(&mut self, parent: u32, span: Span) -> u32 {
        // (NONE, k): a `SelectionKind::NoneOf(k)` (`defer_if`)
        if span.0 == NONE {
            return self.get_or_append_child(parent, SelectionKind::NoneOf(span.1));
        }
        let text = self.op.text(span);
        let mut c = self.nodes[parent as usize].first_child;
        while c != NONE {
            if let SelectionKind::Cond(sp) = self.nodes[c as usize].kind {
                if self.op.text(sp) == text {
                    return c;
                }
            }
            c = self.nodes[c as usize].next_sibling;
        }
        self.append_node(parent, SelectionKind::Cond(span))
    }

    /// `node`, under the conditions of the field required fields are fetched for
    fn under_req_conds(&mut self, mut node: u32) -> u32 {
        for span in self.cond_list(self.req_conds) {
            node = self.find_cond(node, span);
        }
        if self.req_dirs.0 != self.req_dirs.1 {
            for span in cond_dirs(self.op, self.req_dirs) {
                node = self.find_cond(node, span);
            }
        }
        node
    }

    fn push_cond(&mut self, span: Span, parent: u32) -> u32 {
        self.conds.push((span, parent));
        self.conds.len() as u32 - 1
    }

    fn chain_onto(&mut self, e: u32, base: u32) -> u32 {
        if e == NONE {
            return base;
        }
        let (span, parent) = self.conds[e as usize];
        let p = self.chain_onto(parent, base);
        self.push_cond(span, p)
    }

    /// Outermost first.
    fn cond_list(&self, mut e: u32) -> Vec<Span> {
        let mut v = Vec::new();
        while e != NONE {
            v.push(self.conds[e as usize].0);
            e = self.conds[e as usize].1;
        }
        v.reverse();
        v
    }

    fn possible_in(&mut self, t: TypeId, sg: SubgraphId) -> (u32, u32) {
        if let Some(&r) = self.possible.get(&(t, sg)) {
            return r;
        }
        let mut tmp = std::mem::take(&mut self.tmp);
        self.s.possible_in(t, sg, &mut tmp);
        let a = self.possible_pool.len() as u32;
        self.possible_pool.extend_from_slice(&tmp);
        self.tmp = tmp;
        let r = (a, self.possible_pool.len() as u32);
        self.possible.insert((t, sg), r);
        r
    }

    /// `key_for`, or a key whose fields a parent's @provides gives here.
    fn key_here(&self, c: SelectionContext, o: TypeId, g: SubgraphId) -> Option<u32> {
        if let Some(k) = self.key_for(o, g, c.sg) {
            return Some(k);
        }
        if c.prov == NONE {
            return None;
        }
        let s = self.s;
        let keys = &s.ty(o).keys;
        let i = keys.iter().position(|k| {
            k.sg == g
                && k.resolvable
                && k.sel.fields.iter().all(|(n, sub)| {
                    let owned = s.field(o, *n).is_some_and(|f| {
                        s.owns(f, c.sg)
                            && (sub.fields.is_empty()
                                || self.key_selectable(s.fields[f as usize].ret, sub, c.sg))
                    });
                    owned || self.provided(c.prov, o, *n).is_some_and(|p| covers(p, sub))
                })
        })?;
        Some(i as u32)
    }

    /// A key of `o` in subgraph `g` that subgraph `from` can select.
    fn key_for(&self, o: TypeId, g: SubgraphId, from: SubgraphId) -> Option<u32> {
        let keys = &self.s.ty(o).keys;
        let i = keys
            .iter()
            .position(|k| k.sg == g && k.resolvable && self.key_selectable(o, &k.sel, from))?;
        Some(i as u32)
    }

    fn key_selectable(&self, t: TypeId, sel: &KeySel, from: SubgraphId) -> bool {
        let s = self.s;
        let fields = sel.fields.iter().all(|(n, sub)| {
            let Some(f) = s.field(t, *n) else {
                return false;
            };
            s.owns(f, from)
                && !self.reads_ctx(f, from)
                && ((sub.fields.is_empty() && sub.on.is_empty())
                    || self.key_selectable(s.fields[f as usize].ret, sub, from))
        });
        // `... on T { }` parts: the fields on T
        fields
            && sel.on.iter().all(|(tn, sub)| {
                s.type_of_name
                    .get(tn)
                    .is_some_and(|&u| self.key_selectable(u, sub, from))
            })
    }

    fn finish_pending(&mut self, mark: usize) {
        while self.pending.len() > mark {
            let p = self.pending.pop().unwrap();
            self.add_keys(p);
        }
    }

    fn add_keys(&mut self, p: PendingKeySelection) {
        let outer = std::mem::replace(&mut self.apart_owner, p.node);
        self.add_keys_in(p);
        self.apart_owner = outer;
    }

    fn add_keys_in(&mut self, p: PendingKeySelection) {
        let s = self.s;
        {
            let mut target = if p.node_ty == p.o {
                p.node
            } else {
                self.get_or_append_child(p.node, SelectionKind::On(p.o))
            };
            if p.req != NONE && p.req != HOP {
                // for @requires: only fetched when the field that needs them is
                for sp in cond_dirs(self.op, p.dirs) {
                    target = self.find_cond(target, sp);
                }
            }
            self.ensure(target, s.typename, &KeySel::default());
            if p.hop {
                // what's here, and keys of whoever has the rest
                self.select_sel(
                    target,
                    p.o,
                    &s.ty(p.key_type).keys[p.key as usize].sel,
                    p.from,
                    0,
                );
                if p.req == HOP {
                    return;
                }
            } else {
                for (n, sub) in &s.ty(p.key_type).keys[p.key as usize].sel.fields {
                    self.ensure(target, *n, sub);
                }
            }
            if p.req == NONE {
                return;
            }
            self.req_prov = p.prov;
            self.select_required(target, p.o, p.req, p.target, p.from, 0);
            self.req_prov = NONE;
        }
    }

    /// Required fields: select them here, or the key of whoever provides them
    /// (and, when that one has @requires too, what it needs in turn).
    fn select_required(
        &mut self,
        target: u32,
        o: TypeId,
        fd: u32,
        g: SubgraphId,
        from: SubgraphId,
        depth: u32,
    ) {
        let s = self.s;
        if depth > s.fields.len() as u32 {
            return; // a loop; providers() reports it
        }
        self.select_sel(target, o, &s.requires[&(fd, g)], from, depth)
    }

    fn select_sel(
        &mut self,
        target: u32,
        o: TypeId,
        sel: &'s KeySel,
        from: SubgraphId,
        depth: u32,
    ) {
        let s = self.s;
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            // every depth here is on `o`, where the parent's @provides applies too (a hop key)
            if sel.fargs[i].is_empty()
                && self
                    .provided(self.req_prov, o, *n)
                    .is_some_and(|k| covers(k, sub))
            {
                self.ensure(target, *n, sub);
                continue; // the parent's @provides gives it here
            }
            match self.provider(o, *n, sub, from) {
                // the rest below it: `below_parent`
                Ok(None) => self.req_field(
                    NONE,
                    from,
                    target,
                    NONE,
                    o,
                    *n,
                    &sel.fargs[i],
                    sub,
                    &mut Vec::new(),
                ),
                Ok(Some((h, k))) => {
                    let (kt, nfd) = self.prov_ty(o, *n);
                    let ksel = &s.ty(kt).keys[k as usize].sel;
                    if self.key_selectable(kt, ksel, from) {
                        for (kn, ks) in &ksel.fields {
                            self.ensure(target, *kn, ks);
                        }
                    } else if depth <= s.fields.len() as u32 {
                        // a hop key: what's here, and keys of whoever has the rest
                        self.select_sel(target, o, ksel, from, depth + 1);
                    }
                    if self.has_req(nfd, h) {
                        self.select_required(target, o, nfd, h, from, depth + 1);
                    }
                }
                Err(()) => {}
            }
        }
        // `... on T { }` parts: on the object itself (or an interface it implements) they're its
        // own fields, under an abstract type they go under `... on T`
        for (tn, sub) in &sel.on {
            let Some(&t) = s.type_of_name.get(tn) else {
                continue;
            };
            if t == o || s.is_object(o) && s.possible_all(t).contains(&o) {
                self.select_sel(target, o, sub, from, depth);
            } else if !s.is_object(o) && s.possible_all(o).contains(&t) {
                self.ensure(target, s.typename, &KeySel::default());
                let node = self.get_or_append_child(target, SelectionKind::On(t));
                self.select_sel(node, t, sub, from, depth);
            }
        }
    }

    /// Is leaf `name` selected under `node` as written, unaliased, with no
    /// arguments or directives?
    fn selected_plain(&self, node: u32, name: u32) -> bool {
        let op = self.op;
        let mut c = self.nodes[node as usize].first_child;
        while c != NONE {
            match self.nodes[c as usize].kind {
                SelectionKind::Added(n) if n == name => return true,
                SelectionKind::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    if f.name == name
                        && f.alias.is_none()
                        && f.args.0 == f.args.1
                        && f.dirs.0 == f.dirs.1
                    {
                        return true;
                    }
                }
                _ => {}
            }
            c = self.nodes[c as usize].next_sibling;
        }
        false
    }

    /// Makes sure `name { sub }` is selected under `node`.
    fn ensure(&mut self, node: u32, name: u32, sub: &KeySel) {
        if self.is_alias(name) {
            return self.ensure_aliased(node, name, "", sub);
        }
        let mut c = self.nodes[node as usize].first_child;
        while c != NONE {
            match self.nodes[c as usize].kind {
                SelectionKind::Added(n) if n == name => break,
                SelectionKind::Field(fid) => {
                    let f = &self.op.fields[fid as usize];
                    let same = f.name == name && f.alias.is_none() && f.args.0 == f.args.1;
                    // one under @include / @skip may not be there
                    if same && f.dirs.0 == f.dirs.1 && sub.fields.is_empty() {
                        return;
                    }
                    // a written field already uses the key's name as its response key
                    if !same && self.op.keys.name(f.key) == self.s.names.name(name) {
                        self.record_issue(
                            "planner-added key clashes with a written alias",
                            NONE,
                            name,
                        );
                    }
                }
                _ => {}
            }
            c = self.nodes[c as usize].next_sibling;
        }
        if c == NONE {
            self.typed_apart(name, node);
            c = self.append_node(node, SelectionKind::Added(name));
        }
        self.ensure_sub(c, sub);
    }

    /// `ensure` for a field with arguments (as written, "" for none): it's
    /// added aliased (see `req_alias`).
    fn ensure_field_with_args(&mut self, node: u32, name: u32, args: &str, sub: &KeySel) {
        if args.is_empty() {
            return self.ensure(node, name, sub);
        }
        self.ensure_aliased(node, name, args, sub);
    }

    fn ensure_aliased(&mut self, node: u32, name: u32, args: &str, sub: &KeySel) {
        self.typed_apart(name, node);
        let id = self.req_id(name, args, 0);
        let c = self.get_or_append_child(node, SelectionKind::Req(id));
        self.ensure_sub(c, sub);
    }

    fn req_id(&mut self, name: u32, args: &str, tag: u32) -> u32 {
        let key = (name, bare_args(args), tag);
        if let Some(&id) = self.req_ids.get(&key) {
            return id;
        }
        self.reqf.push((name, args.to_string(), tag));
        let id = self.reqf.len() as u32 - 1;
        self.req_ids.insert(key, id);
        id
    }

    /// Does the operation use name `n` as a response key for something else?
    pub fn is_alias(&self, n: u32) -> bool {
        self.alias_bits
            .get(n as usize / 64)
            .is_some_and(|w| w & 1 << (n % 64) != 0)
    }

    /// Response key of a planner-added field: aliased with arguments, or
    /// when the operation uses its name for something else (`is_alias`).
    pub fn added_key(&self, n: u32, args: &str) -> String {
        let name = self.s.names.name(n);
        if args.is_empty() && !self.is_alias(n) {
            return name.to_string();
        }
        req_alias(name, args, 0)
    }

    /// The fields of `sub` under `node`, `... on T` parts included.
    fn ensure_sub(&mut self, node: u32, sub: &KeySel) {
        for (i, (n, s2)) in sub.fields.iter().enumerate() {
            self.ensure_field_with_args(node, *n, sub.fargs.get(i).map_or("", |a| a.as_str()), s2);
        }
        if sub.on.is_empty() {
            return;
        }
        self.ensure(node, self.s.typename, &KeySel::default());
        for (tn, s2) in &sub.on {
            let Some(&t) = self.s.type_of_name.get(tn) else {
                continue;
            };
            let on = self.get_or_append_child(node, SelectionKind::On(t));
            self.ensure_sub(on, s2);
        }
    }
}

pub struct Children<'a> {
    nodes: &'a [SelectionNode],
    cur: u32,
}

impl Iterator for Children<'_> {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        if self.cur == NONE {
            return None;
        }
        let c = self.cur;
        self.cur = self.nodes[c as usize].next_sibling;
        Some(c)
    }
}
