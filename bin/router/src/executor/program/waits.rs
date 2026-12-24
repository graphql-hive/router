//! `@defer`: a part waits for the requests that write the fields it reads.
//!
//! The planner plans a selection written in several parts once, for one of them. The others read
//! what that request writes too. Here the client's layouts and the fetches' selections are walked
//! together, object type by object type: where a part reads a field that nothing it waits for
//! writes, it waits for the request that does.

use super::*;
use crate::executor::projection::plan::layout::EntryKind;
use crate::query_planner::planner::cond::{none_var, push_dirs, Atom as Guard, Chain};
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;

/// How far a request's fetch is at the object being read
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Writer {
    request: u32,
    at: WriterAt,
    /// what its fields there are under, an id of `Chains`
    guards: u32,
    /// do the requests before it, whose objects it's below, all take an object of this type and
    /// write what it's below there?
    sure: bool,
}

/// A request that writes a field: its index, the conditions it does it under, and `Writer::sure`
type Write = (u32, u32, bool);

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum WriterAt {
    /// above the fetch's path, this many steps of it taken
    Above { fetch: u32, steps: u32 },
    /// in its selection, at this node
    Selection(u32),
}

/// A request has a field at an object: response key (an id of `Op::keys`), whether it writes it or
/// only goes on below it, and the request there
type Found = (u32, bool, Writer);

/// A type condition the walk of an object went by, and whether the object's type is one of it
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Test {
    /// of a fragment or a path
    On(TypeId, bool),
    /// of a field in a layout, one of the program's `guards`
    Guard(u32, bool),
}

/// Lists of `T`, by id
struct Lists<T> {
    lists: Vec<Rc<[T]>>,
    ids: FxHashMap<Rc<[T]>, u32>,
}

impl<T: Copy + Eq + std::hash::Hash> Lists<T> {
    fn new() -> Self {
        Lists {
            lists: Vec::new(),
            ids: FxHashMap::default(),
        }
    }

    fn id(&mut self, list: &[T]) -> u32 {
        if let Some(&id) = self.ids.get(list) {
            return id;
        }
        let (id, list) = (self.lists.len() as u32, Rc::<[T]>::from(list));
        self.lists.push(list.clone());
        self.ids.insert(list, id);
        id
    }
}

/// Lists of conditions, by id
struct Chains<'o>(Lists<Guard<'o>>);

/// The empty list's id in `Chains`
const ALWAYS: u32 = 0;

impl<'o> Chains<'o> {
    fn new() -> Self {
        let mut lists = Lists::new();
        lists.id(&[]);
        Chains(lists)
    }

    fn get(&self, list: u32) -> &[Guard<'o>] {
        &self.0.lists[list as usize]
    }

    /// The conditions of `list` and `more`
    fn and(&mut self, list: u32, more: Chain<'o>) -> u32 {
        if more.is_empty() {
            return list;
        }
        let mut all = more;
        all.extend(self.get(list));
        all.sort_unstable();
        all.dedup();
        self.0.id(&all)
    }
}

/// A field a part reads, and who writes it
struct Read {
    part: usize,
    /// the condition it's read under, one of the program's
    cond: usize,
    writers: Rc<[Write]>,
}

/// More variables than this around one field: it waits for every request that may write it
const MAX_VARS: usize = 8;

/// Steps the walk may take. Conditions on fragments that spread each other can make a small
/// operation take any number of them, and the planning deadline is over by now. Past this every
/// part waits for every request, which is always right.
const MAX_STEPS: usize = 1 << 20;

#[cfg(test)]
thread_local! {
    /// The steps the next walks may take instead of `MAX_STEPS`, and those the last one took
    pub(crate) static STEPS: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((MAX_STEPS, 0)) };
}

/// Finds the requests a read has to wait for
struct Missing<'w, 'o> {
    program: &'w ExecutionProgram,
    p: &'w Plan<'w, 'o>,
    chains: Chains<'o>,
    /// the router's own variables: each stands for some of the client's
    own: Vec<&'o str>,
}

