//! Merging what a subgraph sent into what's stored: cell by cell, no value trees.

use crate::executor::response::storage::{Arena, Cell, TooLarge};

impl Arena {
    /// Merges `source` into what `target` holds: a null or missing source changes nothing,
    /// objects merge cell by cell, lists zip by index, anything else replaces the target.
    /// Returns the target's new value when it changes. The source's nested objects are shared,
    /// not copied. `widths` are the class widths.
    pub fn merge(&mut self, widths: &[u16], target: Cell, source: Cell) -> Option<Cell> {
        match (target, source) {
            (_, Cell::Missing | Cell::Null) => None,
            (Cell::Object { class: a, first: t }, Cell::Object { class: b, first: s })
                if a == b =>
            {
                if t != s {
                    self.merge_object(widths, widths[a as usize], t, s);
                }
                None
            }
            (Cell::List { start: t, len: tl }, Cell::List { start: s, len: sl }) => {
                for i in 0..tl.min(sl) {
                    let target = self.items[(t + i) as usize];
                    let source = self.items[(s + i) as usize];
                    if let Some(v) = self.merge(widths, target, source) {
                        self.items[(t + i) as usize] = v;
                    }
                }
                None
            }
            _ => Some(source),
        }
    }

    /// Merges the block at `source` into the block at `target`, both `width` wide.
    pub fn merge_object(&mut self, widths: &[u16], width: u16, target: u32, source: u32) {
        for i in 0..width as u32 {
            let s = self.cells[(source + i) as usize];
            if s == Cell::Missing {
                continue;
            }
            let t = self.cells[(target + i) as usize];
            if t == Cell::Missing {
                self.cells[(target + i) as usize] = s;
            } else if let Some(v) = self.merge(widths, t, s) {
                self.cells[(target + i) as usize] = v;
            }
        }
    }

    /// `cell` with nested blocks of its own: for a value merged into two objects that get
    /// different values under it later (a `@fromContext` value from each one's ancestors).
    /// Fails when it doesn't fit the arena: it only appends, so what's stored is unchanged.
    #[cold]
    pub fn deep_copy(&mut self, widths: &[u16], cell: Cell) -> Result<Cell, TooLarge> {
        Ok(match cell {
            Cell::Object { class, first } => {
                let width = widths[class as usize] as u32;
                let copy = self.object(width as usize)?;
                for i in 0..width {
                    let c = self.deep_copy(widths, self.cells[(first + i) as usize])?;
                    self.cells[(copy + i) as usize] = c;
                }
                Cell::Object { class, first: copy }
            }
            Cell::List { start, len } => {
                let copy = self.item_run(len as usize)?;
                for i in 0..len {
                    let c = self.deep_copy(widths, self.items[(start + i) as usize])?;
                    self.items[(copy + i) as usize] = c;
                }
                Cell::List { start: copy, len }
            }
            other => other,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_copies_own_their_nested_blocks() {
        let widths = [1, 1];
        let mut arena = Arena::default();
        let inner = arena.object(1).unwrap();
        arena.cells[inner as usize] = Cell::True;
        let list = arena.item_run(1).unwrap();
        arena.items[list as usize] = Cell::Object {
            class: 1,
            first: inner,
        };
        let outer = arena.object(1).unwrap();
        arena.cells[outer as usize] = Cell::List {
            start: list,
            len: 1,
        };
        let source = Cell::Object {
            class: 0,
            first: outer,
        };
        let Ok(Cell::Object { first, .. }) = arena.deep_copy(&widths, source) else {
            panic!("no copy");
        };
        let Cell::List { start, len: 1 } = arena.cells[first as usize] else {
            panic!("no list");
        };
        assert_ne!(start, list);
        let Cell::Object { first: copied, .. } = arena.items[start as usize] else {
            panic!("no item");
        };
        assert_ne!(copied, inner);
        // a write under the copy leaves the source alone
        arena.cells[copied as usize] = Cell::False;
        assert_eq!(arena.cells[inner as usize], Cell::True);
    }
}
