//! Running a program for one client request. Synchronous: the caller sends the requests
//! `ready` gives it and hands each body back to `complete`, so the same code runs under the
//! router's transport, in benches and in tests.

use bytes::Bytes;
use fast_qp::lex::FxMap;
use fast_qp::schema::{Schema, TypeId, NONE};

use crate::parse::{self, parse_body};
use crate::program::{Alias, Path, Program, RepField, RequestKind, When, NO_CLASS, NO_FIELD};
use crate::store::{Arena, Cell};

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
}

pub struct Run<'p, 's> {
    pub(crate) program: &'p Program,
    pub(crate) schema: &'p Schema<'s>,
    pub(crate) arena: Arena,
    /// Client variables JSON and where each variable's value is in it
    variables: &'p [u8],
    var_spans: Vec<Option<(u32, u32)>>,
    pub(crate) cond_ok: Vec<bool>,
    pub(crate) root: Cell,
    state: Vec<State>,
    /// unfinished dependencies per request
    waiting_on: Vec<u32>,
    /// entity targets of each sent request: per alias (target block, entity index)
    targets: Vec<Vec<Vec<(u32, u32)>>>,
    /// Errors so far, as JSON array elements separated by commas
    pub(crate) errors: Vec<u8>,
    left: usize,
    seen: FxMap<u64, u32>,
    found: Vec<Cell>,
    frontier: Vec<Cell>,
}

impl<'p, 's> Run<'p, 's> {
    /// `variables`: the client's `variables` JSON object (or empty).
    pub fn new(program: &'p Program, schema: &'p Schema<'s>, variables: &'p [u8]) -> Self {
        let n = program.requests.len();
        let mut run = Run {
            program,
            schema,
            arena: Arena::take(),
            variables,
            var_spans: vec![None; program.vars.len()],
            cond_ok: vec![true; program.conds.len()],
            root: Cell::Missing,
            state: vec![State::Waiting; n],
            waiting_on: program
                .requests
                .iter()
                .map(|r| r.deps.len() as u32)
                .collect(),
            targets: (0..n).map(|_| Vec::new()).collect(),
            errors: Vec::new(),
            left: n,
            seen: FxMap::default(),
            found: Vec::new(),
            frontier: Vec::new(),
        };
        run.read_variables();
        run
    }

    fn read_variables(&mut self) {
        if !self.variables.is_empty() {
            let vars = &self.program.vars;
            let spans = &mut self.var_spans;
            parse::object_entries(self.variables, |key, start, end| {
                if let Some(i) = vars.iter().position(|v| v.name.as_bytes() == key) {
                    spans[i] = Some((start, end));
                }
            });
        }
        let values: Vec<bool> = self
            .program
            .vars
            .iter()
            .zip(&self.var_spans)
            .map(|(v, span)| match span {
                Some((a, b)) => &self.variables[*a as usize..*b as usize] == b"true",
                None => v.default_bool.unwrap_or(false),
            })
            .collect();
        for (i, atoms) in self.program.conds.iter().enumerate() {
            self.cond_ok[i] = atoms.iter().all(|&(v, want)| values[v as usize] == want);
        }
    }

    fn holds(&self, when: &When) -> bool {
        match when {
            None => true,
            Some(ids) => ids.iter().any(|&c| self.cond_ok[c as usize]),
        }
    }

    pub fn is_done(&self) -> bool {
        self.left == 0
    }

