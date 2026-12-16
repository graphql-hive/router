use std::collections::btree_map::Entry;

use super::{Expr, FieldSet, Head, Member, Selection, Step};

impl FieldSet {
    /// Requests the entire value at an output path. For example, `&["author", "id"]`
    /// requests just the author's ID, unless `&["author"]` is also requested.
    pub fn select(&mut self, path: &[impl AsRef<str>]) {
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

impl Selection {
    /// Returns a mapping that skips unneeded output fields where safe. An empty set
    /// requests the whole value. The result may still contain extra fields, including
    /// `__typename`, so callers must still project it onto the requested fields.
    pub fn prune(&self, fields: &FieldSet) -> Self {
        Self(self.0.prune(fields))
    }
}

impl Expr {
    fn prune(&self, fields: &FieldSet) -> Self {
        if fields.0.is_empty() {
            return self.clone();
        }
        let literal = matches!(self, Self::Object(_) | Self::LegacyObject(_));
        let prune = |member: &Member| {
            let Some(name) = &member.name else {
                return Some(member.clone());
            };
            if let Some(children) = fields.0.get(name) {
                return Some(Member {
                    name: Some(name.clone()),
                    explicit_spread: member.explicit_spread,
                    value: member.value.prune(children),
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
        match self {
            Self::Fields(items) => Self::Fields(members(items)),
            Self::Object(items) => Self::Object(members(items)),
            Self::LegacyObject(items) => Self::LegacyObject(members(items)),
            Self::Path(head, steps, Some(items)) => {
                Self::Path(head.clone(), steps.clone(), Some(members(items)))
            }
            _ => self.clone(),
        }
    }
}