impl<'o> Missing<'_, 'o> {
    /// The requests to wait for besides the `ready` ones. A field can be written under `$a` by one
    /// and under `!$a` by another (`@defer(if: $a)` is planned so), so this goes through the values
    /// the variables can have. For each one request that writes the field is enough, a sure one if
    /// there is any: another may never be sent for this object.
    fn of(&self, read: &Read, ready: &[u64]) -> Vec<u32> {
        let none_of = |g: &Guard| {
            let k = self.own.iter().position(|&n| n == g.var);
            k.map(|k| &self.p.nones[k])
        };
        let list = |w: &Write| self.chains.get(w.1);
        let mut vars: Vec<&str> = Vec::new();
        for g in read.writers.iter().flat_map(list) {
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
                (read.writers.iter())
                    .map(|w| w.0)
                    .filter(|&w| !has(ready, w)),
            );
            return out;
        }
        let guards = self.read_under(read.cond);
        for values in 0..1u32 << vars.len() {
            let is = |g: &Guard| {
                let at = vars.iter().position(|&v| v == g.var);
                at.is_none_or(|i| (values >> i & 1 == 1) == g.want)
            };
            if !guards.iter().all(is) {
                continue;
            }
            let holds = |g: &Guard| match none_of(g) {
                Some(atoms) => atoms.iter().all(is) != g.want,
                None => is(g),
            };
            let writers = read.writers.iter().filter(|w| list(w).iter().all(holds));
            let sure = writers.clone().any(|w| w.2);
            let mut writers = writers.filter(|w| w.2 || !sure);
            if (writers.clone()).any(|w| has(ready, w.0) || out.contains(&w.0)) {
                continue;
            }
            out.extend(writers.next().map(|w| w.0));
        }
        out
    }

    /// The client's variables in condition `cond` of the program
    fn read_under(&self, cond: usize) -> Chain<'o> {
        let mut guards = Chain::new();
        for atom in self.program.conds[cond].iter() {
            if let Atom::Var { id, want } = *atom {
                // the operation's own text, it outlives the program
                let op = self.p.op;
                let names = (op.vars.iter()).map(|v| op.text(v.0).trim_start_matches('$'));
                let name = &*self.program.vars[id as usize].name;
                let var = names.into_iter().find(|&n| n == name);
                guards.extend(var.map(|var| Guard { var, want }));
            }
        }
        guards
    }
}

struct Walk<'w, 's, 'o> {
    s: &'w Schema<'s>,
    p: &'w Plan<'s, 'o>,
    program: &'w ExecutionProgram,
    /// the steps of every fetch's path, and per fetch where its own end
    paths: Vec<(u32, u8, TypeId)>,
    path_ends: Vec<u32>,
    /// per fetch, the request it's in
    request_of: Vec<u32>,
    writers: Lists<Writer>,
    writes: Lists<Write>,
    /// (layout, type of the position, id of `writers`) walked already
    seen: FxHashSet<(u32, TypeId, u32)>,
    chains: Chains<'o>,
    /// what's found at the current object, after what was at those it's in
    found: Vec<Found>,
    /// per item of `found`, for the first with its key: the ids in `writes` and `writers` of what
    /// has the key, `NONE` until asked for
    lists: Vec<(u32, u32)>,
    /// for making those lists
    write_buf: Vec<Write>,
    writer_buf: Vec<Writer>,
    /// the type conditions looked at for the current object
    tests: Vec<Test>,
    /// fragments gone into at the current object: request, fragment, conditions
    pieces: FxHashSet<(u32, u32, u32)>,
    reads: Vec<Read>,
    /// (condition, id of `writes`) in `reads` already
    known: FxHashSet<(u32, u32)>,
    /// per layout, the requests some part that reads something in it or below doesn't wait for
    missed: Sets,
    /// the layouts `missed` is worked out for
    missed_known: Vec<bool>,
    /// per part, the primary part first: the requests that are done when it goes out
    ready: Sets,
    /// what's left of `MAX_STEPS`
    steps: usize,
}

