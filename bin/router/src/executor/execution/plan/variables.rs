//! The client's variables as requests send them, and which @defer blocks they leave on.

use super::*;

/// Whether variable `v` is a `@defer(if:)` one sent as null. `@defer(if: $d)` with `"d": null`
/// defers, like a missing `if` (its default is `true`). Only the conditions `@defer(if:)` makes
/// read it as true: `@include(if: $d)` and `@skip(if: $d)` still read null as not true.
#[cold]
fn is_defer_null(program: &ExecutionProgram, variables: &CoercedVariables, v: u16) -> bool {
    program.blocks.iter().any(|b| b.var == Some(v))
        && variables
            .at(v as usize)
            .is_some_and(|value| value.is_null())
}

impl<'p, 's> OperationRun<'p, 's> {
    /// Adds variable `v` to a request's variables: its key, then its value or the router's own for
    /// a condition it works out. Nothing when it has no value. `comma`: others are before it.
    pub(super) fn push_var(&mut self, v: u16, body: &mut Vec<u8>, comma: bool) {
        let var = &self.program.vars[v as usize];
        let key = |body: &mut Vec<u8>| {
            if comma {
                body.push(b',');
            }
            body.extend_from_slice(&var.json_key);
        };
        let s = &mut self.buffers;
        if var.none_of.is_some() {
            key(body);
            let holds = s.var_flags[v as usize];
            return body.extend_from_slice(if holds { b"true" } else { b"false" });
        }
        let Some(value) = self.variables.at(v as usize) else {
            return;
        };
        key(body);
        if let Some(json) = self.variables.json_at(v as usize) {
            return body.extend_from_slice(json);
        }
        let sent = &mut s.var_sent[v as usize];
        if let VarSent::Again(json) = sent {
            return body.extend_from_slice(json);
        }
        let start = body.len();
        sonic_rs::to_writer(&mut *body, value).expect("a JSON value serializes");
        // most variables go in one request, so the first one doesn't pay for a copy
        *sent = match sent {
            VarSent::Never => VarSent::Once,
            _ => VarSent::Again(body[start..].into()),
        };
    }

    /// Works out which conditions hold. The operation's variables come first in the program, in
    /// the order it defines them, so a variable's id is its slot.
    pub(super) fn read_variables(&mut self) {
        let program = self.program;
        let variables = &*self.variables;
        let s = &mut self.buffers;
        s.var_sent
            .resize_with(program.vars.len(), || VarSent::Never);
        s.var_flags.extend(
            program
                .vars
                .iter()
                .enumerate()
                .map(|(v, var)| match variables.at(v) {
                    Some(value) => value.as_bool() == Some(true),
                    None => var.default_bool.unwrap_or(false),
                }),
        );
        // the router's own, from the client's
        for (i, v) in program.vars.iter().enumerate() {
            if let Some(atoms) = &v.none_of {
                let holds = |&(a, want): &(u16, bool)| {
                    s.var_flags.get(a as usize).is_some_and(|&x| {
                        (x || v.defer_none && is_defer_null(program, variables, a)) == want
                    })
                };
                s.var_flags[i] = !atoms.iter().all(holds);
            }
        }
        if !program.blocks.is_empty() {
            return self.resolve_defer_blocks();
        }
        // Without `@defer` blocks there are no `Deferred` atoms.
        for (i, atoms) in program.conds.iter().enumerate() {
            s.cond_ok[i] = atoms.iter().all(|&atom| match atom {
                Atom::Var { id, want } => s.var_flags[id as usize] == want,
                Atom::Deferred(_) => true,
            });
        }
    }

    /// Whether the operation's variable `name`, or the router's own, is true
    pub(super) fn variable_holds(&self, name: &str) -> bool {
        let at = self.program.vars.iter().position(|v| &*v.name == name);
        at.is_some_and(|v| self.buffers.var_flags[v])
    }

    /// Conditions with `@defer` blocks: a block's atom holds where its fields go out in the
    /// primary part
    #[cold]
    pub(super) fn resolve_defer_blocks(&mut self) {
        let s = &mut self.buffers;
        let variables = &*self.variables;
        for (i, b) in self.program.blocks.iter().enumerate() {
            let deferred = b.deferred(|v| match variables.at(v as usize) {
                Some(value) => value.as_bool(),
                None => self.program.vars[v as usize].default_bool,
            });
            // parents come first, so the parent's part is known
            let part = if deferred {
                Part::Deferred(i as u16)
            } else {
                s.effective_part(b.parent)
            };
            s.effective_blocks.push(part);
        }
        s.cond_vars.resize(self.program.conds.len(), true);
        for (i, atoms) in self.program.conds.iter().enumerate() {
            let mut vars = true;
            let mut primary = true;
            for &atom in atoms.iter() {
                match atom {
                    Atom::Var { id, want } => vars &= s.var_flags[id as usize] == want,
                    Atom::Deferred(block) => {
                        primary &= s.effective_blocks[block as usize] == Part::Primary;
                    }
                }
            }
            s.cond_vars[i] = vars;
            s.cond_ok[i] = vars && primary;
        }
    }
}
