//! `@defer`: a part waits for the requests that write the fields it reads.
//!
//! The planner plans a selection written in several parts once, for one of them. The others read
//! what that request writes too. Here the client's layouts and the fetches' selections are walked
//! together, object type by object type: where a part reads a field that nothing it waits for
//! writes, it waits for the request that does.

use super::*;
use crate::executor::projection::plan::layout::EntryKind;
use crate::query_planner::planner::cond::{none_var, push_dirs, Atom as Guard, Chain};
use rustc_hash::FxHashSet;
use std::rc::Rc;

/// How far a request's fetch is at the object being read
#[derive(Clone, PartialEq, Eq, Hash)]
struct Writer<'o> {
    request: u32,
    at: WriterAt,
    /// what its fields there are under
    guards: Chain<'o>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum WriterAt {
    /// above the fetch's path, this many steps of it taken
    Above { fetch: u32, steps: u32 },
    /// in its selection, at this node
    Selection(u32),
}

/// A field a part reads, and who writes it
#[derive(PartialEq, Eq, Hash, Clone)]
struct Read<'o> {
    part: usize,
    guards: Chain<'o>,
    writers: Vec<(u32, Chain<'o>)>,
}

/// More variables than this around one field: it waits for every request that may write it
const MAX_VARS: usize = 8;

impl<'o> Read<'o> {
    /// The requests to wait for besides the `ready` ones. A field can be written under `$a` by one
    /// and under `!$a` by another (`@defer(if: $a)` is planned so), so this goes through the values
    /// the variables can have. For each one request that writes the field is enough.
    fn missing(&self, p: &Plan<'_, 'o>, ready: &[bool]) -> Vec<u32> {
        // the router's own variables stand for some of the client's
        let own: Vec<&str> = (0..p.nones.len() as u32)
            .map(|k| none_var(p.op, k))
            .collect();
        let none_of = |g: &Guard| own.iter().position(|&n| n == g.var).map(|k| &p.nones[k]);
        let mut vars: Vec<&str> = Vec::new();
        for g in self.writers.iter().flat_map(|w| &w.1) {
            match none_of(g) {
                Some(atoms) => vars.extend(atoms.iter().map(|a| a.var)),
                None => vars.push(g.var),
            }
        }
        vars.sort_unstable();
        vars.dedup();
        let mut out = Vec::new();
        if vars.len() > MAX_VARS {
            out.extend(
                self.writers
                    .iter()
                    .map(|w| w.0)
                    .filter(|&w| !ready[w as usize]),
            );
            return out;
        }
        for values in 0..1u32 << vars.len() {
            let is = |g: &Guard| {
                let at = vars.iter().position(|&v| v == g.var);
                at.is_none_or(|i| (values >> i & 1 == 1) == g.want)
            };
            if !self.guards.iter().all(is) {
                continue;
            }
            let holds = |g: &Guard| match none_of(g) {
                Some(atoms) => atoms.iter().all(is) != g.want,
                None => is(g),
            };
            let mut writers = self.writers.iter().filter(|w| w.1.iter().all(holds));
            if writers
                .clone()
                .any(|w| ready[w.0 as usize] || out.contains(&w.0))
            {
                continue;
            }
            out.extend(writers.next().map(|w| w.0));
        }
        out
    }
}