/// Makes `program`'s parts wait for every request that writes a field they read.
#[cold]
pub(super) fn wait_for_writers(
    s: &Schema,
    p: &Plan,
    requests: &[Printed],
    program: &mut ExecutionProgram,
) {
    let mut writers = Vec::new();
    let mut request_of = vec![NONE; p.fetches.len()];
    for (request, r) in requests.iter().enumerate() {
        for &fetch in r.aliases.iter().flat_map(|a| &a.fetches) {
            writers.push((request as u32, fetch));
            request_of[fetch as usize] = request as u32;
        }
    }
    let (mut paths, mut path_ends) = (Vec::new(), Vec::new());
    for f in &p.fetches {
        p.paths.add_segments(f.path, &mut paths);
        path_ends.push(paths.len() as u32);
    }
    let mut walk = Walk {
        s,
        p,
        program,
        paths,
        path_ends,
        request_of,
        writers: Lists::new(),
        writes: Lists::new(),
        seen: FxHashSet::default(),
        chains: Chains::new(),
        found: Vec::new(),
        lists: Vec::new(),
        write_buf: Vec::new(),
        writer_buf: Vec::new(),
        tests: Vec::new(),
        pieces: FxHashSet::default(),
        reads: Vec::new(),
        known: FxHashSet::default(),
        missed: Sets::new(program.layouts.len(), requests.len()),
        missed_known: vec![false; program.layouts.len()],
        ready: ready(program),
        steps: MAX_STEPS,
    };
    #[cfg(test)]
    {
        walk.steps = STEPS.get().0;
    }
    let writers: Rc<[Writer]> = (writers.into_iter())
        .map(|(request, fetch)| Writer {
            request,
            at: walk.at(fetch, 0),
            guards: ALWAYS,
            sure: true,
        })
        .collect();
    walk.find_missed(program.root_layout);
    if walk.may_miss(program.root_layout, &writers) {
        walk.object(program.root_layout, program.root_ty, false, &writers);
    }
    let (mut reads, mut ready) = (walk.reads, walk.ready);
    #[cfg(test)]
    STEPS.set((STEPS.get().0, STEPS.get().0 - walk.steps));
    if walk.steps == 0 {
        program.deferred_requests = Box::new([]);
        return;
    }
    if reads.is_empty() {
        return;
    }
    let missing = Missing {
        program,
        p,
        chains: walk.chains,
        own: (0..p.nones.len() as u32)
            .map(|k| none_var(p.op, k))
            .collect(),
    };
    // the primary part first, then the blocks after their parents (those have lower ids): what a
    // part waits for is in before the parts nested in it. In a part, the fields with the least
    // choice first: what they need may do for the others.
    reads.sort_by_key(|r| (r.part, r.writers.len()));
    let mut reads = reads.iter().peekable();
    let mut moved = Sets::new(1, requests.len());
    while let Some(read) = reads.next_if(|r| r.part == 0) {
        for request in missing.of(read, ready.get(0)) {
            add_with_deps(program, moved.get_mut(0), request);
            add_with_deps(program, ready.get_mut(0), request);
        }
    }
    // the primary part's from now on, with what they need themselves
    let mut waits = program.deferred_requests.to_vec();
    waits.retain(|d| !has(moved.get(0), d.request));
    for part in 1..=program.blocks.len() {
        ready.add_all(part, program.blocks[part - 1].parent.slot());
        while let Some(read) = reads.next_if(|r| r.part == part) {
            for request in missing.of(read, ready.get(part)) {
                add_with_deps(program, ready.get_mut(part), request);
                waits.push(RequestBlock {
                    request,
                    block: part as u32 - 1,
                });
            }
        }
    }
    program.deferred_requests = waits.into();
}

/// Sets of small numbers, a bit each, all in one allocation
struct Sets {
    words: usize,
    bits: Vec<u64>,
}

impl Sets {
    fn new(sets: usize, size: usize) -> Sets {
        let words = size.div_ceil(64);
        Sets {
            words,
            bits: vec![0; sets * words],
        }
    }

    fn get(&self, set: usize) -> &[u64] {
        &self.bits[set * self.words..][..self.words]
    }

    fn get_mut(&mut self, set: usize) -> &mut [u64] {
        &mut self.bits[set * self.words..][..self.words]
    }

    /// Adds what's in set `from` to set `to`
    fn add_all(&mut self, to: usize, from: usize) {
        for word in 0..self.words {
            self.bits[to * self.words + word] |= self.bits[from * self.words + word];
        }
    }
}

fn has(set: &[u64], i: u32) -> bool {
    set[i as usize / 64] >> (i % 64) & 1 == 1
}

/// Adds request `request` and those it comes after
fn add_with_deps(program: &ExecutionProgram, set: &mut [u64], request: u32) {
    if has(set, request) {
        return;
    }
    set[request as usize / 64] |= 1 << (request % 64);
    for &dep in program.requests[request as usize].deps.iter() {
        add_with_deps(program, set, dep);
    }
}

