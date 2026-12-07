//! Running a program for one client request. Synchronous: the caller sends the requests
//! `ready` gives it and hands each body back to `complete`, so the same code runs under the
//! router's transport, in benches and in tests.

use bytes::Bytes;
use fast_qp::lex::FxMap;
use fast_qp::schema::{Schema, TypeId, NONE};

use crate::executor::response::subgraph_response::{self as parse, parse_body};
use crate::fast_exec::program::{
    Alias, CtxVar, Path, Program, RepField, RequestKind, Step, TypeSplit, When, GROUP_WAVES,
    NO_CLASS, NO_FIELD, NO_SET,
};

/// A part's group value: copies for several waves, starting at the wave below the bit
const COPIES: u32 = 1 << 31;
use crate::executor::response::storage::{Arena, Cell};

/// One group of @fromContext values of a request sent in parts
#[derive(Default)]
struct Part {
    /// `,"name":value` per variable
    values: Vec<u8>,
    /// where each value is in `values`
    spans: Vec<(u32, u32)>,
    /// its entities' type, when `CtxReq::by_type` splits them by it
    rep: u32,
    /// the representations, comma-separated
    reps: Vec<u8>,
    count: u32,
    seen: FxMap<u64, u32>,
    /// (target block, entity index)
    targets: Vec<(u32, u32)>,
}

/// A subgraph request to send
pub struct Outgoing {
    pub request: u32,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Waiting,
    Sent,
    Done,
    /// Finished without being sent: its condition was off, or nothing to send
    Skipped,
}

/// A segment of a response path
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSeg<'a> {
    Key(&'a str),
    Index(usize),
}

/// What a subgraph body turned out to be
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    /// Read and merged; where its `errors` and `extensions` are in the body
    Done {
        errors: Option<(u32, u32)>,
        extensions: Option<(u32, u32)>,
    },
    /// Not JSON, or neither data nor errors: nothing merged
    Invalid,
}

pub struct Run<'p, 's> {
    pub(crate) program: &'p Program,
    pub(crate) schema: &'p Schema<'s>,
    pub(crate) arena: Arena,
    /// Client variables JSON
    variables: &'p [u8],
    pub(crate) root: Cell,
    left: usize,
    /// Everything else a run needs, kept with the pooled arena so a run allocates nothing
    pub(crate) s: Scratch,
}

/// The per-run buffers, pooled with the arena.
#[derive(Default)]
pub struct Scratch {
    /// Where each variable's value is in the client's variables
    var_spans: Vec<Option<(u32, u32)>>,
    values: Vec<bool>,
    pub(crate) cond_ok: Vec<bool>,
    state: Vec<State>,
    /// A mutation field made `data` null, nothing more is sent
    stopped: bool,
    /// unfinished dependencies per request
    waiting_on: Vec<u32>,
    /// entity targets of each sent request: per alias (target block, entity index)
    targets: Vec<Vec<Vec<(u32, u32)>>>,
    /// Errors so far, as JSON array elements separated by commas
    pub(crate) errors: Vec<u8>,
    /// How many errors `errors` has
    pub(crate) error_count: usize,
    seen: FxMap<u64, u32>,
    /// Entity reuse: source objects by representation fingerprint, (source << 32) | first
    sources: FxMap<u64, u64>,
    reuse_found: Vec<Cell>,
    /// Requests sent in parts (one per group of @fromContext values): (request, group) of
    /// each ticket past the requests, see `request_of`
    parts: Vec<(u32, u32)>,
    /// parts not back yet, per request
    parts_left: Vec<u32>,
    found: Vec<Cell>,
    frontier: Vec<Cell>,
    next: Vec<Cell>,
}

impl Scratch {
    pub fn clear(&mut self) {
        self.var_spans.clear();
        self.values.clear();
        self.cond_ok.clear();
        self.state.clear();
        self.stopped = false;
        self.waiting_on.clear();
        for t in &mut self.targets {
            t.clear();
        }
        self.errors.clear();
        self.error_count = 0;
        self.seen.clear();
        self.parts.clear();
        self.parts_left.clear();
        self.found.clear();
        self.frontier.clear();
        self.next.clear();
    }

    pub fn kept_bytes(&self) -> usize {
        self.errors.capacity()
            + (self.found.capacity() + self.frontier.capacity() + self.next.capacity()) * 16
    }
}

impl<'p, 's> Run<'p, 's> {
    /// `variables`: the client's `variables` JSON object (or empty).
    pub fn new(program: &'p Program, schema: &'p Schema<'s>, variables: &'p [u8]) -> Self {
        let n = program.requests.len();
        let mut arena = Arena::take();
        let mut s = std::mem::take(&mut arena.run);
        arena.guesses.resize(
            program.guesses as usize,
            crate::executor::response::storage::NO_GUESS,
        );
        s.var_spans.resize(program.vars.len(), None);
        s.cond_ok.resize(program.conds.len(), true);
        s.state.resize(n, State::Waiting);
        s.parts_left.resize(n, 1);
        s.waiting_on
            .extend(program.requests.iter().map(|r| r.deps.len() as u32));
        if s.targets.len() < n {
            s.targets.resize_with(n, Vec::new);
        }
        let mut run = Run {
            program,
            schema,
            arena,
            variables,
            root: Cell::Missing,
            left: n,
            s,
        };
        run.read_variables();
        run
    }

    fn read_variables(&mut self) {
        if !self.variables.is_empty() {
            let vars = &self.program.vars;
            let spans = &mut self.s.var_spans;
            parse::object_entries(self.variables, |key, start, end| {
                if let Some(i) = vars.iter().position(|v| v.name.as_bytes() == key) {
                    spans[i] = Some((start, end));
                }
            });
        }
        let variables = self.variables;
        let s = &mut self.s;
        s.values.extend(
            self.program
                .vars
                .iter()
                .zip(&s.var_spans)
                .map(|(v, span)| match span {
                    Some((a, b)) => &variables[*a as usize..*b as usize] == b"true",
                    None => v.default_bool.unwrap_or(false),
                }),
        );
        for (i, atoms) in self.program.conds.iter().enumerate() {
            s.cond_ok[i] = atoms.iter().all(|&(v, want)| s.values[v as usize] == want);
        }
    }

