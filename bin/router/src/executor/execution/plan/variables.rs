//! The client's variables as requests send them, and which @defer blocks they leave on.

use super::*;

/// `@defer(if: $d)` with `"d": null` defers, like a missing `if` (its default is `true`): the
/// `@defer` variables sent as null. Only the conditions `@defer(if:)` makes read them as true:
/// `@include(if: $d)` and `@skip(if: $d)` still read null as not true.
#[cold]
fn defer_nulls(
    blocks: &[crate::fast_exec::program::DeferBlock],
    spans: &[Option<(u32, u32)>],
    variables: &[u8],
) -> Vec<u16> {
    blocks
        .iter()
        .filter_map(|b| b.var)
        .filter(|&v| {
            spans[v as usize].is_some_and(|(a, z)| &variables[a as usize..z as usize] == b"null")
        })
        .collect()
}

impl<'p, 's> OperationRun<'p, 's> {
    /// What a request sends for variable `v`: the client's value, or the router's own for a
    /// condition it works out. `None` when the client didn't send it.
    pub(super) fn var_value(&self, v: u16) -> Option<&'p [u8]> {
        if self.program.vars[v as usize].none_of.is_some() {
            return Some(if self.buffers.var_flags[v as usize] {
                b"true"
            } else {
                b"false"
            });
        }
        let (a, b) = self.buffers.var_spans[v as usize]?;
        Some(&self.variables[a as usize..b as usize])
    }

    pub(super) fn read_variables(&mut self) {
        if !self.variables.is_empty() {
            let vars = &self.program.vars;
            let spans = &mut self.buffers.var_spans;
            parse::object_entries(self.variables, |key, start, end| {
                if let Some(i) = vars.iter().position(|v| v.name.as_bytes() == key) {
                    spans[i] = Some((start, end));
                }
            });
        }
        let variables = self.variables;
        let s = &mut self.buffers;
        s.var_flags
            .extend(
                self.program
                    .vars
                    .iter()
                    .zip(&s.var_spans)
                    .map(|(v, span)| match span {
                        Some((a, b)) => &variables[*a as usize..*b as usize] == b"true",
                        None => v.default_bool.unwrap_or(false),
                    }),
            );
        let nulls = if self.program.blocks.is_empty() {
            Vec::new()
        } else {
            defer_nulls(&self.program.blocks, &s.var_spans, variables)
        };
        // the router's own, from the client's
        for (i, v) in self.program.vars.iter().enumerate() {
            if let Some(atoms) = &v.none_of {
                let holds = |&(a, want): &(u16, bool)| {
                    s.var_flags
                        .get(a as usize)
                        .is_some_and(|&x| (x || v.defer_none && nulls.contains(&a)) == want)
                };
                s.var_flags[i] = !atoms.iter().all(holds);
            }
        }
        if !self.program.blocks.is_empty() {
            return self.resolve_defer_blocks();
        }
        // Without `@defer` blocks there are no `Deferred` atoms.
        for (i, atoms) in self.program.conds.iter().enumerate() {
            s.cond_ok[i] = atoms.iter().all(|&atom| match atom {
                Atom::Var { id, want } => s.var_flags[id as usize] == want,
                Atom::Deferred(_) => true,
            });
        }
    }

    /// Conditions with `@defer` blocks: a block's atom holds where its fields go out in the
    /// primary part
    #[cold]
    pub(super) fn resolve_defer_blocks(&mut self) {
        let s = &mut self.buffers;
        let variables = self.variables;
        for (i, b) in self.program.blocks.iter().enumerate() {
            let deferred = b.deferred(|v| match s.var_spans[v as usize] {
                Some((a, z)) => match &variables[a as usize..z as usize] {
                    b"true" => Some(true),
                    b"false" => Some(false),
                    _ => None,
                },
                None => self.program.vars[v as usize].default_bool,
            });
            let effective_block = if deferred {
                i as u32
            } else if b.parent == NONE {
                NONE
            } else {
                s.effective_blocks[b.parent as usize]
            };
            s.effective_blocks.push(effective_block);
        }
        s.cond_vars.resize(self.program.conds.len(), true);
        for (i, atoms) in self.program.conds.iter().enumerate() {
            let mut vars = true;
            let mut primary = true;
            for &atom in atoms.iter() {
                match atom {
                    Atom::Var { id, want } => vars &= s.var_flags[id as usize] == want,
                    Atom::Deferred(block) => {
                        primary &= s.effective_blocks[block as usize] == NONE;
                    }
                }
            }
            s.cond_vars[i] = vars;
            s.cond_ok[i] = vars && primary;
        }
    }
}