/// Per part, the primary part first, the requests that are done when it goes out: its own, those of
/// the parts it's nested in, and what they all come after
fn ready(program: &ExecutionProgram) -> Sets {
    let requests = program.requests.len();
    let mut deferred = vec![false; requests];
    let mut ready = Sets::new(program.blocks.len() + 1, requests);
    for w in &program.deferred_requests {
        deferred[w.request as usize] = true;
        add_with_deps(program, ready.get_mut(w.block as usize + 1), w.request);
    }
    for request in (0..requests).filter(|&r| !deferred[r]) {
        add_with_deps(program, ready.get_mut(0), request as u32);
    }
    for (block, b) in program.blocks.iter().enumerate() {
        ready.add_all(block + 1, b.parent.slot());
    }
    ready
}

impl<'o> Walk<'_, '_, 'o> {
    /// The steps of `fetch`'s path
    fn path(&self, fetch: u32) -> &[(u32, u8, TypeId)] {
        let fetch = fetch as usize;
        let start = fetch.checked_sub(1).map_or(0, |f| self.path_ends[f]);
        &self.paths[start as usize..self.path_ends[fetch] as usize]
    }

    fn at(&self, fetch: u32, steps: u32) -> WriterAt {
        if steps as usize == self.path(fetch).len() {
            WriterAt::Selection(self.p.fetches[fetch as usize].root)
        } else {
            WriterAt::Above { fetch, steps }
        }
    }

    fn part(&self, cond: Option<std::num::NonZeroU32>) -> usize {
        self.program.innermost_blocks[cond.map_or(0, |c| c.get() as usize)].slot()
    }

    /// Works out `missed` for `layout` and those below it
    fn find_missed(&mut self, layout: u32) {
        let program = self.program;
        if std::mem::replace(&mut self.missed_known[layout as usize], true) {
            return;
        }
        for e in program.layouts[layout as usize].entries.iter() {
            let ready = self.ready.get(self.part(e.cond));
            let missed = self.missed.get_mut(layout as usize).iter_mut();
            missed.zip(ready).for_each(|(m, r)| *m |= !r);
            if let Some(children) = e.kind.children() {
                let children = &program.children[children as usize];
                if children.ty != NONE {
                    self.find_missed(children.layout);
                    self.missed
                        .add_all(layout as usize, children.layout as usize);
                }
            }
        }
    }

    /// Can a part that reads something in `layout` or below miss what one of `writers` writes?
    fn may_miss(&self, layout: u32, writers: &[Writer]) -> bool {
        let missed = self.missed.get(layout as usize);
        writers.iter().any(|w| has(missed, w.request))
    }

    /// Is an object of type `ty` one of type condition `on`?
    fn is_a(&self, on: TypeId, ty: TypeId) -> bool {
        on == NONE || on == ty || self.s.possible_all(on).binary_search(&ty).is_ok()
    }

    /// `is_a`, for the object being walked
    fn fits(&mut self, on: TypeId, ty: TypeId) -> bool {
        let fits = self.is_a(on, ty);
        if on != NONE && self.tests.last() != Some(&Test::On(on, fits)) {
            self.tests.push(Test::On(on, fits));
        }
        fits
    }

    /// Do the fetches before `fetch` that start at the current object, `steps` down its path, take
    /// one of type `ty`? What `fetch` is sent for is in their answers.
    fn taken_before(&mut self, fetch: u32, steps: u32, ty: TypeId) -> bool {
        let p = self.p;
        let mut before = p.fetches[fetch as usize].parent;
        while before != NONE && self.path(before).len() >= steps as usize {
            let f = &p.fetches[before as usize];
            if self.path(before).len() == steps as usize
                && !f.reps.is_empty()
                && !f
                    .reps
                    .iter()
                    .flat_map(|r| r.types())
                    .any(|&on| self.fits(on, ty))
            {
                return false;
            }
            before = f.parent;
        }
        true
    }

    /// Does the fetch before `fetch` that selects from the current object, `steps` down its path,
    /// write `key` there? An object of another type can get that field from another request.
    /// `written`: what's written at the object, sorted
    fn written_before(&self, fetch: u32, steps: u32, key: u32, written: &[Found]) -> bool {
        let mut before = self.p.fetches[fetch as usize].parent;
        while before != NONE && self.path(before).len() > steps as usize {
            before = self.p.fetches[before as usize].parent;
        }
        if before == NONE {
            return true;
        }
        let request = self.request_of[before as usize];
        let from = written.partition_point(|f| f.0 < key);
        let mut here = written[from..].iter().take_while(|f| f.0 == key);
        here.any(|f| f.2.request == request && f.2.sure)
    }