    fn holds(&self, when: &When) -> bool {
        match when {
            None => true,
            Some(ids) => ids.iter().any(|&c| self.s.cond_ok[c as usize]),
        }
    }

    pub fn is_done(&self) -> bool {
        self.left == 0
    }

    /// The requests that can go now, with their bodies. Requests with nothing to send are
    /// finished on the spot (and may make more ready).
    pub fn ready(&mut self, out: &mut Vec<Outgoing>) {
        let mut i = 0;
        while i < self.s.state.len() {
            if self.s.state[i] != State::Waiting || self.s.waiting_on[i] != 0 {
                i += 1;
                continue;
            }
            // a mutation stops at the field that made `data` null: the rest never run
            let next_field = !self.program.requests[i].root_cells.is_empty()
                && !self.program.requests[i].deps.is_empty();
            if next_field && !self.s.stopped {
                // the fields so far are final once everything not after this one is in
                if self.others_pending(i) {
                    i += 1;
                    continue;
                }
                if self.data_is_null() {
                    self.s.stopped = true;
                }
            }
            if !self.s.stopped && self.in_parts(i) {
                if self.prepare_parts(i as u32, out) {
                    self.s.state[i] = State::Sent;
                    i += 1;
                } else {
                    self.finish_request(i as u32);
                    i = 0;
                }
                continue;
            }
            let body = if self.s.stopped {
                None
            } else {
                self.prepare(i as u32)
            };
            match body {
                Some(body) => {
                    self.s.state[i] = State::Sent;
                    out.push(Outgoing {
                        request: i as u32,
                        body,
                    });
                    i += 1;
                }
                None => {
                    // finishing it can make an earlier one ready: look again from the start
                    self.finish_request(i as u32);
                    i = 0;
                }
            }
        }
    }

    /// Whether a request that doesn't wait on `i` (even through others) isn't finished yet.
    /// ponytail: a fixpoint over the requests per mutation field, fine for mutation sizes
    fn others_pending(&self, i: usize) -> bool {
        let requests = &self.program.requests;
        let mut after = vec![false; requests.len()];
        after[i] = true;
        let mut changed = true;
        while changed {
            changed = false;
            for (j, r) in requests.iter().enumerate() {
                if !after[j] && r.deps.iter().any(|&d| after[d as usize]) {
                    after[j] = true;
                    changed = true;
                }
            }
        }
        (0..requests.len())
            .any(|j| !after[j] && matches!(self.s.state[j], State::Waiting | State::Sent))
    }

    /// Whether the mutation fields done so far make `data` null
    fn data_is_null(&self) -> bool {
        let done = |cell: u16| {
            self.program
                .requests
                .iter()
                .enumerate()
                .any(|(j, r)| self.s.state[j] == State::Done && r.root_cells.contains(&cell))
        };
        crate::executor::projection::response::root_is_null(self, done)
    }

    fn finish_request(&mut self, i: u32) {
        let state = &mut self.s.state[i as usize];
        *state = if *state == State::Sent {
            State::Done
        } else {
            State::Skipped
        };
        self.left -= 1;
        for &j in self.program.requests[i as usize].dependents.iter() {
            self.s.waiting_on[j as usize] -= 1;
        }
    }

    /// The body of request `i`, `None` when there's nothing to send.
    fn prepare(&mut self, i: u32) -> Option<Vec<u8>> {
        let program = self.program;
        let r = &program.requests[i as usize];
        if !self.holds(&r.when) {
            return None;
        }
        let hint = r.body_hint.load(std::sync::atomic::Ordering::Relaxed) as usize;
        let mut body = Vec::with_capacity(hint.max(r.head.len()) + 64);
        body.extend_from_slice(&r.head);
        let mut comma = false;
        for &v in r.vars.iter() {
            let Some((a, b)) = self.s.var_spans[v as usize] else {
                continue;
            };
            if comma {
                body.push(b',');
            }
            comma = true;
            body.extend_from_slice(&program.vars[v as usize].json_key);
            body.extend_from_slice(&self.variables[a as usize..b as usize]);
        }
        if let RequestKind::Entities(aliases) = &r.kind {
            let mut targets = std::mem::take(&mut self.s.targets[i as usize]);
            targets.resize_with(aliases.len(), Vec::new);
            let mut any = false;
            // the alias whose walk is in `found`: aliases of one request often walk the same
            // paths, and nothing merges between them
            let mut walked: Option<&Alias> = None;
            for (a, alias) in aliases.iter().enumerate() {
                let mut t = std::mem::take(&mut targets[a]);
                t.clear();
                // every alias gets its variable, `[]` when it's off or has nothing: the text
                // declares them all non-null
                if comma {
                    body.push(b',');
                }
                comma = true;
                body.extend_from_slice(&alias.var_key);
                body.push(b'[');
                if self.holds(&alias.when) {
                    let same = walked.is_some_and(|w| w.paths == alias.paths);
                    walked = Some(alias);
                    if self.collect(alias, same, &mut body, &mut t) > 0 {
                        any = true;
                    }
                }
                body.push(b']');
                targets[a] = t;
            }
            self.s.targets[i as usize] = targets;
            if !any {
                return None;
            }
        }
        body.extend_from_slice(b"}}");
        r.body_hint
            .store(body.len() as u32, std::sync::atomic::Ordering::Relaxed);
        Some(body)
    }

