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
    pub run: crate::executor::execution::plan::Scratch,
}

pub const NO_GUESS: u16 = u16::MAX;

/// Arenas kept for the next request on this thread: up to one per request in flight.
const POOL_SIZE: usize = 64;
/// The most the pool keeps on one thread, so a few huge responses don't pin their memory.
const POOL_BUDGET: usize = 4 << 20;

thread_local! {
    static POOL: RefCell<Vec<Arena>> = const { RefCell::new(Vec::new()) };
    // arenas taken on this thread, so the idle trim can tell a quiet worker from a busy one
    static TAKEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TRIM_STARTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Once per worker thread, every 5 s, if the worker ran no request since the last tick, drops
/// its pooled arenas and has the allocator hand this thread's free pages back to the os. The
/// allocator only does that on its own while the thread allocates, so without this a quiet
/// worker keeps its burst-time memory until it gets busy again.
pub fn start_idle_trim() {
    if TRIM_STARTED.replace(true) {
        return;
    }
    ntex::rt::spawn(async {
        let mut seen = u64::MAX;
        loop {
            ntex::time::sleep(ntex::time::Millis(5_000)).await;
            let taken = TAKEN.get();
            if taken == seen {
                POOL.with(|pool| *pool.borrow_mut() = Vec::new());
                unsafe extern "C" {
                    fn mi_collect(force: bool);
                }
                // SAFETY: plain call into the allocator, collects only this thread's heap
                unsafe { mi_collect(true) };
            }
            seen = taken;
        }
    });
}

impl Arena {
    pub fn take() -> Arena {
        TAKEN.set(TAKEN.get() + 1);
        POOL.with(|pool| pool.borrow_mut().pop())
            .unwrap_or_default()
    }

    pub fn give_back(mut self) {
        self.clear();
        POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            let kept: usize = pool.iter().map(Arena::kept_bytes).sum();
            if pool.len() < POOL_SIZE && kept + self.kept_bytes() <= POOL_BUDGET {
                pool.push(self);
            }
        });
    }

    fn kept_bytes(&self) -> usize {
        (self.cells.capacity() + self.items.capacity() + self.scratch.capacity())
            * size_of::<Cell>()
            + self.guesses.capacity() * 2
            + self.run.kept_bytes()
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