    /// Would the walk that made `tests` go the same way for an object of type `ty`?
    fn alike(&self, tests: &[Test], ty: TypeId) -> bool {
        tests.iter().all(|test| match *test {
            Test::On(on, fits) => self.is_a(on, ty) == fits,
            Test::Guard(guard, fits) => {
                let types = &self.program.guards[guard as usize];
                types.binary_search(&ty).is_ok() == fits
            }
        })
    }

    /// The objects of a position of type `ty`, written as `layout`
    fn objects(&mut self, layout: u32, ty: TypeId, writers: &[Writer]) {
        // an interface can have hundreds of types, and most fragments don't tell them apart
        let mut walked: Vec<Vec<Test>> = Vec::new();
        let types = self.s.written_types(ty);
        for &ty in types {
            if !walked.iter().any(|tests| self.alike(tests, ty)) {
                walked.push(self.object(layout, ty, types.len() > 1, writers));
            }
        }
    }

    /// An object of type `ty`, written as `layout`. `others`: it could be of another type.
    /// Returns the type conditions it went by.
    fn object(&mut self, layout: u32, ty: TypeId, others: bool, writers: &[Writer]) -> Vec<Test> {
        self.tests.clear();
        self.pieces.clear();
        let start = self.found.len();
        for w in writers {
            if let WriterAt::Selection(node) = w.at {
                self.fields(node, ty, *w);
            }
        }
        self.found[start..].sort_unstable();
        let written = start..self.found.len();
        for w in writers {
            let WriterAt::Above { fetch, steps } = w.at else {
                continue;
            };
            let (key, _, on) = self.path(fetch)[steps as usize];
            if !self.fits(on, ty) {
                continue;
            }
            // a key the operation doesn't have is never read
            let Some(key) = self.p.op.keys.get(self.p.key_name(key)) else {
                continue;
            };
            let at = self.at(fetch, steps + 1);
            let sure = w.sure
                && self.taken_before(fetch, steps, ty)
                && (!others
                    || self.written_before(fetch, steps, key, &self.found[written.clone()]));
            self.found.push((key, false, Writer { at, sure, ..*w }));
        }
        self.found[start..].sort_unstable();
        self.lists.resize(self.found.len(), (NONE, NONE));
        let mut tests = std::mem::take(&mut self.tests);
        let program = self.program;
        let entries = program.layouts[layout as usize].entries.iter();
        for e in entries {
            self.steps = self.steps.saturating_sub(1);
            if self.steps == 0 {
                break;
            }
            if e.kind == EntryKind::Typename {
                continue;
            }
            let fits = e.applies_to(&program.guards, ty);
            if let Some(guard) = e.type_guard {
                tests.push(Test::Guard(guard.get(), fits));
            }
            if !fits {
                continue;
            }
            let Some(key) = self.p.op.keys.get(e.response_key()) else {
                continue;
            };
            let found = &self.found[start..];
            let from = start + found.partition_point(|f| f.0 < key);
            let to = start + found.partition_point(|f| f.0 <= key);
            if from == to {
                continue;
            }
            self.read(e.cond, from..to);
            let Some(children) = e.kind.children() else {
                continue;
            };
            let children = &program.children[children as usize];
            let missed = self.missed.get(children.layout as usize);
            let mut here = self.found[from..to].iter();
            if children.ty == NONE || !here.any(|f| has(missed, f.2.request)) {
                continue;
            }
            if self.lists[from].1 == NONE {
                let below = &mut self.writer_buf;
                below.clear();
                below.extend(self.found[from..to].iter().map(|f| f.2));
                // fragments that spread each other lead to one field many ways: once is enough
                below.sort_unstable();
                below.dedup();
                self.lists[from].1 = self.writers.id(below);
            }
            let id = self.lists[from].1;
            if self.seen.insert((children.layout, children.ty, id)) {
                let below = self.writers.lists[id as usize].clone();
                self.objects(children.layout, children.ty, &below);
            }
        }
        self.found.truncate(start);
        self.lists.truncate(start);
        tests.sort_unstable();
        tests.dedup();
        tests
    }

    /// Notes a field at the current object
    fn add(&mut self, key: Option<u32>, writes: bool, writer: Writer) {
        // a key the operation doesn't have is never read
        self.found.extend(key.map(|key| (key, writes, writer)));
    }