    /// Finds the entity targets of an alias and writes their representations into `body`,
    /// each distinct one once. Returns how many it wrote.
    /// `walked`: `found` already holds what this alias's paths lead to.
    fn collect(
        &mut self,
        alias: &Alias,
        walked: bool,
        body: &mut Vec<u8>,
        targets: &mut Vec<(u32, u32)>,
    ) -> u32 {
        self.s.seen.clear();
        let mut found = std::mem::take(&mut self.s.found);
        if !walked {
            found.clear();
            for path in alias.paths.iter() {
                self.walk(path, &mut found);
            }
        }
        let mut count = 0u32;
        let typename = self.program.classes[alias.class as usize].typename;
        // never once something failed: what's in the response may be missing or partial
        let reuse = alias.reuse.as_deref().filter(|_| self.s.error_count == 0);
        if let Some(reuse) = reuse {
            self.index_sources(alias, reuse);
        }
        for &cell in &found {
            let Cell::Object { first, .. } = cell else {
                continue;
            };
            let name = self.typename(first, typename);
            let r = match name {
                Some(n) => alias
                    .reps
                    .iter()
                    .position(|r| r.names.iter().any(|t| &**t == n)),
                None if alias.reps.len() == 1 => Some(0),
                None => None,
            };
            let Some(r) = r else {
                continue;
            };
            let rep = &alias.reps[r];
            if !self.holds(&rep.when) {
                continue; // everything its type is asked here is switched off
            }
            // a duplicate is found by a hash of its cells, before writing anything
            let tn = match typename {
                NO_FIELD => Cell::Missing,
                t => self.arena.cells[(first + t as u32) as usize],
            };
            let Some(h) = self.fingerprint(&rep.fields, first, mix_cell(&self.arena, r as u64, tn))
            else {
                continue;
            };
            if let Some(reuse) = reuse {
                if let Some(&at) = self.s.sources.get(&h) {
                    let source = &reuse.sources[(at >> 32) as usize];
                    let from = at as u32;
                    for (&to, &cell) in reuse.copy.iter().zip(source.copy.iter()) {
                        self.arena.cells[(first + to as u32) as usize] =
                            self.arena.cells[(from + cell as u32) as usize];
                    }
                    continue;
                }
            }
            if let Some(&idx) = self.s.seen.get(&h) {
                targets.push((first, idx));
                continue;
            }
            let start = body.len();
            if count > 0 {
                body.push(b',');
            }
            body.extend_from_slice(b"{\"__typename\":");
            if !rep.send_as.is_empty() {
                body.extend_from_slice(&rep.send_as);
            } else if typename != NO_FIELD
                && self.arena.cells[(first + typename as u32) as usize] != Cell::Missing
            {
                let tn = self.arena.cells[(first + typename as u32) as usize];
                write_cell_raw(&self.arena, tn, body);
            } else if rep.types.len() == 1 {
                crate::fast_exec::program::json_string(body, self.schema.type_name(rep.types[0]));
            } else {
                body.truncate(start);
                continue;
            }
            if !self.write_fields(&rep.fields, first, body, true) {
                body.truncate(start);
                continue;
            }
            body.push(b'}');
            self.s.seen.insert(h, count);
            targets.push((first, count));
            count += 1;
        }
        self.s.found = found;
        count
    }

