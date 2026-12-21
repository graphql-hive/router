use std::collections::btree_map::Entry;

use super::{Expr, FieldSet, Head, Member, Step};

pub(crate) trait FieldSetExt {
    /// Requests the entire value at an output path. For example, `&["author", "id"]`
    /// requests just the author's ID, unless `&["author"]` is also requested.
    fn select(&mut self, path: &[impl AsRef<str>]);
}

impl FieldSetExt for FieldSet {
    fn select(&mut self, path: &[impl AsRef<str>]) {
        let Some((leaf, parents)) = path.split_last() else {
            return;
        };
        let mut fields = self;
        for name in parents {
            fields = match fields.0.entry(name.as_ref().to_owned()) {
                Entry::Vacant(entry) => entry.insert(Self::default()),
                Entry::Occupied(entry) if entry.get().0.is_empty() => return,
                Entry::Occupied(entry) => entry.into_mut(),
            };
        }
        fields.0.insert(leaf.as_ref().to_owned(), Self::default());
    }
}

pub(super) fn prune(expr: &Expr, fields: &FieldSet) -> Expr {
    if fields.0.is_empty() {
        return expr.clone();
    }
    let literal = matches!(expr, Expr::Object(_) | Expr::LegacyObject(_));
    let prune = |member: &Member| {
        let Some(name) = &member.name else {
            return Some(member.clone());
        };
        if let Some(children) = fields.0.get(name) {
            return Some(Member {
                name: Some(name.clone()),
                explicit_spread: member.explicit_spread,
                value: prune(&member.value, children),
            });
        }
        // unlike object literals, selections pass scalars and null through when
        // empty. keep anything that could produce a field on those inputs.
        let needs_object = match &member.value {
            Expr::Path(Head::Key(_), ..) => true,
            Expr::Path(Head::Dollar | Head::At, steps, _) => {
                matches!(steps.first(), Some(Step::Key(_)))
            }
            _ => false,
        };
        (name == "__typename" || (!literal && !needs_object)).then(|| member.clone())
    };
    let members = |items: &[Member]| items.iter().filter_map(prune).collect();
    match expr {
        Expr::Fields(items) => Expr::Fields(members(items)),
        Expr::Object(items) => Expr::Object(members(items)),
        Expr::LegacyObject(items) => Expr::LegacyObject(members(items)),
        Expr::Path(head, steps, Some(items)) => {
            Expr::Path(head.clone(), steps.clone(), Some(members(items)))
        }
        _ => expr.clone(),
    }
}