    /// Notes the field at `found[here]`, read under `cond`, unless a request its part waits for
    /// always writes it
    fn read(&mut self, cond: Option<std::num::NonZeroU32>, here: std::ops::Range<usize>) {
        let part = self.part(cond);
        let ready = self.ready.get(part);
        let writers = (self.found[here.clone()].iter())
            .filter(|f| f.1)
            .map(|f| (f.2.request, f.2.guards, f.2.sure));
        if writers.clone().all(|w| has(ready, w.0))
            || writers
                .clone()
                .any(|w| w.1 == ALWAYS && w.2 && has(ready, w.0))
        {
            return;
        }
        if self.lists[here.start].0 == NONE {
            self.write_buf.clear();
            self.write_buf.extend(writers);
            self.write_buf.sort_unstable();
            self.write_buf.dedup();
            self.lists[here.start].0 = self.writes.id(&self.write_buf);
        }
        let writes = self.lists[here.start].0;
        let writers = &self.writes.lists[writes as usize];
        let cond = cond.map_or(0, |c| c.get());
        if self.known.insert((cond, writes)) {
            // what `Missing::of` takes
            let vars: usize = writers.iter().map(|w| self.chains.get(w.1).len()).sum();
            let looks = writers.len() << vars.min(MAX_VARS);
            self.steps = self.steps.saturating_sub(looks);
            self.reads.push(Read {
                part,
                cond: cond as usize,
                writers: writers.clone(),
            });
        }
    }

    /// Notes the fields right below `node`, for an object of type `ty`
    fn fields(&mut self, node: u32, ty: TypeId, from: Writer) {
        let (s, p, op) = (self.s, self.p, self.p.op);
        for c in p.children(node) {
            self.steps = self.steps.saturating_sub(1);
            if self.steps == 0 {
                return;
            }
            // `None` for a condition that never holds
            let under = |walk: &mut Self, dirs, not| {
                let mut more = Chain::new();
                push_dirs(op, dirs, not, &mut more).then(|| walk.chains.and(from.guards, more))
            };
            let field = |guards| Writer {
                at: WriterAt::Selection(c),
                guards,
                ..from
            };
            let below = match p.nodes[c as usize].kind {
                SelectionKind::Field(f) | SelectionKind::Typed(f, _) => {
                    let f = &op.fields[f as usize];
                    if let Some(guards) = under(self, f.dirs, false) {
                        self.add(Some(f.key), true, field(guards));
                    }
                    None
                }
                SelectionKind::Added(name) => {
                    let key = op.keys.get(s.names.name(name));
                    self.add(key, true, field(from.guards));
                    None
                }
                SelectionKind::Root | SelectionKind::Req(_) => None,
                SelectionKind::Inline(i) => {
                    let i = &op.inlines[i as usize];
                    let on = i.cond.map_or(Some(NONE), |on| s.type_by_name(op.text(on)));
                    let fits = on.is_some_and(|on| self.fits(on, ty));
                    let guards = if fits {
                        under(self, i.dirs, false)
                    } else {
                        None
                    };
                    guards.map(|g| (c, g))
                }
                SelectionKind::On(on) => self.fits(on, ty).then_some((c, from.guards)),
                SelectionKind::Cond(dirs) => under(self, dirs, false).map(|g| (c, g)),
                SelectionKind::Not(dirs) => under(self, dirs, true).map(|g| (c, g)),
                SelectionKind::NoneOf(k) => {
                    let var = none_var(op, k);
                    let more = vec![Guard { var, want: true }];
                    Some((c, self.chains.and(from.guards, more)))
                }
                SelectionKind::Spread(v, spread) => {
                    let spread = &op.spreads[spread as usize];
                    let on = op.text(op.frags[spread.frag as usize].cond);
                    let fits = (s.type_by_name(on)).is_some_and(|on| self.fits(on, ty));
                    let guards = if fits {
                        under(self, spread.dirs, false)
                    } else {
                        None
                    };
                    guards.map(|g| (p.variants[v as usize].root, g))
                }
                SelectionKind::Shared(root, on) | SelectionKind::Unit(root, on) => {
                    self.fits(on, ty).then_some((root, from.guards))
                }
            };
            // a piece again under the same conditions adds nothing
            if let Some((n, guards)) = below {
                if n == c || self.pieces.insert((from.request, n, guards)) {
                    self.fields(n, ty, Writer { guards, ..from });
                }
            }
        }
    }
}