    /// Where entity `index` of an entity request's alias (`_entities`, or `_e<n>` when there are
    /// several) landed in the response: keys and list indexes from the root. For errors only,
    /// it walks the alias's paths again.
    pub fn entity_target_path(
        &self,
        ticket: u32,
        alias: &str,
        index: u32,
    ) -> Option<Vec<PathSeg<'p>>> {
        let (request, group) = self.part_of(ticket);
        let RequestKind::Entities(aliases) = &self.program.requests[request as usize].kind else {
            return None;
        };
        // copies of the aliases end in `_<k>`, the wave after the part's first
        let (alias, wave) = match group & COPIES {
            0 => (alias, group as usize),
            _ => {
                let (name, k) = alias.rsplit_once('_')?;
                (name, (group & !COPIES) as usize + k.parse::<usize>().ok()?)
            }
        };
        let a = match alias.strip_prefix("_e") {
            Some(n) if aliases.len() > 1 => n.parse::<usize>().ok()?,
            _ if alias == "_entities" => 0,
            _ => return None,
        };
        let at = if aliases[0].ctx.is_empty() {
            a
        } else {
            wave * aliases.len() + a
        };
        let targets = self.s.targets.get(request as usize)?.get(at)?;
        let &(first, _) = targets.iter().find(|t| t.1 == index)?;
        let mut path = Vec::new();
        for steps in aliases.get(a)?.paths.iter() {
            if self.find_path(self.root, steps, first, &mut path) {
                return Some(path);
            }
        }
        None
    }

    fn find_path(
        &self,
        cell: Cell,
        steps: &[crate::fast_exec::program::Step],
        target: u32,
        path: &mut Vec<PathSeg<'p>>,
    ) -> bool {
        match cell {
            Cell::List { start, len } => {
                for i in 0..len {
                    path.push(PathSeg::Index(i as usize));
                    if self.find_path(self.arena.items[(start + i) as usize], steps, target, path) {
                        return true;
                    }
                    path.pop();
                }
                false
            }
            Cell::Object { class, first } => {
                let Some((step, rest)) = steps.split_first() else {
                    return first == target;
                };
                if step.field == NO_FIELD {
                    return false;
                }
                let program = self.program;
                if step.on != NO_SET {
                    let tn = self.typename(first, program.classes[class as usize].typename);
                    let names = &program.type_sets[step.on as usize];
                    if !tn.is_some_and(|n| names.iter().any(|t| &**t == n)) {
                        return false;
                    }
                }
                path.push(PathSeg::Key(
                    program.classes[class as usize].keys[step.field as usize].name(),
                ));
                let v = self.arena.cells[(first + step.field as u32) as usize];
                if self.find_path(v, rest, target, path) {
                    return true;
                }
                path.pop();
                false
            }
            _ => false,
        }
    }

    /// Indexes the objects at the alias's reuse sources by the fingerprint its targets get. An
    /// object missing a copied field (a condition was off) isn't a source.
    fn index_sources(&mut self, alias: &Alias, reuse: &crate::fast_exec::program::Reuse) {
        self.s.sources.clear();
        let mut found = std::mem::take(&mut self.s.reuse_found);
        for (si, source) in reuse.sources.iter().enumerate() {
            found.clear();
            self.walk(&source.path, &mut found);
            for &cell in &found {
                let Cell::Object { first, .. } = cell else {
                    continue;
                };
                let complete = source
                    .copy
                    .iter()
                    .all(|&c| self.arena.cells[(first + c as u32) as usize] != Cell::Missing);
                if !complete {
                    continue;
                }
                let name = self.typename(first, source.typename);
                let r = match name {
                    Some(n) => alias
                        .reps
                        .iter()
                        .position(|r| r.names.iter().any(|t| &**t == n)),
                    None => None,
                };
                let Some(r) = r else {
                    continue;
                };
                let tn = self.arena.cells[(first + source.typename as u32) as usize];
                let Some(h) =
                    self.fingerprint(&source.reps[r], first, mix_cell(&self.arena, r as u64, tn))
                else {
                    continue;
                };
                self.s
                    .sources
                    .entry(h)
                    .or_insert(((si as u64) << 32) | first as u64);
            }
        }
        self.s.reuse_found = found;
    }

    /// The value of rep field `f` in the object at `first`: its own cell, else the first of
    /// its aliased ones that's there (`RepField::alts`).
    #[inline]
    fn rep_cell(&self, f: &RepField, first: u32) -> Cell {
        if f.field == NO_FIELD {
            return Cell::Missing;
        }
        let cell = self.arena.cells[(first + f.field as u32) as usize];
        if cell != Cell::Missing || f.alts.is_empty() {
            return cell;
        }
        f.alts
            .iter()
            .map(|&a| self.arena.cells[(first + a as u32) as usize])
            .find(|c| *c != Cell::Missing)
            .unwrap_or(Cell::Missing)
    }

    /// Writes `,"name":value` for each field; `false` when one is missing or null.
    fn write_fields(
        &self,
        fields: &[RepField],
        first: u32,
        body: &mut Vec<u8>,
        comma: bool,
    ) -> bool {
        let mut comma = comma;
        for f in fields {
            let cell = self.rep_cell(f, first);
            if matches!(cell, Cell::Missing | Cell::Null) && !f.nullable {
                return false;
            }
            if comma {
                body.push(b',');
            }
            comma = true;
            body.extend_from_slice(&f.out);
            if !self.write_rep_value(f, cell, body) {
                return false;
            }
        }
        true
    }

    fn write_rep_value(&self, f: &RepField, cell: Cell, body: &mut Vec<u8>) -> bool {
        match cell {
            Cell::Object { class, first } if !f.fields.is_empty() || f.typename => {
                body.push(b'{');
                let mut comma = false;
                let tn_field = self.program.classes[class as usize].typename;
                if f.typename {
                    if tn_field == NO_FIELD {
                        return false;
                    }
                    body.extend_from_slice(b"\"__typename\":");
                    write_cell_raw(
                        &self.arena,
                        self.arena.cells[(first + tn_field as u32) as usize],
                        body,
                    );
                    comma = true;
                }
                if !self.write_fields(&f.fields, first, body, comma) {
                    return false;
                }
                if !f.on.is_empty() {
                    let ty = self.type_of(first, tn_field);
                    for (types, fields) in f.on.iter() {
                        if types.binary_search(&ty).is_ok()
                            && !self.write_fields(fields, first, body, true)
                        {
                            return false;
                        }
                    }
                }
                body.push(b'}');
                true
            }
            Cell::List { start, len } => {
                body.push(b'[');
                for i in 0..len {
                    if i > 0 {
                        body.push(b',');
                    }
                    let item = self.arena.items[(start + i) as usize];
                    if !self.write_rep_value(f, item, body) {
                        return false;
                    }
                }
                body.push(b']');
                true
            }
            cell => {
                write_cell_raw(&self.arena, cell, body);
                true
            }
        }
    }

    /// A hash of what `write_fields` writes for these fields, without writing it, mixed into
    /// `h`. `None` where `write_fields` fails.
    fn fingerprint(&self, fields: &[RepField], first: u32, mut h: u64) -> Option<u64> {
        for f in fields {
            let cell = self.rep_cell(f, first);
            if matches!(cell, Cell::Missing | Cell::Null) && !f.nullable {
                return None;
            }
            h = self.fingerprint_value(f, cell, h)?;
        }
        Some(h)
    }

    /// `fingerprint` of what `write_rep_value` writes
    fn fingerprint_value(&self, f: &RepField, cell: Cell, h: u64) -> Option<u64> {
        match cell {
            Cell::Object { class, first } if !f.fields.is_empty() || f.typename => {
                let tn_field = self.program.classes[class as usize].typename;
                let mut h = mix(h, 1);
                if f.typename {
                    if tn_field == NO_FIELD {
                        return None;
                    }
                    let tn = self.arena.cells[(first + tn_field as u32) as usize];
                    h = mix_cell(&self.arena, h, tn);
                }
                h = self.fingerprint(&f.fields, first, h)?;
                if !f.on.is_empty() {
                    let ty = self.type_of(first, tn_field);
                    for (types, fields) in f.on.iter() {
                        if types.binary_search(&ty).is_ok() {
                            h = self.fingerprint(fields, first, h)?;
                        }
                    }
                }
                Some(mix(h, 2))
            }
            Cell::List { start, len } => {
                let mut h = mix(h, 3 + len as u64);
                for i in 0..len {
                    let item = self.arena.items[(start + i) as usize];
                    h = self.fingerprint_value(f, item, h)?;
                }
                Some(h)
            }
            cell => Some(mix_cell(&self.arena, h, cell)),
        }
    }

    /// The `__typename` of the object at `first`, quotes and all
    #[inline]
    pub(crate) fn typename(&self, first: u32, typename: u16) -> Option<&[u8]> {
        if typename == NO_FIELD {
            return None;
        }
        self.arena
            .raw(self.arena.cells[(first + typename as u32) as usize])
    }

    /// The type of the object at `first` from its `__typename` cell, `NONE` when unknown
    pub(crate) fn type_of(&self, first: u32, typename: u16) -> TypeId {
        if typename == NO_FIELD {
            return NONE;
        }
        let cell = self.arena.cells[(first + typename as u32) as usize];
        let Some(name) = self.arena.plain_str(cell) else {
            return NONE;
        };
        std::str::from_utf8(name)
            .ok()
            .and_then(|n| self.schema.type_by_name(n))
            .unwrap_or(NONE)
    }

    /// The objects at the end of `path`, lists flattened, into `out`.
    fn walk(&mut self, path: &Path, out: &mut Vec<Cell>) {
        let mut frontier = std::mem::take(&mut self.s.frontier);
        let mut next = std::mem::take(&mut self.s.next);
        frontier.clear();
        frontier.push(self.root);
        for step in path.iter() {
            next.clear();
            for &cell in &frontier {
                self.step(cell, step.on, step.field, &mut next);
            }
            std::mem::swap(&mut frontier, &mut next);
            if frontier.is_empty() {
                break;
            }
        }
        if path.iter().any(|s| s.field == NO_FIELD) {
            frontier.clear();
        }
        for &cell in &frontier {
            flatten(&self.arena, cell, out);
        }
        self.s.frontier = frontier;
        self.s.next = next;
    }

    fn step(&self, cell: Cell, on: u32, field: u16, out: &mut Vec<Cell>) {
        match cell {
            Cell::Object { class, first } => {
                if field == NO_FIELD {
                    return;
                }
                if on != NO_SET {
                    let tn = self.typename(first, self.program.classes[class as usize].typename);
                    let names = &self.program.type_sets[on as usize];
                    if !tn.is_some_and(|n| names.iter().any(|t| &**t == n)) {
                        return;
                    }
                }
                let v = self.arena.cells[(first + field as u32) as usize];
                flatten(&self.arena, v, out);
            }
            Cell::List { start, len } => {
                for i in 0..len {
                    let item = self.arena.items[(start + i) as usize];
                    self.step(item, on, field, out);
                }
            }
            _ => {}
        }
    }

    /// Hands back the body of request `i`.
    /// Hands back the body of request `i`. Its errors are the caller's to add (it knows how
    /// the client wants them), see `Completion`.
    pub fn complete(&mut self, ticket: u32, body: Bytes) -> Completion {
        let program = self.program;
        let (i, group) = self.part_of(ticket);
        let r = &program.requests[i as usize];
        let class = match &r.ctx {
            Some(ctx) if group & COPIES != 0 => ctx.class,
            _ => r.class,
        };
        let done = match parse_body(
            &mut self.arena,
            &program.classes,
            &program.widths,
            class,
            &body,
        ) {
            // no data and no errors isn't a GraphQL response
            Some(parsed)
                if parsed.errors.is_none() && matches!(parsed.data, Cell::Missing | Cell::Null) =>
            {
                Completion::Invalid
            }
            Some(parsed) => {
                self.merge(i, group, parsed.data);
                Completion::Done {
                    errors: parsed.errors,
                    extensions: parsed.extensions,
                }
            }
            None => Completion::Invalid,
        };
        self.finish_part(i);
        done
    }

    /// Request `ticket` failed without a body.
    pub fn fail(&mut self, ticket: u32, message: &str) {
        let (i, _) = self.part_of(ticket);
        self.add_error(i, message);
        self.finish_part(i);
    }

    /// Request `ticket` failed with this error, a JSON object the caller wrote.
    pub fn fail_with(&mut self, ticket: u32, error: &[u8]) {
        let (i, _) = self.part_of(ticket);
        self.error(error);
        self.finish_part(i);
    }

    /// The request an `Outgoing::request` ticket is for. Requests sent in parts (one per
    /// group of @fromContext values) get one ticket per part.
    pub fn request_of(&self, ticket: u32) -> u32 {
        self.part_of(ticket).0
    }

    fn part_of(&self, ticket: u32) -> (u32, u32) {
        let n = self.program.requests.len() as u32;
        if ticket < n {
            return (ticket, 0);
        }
        self.s.parts[(ticket - n) as usize]
    }

    fn finish_part(&mut self, i: u32) {
        let left = &mut self.s.parts_left[i as usize];
        *left -= 1;
        if *left == 0 {
            self.finish_request(i);
        }
    }

    /// Whether request `i` has @fromContext values: sent in parts, see `prepare_parts`
    #[inline]
    fn in_parts(&self, i: usize) -> bool {
        match &self.program.requests[i].kind {
            RequestKind::Entities(aliases) => !aliases[0].ctx.is_empty(),
            _ => false,
        }
    }

    /// Sends request `i`, an entity request with @fromContext values (see `CtxReq`): each
    /// alias's entities grouped by their values, a wave per group. `false` when there's
    /// nothing to send.
    #[cold]
    #[inline(never)]
    fn prepare_parts(&mut self, i: u32, out: &mut Vec<Outgoing>) -> bool {
        let program = self.program;
        let r = &program.requests[i as usize];
        let (RequestKind::Entities(aliases), Some(ctx)) = (&r.kind, &r.ctx) else {
            return false;
        };
        if !self.holds(&r.when) {
            return false;
        }
        let by_type = &ctx.by_type[..];
        let per: Vec<Vec<Part>> = aliases
            .iter()
            .map(|a| self.ctx_groups(a, by_type))
            .collect();
        let waves = per.iter().map(Vec::len).max().unwrap_or(0);
        if waves == 0 {
            return false;
        }
        // the client's variables, the same in every request
        let mut client = Vec::new();
        for &v in r.vars.iter() {
            let Some((a, b)) = self.s.var_spans[v as usize] else {
                continue;
            };
            client.push(b',');
            client.extend_from_slice(&program.vars[v as usize].json_key);
            client.extend_from_slice(&self.variables[a as usize..b as usize]);
        }
        let n_aliases = aliases.len();
        let mut targets = vec![Vec::new(); waves * n_aliases];
        let mut sends: Vec<(u32, Vec<u8>)> = Vec::new();
        let per_request = if ctx.one_per_wave { 1 } else { GROUP_WAVES };
        let mut w0 = 0;
        while w0 < waves {
            let n = per_request.min(waves - w0);
            let mut vars = client.clone();
            let mut head = &r.head[..];
            for w in w0..w0 + n {
                let suffix = (n > 1).then_some(w - w0);
                for (a, alias) in aliases.iter().enumerate() {
                    let part = per[a].get(w);
                    let only = match part {
                        Some(p) if !by_type.is_empty() => {
                            let (_, h, vars) = &by_type[p.rep as usize];
                            head = h;
                            Some(&vars[..])
                        }
                        _ => None,
                    };
                    write_wave_vars(&mut vars, alias, part, suffix, only);
                }
            }
            let mut body = if n > 1 {
                let mut body = b"{\"query\":".to_vec();
                crate::fast_exec::program::json_string(&mut body, &ctx.text(n));
                body.extend_from_slice(b",\"variables\":{");
                body
            } else {
                head.to_vec()
            };
            body.extend_from_slice(vars.get(1..).unwrap_or_default());
            body.extend_from_slice(b"}}");
            sends.push((if n > 1 { w0 as u32 | COPIES } else { w0 as u32 }, body));
            w0 += n;
        }
        for (a, groups) in per.into_iter().enumerate() {
            for (w, part) in groups.into_iter().enumerate() {
                targets[w * n_aliases + a] = part.targets;
            }
        }
        self.s.targets[i as usize] = targets;
        self.s.parts_left[i as usize] = sends.len() as u32;
        let n = program.requests.len() as u32;
        for (group, body) in sends {
            self.s.parts.push((i, group));
            out.push(Outgoing {
                request: n + self.s.parts.len() as u32 - 1,
                body,
            });
        }
        true
    }

    /// The entities of `alias` grouped by their @fromContext values, in first-seen order;
    /// none when it doesn't run.
    fn ctx_groups(&mut self, alias: &Alias, by_type: &[TypeSplit]) -> Vec<Part> {
        if !self.holds(&alias.when) {
            return Vec::new();
        }
        // the entities with their ancestors
        let mut found: Vec<(u32, u32, u32)> = Vec::new();
        let mut ancs: Vec<Cell> = Vec::new();
        let mut chain: Vec<Cell> = Vec::new();
        for (pi, path) in alias.paths.iter().enumerate() {
            let vars = &alias.ctx[pi];
            self.walk_anc(
                self.root, path, 0, &mut chain, vars, pi as u32, &mut found, &mut ancs,
            );
        }
        let typename = self.program.classes[alias.class as usize].typename;
        let mut by_values: FxMap<Vec<u8>, usize> = FxMap::default();
        let mut groups: Vec<Part> = Vec::new();
        let mut values = Vec::new();
        let mut spans = Vec::new();
        for &(first, pi, start) in &found {
            values.clear();
            spans.clear();
            for (v, var) in alias.ctx[pi as usize].iter().enumerate() {
                values.push(b',');
                values.extend_from_slice(&var.json_key);
                let at = values.len() as u32;
                let anc = ancs[start as usize + v];
                if !var
                    .sources
                    .iter()
                    .any(|s| self.ctx_value(anc, s, &mut values))
                {
                    values.extend_from_slice(b"null");
                }
                spans.push((at, values.len() as u32));
            }
            let rep = if !by_type.is_empty() {
                let r = self.split_type(by_type, typename, first);
                values.extend_from_slice(&r.to_le_bytes());
                r
            } else {
                0
            };
            let g = match by_values.get(&values) {
                Some(&g) => g,
                None => {
                    by_values.insert(values.clone(), groups.len());
                    groups.push(Part {
                        values: values.clone(),
                        spans: spans.clone(),
                        rep,
                        ..Part::default()
                    });
                    groups.len() - 1
                }
            };
            let part = &mut groups[g];
            let at = self.part_rep(
                alias,
                typename,
                first,
                &mut part.reps,
                part.count,
                &mut part.seen,
            );
            if let Some(idx) = at {
                if idx == part.count {
                    part.count += 1;
                }
                part.targets.push((first, idx));
            }
        }
        groups.retain(|g| g.count > 0);
        groups
    }

    /// The index in `by_type` of the entity at `first`'s type (0 when it isn't there)
    fn split_type(&self, by_type: &[TypeSplit], typename: u16, first: u32) -> u32 {
        let Some(n) = self.typename(first, typename) else {
            return 0;
        };
        by_type.iter().position(|(t, _, _)| &**t == n).unwrap_or(0) as u32
    }

    /// `collect`'s work for one entity of a request sent in parts: writes its representation
    /// into `reps` unless the same one is there. Its index there, `None` when it can't be sent.
    /// ponytail: the same as `collect`'s loop body (without entity reuse), apart so that one
    /// stays as it is
    fn part_rep(
        &mut self,
        alias: &Alias,
        typename: u16,
        first: u32,
        reps: &mut Vec<u8>,
        count: u32,
        seen: &mut FxMap<u64, u32>,
    ) -> Option<u32> {
        let name = self.typename(first, typename);
        let r = match name {
            Some(n) => alias
                .reps
                .iter()
                .position(|r| r.names.iter().any(|t| &**t == n)),
            None if alias.reps.len() == 1 => Some(0),
            None => None,
        }?;
        let rep = &alias.reps[r];
        if !self.holds(&rep.when) {
            return None;
        }
        let tn = match typename {
            NO_FIELD => Cell::Missing,
            t => self.arena.cells[(first + t as u32) as usize],
        };
        let h = self.fingerprint(&rep.fields, first, mix_cell(&self.arena, r as u64, tn))?;
        if let Some(&idx) = seen.get(&h) {
            return Some(idx);
        }
        let start = reps.len();
        if count > 0 {
            reps.push(b',');
        }
        reps.extend_from_slice(b"{\"__typename\":");
        if !rep.send_as.is_empty() {
            reps.extend_from_slice(&rep.send_as);
        } else if tn != Cell::Missing {
            write_cell_raw(&self.arena, tn, reps);
        } else if rep.types.len() == 1 {
            crate::fast_exec::program::json_string(reps, self.schema.type_name(rep.types[0]));
        } else {
            reps.truncate(start);
            return None;
        }
        if !self.write_fields(&rep.fields, first, reps, true) {
            reps.truncate(start);
            return None;
        }
        reps.push(b'}');
        seen.insert(h, count);
        Some(count)
    }

    /// `walk`, keeping for each entity the ancestors `vars` read from: pushes
    /// (entity, `pi`, where its ancestors start in `ancs`).
    #[allow(clippy::too_many_arguments)]
    fn walk_anc(
        &self,
        cell: Cell,
        path: &[Step],
        k: usize,
        chain: &mut Vec<Cell>,
        vars: &[CtxVar],
        pi: u32,
        found: &mut Vec<(u32, u32, u32)>,
        ancs: &mut Vec<Cell>,
    ) {
        match cell {
            Cell::List { start, len } => {
                for j in 0..len {
                    let item = self.arena.items[(start + j) as usize];
                    self.walk_anc(item, path, k, chain, vars, pi, found, ancs);
                }
            }
            Cell::Object { class, first } => {
                chain.truncate(k);
                chain.push(cell);
                if k == path.len() {
                    found.push((first, pi, ancs.len() as u32));
                    for v in vars {
                        ancs.push(
                            chain
                                .get(v.depth as usize)
                                .copied()
                                .unwrap_or(Cell::Missing),
                        );
                    }
                    return;
                }
                let step = path[k];
                if step.field == NO_FIELD || !self.is_in(class, first, step.on) {
                    return;
                }
                let next = self.arena.cells[(first + step.field as u32) as usize];
                self.walk_anc(next, path, k + 1, chain, vars, pi, found, ancs);
            }
            _ => {}
        }
    }

    /// Whether the object is of a type in set `on` (`NO_SET`: any)
    fn is_in(&self, class: u32, first: u32, on: u32) -> bool {
        if on == NO_SET {
            return true;
        }
        let tn = self.typename(first, self.program.classes[class as usize].typename);
        let names = &self.program.type_sets[on as usize];
        tn.is_some_and(|n| names.iter().any(|t| &**t == n))
    }

    /// Writes the value at `steps` from `cell` (lists element by element). `false` when it
    /// doesn't lead anywhere (missing field, another type).
    /// ponytail: an object value is written as null; the selections seen end at leaves
    fn ctx_value(&self, cell: Cell, steps: &[Step], out: &mut Vec<u8>) -> bool {
        match cell {
            Cell::Missing => false,
            Cell::Null => {
                out.extend_from_slice(b"null");
                true
            }
            Cell::List { start, len } if !steps.is_empty() => {
                out.push(b'[');
                for j in 0..len {
                    if j > 0 {
                        out.push(b',');
                    }
                    let item = self.arena.items[(start + j) as usize];
                    if !self.ctx_value(item, steps, out) {
                        out.extend_from_slice(b"null");
                    }
                }
                out.push(b']');
                true
            }
            _ if steps.is_empty() => {
                write_cell_raw(&self.arena, cell, out);
                true
            }
            Cell::Object { class, first } => {
                let step = steps[0];
                if step.field == NO_FIELD || !self.is_in(class, first, step.on) {
                    return false;
                }
                let next = self.arena.cells[(first + step.field as u32) as usize];
                self.ctx_value(next, &steps[1..], out)
            }
            _ => false,
        }
    }

    /// Adds an error, a JSON object the caller wrote.
    pub fn error(&mut self, error: &[u8]) {
        if !self.s.errors.is_empty() {
            self.s.errors.push(b',');
        }
        self.s.errors.extend_from_slice(error);
        self.s.error_count += 1;
    }

    fn merge(&mut self, i: u32, group: u32, data: Cell) {
        let program = self.program;
        let r = &program.requests[i as usize];
        let Cell::Object {
            first: data_first, ..
        } = data
        else {
            return;
        };
        match &r.kind {
            RequestKind::Root => {
                if self.root == Cell::Missing {
                    self.root = data;
                } else if let Some(v) = self.arena.merge(&program.widths, self.root, data) {
                    self.root = v;
                }
            }
            RequestKind::Query(path) => {
                let mut found = std::mem::take(&mut self.s.found);
                found.clear();
                self.walk(path, &mut found);
                for &cell in &found {
                    let _ = self.arena.merge(&program.widths, cell, data);
                }
                self.s.found = found;
            }
            RequestKind::Entities(aliases) => {
                // with @fromContext values the targets are per wave and alias, see
                // `prepare_parts`
                let n = aliases.len();
                let (w0, copies) = match r.ctx {
                    Some(_) if group & COPIES != 0 => ((group & !COPIES) as usize, GROUP_WAVES),
                    Some(_) => (group as usize, 1),
                    None => (0, 1),
                };
                for k in 0..copies * n {
                    let (a, alias) = (k % n, &aliases[k % n]);
                    let at = if r.ctx.is_some() {
                        (w0 + k / n) * n + a
                    } else {
                        a
                    };
                    let Some(targets) = self.s.targets[i as usize].get(at) else {
                        continue;
                    };
                    let field = if copies > 1 {
                        k as u32
                    } else {
                        alias.field as u32
                    };
                    let list = self.arena.cells[(data_first + field) as usize];
                    let Cell::List { start, len } = list else {
                        continue;
                    };
                    let width = program.widths[alias.class as usize];
                    for &(target, idx) in targets {
                        if idx >= len {
                            continue;
                        }
                        let item = self.arena.items[(start + idx) as usize];
                        if let Cell::Object { first, class } = item {
                            if class == alias.class && first != target {
                                self.arena
                                    .merge_object(&program.widths, width, target, first);
                            }
                        }
                    }
                }
            }
        }
    }

    fn add_error(&mut self, i: u32, message: &str) {
        let sg = &self.program.requests[i as usize].sg_name;
        if !self.s.errors.is_empty() {
            self.s.errors.push(b',');
        }
        self.s.error_count += 1;
        self.s.errors.extend_from_slice(b"{\"message\":");
        crate::fast_exec::program::json_string(&mut self.s.errors, message);
        self.s.errors.extend_from_slice(
            b",\"extensions\":{\"code\":\"SUBGRAPH_REQUEST_FAILURE\",\"serviceName\":",
        );
        crate::fast_exec::program::json_string(&mut self.s.errors, sg);
        self.s.errors.extend_from_slice(b"}}");
    }

    /// Writes the client response and gives the arena back.
    /// The client response, and how many errors it has.
    pub fn finish(self) -> (Vec<u8>, usize) {
        self.finish_with(&[])
    }

    /// `finish` with the response's `extensions`, a JSON object (none when empty).
    pub fn finish_with(mut self, extensions: &[u8]) -> (Vec<u8>, usize) {
        let hint = self
            .program
            .output_hint
            .load(std::sync::atomic::Ordering::Relaxed) as usize;
        // slack for the writer's word copies past the end, so the last one doesn't double it
        let mut out = Vec::with_capacity(hint + 64);
        // no root data: the root fields are written as missing (null, or nothing when skipped)
        if !matches!(self.root, Cell::Object { .. }) {
            let class = self.program.root_class;
            let first = self
                .arena
                .object(self.program.widths[class as usize] as usize);
            self.root = Cell::Object { class, first };
        }
        let error_count =
            crate::executor::projection::response::response(&mut self, extensions, &mut out);
        self.program
            .output_hint
            .store(out.len() as u32, std::sync::atomic::Ordering::Relaxed);
        let mut arena = std::mem::take(&mut self.arena);
        arena.run = std::mem::take(&mut self.s);
        arena.give_back();
        (out, error_count)
    }
}

