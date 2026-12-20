//! Where a request's response data lives: plain `Copy` cells in a few `Vec`s, pointing at the
//! subgraph bodies by index. Nothing to drop, so clearing it is O(1) and keeps the capacity for
//! the next request. (From the indexed pipeline, plugin bits left out.)

use std::cell::RefCell;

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
    /// The run's own buffers, pooled along
    pub run: crate::executor::execution::plan::RunBuffers,
}

pub const NO_GUESS: u16 = u16::MAX;

/// Arenas kept for the next request on this thread: up to one per request in flight.
const POOL_SIZE: usize = 64;
/// The most the pool keeps on one thread, so a few huge responses don't pin their memory.
const POOL_BUDGET: usize = 4 << 20;

// Store the running total at each depth. Popping an arena restores the
// previous total without walking the remaining arenas or their target lists.
#[derive(Default)]
struct ArenaPool(Vec<(Arena, usize)>);

impl ArenaPool {
    fn put(&mut self, arena: Arena) {
        if self.0.len() < POOL_SIZE {
            let total = self.0.last().map_or(0, |entry| entry.1) + arena.kept_bytes();
            if total <= POOL_BUDGET {
                self.0.push((arena, total));
            }
        }
    }

    fn take(&mut self) -> Option<Arena> {
        self.0.pop().map(|(arena, _)| arena)
    }
}

thread_local! {
    static POOL: RefCell<ArenaPool> = const { RefCell::new(ArenaPool(Vec::new())) };
}

impl Arena {
    pub fn take() -> Arena {
        POOL.with(|pool| pool.borrow_mut().take())
            .unwrap_or_default()
    }

    pub fn give_back(mut self) {
        self.clear();
        POOL.with(|pool| pool.borrow_mut().put(self));
    }

    fn kept_bytes(&self) -> usize {
        (self.cells.capacity() + self.items.capacity() + self.scratch.capacity())
            * size_of::<Cell>()
            + self.bodies.capacity() * size_of::<Bytes>()
            + self.guesses.capacity() * size_of::<u16>()
            + self.run.estimated_retained_bytes()
    }

    pub fn clear(&mut self) {
        self.bodies.clear();
        self.cells.clear();
        self.items.clear();
        self.scratch.clear();
        self.guesses.clear();
        self.run.clear();
    }

    #[inline]
    pub fn json(&self, span: Span) -> &[u8] {
        &self.bodies[span.body as usize][span.start as usize..(span.start + span.len) as usize]
    }

    /// A new block of `width` missing cells
    #[inline]
    pub fn object(&mut self, width: usize) -> u32 {
        let first = self.cells.len();
        self.cells.resize(first + width, Cell::Missing);
        first as u32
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
    fn pool_accounts_for_empty_body_slots_and_recovers_space_on_pop() {
        let large = || Arena {
            bodies: Vec::with_capacity(POOL_BUDGET / size_of::<Bytes>() / 2 + 1),
            ..Arena::default()
        };
        let mut pool = ArenaPool::default();
        pool.put(Arena::default());
        pool.put(large());
        pool.put(large());
        let a = pool.take().unwrap();
        assert!(a.bodies.capacity() > 0);
        pool.put(a);
        assert!(pool.take().unwrap().bodies.capacity() > 0);
        assert_eq!(pool.take().unwrap().bodies.capacity(), 0);
        assert!(pool.take().is_none());
    }
}
