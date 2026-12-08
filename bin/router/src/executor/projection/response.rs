//! Writes the client response by walking the client layouts from the root: per object, its
//! concrete type picks the layout, per entry a condition bit, the key, the cell. A non-null
//! field that ends up null cuts the output back to where its object started and nulls that
//! object instead, up to the nearest nullable place.

use crate::executor::execution::plan::{write_cell_raw, Run};
use crate::executor::operation_filter::PathSegment;
use crate::executor::projection::plan::layout::{EntryKind, Layout, KEY_WINDOW, NO_DUP};
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::NO_FIELD;
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::{TypeId, NONE};

/// `{"data":…,"errors":[…]}`; returns how many errors it wrote. The fields `rejected` marks
/// (what plugins took out of the operation) are written as null.
pub(crate) fn response(
    run: &mut Run,
    extensions: &[u8],
    rejected: Option<&Trie>,
    out: &mut Vec<u8>,
) -> usize {
    out.extend_from_slice(b"{\"data\":");
    let mut w = Writer {
        run,
        enum_errors: 0,
        rejected,
    };
    let root = w.run.root;
    let layout = w.run.program.root_layout;
    let ty = w.run.program.root_ty;
    let at = rejected.map(|_| PathIndex::root());
    match root {
        Cell::Object { first, .. } => {
            if w.object(layout, ty, first, at, out).is_err() {
                out.extend_from_slice(b"null");
            }
        }
        _ => out.extend_from_slice(b"null"),
    }
    let enum_errors = w.enum_errors;
    let errors = &run.s.errors;
    if !errors.is_empty() || enum_errors > 0 {
        out.extend_from_slice(b",\"errors\":[");
        out.extend_from_slice(errors);
        for i in 0..enum_errors {
            if i > 0 || !errors.is_empty() {
                out.push(b',');
            }
            out.extend_from_slice(b"{\"message\":\"Value is not a valid enum value\"}");
        }
        out.push(b']');
    }
    if !extensions.is_empty() {
        out.extend_from_slice(b",\"extensions\":");
        out.extend_from_slice(extensions);
    }
    out.push(b'}');
    run.s.error_count + enum_errors as usize
}

/// Whether the root's fields `done` picks make `data` null. Only for mutations, between their
/// fields, so writing them out once more is fine.
pub fn root_is_null(run: &Run, done: impl Fn(u16) -> bool) -> bool {
    let mut w = Writer {
        run,
        enum_errors: 0,
        rejected: None,
    };
    let l = &run.program.layouts[run.program.root_layout as usize];
    let mut scratch = Vec::new();
    for e in l.entries.iter() {
        if e.kind == EntryKind::Typename || e.field == NO_FIELD || !done(e.field) {
            continue;
        }
        if e.cond != 0 && !run.s.cond_ok[e.cond as usize] {
            continue;
        }
        // nothing merged yet: every field done so far came back null
        let cell = match run.root {
            Cell::Object { first, .. } => run.arena.cells[(first + e.field as u32) as usize],
            _ => Cell::Missing,
        };
        scratch.clear();
        if w.value(e, cell, 0, None, &mut scratch).is_err() {
            return true;
        }
    }
    false
}

struct Writer<'r, 'p, 's> {
    run: &'r Run<'p, 's>,
    enum_errors: u32,
    rejected: Option<&'r Trie<'r>>,
}

/// The value is null where the type says non-null: the parent has to be null
struct Null;