struct Walk<'w, 's, 'o> {
    s: &'w Schema<'s>,
    p: &'w Plan<'s, 'o>,
    program: &'w ExecutionProgram,
    /// per request, whether a block has it
    deferred: Vec<bool>,
    /// per fetch, the steps of its path
    paths: Vec<Vec<(u32, u8, TypeId)>>,
    /// (layout, object type, writers) walked already
    seen: FxHashSet<(u32, TypeId, Rc<[Writer<'o>]>)>,
    reads: Vec<Read<'o>>,
    known: FxHashSet<Read<'o>>,
}

/// Makes `program`'s parts wait for every request that writes a field they read.
#[cold]
pub(super) fn wait_for_writers(
    s: &Schema,
    p: &Plan,
    requests: &[Printed],
    program: &mut ExecutionProgram,
) {
    let mut deferred = vec![false; requests.len()];
    for d in &program.deferred_requests {
        deferred[d.request as usize] = true;
    }
    let mut writers = Vec::new();
    for (request, r) in requests.iter().enumerate() {
        for &fetch in r.aliases.iter().flat_map(|a| &a.fetches) {
            writers.push((request as u32, fetch));
        }
    }
    let mut walk = Walk {
        s,
        p,
        program,
        deferred,
        paths: (p.fetches.iter())
            .map(|f| p.paths.segments(f.path))
            .collect(),
        seen: FxHashSet::default(),
        reads: Vec::new(),
        known: FxHashSet::default(),
    };
    let writers = (writers.into_iter())
        .map(|(request, fetch)| Writer {
            request,
            at: walk.at(fetch, 0),
            guards: Vec::new(),
        })
        .collect();
    walk.object(program.root_layout, program.root_ty, writers);
    let mut reads = walk.reads;
    if reads.is_empty() {
        return;
    }
    // the primary part first, then the blocks after their parents: what a part waits for is in
    // before the parts nested in it
    reads.sort_by_key(|r| r.part);
    let mut waits = std::mem::take(&mut program.deferred_requests).into_vec();
    for read in reads {
        let needed = read.missing(p, &program.ready_for(read.part, &waits));
        if needed.is_empty() {
            continue;
        }
        if read.part == 0 {
            // the primary part's from now on, with what they need themselves
            let needed = program.with_deps(needed);
            waits.retain(|d| !needed[d.request as usize]);
            continue;
        }
        for request in needed {
            let entry = RequestBlock {
                request,
                block: read.part as u32 - 1,
            };
            if !waits.contains(&entry) {
                waits.push(entry);
            }
        }
    }
    program.deferred_requests = waits.into();
}

impl ExecutionProgram {
    /// Per request, whether it's one of `requests` or has to be done before one of them
    fn with_deps(&self, mut requests: Vec<u32>) -> Vec<bool> {
        let mut out = vec![false; self.requests.len()];
        while let Some(r) = requests.pop() {
            if !std::mem::replace(&mut out[r as usize], true) {
                requests.extend(self.requests[r as usize].deps.iter());
            }
        }
        out
    }

    /// Per request, whether it's done when the part at `slot` goes out
    fn ready_for(&self, slot: usize, waits: &[RequestBlock]) -> Vec<bool> {
        let mut parts = vec![false; self.blocks.len() + 1];
        let mut at = slot;
        while at != 0 {
            parts[at] = true;
            at = self.blocks[at - 1].parent.slot();
        }
        let mut primary = vec![true; self.requests.len()];
        for w in waits {
            primary[w.request as usize] = false;
        }
        let own = waits.iter().filter(|w| parts[w.block as usize + 1]);
        let primary = (0..primary.len() as u32).filter(|&r| primary[r as usize]);
        self.with_deps(primary.chain(own.map(|w| w.request)).collect())
    }
}

impl<'o> Walk<'_, '_, 'o> {
    fn at(&self, fetch: u32, steps: u32) -> WriterAt {
        if steps as usize == self.paths[fetch as usize].len() {
            WriterAt::Selection(self.p.fetches[fetch as usize].root)
        } else {
            WriterAt::Above { fetch, steps }
        }
    }

    /// Is an object of type `ty` one of type condition `on`?
    fn fits(&self, on: TypeId, ty: TypeId) -> bool {
        on == NONE || on == ty || self.s.possible_all(on).binary_search(&ty).is_ok()
    }

    /// An object of type `ty`, written as `layout`
    fn object(&mut self, layout: u32, ty: TypeId, writers: Rc<[Writer<'o>]>) {
        if !(writers.iter()).any(|w| self.deferred[w.request as usize])
            || !self.seen.insert((layout, ty, writers.clone()))
        {
            return;
        }
        let program = self.program;
        for e in program.layouts[layout as usize].entries.iter() {
            if e.kind == EntryKind::Typename || !e.applies_to(&program.guards, ty) {
                continue;
            }
            // who writes the field, and who is at the object below it
            let mut writes: Vec<Writer> = Vec::new();
            let mut below = Vec::new();
            for w in writers.iter() {
                match w.at {
                    WriterAt::Above { fetch, steps } => {
                        let (key, _, on) = self.paths[fetch as usize][steps as usize];
                        if self.p.key_name(key) == e.response_key() && self.fits(on, ty) {
                            below.push(Writer {
                                at: self.at(fetch, steps + 1),
                                ..w.clone()
                            });
                        }
                    }
                    WriterAt::Selection(node) => {
                        let mut guards = w.guards.clone();
                        let mut found = Vec::new();
                        self.fields(
                            node,
                            ty,
                            e.response_key(),
                            &mut guards,
                            &mut FxHashSet::default(),
                            &mut found,
                        );
                        writes.extend(found.into_iter().map(|(node, guards)| Writer {
                            request: w.request,
                            at: WriterAt::Selection(node),
                            guards,
                        }));
                    }
                }
            }
            self.read(e.cond, &writes);
            below.append(&mut writes);
            let Some(children) = e.kind.children() else {
                continue;
            };
            let children = &program.children[children as usize];
            if children.ty == NONE {
                continue;
            }
            let below: Rc<[Writer]> = below.into();
            for &ty in self.s.written_types(children.ty) {
                self.object(children.layout, ty, below.clone());
            }
        }
    }

    /// Notes a field read under `cond`, unless a request of the primary part always writes it
    fn read(&mut self, cond: Option<std::num::NonZeroU32>, writers: &[Writer<'o>]) {
        if !(writers.iter()).any(|w| self.deferred[w.request as usize]) {
            return;
        }
        let program = self.program;
        let cond = cond.map_or(0, |c| c.get() as usize);
        let mut guards = Chain::new();
        for atom in program.conds[cond].iter() {
            if let Atom::Var { id, want } = *atom {
                // the operation's own text, it outlives the program
                let names = self.p.op.vars.iter().map(|v| self.p.op.text(v.0));
                let name = &*program.vars[id as usize].name;
                let var = names
                    .map(|n| n.trim_start_matches('$'))
                    .find(|&n| n == name);
                guards.extend(var.map(|var| Guard { var, want }));
            }
        }
        let mut found: Vec<(u32, Chain)> = Vec::new();
        for w in writers {
            let entry = (w.request, w.guards.clone());
            if !found.contains(&entry) {
                found.push(entry);
            }
        }
        // the usual field
        if (found.iter()).any(|w| !self.deferred[w.0 as usize] && w.1.is_empty()) {
            return;
        }
        let read = Read {
            part: program.innermost_blocks[cond].slot(),
            guards,
            writers: found,
        };
        if self.known.insert(read.clone()) {
            self.reads.push(read);
        }
    }

    /// The fields right below `node` with response key `key`, for an object of type `ty`
    fn fields(
        &self,
        node: u32,
        ty: TypeId,
        key: &str,
        guards: &mut Chain<'o>,
        pieces: &mut FxHashSet<(u32, Chain<'o>)>,
        out: &mut Vec<(u32, Chain<'o>)>,
    ) {
        let (p, op) = (self.p, self.p.op);
        for c in p.children(node) {
            let mark = guards.len();
            let below = match p.nodes[c as usize].kind {
                SelectionKind::Field(f) | SelectionKind::Typed(f, _) => {
                    let f = &op.fields[f as usize];
                    if op.keys.name(f.key) == key && push_dirs(op, f.dirs, false, guards) {
                        out.push((c, guards.clone()));
                    }
                    None
                }
                SelectionKind::Added(name) => {
                    if self.s.names.name(name) == key {
                        out.push((c, guards.clone()));
                    }
                    None
                }
                SelectionKind::Root | SelectionKind::Req(_) => None,
                SelectionKind::Inline(i) => {
                    let i = &op.inlines[i as usize];
                    let on = i
                        .cond
                        .map_or(Some(NONE), |on| self.s.type_by_name(op.text(on)));
                    (on.is_some_and(|on| self.fits(on, ty)) && push_dirs(op, i.dirs, false, guards))
                        .then_some(c)
                }
                SelectionKind::On(on) => self.fits(on, ty).then_some(c),
                SelectionKind::Cond(dirs) => push_dirs(op, dirs, false, guards).then_some(c),
                SelectionKind::Not(dirs) => push_dirs(op, dirs, true, guards).then_some(c),
                SelectionKind::NoneOf(k) => {
                    let var = none_var(op, k);
                    guards.push(Guard { var, want: true });
                    Some(c)
                }
                SelectionKind::Spread(v, spread) => {
                    let spread = &op.spreads[spread as usize];
                    let on = op.text(op.frags[spread.frag as usize].cond);
                    (self.s.type_by_name(on).is_some_and(|on| self.fits(on, ty))
                        && push_dirs(op, spread.dirs, false, guards))
                    .then_some(p.variants[v as usize].root)
                }
                SelectionKind::Shared(root, on) | SelectionKind::Unit(root, on) => {
                    self.fits(on, ty).then_some(root)
                }
            };
            // a piece again under the same conditions adds nothing
            if let Some(n) = below.filter(|&n| n == c || pieces.insert((n, guards.clone()))) {
                self.fields(n, ty, key, guards, pieces, out);
            }
            guards.truncate(mark);
        }
    }
}
