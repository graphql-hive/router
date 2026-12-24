//! Store classes: the response keys each object can hold, joined across the requests that write it.

use super::*;

/// Classes with this many keys or fewer find one by scanning: cheaper than hashing
const KEY_SCAN: usize = 16;

/// What a field holds, see `ensure_child_class`
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FieldValue {
    Object,
    Leaf,
}

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    pub(super) fn intern_key(&mut self, name: &str) -> u32 {
        if let Some(&k) = self.key_ids.get(name) {
            return k;
        }
        self.insert_key(std::borrow::Cow::Owned(name.to_string()))
    }

    pub(super) fn insert_key(&mut self, name: std::borrow::Cow<'a, str>) -> u32 {
        let k = self.key_names.len() as u32;
        self.key_names.push(name.clone());
        self.key_ids.insert(name, k);
        k
    }

    pub(super) fn new_class(&mut self) -> u32 {
        let id = self.scratch.classes.len() as u32;
        self.scratch.classes.push(StoreClassBuilder {
            parent: id,
            keys_and_children: Vec::new(),
            aliases: Vec::new(),
        });
        id
    }

    pub(super) fn find(&mut self, mut c: u32) -> u32 {
        while self.scratch.classes[c as usize].parent != c {
            let gp = self.scratch.classes[self.scratch.classes[c as usize].parent as usize].parent;
            self.scratch.classes[c as usize].parent = gp;
            c = gp;
        }
        c
    }

    /// One class for both, and for their children with the same key.
    pub(super) fn union(&mut self, a: u32, b: u32) {
        let mut work = vec![(a, b)];
        while let Some((a, b)) = work.pop() {
            let (a, b) = (self.find(a), self.find(b));
            if a == b {
                continue;
            }
            self.scratch.classes[b as usize].parent = a;
            for x in std::mem::take(&mut self.scratch.classes[b as usize].aliases) {
                if !self.scratch.classes[a as usize].aliases.contains(&x) {
                    self.scratch.classes[a as usize].aliases.push(x);
                }
            }
            let kids = std::mem::take(&mut self.scratch.classes[b as usize].keys_and_children);
            for (k, child_b) in kids {
                match self.key_pos(a, k) {
                    Some(i) => {
                        let child_a = self.scratch.classes[a as usize].keys_and_children[i].1;
                        match (child_a == NO_CLASS, child_b == NO_CLASS) {
                            (false, false) => work.push((child_a, child_b)),
                            (true, false) => {
                                self.scratch.classes[a as usize].keys_and_children[i].1 = child_b
                            }
                            _ => {}
                        }
                    }
                    None => self.push_key(a, k, child_b),
                }
            }
        }
    }

    /// Where key `k` is in class `c`'s `keys_and_children`
    fn key_pos(&self, c: u32, k: u32) -> Option<usize> {
        let kids = &self.scratch.classes[c as usize].keys_and_children;
        if kids.len() <= KEY_SCAN {
            return kids.iter().position(|&(ka, _)| ka == k);
        }
        self.key_index.get(&(c, k)).map(|&i| i as usize)
    }

    /// Adds key `k` to class `c`, `child` its class
    fn push_key(&mut self, c: u32, k: u32, child: u32) {
        let kids = &mut self.scratch.classes[c as usize].keys_and_children;
        kids.push((k, child));
        let n = kids.len();
        if n == KEY_SCAN + 1 {
            for (i, &(k, _)) in kids.iter().enumerate() {
                self.key_index.insert((c, k), i as u32);
            }
        } else if n > KEY_SCAN + 1 {
            self.key_index.insert((c, k), n as u32 - 1);
        }
    }

    /// The child class of key `k` in class `c`, added when the key is new. An object field
    /// gets a class if it doesn't have one yet, a leaf gets `NO_CLASS`.
    pub(super) fn ensure_child_class(&mut self, c: u32, k: u32, field: FieldValue) -> u32 {
        let is_object = field == FieldValue::Object;
        let c = self.find(c);
        if let Some(i) = self.key_pos(c, k) {
            let child = self.scratch.classes[c as usize].keys_and_children[i].1;
            if child != NO_CLASS || !is_object {
                return child;
            }
            let n = self.new_class();
            self.scratch.classes[c as usize].keys_and_children[i].1 = n;
            return n;
        }
        let child = if is_object {
            self.new_class()
        } else {
            NO_CLASS
        };
        self.push_key(c, k, child);
        child
    }

    /// Classes from the client's selections: the root class holds the root set, a key's child
    /// class every sub-selection of the fields with that key, fragments included.
    pub(super) fn client_classes(&mut self) {
        let mut intro = Vec::new();
        self.collect_introspection_keys(
            self.op.root,
            &mut intro,
            &mut vec![false; self.op.frags.len()],
        );
        // a fragment is walked once per pass: its keys are in already the next time
        let mut seen = vec![0u32; self.op.frags.len()];
        let mut pass = 0;
        let root = self.new_class();
        self.scratch.set_lists.insert(vec![self.op.root], root);
        let mut work = vec![(root, vec![self.op.root])];
        let mut flat: Vec<(u32, u32)> = Vec::new();
        while let Some((c, sets)) = work.pop() {
            flat.clear();
            pass += 1;
            for &set in &sets {
                self.flatten(set, &mut flat, &mut seen, pass);
            }
            // key -> its child sets, in the order seen
            let mut groups: Vec<(u32, Vec<u32>)> = Vec::new();
            self.scratch
                .key_group_index
                .resize(self.key_names.len(), u32::MAX);
            for &(k, child) in &flat {
                let slot = &mut self.scratch.key_group_index[k as usize];
                if *slot == u32::MAX {
                    *slot = groups.len() as u32;
                    groups.push((k, Vec::new()));
                }
                let g = &mut groups[*slot as usize].1;
                if child != NONE && !g.contains(&child) {
                    g.push(child);
                }
            }
            for g in &groups {
                self.scratch.key_group_index[g.0 as usize] = u32::MAX;
            }
            for (k, mut child_sets) in groups {
                // introspection is answered by the router as one value: kept whole, like a
                // custom scalar
                if child_sets.is_empty() || (c == root && intro.contains(&k)) {
                    self.push_key(c, k, NO_CLASS);
                    continue;
                }
                child_sets.sort_unstable();
                let child = match self.scratch.set_lists.get(&child_sets) {
                    Some(&id) => id,
                    None => {
                        let id = self.new_class();
                        self.scratch.set_lists.insert(child_sets.clone(), id);
                        work.push((id, child_sets));
                        id
                    }
                };
                self.push_key(c, k, child);
            }
        }
    }

    pub(crate) fn root_ty(&self) -> TypeId {
        self.p.root_ty()
    }

    /// The keys of the root's `__schema` and `__type` fields, fragments opened (each once:
    /// `seen` says which were)
    pub(super) fn collect_introspection_keys(
        &self,
        set: u32,
        out: &mut Vec<u32>,
        seen: &mut [bool],
    ) {
        let op = self.op;
        for &sel in op.set(set) {
            match sel {
                Sel::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    if is_introspection(op, fid) {
                        out.push(f.key);
                    }
                }
                Sel::Inline(i) => {
                    self.collect_introspection_keys(op.inlines[i as usize].set, out, seen)
                }
                Sel::Spread(sp) => {
                    let frag = op.spreads[sp as usize].frag;
                    if !std::mem::replace(&mut seen[frag as usize], true) {
                        self.collect_introspection_keys(op.frags[frag as usize].set, out, seen)
                    }
                }
            }
        }
    }

    /// Every (key, sub-selection set) of `set`, fragments opened, type conditions ignored.
    /// A fragment is opened once per `pass`, which starts at 1 (`seen` has the pass it was
    /// last opened in, 0 never): a second time adds pairs `out` has already.
    pub(super) fn flatten(
        &mut self,
        set: u32,
        out: &mut Vec<(u32, u32)>,
        seen: &mut [u32],
        pass: u32,
    ) {
        let op = self.op;
        for &sel in op.set(set) {
            match sel {
                Sel::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    let k = f.key;
                    // sets written the same way share a class, like a fragment's
                    let child = if op.set(f.set).is_empty() {
                        NONE
                    } else {
                        self.canon(f.set)
                    };
                    out.push((k, child));
                }
                Sel::Inline(i) => self.flatten(op.inlines[i as usize].set, out, seen, pass),
                Sel::Spread(sp) => {
                    let frag = op.spreads[sp as usize].frag;
                    if std::mem::replace(&mut seen[frag as usize], pass) != pass {
                        self.flatten(op.frags[frag as usize].set, out, seen, pass)
                    }
                }
            }
        }
    }

    pub(super) fn path_class(&mut self, path: u32) -> u32 {
        if path == 0 {
            return self.find(0);
        }
        let known = self.scratch.path_class[path as usize];
        if known != NO_CLASS {
            return self.find(known);
        }
        let (parent, key, _, _) = self.p.paths.nodes[path as usize];
        let pc = self.path_class(parent);
        // past the op's keys: one the plan added
        let k = if key as usize >= self.op.keys.names.len() {
            self.intern_key(self.p.key_name(key))
        } else {
            key
        };
        let c = self.ensure_child_class(pc, k, FieldValue::Object);
        self.scratch.path_class[path as usize] = c;
        c
    }

    /// Unions the classes of every path an alias is sent for. Returns per request, per alias,
    /// the class of its entities.
    pub(super) fn request_classes(&mut self, requests: &[Printed]) -> Vec<Vec<u32>> {
        let mut out = Vec::with_capacity(requests.len());
        for r in requests {
            let mut per = Vec::new();
            if r.entity {
                for a in &r.aliases {
                    let mut class = NO_CLASS;
                    for &f in &a.fetches {
                        let c = self.path_class(self.p.fetches[f as usize].path);
                        if class == NO_CLASS {
                            class = c;
                        } else {
                            self.union(class, c);
                        }
                    }
                    per.push(class);
                }
            }
            out.push(per);
        }
        out
    }

    /// Adds the keys fetch `f` writes that the client didn't ask for (keys, `@requires` fields,
    /// `__typename`), from the steps its printed body left (`KeyStep`).
    pub(super) fn fetch_keys(&mut self, f: u32, steps: &[KeyStep], pieces: &[(u32, Vec<KeyStep>)]) {
        let x = &self.p.fetches[f as usize];
        let class = if x.parent == NONE {
            self.find(0)
        } else {
            self.path_class(x.path)
        };
        self.replay_keys(steps, class, pieces);
    }

    pub(super) fn replay_keys(
        &mut self,
        steps: &[KeyStep],
        class: u32,
        pieces: &[(u32, Vec<KeyStep>)],
    ) {
        let mut stack = std::mem::take(&mut self.scratch.key_stack);
        let base = stack.len();
        let mut cur = self.find(class);
        for &step in steps {
            match step {
                KeyStep::Enter(n) => {
                    let k = self.node_key(n);
                    self.note_alias(cur, n, k);
                    let kid = self.ensure_child_class(cur, k, FieldValue::Object);
                    stack.push(cur);
                    cur = self.find(kid);
                }
                KeyStep::Leaf(n) => {
                    let k = self.node_key(n);
                    self.note_alias(cur, n, k);
                    self.ensure_child_class(cur, k, FieldValue::Leaf);
                }
                KeyStep::Exit => cur = stack.pop().expect("every exit has its enter"),
                KeyStep::Piece(root) => {
                    // a fragment once per class it's under
                    if !self.scratch.walked.insert((root, cur)) {
                        continue;
                    }
                    if let Some((_, sub)) = pieces.iter().find(|p| p.0 == root) {
                        self.scratch.key_stack = stack;
                        self.replay_keys(sub, cur, pieces);
                        stack = std::mem::take(&mut self.scratch.key_stack);
                    }
                }
            }
        }
        stack.truncate(base);
        self.scratch.key_stack = stack;
    }

    /// A field the planner aliased per type comes back under `key__Type`: the reader puts it
    /// in the cell of `key`
    pub(super) fn note_alias(&mut self, class: u32, n: u32, k: u32) {
        let SelectionKind::Typed(_, t) = self.p.nodes[n as usize].kind else {
            return;
        };
        let alias = self.intern_key(&typed_alias(
            &self.op.keys,
            self.s,
            &self.key_names[k as usize].clone(),
            self.s.type_name(t),
        ));
        let c = self.find(class);
        if !self.scratch.classes[c as usize]
            .aliases
            .contains(&(k, alias))
        {
            self.scratch.classes[c as usize].aliases.push((k, alias));
        }
    }

    /// The response key of a field node
    pub(super) fn node_key(&mut self, n: u32) -> u32 {
        let (p, op, s) = (self.p, self.op, self.s);
        match p.nodes[n as usize].kind {
            SelectionKind::Field(fid) | SelectionKind::Typed(fid, _) => op.fields[fid as usize].key,
            SelectionKind::Added(nm) => self.intern_key(s.names.name(nm)),
            SelectionKind::Req(i) => {
                let (nm, args, tag) = &p.reqf[i as usize];
                self.intern_key(&p.req_alias(s.names.name(*nm), args, *tag))
            }
            _ => unreachable!("a key step on a node that isn't a field"),
        }
    }

    /// Gives every root class its final id and its keys their cells.
    pub(super) fn finish_classes(&mut self) {
        let n = self.scratch.classes.len();
        self.scratch.final_ids = vec![NO_CLASS; n];
        for c in 0..n as u32 {
            if self.find(c) == c {
                self.scratch.final_ids[c as usize] = self.scratch.class_roots.len() as u32;
                self.scratch.class_roots.push(c);
            }
        }
        // the planner's own `__typename`: under an alias when the operation uses the name
        // for another field
        let typename = self.intern_key(&self.p.added_key(self.s.typename, ""));
        for id in 0..self.scratch.class_roots.len() {
            let c = self.scratch.class_roots[id];
            let class = &self.scratch.classes[c as usize];
            let count = class.keys_and_children.len();
            let mut keys = Vec::with_capacity(count + class.aliases.len());
            let mut typename_cell = NO_FIELD;
            for i in 0..count {
                let (k, child) = self.scratch.classes[c as usize].keys_and_children[i];
                if k == typename {
                    typename_cell = keys.len() as u16;
                }
                let child = if child == NO_CLASS {
                    NO_CLASS
                } else {
                    self.final_class(child)
                };
                keys.push(Key::new(&self.key_names[k as usize], child, keys.len()));
            }
            // after every key of its own, so a key's position stays its cell
            for &(k, alias) in &self.scratch.classes[c as usize].aliases {
                let Some(at) = self.key_pos(c, k) else {
                    continue;
                };
                let key = Key::new(&self.key_names[alias as usize], keys[at].child, at);
                keys.push(key);
                keys[at].cell = SHARED;
            }
            self.classes_out.push(StoreClass {
                keys: keys.into(),
                typename: typename_cell,
                guesses: 0,
            });
        }
    }

    /// The root cells a root request's fields fill, found by their response keys
    pub(super) fn root_cells(&mut self, r: &Printed) -> Box<[u16]> {
        let p = self.p;
        let class = self.final_class(0);
        let keys = &self.classes_out[class as usize].keys;
        let mut cells = Vec::new();
        let mut stack: Vec<u32> = r.aliases[0]
            .fetches
            .iter()
            .map(|&f| p.nodes[p.fetches[f as usize].root as usize].first_child)
            .collect();
        while let Some(n) = stack.pop() {
            if n == NONE {
                continue;
            }
            let node = &p.nodes[n as usize];
            stack.push(node.next_sibling);
            let SelectionKind::Field(fid) = node.kind else {
                // `@include` / `@skip` wrappers hold fields too
                stack.push(node.first_child);
                continue;
            };
            let key = p.op.keys.name(p.op.fields[fid as usize].key);
            let at = Key::cell_in(keys, key);
            if at != NO_FIELD {
                cells.push(at);
            }
        }
        cells.into()
    }

    /// The field of key id `k` in final class `class`
    pub(crate) fn field_of(&self, class: u32, k: u32) -> u16 {
        self.key_pos(self.scratch.class_roots[class as usize], k)
            .map_or(NO_FIELD, |i| i as u16)
    }

    pub(super) fn final_class(&mut self, c: u32) -> u32 {
        let r = self.find(c);
        self.scratch.final_ids[r as usize]
    }
}