impl Writer<'_, '_, '_> {
    fn object(
        &mut self,
        layout: u32,
        ty: TypeId,
        first: u32,
        // where this object is in `rejected`, `None` when nothing under it is
        at: Option<PathIndex>,
        out: &mut Vec<u8>,
    ) -> Result<(), Null> {
        let program = self.run.program;
        // a fragment segment names the object's own type
        let typed = match (self.rejected, at) {
            (Some(trie), Some(at)) => trie
                .find_segment_at_position(at, PathSegment::Fragment(self.run.schema.type_name(ty)))
                .map(|(i, _)| i),
            _ => None,
        };
        let l: &Layout = &program.layouts[layout as usize];
        let mark = out.len();
        let mut dups = 0u64;
        // more than 64 repeated keys: a bit per key in a vector (rare, so it allocates)
        let mut wide = if l.dups > 64 {
            vec![0u64; (l.dups as usize).div_ceil(64)]
        } else {
            Vec::new()
        };
        for e in l.entries.iter() {
            if e.cond != 0 && !self.run.s.cond_ok[e.cond as usize] {
                continue;
            }
            if e.types != 0 && program.guards[e.types as usize].binary_search(&ty).is_err() {
                continue;
            }
            if e.dup != NO_DUP {
                let bit = 1u64 << (e.dup & 63);
                let word = if wide.is_empty() {
                    &mut dups
                } else {
                    &mut wide[e.dup as usize / 64]
                };
                if *word & bit != 0 {
                    continue;
                }
                *word |= bit;
            }
            match &e.long_key {
                Some(k) => out.extend_from_slice(k),
                None => put_window(out, &e.key, e.key_len),
            }
            if e.kind == EntryKind::Typename {
                out.push(b'"');
                out.extend_from_slice(self.run.schema.type_name(ty).as_bytes());
                out.push(b'"');
                continue;
            }
            let mut cell = if e.field == NO_FIELD {
                Cell::Missing
            } else {
                self.run.arena.cells[(first + e.field as u32) as usize]
            };
            let mut below = None;
            if let (Some(trie), Some(at)) = (self.rejected, at) {
                let key = entry_key(e);
                for pos in [Some(at), typed].into_iter().flatten() {
                    match trie.find_segment_at_position(pos, PathSegment::Field(key)) {
                        Some((_, true)) => cell = Cell::Missing,
                        Some((child, false)) => below = Some(child),
                        None => {}
                    }
                }
            }
            // most entries: a scalar the subgraph sent, copied as it is
            if let (EntryKind::Scalar, 0, Cell::Raw(span)) = (e.kind, e.depth, cell) {
                put(out, self.run.arena.json(span));
                continue;
            }
            if self.value(e, cell, 0, below, out).is_err() {
                out.truncate(mark);
                return Err(Null);
            }
        }
        // the first key's comma is the object's `{`
        if out.len() == mark {
            out.push(b'{');
        } else {
            out[mark] = b'{';
        }
        out.push(b'}');
        Ok(())
    }

    /// Writes `cell` at list level `level` of entry `e`.
    fn value(
        &mut self,
        e: &crate::executor::projection::plan::layout::Entry,
        cell: Cell,
        level: u8,
        at: Option<PathIndex>,
        out: &mut Vec<u8>,
    ) -> Result<(), Null> {
        let non_null = e.non_null & (1 << level) != 0;
        let null = |out: &mut Vec<u8>| {
            out.extend_from_slice(b"null");
            if non_null {
                Err(Null)
            } else {
                Ok(())
            }
        };
        match cell {
            Cell::Missing | Cell::Null => null(out),
            Cell::List { start, len } if level < e.depth => {
                let mark = out.len();
                out.push(b'[');
                for i in 0..len {
                    if i > 0 {
                        out.push(b',');
                    }
                    let item = self.run.arena.items[(start + i) as usize];
                    if self.value(e, item, level + 1, at, out).is_err() {
                        out.truncate(mark);
                        return null(out);
                    }
                }
                out.push(b']');
                Ok(())
            }
            _ if level < e.depth => null(out),
            Cell::Object { class, first } if e.kind == EntryKind::Object => {
                let program = self.run.program;
                let children = &program.children[e.child as usize];
                if children.ty == NONE {
                    return null(out);
                }
                let schema = self.run.schema;
                let types = schema.possible_all(children.ty);
                let layout = children.layout;
                let ty = if types.len() == 1 {
                    types[0]
                } else {
                    let tn = program.classes[class as usize].typename;
                    let name = if tn == NO_FIELD {
                        None
                    } else {
                        self.run
                            .arena
                            .plain_str(self.run.arena.cells[(first + tn as u32) as usize])
                    };
                    // an interface object subgraph names the interface itself: write what
                    // doesn't hang on the object type. An interface nothing implements never has a
                    // value, so it stays null
                    let found = name.and_then(|n| {
                        types
                            .iter()
                            .copied()
                            .find(|&t| schema.type_name(t).as_bytes() == n)
                            .or_else(|| {
                                (!types.is_empty() && schema.type_name(children.ty).as_bytes() == n)
                                    .then_some(children.ty)
                            })
                    });
                    // an @inaccessible type is never shown to clients: null, like an unknown one
                    match found {
                        Some(t) if !schema.types[t as usize].hidden => t,
                        _ => return null(out),
                    }
                };
                let mark = out.len();
                match self.object(layout, ty, first, at, out) {
                    Ok(()) => Ok(()),
                    Err(Null) => {
                        out.truncate(mark);
                        null(out)
                    }
                }
            }
            Cell::Raw(_) if e.kind == EntryKind::Enum => {
                let values = &self.run.program.enums[e.child as usize];
                let ok = self
                    .run
                    .arena
                    .raw(cell)
                    .is_some_and(|v| values.iter().any(|a| &**a == v));
                if ok {
                    write_cell_raw(&self.run.arena, cell, out);
                    Ok(())
                } else {
                    self.enum_errors += 1;
                    null(out)
                }
            }
            // a custom scalar that's an array
            Cell::List { .. } if e.kind == EntryKind::Scalar => {
                write_cell_raw(&self.run.arena, cell, out);
                Ok(())
            }
            Cell::Object { .. } | Cell::List { .. } => null(out),
            _ if e.kind == EntryKind::Object => null(out),
            _ => {
                write_cell_raw(&self.run.arena, cell, out);
                Ok(())
            }
        }
    }
}

