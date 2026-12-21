//! Where a request's response data lives: plain `Copy` cells in a few `Vec`s, pointing at the
//! subgraph bodies by index. Nothing to drop, so clearing it is O(1) and keeps the capacity for
//! the next request. (From the indexed pipeline, plugin bits left out.)

use std::cell::RefCell;
use std::ops::Range;

use crate::executor::execution::plan::RunBuffers;
use bytes::Bytes;

/// One JSON value. Scalars are byte ranges of a subgraph body, as the subgraph wrote them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    /// Not in the response
    Missing,
    Null,
    True,
    False,
    /// A number, a string with its quotes, or any JSON kept as it is (a custom scalar)
    Raw(Span),
    /// A block of its class's width in `cells`
    Object {
        class: u32,
        first: u32,
    },
    /// A run of `items`
    List {
        start: u32,
        len: u32,
    },
}

// copied everywhere and stored by the thousand: keep it at 16 bytes
const _: () = assert!(std::mem::size_of::<Cell>() == 16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub body: u32,
    pub start: u32,
    pub len: u32,
}

/// The storage of one request, pooled per thread (`Arena::take` / `give_back`).
#[derive(Default)]
pub struct Arena {
    /// The subgraph bodies, alive for the request
    pub bodies: Vec<Bytes>,
    /// Object blocks, a class's width each
    pub cells: Vec<Cell>,
    /// Finished list items, contiguous per list
    pub items: Vec<Cell>,
    /// List items being parsed, one run per open list
    pub scratch: Vec<Cell>,
    /// The parser's next-key guesses: per class, the key that came after each key last time
    /// (slot 0 the first key). `NO_GUESS`: the next key in the class.
    pub guesses: Vec<u16>,
}

/// Something doesn't fit the arena's `u32` offsets: the response is too large, not malformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

/// `start` as a compact offset, when `start + len` fits one too. Every growth of the arena
/// goes through this: cells point at each other by `u32`.
#[inline]
fn offset(start: usize, len: usize) -> Result<u32, TooLarge> {
    match start.checked_add(len) {
        Some(end) if end <= u32::MAX as usize => Ok(start as u32),
        _ => Err(TooLarge),
    }
}

pub const NO_GUESS: u16 = u16::MAX;

/// Arenas kept for the next request on this thread: up to one per request in flight.
const POOL_SIZE: usize = 64;
/// The most the pool keeps on one thread, so a few huge responses don't pin their memory.
const POOL_BUDGET: usize = 4 << 20;

// Pool both halves together. A live run owns each exactly once.
struct PoolEntry {
    arena: Arena,
    buffers: RunBuffers,
    cumulative_bytes: usize,
}

thread_local! {
    static POOL: RefCell<Vec<PoolEntry>> = const { RefCell::new(Vec::new()) };
}

/// Appends a copy of `range`, its references moved by `cells` and `items`.
fn relocate(values: &mut Vec<Cell>, range: Range<usize>, cells: u32, items: u32) {
    let mark = values.len();
    values.extend_from_within(range);
    for cell in &mut values[mark..] {
        match cell {
            Cell::Object { first, .. } => *first += cells,
            Cell::List { start, len } if *len != 0 => *start += items,
            _ => {}
        }
    }
}

impl Arena {
    pub(crate) fn take() -> (Arena, RunBuffers) {
        POOL.with_borrow_mut(Vec::pop)
            .map(|entry| (entry.arena, entry.buffers))
            .unwrap_or_default()
    }

    pub(crate) fn give_back(mut self, mut buffers: RunBuffers) {
        self.clear();
        buffers.clear();
        POOL.with_borrow_mut(|pool| {
            if pool.len() == POOL_SIZE {
                return;
            }
            let total = pool.last().map_or(0, |entry| entry.cumulative_bytes)
                + self.kept_bytes()
                + buffers.estimated_retained_bytes();
            if total <= POOL_BUDGET {
                pool.push(PoolEntry {
                    arena: self,
                    buffers,
                    cumulative_bytes: total,
                });
            }
        });
    }

    fn kept_bytes(&self) -> usize {
        (self.cells.capacity() + self.items.capacity() + self.scratch.capacity())
            * size_of::<Cell>()
            + self.bodies.capacity() * size_of::<Bytes>()
            + self.guesses.capacity() * size_of::<u16>()
    }

    pub fn clear(&mut self) {
        self.bodies.clear();
        self.cells.clear();
        self.items.clear();
        self.scratch.clear();
        self.guesses.clear();
    }

    #[inline]
    pub fn json(&self, span: Span) -> &[u8] {
        &self.bodies[span.body as usize][span.start as usize..(span.start + span.len) as usize]
    }