/// The objects in `cell`, lists flattened, into `out`
#[inline]
fn flatten(arena: &Arena, cell: Cell, out: &mut Vec<Cell>) {
    match cell {
        Cell::Object { .. } => out.push(cell),
        Cell::List { start, len } => {
            let items = arena.list(start, len);
            out.reserve(items.len());
            for &item in items {
                match item {
                    Cell::Object { .. } => out.push(item),
                    Cell::List { .. } => flatten_nested(arena, item, out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

#[inline(never)]
fn flatten_nested(arena: &Arena, cell: Cell, out: &mut Vec<Cell>) {
    flatten(arena, cell, out)
}

#[inline]
pub(crate) fn write_cell_raw(arena: &Arena, cell: Cell, out: &mut Vec<u8>) {
    match cell {
        Cell::Missing | Cell::Null => out.extend_from_slice(b"null"),
        Cell::True => out.extend_from_slice(b"true"),
        Cell::False => out.extend_from_slice(b"false"),
        Cell::Raw(span) => crate::executor::projection::response::put(out, arena.json(span)),
        // a list of scalars, or a custom scalar that's an array
        Cell::List { start, len } => {
            out.push(b'[');
            for i in 0..len {
                if i > 0 {
                    out.push(b',');
                }
                write_cell_raw(arena, arena.items[(start + i) as usize], out);
            }
            out.push(b']');
        }
        // objects in a key are written by their fields, see `write_rep_value`
        Cell::Object { .. } => out.extend_from_slice(b"null"),
    }
}

#[inline]
fn mix(h: u64, v: u64) -> u64 {
    let x = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^ (x >> 29)
}

/// Mixes in what `write_cell_raw` writes for `cell`
#[inline]
fn mix_cell(arena: &Arena, h: u64, cell: Cell) -> u64 {
    match cell {
        Cell::Raw(span) => mix(h, hash(arena.json(span))),
        Cell::True => mix(h, 5),
        Cell::False => mix(h, 6),
        Cell::List { start, len } => mix_list(arena, h, start, len),
        _ => mix(h, 7),
    }
}

/// Lists in keys are rare: kept out of `mix_cell` so that one stays inlined
#[cold]
#[inline(never)]
fn mix_list(arena: &Arena, h: u64, start: u32, len: u32) -> u64 {
    let mut h = mix(h, 8 + len as u64);
    for i in 0..len {
        h = mix_cell(arena, h, arena.items[(start + i) as usize]);
    }
    h
}

/// FNV-1a over 8 byte words
fn hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let (chunks, rest) = bytes.as_chunks::<8>();
    for c in chunks {
        h = (h ^ u64::from_le_bytes(*c)).wrapping_mul(0x100000001b3);
    }
    for &b in rest {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    h ^ bytes.len() as u64
}

#[allow(dead_code)]
const _: u32 = NO_CLASS;

/// `,"name":value` of `alias`'s @fromContext variables and representations in one wave, each
/// name with `_{suffix}` when there are copies. Without a group: null values, no entities.
fn write_wave_vars(
    out: &mut Vec<u8>,
    alias: &Alias,
    part: Option<&Part>,
    suffix: Option<usize>,
    only: Option<&[u16]>,
) {
    let key = |out: &mut Vec<u8>, json_key: &[u8]| {
        out.push(b',');
        match suffix {
            // `"name":` → `"name_3":`
            Some(w) => {
                out.extend_from_slice(&json_key[..json_key.len() - 2]);
                out.push(b'_');
                out.extend_from_slice(w.to_string().as_bytes());
                out.extend_from_slice(b"\":");
            }
            None => out.extend_from_slice(json_key),
        }
    };
    let vars = alias.ctx.first().map_or(&[][..], |v| &v[..]);
    for (k, var) in vars.iter().enumerate() {
        if only.is_some_and(|o| !o.contains(&(k as u16))) {
            continue;
        }
        key(out, &var.json_key);
        match part.and_then(|p| {
            p.spans
                .get(k)
                .map(|&(a, b)| &p.values[a as usize..b as usize])
        }) {
            Some(v) => out.extend_from_slice(v),
            None => out.extend_from_slice(b"null"),
        }
    }
    key(out, &alias.var_key);
    out.push(b'[');
    if let Some(p) = part {
        out.extend_from_slice(&p.reps);
    }
    out.push(b']');
}
