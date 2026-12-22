//! Which null fields a request asked for, to tell whose errors explain them. The program doesn't
//! keep it: the request's own text is read again, only once a null and an error have to be
//! brought together.

use super::prepare::flatten;
use super::*;
use crate::fast_exec::program::Key;
use crate::query_planner::planner::doc::{parse_printed, Dir, Doc, Range, Sel, Value as DocValue};
use rustc_hash::FxHashSet;

/// A field a request asked for that is null in the response's data
pub(crate) struct UnwrittenField {
    /// Where the cells of the object it's in start, and the object's class
    pub(crate) object: u32,
    pub(crate) class: u32,
    pub(crate) cell: u16,
    /// The request went out for this object. It doesn't when a request before it failed to give
    /// the object its key.
    pub(crate) sent: bool,
}

/// The selections of one request, walked next to the data
struct Asked<'a, 'd> {
    doc: &'a Doc<'d>,
    sent: bool,
    /// (selection, object) walked already: fragments that spread each other can lead to one
    /// selection any number of ways
    seen: FxHashSet<(Range, u32)>,
    found: &'a mut Vec<UnwrittenField>,
}

impl OperationRun<'_, '_> {
    /// Adds the fields request `i` asked for that are null
    #[cold]
    pub(crate) fn unwritten_fields(&self, i: u32, found: &mut Vec<UnwrittenField>) {
        let program = self.program;
        let r = &program.requests[i as usize];
        if !self.is_request_finished(i) || !self.conditions_met(&r.when) {
            return;
        }
        let Some(text) = r.query_text() else { return };
        let Ok(doc) = parse_printed(&text) else {
            return;
        };
        let Some(set) = doc.ops.first().map(|op| op.set) else {
            return;
        };
        let mut asked = Asked {
            doc: &doc,
            sent: true,
            seen: FxHashSet::default(),
            found,
        };
        let aliases = match &r.kind {
            RequestKind::Root => return self.asked_of(&mut asked, set, self.root),
            RequestKind::Query(path) => {
                for object in self.objects_at(path) {
                    self.asked_of(&mut asked, set, object);
                }
                return;
            }
            RequestKind::Entities(aliases) => aliases,
        };
        let targets: FxHashSet<u32> = self.target_objects(i).collect();
        let keys = &program.classes[r.class as usize].keys;
        for &sel in doc.set(set) {
            let Sel::Field(f) = sel else { continue };
            let field = &doc.fields[f as usize];
            let cell = Key::cell_in(keys, field.alias.unwrap_or(field.name));
            let Some(alias) = aliases.iter().find(|a| a.field == cell) else {
                continue;
            };
            if !self.conditions_met(&alias.when) {
                continue;
            }
            for object in alias.paths.iter().flat_map(|path| self.objects_at(path)) {
                let Cell::Object { first, .. } = object else {
                    continue;
                };
                asked.sent = targets.contains(&first);
                self.asked_of(&mut asked, field.set, object);
            }
        }
    }

    /// The objects at `path`, from the root
    fn objects_at(&self, path: &Path) -> Vec<Cell> {
        let mut objects = Vec::new();
        if path.iter().any(|s| s.field == NO_FIELD) {
            return objects;
        }
        flatten(&self.arena, self.root, &mut objects);
        for &step in path.iter() {
            let mut below = Vec::new();
            for &object in &objects {
                self.step(object, step, &mut below);
            }
            objects = below;
        }
        objects
    }

    /// The null fields of `object`, and of the objects under it, that selection `set` asks for
    fn asked_of(&self, asked: &mut Asked, set: Range, object: Cell) {
        let Cell::Object { class, first } = object else {
            return;
        };
        if !asked.seen.insert((set, first)) {
            return;
        }
        let doc = asked.doc;
        for &sel in doc.set(set) {
            if !self.included(doc, doc.sel_dirs(sel)) {
                continue;
            }
            let field = match sel {
                Sel::Field(f) => &doc.fields[f as usize],
                Sel::Inline(i) => {
                    let inline = &doc.inlines[i as usize];
                    if inline.cond.is_none_or(|on| self.is_a(object, on)) {
                        self.asked_of(asked, inline.set, object);
                    }
                    continue;
                }
                Sel::Spread(s) => {
                    let name = doc.spreads[s as usize].name;
                    let fragment = doc.frags.iter().find(|f| f.name == name);
                    if let Some(f) = fragment.filter(|f| self.is_a(object, f.cond)) {
                        self.asked_of(asked, f.set, object);
                    }
                    continue;
                }
            };
            let keys = &self.program.classes[class as usize].keys;
            let cell = Key::cell_in(keys, field.alias.unwrap_or(field.name));
            if cell == NO_FIELD {
                continue;
            }
            let value = self.arena.cells[(first + cell as u32) as usize];
            if matches!(value, Cell::Missing | Cell::Null) {
                asked.found.push(UnwrittenField {
                    object: first,
                    class,
                    cell,
                    sent: asked.sent,
                });
                continue;
            }
            let mut below = Vec::new();
            flatten(&self.arena, value, &mut below);
            for object in below {
                self.asked_of(asked, field.set, object);
            }
        }
    }

    /// Whether `@include` and `@skip` let a selection in
    fn included(&self, doc: &Doc, dirs: &[Dir]) -> bool {
        dirs.iter().all(|dir| {
            let want = match dir.name {
                "include" => true,
                "skip" => false,
                _ => return true,
            };
            doc.args(dir.args).iter().all(|arg| {
                let holds = match arg.value {
                    DocValue::Bool(value) => value,
                    DocValue::Var(name) => self.variable_holds(name),
                    _ => return true,
                };
                holds == want
            })
        })
    }

    /// Whether `object` is one of type condition `on`. Yes when its type isn't known
    fn is_a(&self, object: Cell, on: &str) -> bool {
        let Cell::Object { class, first } = object else {
            return false;
        };
        let ty = self.type_of(first, self.program.classes[class as usize].typename);
        let Some(on) = self.schema.type_by_name(on).filter(|_| ty != NONE) else {
            return true;
        };
        on == ty || self.schema.possible_all(on).binary_search(&ty).is_ok()
    }
}
