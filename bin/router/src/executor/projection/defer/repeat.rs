//! Errors that explain a null in another part. A request's error goes with one part. When another
//! part has a null the same request should have filled, that part needs the error too:
//! the spec wants every payload to have the errors of its own nulls.
//!
//! Only the copy that goes out is added there. The plugins' hooks, the metrics and the error
//! count had the error already.

use super::*;
use crate::executor::projection::plan::layout::EntryKind;
use crate::executor::projection::response::{entry_cell, object_type};
use crate::executor::projection::writer::FieldDelivery;
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::Key;
use rustc_hash::{FxHashMap, FxHashSet};
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};

/// The request an error came with, and its path as the request gave it
pub(super) type Origin = (u32, Vec<Seg>);

pub(super) fn origin(request: u32, error: &GraphQLError) -> Origin {
    (request, error_path(error).unwrap_or_default().to_vec())
}

/// The primary part's errors, and where each came from
#[cold]
#[inline(never)]
pub(super) fn with_origins(
    errors: Vec<(Option<u32>, GraphQLError)>,
) -> (Vec<GraphQLError>, Vec<Option<Origin>>) {
    let origins = (errors.iter())
        .map(|(request, e)| request.map(|r| origin(r, e)))
        .collect();
    (errors.into_iter().map(|(_, e)| e).collect(), origins)
}

/// The requests' errors, as `on_graphql_error` left them
#[derive(Default)]
pub(super) struct RequestErrors {
    errors: Vec<GraphQLError>,
    /// By where they came from. An error with no path has an empty one here.
    by_origin: FxHashMap<Origin, Vec<usize>>,
}

/// A null in a part
struct Null {
    path: Vec<Seg>,
    /// Where the cells of the object it's in start
    object: u32,
}

/// The null fields of one object that requests asked for
struct ObjectGaps {
    class: u32,
    /// (cell, request, whether the request went out for the object)
    cells: Vec<(u16, u32, bool)>,
}

/// Which requests should have filled the fields that are null
struct Unwritten {
    objects: FxHashMap<u32, ObjectGaps>,
    /// Per request, whether it has errors
    failed: Vec<bool>,
}

impl RequestErrors {
    fn add(&mut self, origin: Origin, error: &GraphQLError) {
        let at = self.errors.len();
        self.by_origin.entry(origin).or_default().push(at);
        self.errors.push(error.clone());
    }

    fn unwritten(&self, run: &OperationRun) -> Unwritten {
        let mut failed = vec![false; run.program.requests.len()];
        for (request, _) in self.by_origin.keys() {
            failed[*request as usize] = true;
        }
        let mut objects: FxHashMap<u32, ObjectGaps> = FxHashMap::default();
        let mut fields = Vec::new();
        for request in 0..failed.len() as u32 {
            // a request that never went out has the errors of the ones before it
            if !failed[request as usize] && failed_before(run, request, &failed).is_empty() {
                continue;
            }
            run.unwritten_fields(request, &mut fields);
            for f in fields.drain(..) {
                let gaps = objects.entry(f.object).or_insert_with(|| ObjectGaps {
                    class: f.class,
                    cells: Vec::new(),
                });
                gaps.cells.push((f.cell, request, f.sent));
            }
        }
        Unwritten { objects, failed }
    }