/// An entry's response key, read back from its `,"key":`
fn entry_key(e: &crate::executor::projection::plan::layout::Entry) -> &str {
    let quoted = match &e.long_key {
        Some(k) => &k[..],
        None => &e.key[..e.key_len as usize],
    };
    std::str::from_utf8(&quoted[2..quoted.len() - 2]).unwrap_or_default()
}

/// Appends a short slice without a memcpy call: two overlapping word copies. Most keys and
/// scalars are a few bytes, where the call costs more than the copy.
#[inline(always)]
pub(crate) fn put(out: &mut Vec<u8>, src: &[u8]) {
    let n = src.len();
    if n > 16 {
        out.extend_from_slice(src);
        return;
    }
    out.reserve(16);
    // SAFETY: 16 bytes are reserved past len, and every read stays inside `src`
    unsafe {
        let d = out.as_mut_ptr().add(out.len());
        let s = src.as_ptr();
        if n >= 8 {
            let a = s.cast::<u64>().read_unaligned();
            let b = s.add(n - 8).cast::<u64>().read_unaligned();
            d.cast::<u64>().write_unaligned(a);
            d.add(n - 8).cast::<u64>().write_unaligned(b);
        } else if n >= 4 {
            let a = s.cast::<u32>().read_unaligned();
            let b = s.add(n - 4).cast::<u32>().read_unaligned();
            d.cast::<u32>().write_unaligned(a);
            d.add(n - 4).cast::<u32>().write_unaligned(b);
        } else {
            for i in 0..n {
                *d.add(i) = *s.add(i);
            }
        }
        out.set_len(out.len() + n);
    }
}

/// Appends the first `len` bytes of a key window: copies the whole window, keeps `len`.
#[inline(always)]
fn put_window(out: &mut Vec<u8>, window: &[u8; KEY_WINDOW], len: u8) {
    out.reserve(KEY_WINDOW);
    // SAFETY: KEY_WINDOW bytes are reserved past len, and len <= KEY_WINDOW
    unsafe {
        let d = out.as_mut_ptr().add(out.len());
        std::ptr::copy_nonoverlapping(window.as_ptr(), d, KEY_WINDOW);
        out.set_len(out.len() + len as usize);
    }
}