    /// The requests that can go now, with their bodies. Requests with nothing to send are
    /// finished on the spot (and may make more ready).
    pub fn ready(&mut self, out: &mut Vec<Outgoing>) {
        let mut i = 0;
        while i < self.state.len() {
            if self.state[i] != State::Waiting || self.waiting_on[i] != 0 {
                i += 1;
                continue;
            }
            match self.prepare(i as u32) {
                Some(body) => {
                    self.state[i] = State::Sent;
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

    fn finish_request(&mut self, i: u32) {
        self.state[i as usize] = State::Done;
        self.left -= 1;
        let program = self.program;
        for (j, r) in program.requests.iter().enumerate() {
            if r.deps.contains(&i) {
                self.waiting_on[j] -= 1;
            }
        }
    }

    /// The body of request `i`, `None` when there's nothing to send.
    fn prepare(&mut self, i: u32) -> Option<Vec<u8>> {
        let program = self.program;
        let r = &program.requests[i as usize];
        if !self.holds(&r.when) {
            return None;
        }
        let mut body = Vec::with_capacity(r.head.len() + 256);
        body.extend_from_slice(&r.head);
        let mut comma = false;
        for &v in r.vars.iter() {
            let Some((a, b)) = self.var_spans[v as usize] else {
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
            let mut targets = Vec::with_capacity(aliases.len());
            let mut any = false;
            for alias in aliases.iter() {
                let mut t = Vec::new();
                if self.holds(&alias.when) {
                    if comma {
                        body.push(b',');
                    }
                    let mark = body.len();
                    body.extend_from_slice(&alias.var_key);
                    body.push(b'[');
                    let n = self.collect(alias, &mut body, &mut t);
                    body.push(b']');
                    if n == 0 {
                        body.truncate(mark - comma as usize);
                    } else {
                        comma = true;
                        any = true;
                    }
                }
                targets.push(t);
            }
            if !any {
                return None;
            }
            self.targets[i as usize] = targets;
        }
        body.extend_from_slice(b"}}");
        Some(body)
    }

    /// Finds the entity targets of an alias and writes their representations into `body`,
    /// each distinct one once. Returns how many it wrote.
    fn collect(&mut self, alias: &Alias, body: &mut Vec<u8>, targets: &mut Vec<(u32, u32)>) -> u32 {
        self.seen.clear();
        let mut found = std::mem::take(&mut self.found);
        found.clear();
        for path in alias.paths.iter() {
            self.walk(path, &mut found);
        }
        let mut count = 0u32;
        let typename = self.program.classes[alias.class as usize].typename;
        for &cell in &found {
            let Cell::Object { first, .. } = cell else {
                continue;
            };
            let ty = self.type_of(first, typename);
            let Some(rep) = alias
                .reps
                .iter()
                .find(|r| ty != NONE && r.types.binary_search(&ty).is_ok())
                .or_else(|| (ty == NONE && alias.reps.len() == 1).then(|| &alias.reps[0]))
            else {
                continue;
            };
            let start = body.len();
            if count > 0 {
                body.push(b',');
            }
            let rep_start = body.len();
            body.extend_from_slice(b"{\"__typename\":");
            if typename != NO_FIELD
                && self.arena.cells[(first + typename as u32) as usize] != Cell::Missing
            {
                let tn = self.arena.cells[(first + typename as u32) as usize];
                write_cell_raw(&self.arena, tn, body);
            } else if rep.types.len() == 1 {
                crate::program::json_string(body, self.schema.type_name(rep.types[0]));
            } else {
                body.truncate(start);
                continue;
            }
            if !self.write_fields(&rep.fields, first, body, true) {
                body.truncate(start);
                continue;
            }
            body.push(b'}');
            let h = hash(&body[rep_start..]);
            match self.seen.get(&h) {
                Some(&idx) => {
                    body.truncate(start);
                    targets.push((first, idx));
                }
                None => {
                    self.seen.insert(h, count);
                    targets.push((first, count));
                    count += 1;
                }
            }
        }
        self.found = found;
        count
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
            if f.field == NO_FIELD {
                return false;
            }
            let cell = self.arena.cells[(first + f.field as u32) as usize];
            if matches!(cell, Cell::Missing | Cell::Null) {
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
                let ty = self.type_of(first, tn_field);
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
                for (types, fields) in f.on.iter() {
                    if types.binary_search(&ty).is_ok()
                        && !self.write_fields(fields, first, body, true)
                    {
                        return false;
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

    fn fits(&self, ty: TypeId, on: TypeId) -> bool {
        ty == on || (ty != NONE && self.schema.ty(on).possible.iter().any(|&(o, _)| o == ty))
    }

    /// The objects at the end of `path`, lists flattened, into `out`.
    fn walk(&mut self, path: &Path, out: &mut Vec<Cell>) {
        let mut frontier = std::mem::take(&mut self.frontier);
        frontier.clear();
        frontier.push(self.root);
        let mut next: Vec<Cell> = Vec::new();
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
        self.frontier = frontier;
    }

    fn step(&self, cell: Cell, on: TypeId, field: u16, out: &mut Vec<Cell>) {
        match cell {
            Cell::Object { class, first } => {
                if field == NO_FIELD {
                    return;
                }
                if on != NONE {
                    let ty = self.type_of(first, self.program.classes[class as usize].typename);
                    if !self.fits(ty, on) {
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
    pub fn complete(&mut self, i: u32, body: Bytes) {
        let program = self.program;
        let r = &program.requests[i as usize];
        match parse_body(&mut self.arena, &program.classes, r.class, &body) {
            Some(parsed) => {
                self.merge(i, parsed.data);
                if let Some((a, b)) = parsed.errors {
                    self.add_errors(i, parsed.body, a, b);
                }
            }
            None => self.add_error(i, "Failed to parse the subgraph response"),
        }
        self.targets[i as usize].clear();
        self.finish_request(i);
    }

    /// Request `i` failed without a body.
    pub fn fail(&mut self, i: u32, message: &str) {
        self.add_error(i, message);
        self.targets[i as usize].clear();
        self.finish_request(i);
    }

    fn merge(&mut self, i: u32, data: Cell) {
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
                let mut found = std::mem::take(&mut self.found);
                found.clear();
                self.walk(path, &mut found);
                for &cell in &found {
                    let _ = self.arena.merge(&program.widths, cell, data);
                }
                self.found = found;
            }
            RequestKind::Entities(aliases) => {
                for (a, alias) in aliases.iter().enumerate() {
                    let Some(targets) = self.targets[i as usize].get(a) else {
                        continue;
                    };
                    let list = self.arena.cells[(data_first + alias.field as u32) as usize];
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
        if !self.errors.is_empty() {
            self.errors.push(b',');
        }
        self.errors.extend_from_slice(b"{\"message\":");
        crate::program::json_string(&mut self.errors, message);
        self.errors.extend_from_slice(
            b",\"extensions\":{\"code\":\"SUBGRAPH_REQUEST_FAILURE\",\"serviceName\":",
        );
        crate::program::json_string(&mut self.errors, sg);
        self.errors.extend_from_slice(b"}}");
    }

    /// The errors of a body, its array at `a..b`.
    fn add_errors(&mut self, i: u32, body: u32, a: u32, b: u32) {
        let bytes = self.arena.bodies[body as usize].clone();
        let entity = matches!(
            self.program.requests[i as usize].kind,
            RequestKind::Entities(_)
        );
        parse::array_items(&bytes[a as usize..b as usize], |item| {
            if !self.errors.is_empty() {
                self.errors.push(b',');
            }
            if entity {
                // ponytail: entity error paths are dropped, remap them to the entity targets
                crate::errors::without_path(item, &mut self.errors);
            } else {
                self.errors.extend_from_slice(item);
            }
        });
    }

    /// Writes the client response and gives the arena back.
    pub fn finish(mut self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4096);
        crate::write::response(&mut self, &mut out);
        let arena = std::mem::take(&mut self.arena);
        arena.give_back();
        out
    }
}

fn flatten(arena: &Arena, cell: Cell, out: &mut Vec<Cell>) {
    match cell {
        Cell::Object { .. } => out.push(cell),
        Cell::List { start, len } => {
            for i in 0..len {
                flatten(arena, arena.items[(start + i) as usize], out);
            }
        }
        _ => {}
    }
}

pub(crate) fn write_cell_raw(arena: &Arena, cell: Cell, out: &mut Vec<u8>) {
    match cell {
        Cell::Missing | Cell::Null => out.extend_from_slice(b"null"),
        Cell::True => out.extend_from_slice(b"true"),
        Cell::False => out.extend_from_slice(b"false"),
        Cell::Raw(span) => out.extend_from_slice(arena.json(span)),
        // objects in a key are written by their fields, see `write_rep_value`
        Cell::Object { .. } | Cell::List { .. } => out.extend_from_slice(b"null"),
    }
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