    /// The errors that explain `null`, as indexes into `errors`
    fn explaining(&self, run: &OperationRun, unwritten: &Unwritten, null: &Null) -> Vec<usize> {
        let key = null.path.iter().rev().find_map(|s| match s {
            Seg::String(key) => Some(key),
            Seg::Index(_) => None,
        });
        let (Some(gaps), Some(key)) = (unwritten.objects.get(&null.object), key) else {
            return Vec::new();
        };
        let cell = Key::cell_in(&run.program.classes[gaps.class as usize].keys, key);
        let mut found = Vec::new();
        for &(_, request, sent) in gaps.cells.iter().filter(|gap| gap.0 == cell) {
            if sent {
                self.closest(request, &null.path, &mut found);
                continue;
            }
            for request in failed_before(run, request, &unwritten.failed) {
                self.closest(request, &null.path, &mut found);
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// Adds `request`'s errors closest above `path`, the ones with no path when there are none
    fn closest(&self, request: u32, path: &[Seg], found: &mut Vec<usize>) {
        let mut origin = (request, path.to_vec());
        loop {
            if let Some(errors) = self.by_origin.get(&origin) {
                found.extend(errors);
                return;
            }
            if origin.1.pop().is_none() {
                return;
            }
        }
    }
}

/// The requests with errors that have to be done before `request`, at any distance
fn failed_before(run: &OperationRun, request: u32, failed: &[bool]) -> Vec<u32> {
    let deps = |r: u32| run.program.requests[r as usize].deps.iter().copied();
    let mut seen = FxHashSet::default();
    let mut left: Vec<u32> = deps(request).collect();
    while let Some(r) = left.pop() {
        if seen.insert(r) {
            left.extend(deps(r));
        }
    }
    seen.retain(|&r| failed[r as usize]);
    seen.into_iter().collect()
}

/// Where each error of `after`, what the end hooks made of `before`, came from. An error they
/// left alone keeps its origin. One they changed has the origin of the error it's in place of.
#[cold]
#[inline(never)]
pub(super) fn origins_after_hooks(
    before: Vec<GraphQLError>,
    mut origins: Vec<Option<Origin>>,
    after: &[GraphQLError],
) -> Vec<Option<Origin>> {
    let mut unchanged: FxHashMap<Vec<u8>, Vec<usize>> = FxHashMap::default();
    for (i, error) in before.iter().enumerate().rev() {
        unchanged.entry(json(error)).or_default().push(i);
    }
    let same: Vec<Option<usize>> = after
        .iter()
        .map(|error| unchanged.get_mut(&json(error))?.pop())
        .collect();
    let mut out: Vec<Option<Origin>> = (same.iter())
        .map(|same| same.and_then(|i| origins[i].take()))
        .collect();
    for (i, origin) in out.iter_mut().enumerate() {
        if same[i].is_none() {
            *origin = origins.get_mut(i).and_then(Option::take);
        }
    }
    out
}

/// A null the writer recorded: one in a non-null place
fn recorded_null(found: &Found) -> Option<Null> {
    found.field?;
    Some(Null {
        path: found.path.clone(),
        object: *found.objects.first()?,
    })
}

/// The nulls in `data`, what part `at` wrote, that are nulls in the response's data too: the
/// ones in nullable places, which the writer doesn't record.
fn written_nulls(
    run: &OperationRun,
    went_out: &FxHashSet<(u16, u32)>,
    at: &DeferInstance,
    data: &[u8],
) -> Vec<Null> {
    let mut found = Vec::new();
    if memchr::memmem::find(data, b"null").is_none() {
        return found;
    }
    let Ok(data) = sonic_rs::from_slice::<Value>(data) else {
        return found;
    };
    let mut w = PartWriter::new(run, None, Part::Deferred(at.block), Some(went_out));
    let above = at.objects.len().saturating_sub(1);
    w.objects.extend_from_slice(&at.objects[..above]);
    let mut path = at.path.clone();
    object_nulls(
        &mut w, &data, at.layout, at.ty, at.first, &mut path, &mut found,
    );
    found
}

fn object_nulls(
    w: &mut PartWriter,
    data: &Value,
    layout: u32,
    ty: TypeId,
    first: u32,
    path: &mut Vec<Seg>,
    found: &mut Vec<Null>,
) {
    let (run, program) = (w.run, w.run.program);
    w.objects.push(first);
    for e in program.layouts[layout as usize].entries.iter() {
        let delivery = w.field_delivery(e, ty);
        if delivery == FieldDelivery::Skip || e.kind == EntryKind::Typename {
            continue;
        }
        let Some(value) = data.get(e.response_key()) else {
            continue;
        };
        let cell = entry_cell(run, e, first);
        path.push(Seg::String(e.response_key().into()));
        if !value.is_null() {
            nulls_below(w, value, cell, e.kind, path, found);
        } else if delivery == FieldDelivery::Owned && matches!(cell, Cell::Missing | Cell::Null) {
            found.push(Null {
                path: path.clone(),
                object: first,
            });
        }
        path.pop();
    }
    w.objects.pop();
}

fn nulls_below(
    w: &mut PartWriter,
    data: &Value,
    cell: Cell,
    kind: EntryKind,
    path: &mut Vec<Seg>,
    found: &mut Vec<Null>,
) {
    let EntryKind::Object(children) = kind else {
        return;
    };
    match cell {
        Cell::List { start, len } => {
            let Some(items) = data.as_array() else { return };
            for (i, (item, n)) in items.iter().zip(0..len).enumerate() {
                let cell = w.run.arena.items[(start + n) as usize];
                path.push(Seg::Index(i));
                nulls_below(w, item, cell, kind, path, found);
                path.pop();
            }
        }
        Cell::Object { class, first } if data.is_object() => {
            if let Some((layout, ty)) = object_type(w.run, children, class, first) {
                object_nulls(w, data, layout, ty, first, path, found);
            }
        }
        _ => {}
    }
}

/// The search for nulls that the requests' errors explain, in the parts of one payload
pub(super) struct Repeats {
    pub(super) errors: Box<RequestErrors>,
    unwritten: Unwritten,
    /// How many parts were looked through
    parts: usize,
    /// (part, a null's path, the errors that explain it as indexes into `errors`)
    explained: Vec<(usize, Vec<Seg>, Vec<usize>)>,
}

impl Repeats {
    #[cold]
    #[inline(never)]
    pub(super) fn new(run: &OperationRun, errors: Box<RequestErrors>) -> Self {
        Repeats {
            unwritten: errors.unwritten(run),
            errors,
            parts: 0,
            explained: Vec::new(),
        }
    }

    /// Looks through the next part. `data`: what it wrote, `None` when a null failed it.
    /// `found`: the nulls the writer recorded. The ones explained here are taken out, they need
    /// no error of the router's own.
    #[cold]
    #[inline(never)]
    pub(super) fn explain(
        &mut self,
        run: &OperationRun,
        went_out: &FxHashSet<(u16, u32)>,
        at: &DeferInstance,
        data: Option<&[u8]>,
        found: &mut Vec<Found>,
    ) {
        let part = self.parts;
        self.parts += 1;
        let mut explain = |null: Null| {
            let by = self.errors.explaining(run, &self.unwritten, &null);
            let explained = !by.is_empty();
            if explained {
                self.explained.push((part, null.path, by));
            }
            explained
        };
        for null in data.map_or_else(Vec::new, |data| written_nulls(run, went_out, at, data)) {
            explain(null);
        }
        found.retain(|f| !recorded_null(f).is_some_and(&mut explain));
    }

    /// Adds to each part in `delivered` the errors that explain its nulls, and gives back how
    /// many. A null under an error the part has needs no other, and an error the part has isn't
    /// repeated. Trims the parts' own errors too.
    #[cold]
    #[inline(never)]
    pub(super) fn add_to(&self, run: &OperationRun, delivered: &mut [Delivered]) -> usize {
        // before the copies go in: one can have a path above the part's object
        for (p, _) in delivered.iter_mut() {
            Incremental::trim_errors(run, p);
        }
        let mut wanted: Vec<Vec<usize>> = vec![Vec::new(); delivered.len()];
        for (part, path, errors) in &self.explained {
            let own = &delivered[*part].0.errors;
            if !own.iter().any(|e| overlaps(e, path)) {
                wanted[*part].extend(errors);
            }
        }
        let mut count = 0;
        for ((p, _), mut wanted) in delivered.iter_mut().zip(wanted) {
            if wanted.is_empty() {
                continue;
            }
            wanted.sort_unstable();
            wanted.dedup();
            let own: Vec<Vec<u8>> = p.errors.iter().map(json).collect();
            for i in wanted {
                let error = self.copy_for(run, &p.at, i);
                if !own.contains(&json(&error)) {
                    p.errors.push(error);
                    count += 1;
                }
            }
        }
        count
    }

    /// Error `i`, its path cut to what the operation selects
    fn copy_for(&self, run: &OperationRun, at: &DeferInstance, i: usize) -> GraphQLError {
        let mut error = self.errors.errors[i].clone();
        let path = error_path(&error).unwrap_or_default();
        let root = run.program.root_layout;
        let primary = Incremental::matched_len(run, root, Part::Primary, path);
        let here = Incremental::matched(run, at, &error).unwrap_or(0);
        truncate_path(&mut error, primary.max(here));
        error
    }
}

impl Incremental<'_> {
    /// Keeps a request's error as the hooks left it, for the nulls of later parts
    pub(super) fn remember(&mut self, origin: Option<Origin>, error: &GraphQLError) {
        let Some(origin) = origin else { return };
        self.request_errors
            .get_or_insert_default()
            .add(origin, error);
    }
}

fn json(error: &GraphQLError) -> Vec<u8> {
    sonic_rs::to_vec(error).unwrap_or_default()
}

/// Whether `error` is at `path`, above it or below it
fn overlaps(error: &GraphQLError, path: &[Seg]) -> bool {
    error_path(error).is_some_and(|p| p.iter().zip(path).all(|(a, b)| a == b))
}