    /// Keeps `body` for the request and gives its index. Fails when the body or its spans
    /// don't fit `u32`.
    #[inline]
    pub fn add_body(&mut self, body: Bytes) -> Result<u32, TooLarge> {
        // spans in it are offsets too
        offset(0, body.len())?;
        let index = offset(self.bodies.len(), 1)?;
        self.bodies.push(body);
        Ok(index)
    }

    /// A new block of `width` missing cells
    #[inline]
    pub fn object(&mut self, width: usize) -> Result<u32, TooLarge> {
        let first = offset(self.cells.len(), width)?;
        self.cells.resize(first as usize + width, Cell::Missing);
        Ok(first)
    }

    /// A new run of `len` missing items
    #[inline]
    pub fn item_run(&mut self, len: usize) -> Result<u32, TooLarge> {
        let start = offset(self.items.len(), len)?;
        self.items.resize(start as usize + len, Cell::Missing);
        Ok(start)
    }

    /// The list of the scratch items from `mark` on, moved to `items`
    #[inline]
    pub fn finish_list(&mut self, mark: usize) -> Result<Cell, TooLarge> {
        let len = self.scratch.len() - mark;
        let start = offset(self.items.len(), len)?;
        self.items.extend_from_slice(&self.scratch[mark..]);
        self.scratch.truncate(mark);
        Ok(Cell::List {
            start,
            len: len as u32,
        })
    }

    /// Appends a copy of a parsed subtree, its blocks in `cells` and `items`, and gives where
    /// its first block went. Only for blocks that point nowhere outside the two ranges.
    pub fn duplicate(&mut self, cells: Range<usize>, items: Range<usize>) -> Result<u32, TooLarge> {
        let first = offset(self.cells.len(), cells.len())?;
        let item = offset(self.items.len(), items.len())?;
        let (moved_cells, moved_items) = (first - cells.start as u32, item - items.start as u32);
        relocate(&mut self.cells, cells, moved_cells, moved_items);
        relocate(&mut self.items, items, moved_cells, moved_items);
        Ok(first)
    }

    #[inline]
    pub fn list(&self, start: u32, len: u32) -> &[Cell] {
        &self.items[start as usize..(start + len) as usize]
    }

    /// The JSON of a scalar cell as the subgraph wrote it, quotes and all. Type names and enum
    /// values are compared this way: they never need escapes.
    #[inline]
    pub fn raw(&self, cell: Cell) -> Option<&[u8]> {
        let Cell::Raw(span) = cell else {
            return None;
        };
        Some(self.json(span))
    }

    /// The string in a cell without its quotes, when it has no escapes. Type names and enum
    /// values never have any.
    #[inline]
    pub fn plain_str(&self, cell: Cell) -> Option<&[u8]> {
        let Cell::Raw(span) = cell else {
            return None;
        };
        let inner = self.json(span).strip_prefix(b"\"")?.strip_suffix(b"\"")?;
        (!inner.contains(&b'\\')).then_some(inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_offsets_include_the_end_of_each_block() {
        let max = u32::MAX as usize;
        assert_eq!(offset(max - 1, 1), Ok(u32::MAX - 1));
        assert_eq!(offset(max, 1), Err(TooLarge));
        assert_eq!(offset(usize::MAX, 1), Err(TooLarge));
    }

    #[test]
    fn duplicates_move_references_inside_the_copy() {
        let mut arena = Arena::default();
        // before the subtree, so its offsets don't start at 0
        arena.cells.push(Cell::True);
        arena.items.push(Cell::Null);
        let first = arena.object(2).unwrap();
        let child = arena.object(1).unwrap();
        let item = arena.item_run(1).unwrap();
        let object = Cell::Object {
            class: 1,
            first: child,
        };
        arena.items[item as usize] = object;
        arena.cells[first as usize] = object;
        arena.cells[first as usize + 1] = Cell::List {
            start: item,
            len: 1,
        };
        arena.cells[child as usize] = Cell::List { start: 0, len: 0 };
        assert_eq!(arena.duplicate(1..4, 1..2), Ok(4));
        let moved = Cell::Object { class: 1, first: 6 };
        assert_eq!(
            arena.cells[4..],
            [
                moved,
                Cell::List { start: 2, len: 1 },
                Cell::List { start: 0, len: 0 }
            ]
        );
        assert_eq!(arena.items[2..], [moved]);
    }

    #[test]
    fn pool_accounts_for_empty_body_slots_and_recovers_space_on_pop() {
        let large = || Arena {
            bodies: Vec::with_capacity(POOL_BUDGET / size_of::<Bytes>() / 2 + 1),
            ..Arena::default()
        };
        POOL.with_borrow_mut(Vec::clear);
        large().give_back(RunBuffers::default());
        large().give_back(RunBuffers::default());
        let (arena, buffers) = Arena::take();
        arena.give_back(buffers);
        assert!(Arena::take().0.bodies.capacity() > 0);
        assert_eq!(Arena::take().0.bodies.capacity(), 0);
    }
}
