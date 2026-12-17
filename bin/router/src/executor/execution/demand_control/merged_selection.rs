//! Selections read the way a response holds them, for costing. `gather` is for
//! `abstract_types: sum` and `by_type` for `max`: an object has one concrete type, so the
//! fragments of an abstract selection are costed per type, not added up, and a field selected
//! twice, like `type` and `... on Point { type }`, is one field in the response.

use ahash::AHashMap;

use super::{doc_conditions, DocFields, DocFragments, SetLevel};
use crate::query_planner::{
    planner::{
        doc::{Doc, Field as DocField, Sel as DocSel},
        plan_nodes::ConditionGroup,
    },
    state::supergraph_state::SupergraphState,
};
use crate::sdl::Kind;

/// A selection set, and the conditions it was selected under, which its fields inherit. Like
/// `f1` in `a @include(if: $x) { f1 } a { f2 }`, it counts only when `$x` is true.
pub(crate) type Scoped<'d> = (ConditionGroup, &'d [DocSel]);

/// What a selection set compiles from: the type it's selected on, and the selection sets merged
/// into it with their conditions. The fields of an abstract type's groups can share their
/// sub-selections, which are compiled once that way.
pub(crate) type SetKey<'d> = (&'d str, Vec<(*const DocSel, usize, ConditionGroup)>);

pub(crate) fn set_key<'d>(sets: &[Scoped<'d>], parent: &'d str) -> SetKey<'d> {
    let sets = sets.iter().map(|(when, set)| {
        let when = when.clone();
        (set.as_ptr(), set.len(), when)
    });
    (parent, sets.collect())
}

/// One response key, with every selection of it merged
pub(crate) struct MergedField<'d> {
    /// Its response key, the alias or the name
    pub key: &'d str,
    /// The type it's selected on, to find its definition. An object type over an interface,
    /// its definition can have its own `@cost` and `@listSize`.
    pub parent: &'d str,
    on_object: bool,
    pub field: &'d DocField<'d>,
    /// The conditions of each selection of it, the field counts when one of them holds. Empty
    /// when one of them has none, it always counts then.
    pub alternatives: Vec<ConditionGroup>,
    /// The sub-selections of every merged occurrence
    pub sets: Vec<Scoped<'d>>,
}

impl MergedField<'_> {
    /// The same selections of the same field, so it costs the same
    fn same(&self, other: &Self) -> bool {
        self.key == other.key
            && self.parent == other.parent
            && std::ptr::eq(self.field, other.field)
            && self.alternatives == other.alternatives
            && self.sets.len() == other.sets.len()
            && self
                .sets
                .iter()
                .zip(&other.sets)
                .all(|(a, b)| std::ptr::eq(a.1, b.1) && a.0 == b.0)
    }
}

/// The fields an object of some concrete types gets
pub(crate) struct TypeGroup<'d> {
    /// Empty when it's the same for every type
    pub types: Vec<&'d str>,
    pub fields: Vec<MergedField<'d>>,
}

pub(crate) struct SelectionGroups<'d> {
    /// When `groups` is per type: the fields every group and the fallback have alike, left out
    /// of them, so they're costed once
    pub shared: Vec<MergedField<'d>>,
    /// One per distinct set of fields, a single one when no fragment narrows the type
    pub groups: Vec<TypeGroup<'d>>,
    /// When `groups` is per type: the fields of an object whose type none of them lists
    pub fallback: Option<Vec<MergedField<'d>>>,
}

/// Where selections are read from
#[derive(Clone, Copy)]
pub(crate) struct Selections<'d> {
    pub doc: &'d Doc<'d>,
    pub schema: &'d SupergraphState<'d>,
    /// Name positions of fields taken out (`ExecutionProgram::masked`), sorted
    pub masked: &'d [u32],
}

impl<'d> Selections<'d> {
    /// Groups `sets`, selected on `parent`, by the concrete types their fragments narrow to
    pub fn by_type(
        self,
        sets: &[Scoped<'d>],
        parent: &'d str,
        level: SetLevel,
    ) -> SelectionGroups<'d> {
        let parent_kind = self.schema.definitions.get(parent).map(|d| d.kind);
        let mut narrowing: Vec<&'d str> = Vec::new();
        if matches!(parent_kind, Some(Kind::Interface | Kind::Union)) {
            for (_, set) in sets {
                self.type_conditions(set, &mut |ty| {
                    if ty != parent && !narrowing.contains(&ty) {
                        narrowing.push(ty);
                    }
                });
            }
        }
        if narrowing.is_empty() {
            // every fragment applies, or for an object, those on its type, its interfaces and
            // unions
            let applies =
                |ty: &str| parent_kind.is_none() || ty == parent || self.is_possible(ty, parent);
            return SelectionGroups {
                shared: Vec::new(),
                groups: vec![TypeGroup {
                    types: Vec::new(),
                    fields: self.fields(sets, parent, level, &applies),
                }],
                fallback: None,
            };
        }

        // The concrete types the fragments name, and the abstract ones too: a subgraph that has
        // an interface as an `@interfaceObject` answers with the interface's name as
        // `__typename`. Types the parent can't be, like the other implementations of
        // `... on Node`, are left out, they'd only make groups that never match.
        let parent_types = self.schema.all_possible_types(parent);
        let mut candidates = narrowing.clone();
        for ty in &narrowing {
            let possible = self.schema.all_possible_types(ty).into_iter().flatten();
            let of_parent = |ty: &&str| parent_types.is_none_or(|types| types.contains(ty));
            candidates.extend(possible.copied().filter(of_parent));
        }
        candidates.sort_unstable();
        candidates.dedup();

        // which narrowing fragments apply to each candidate, a group per distinct answer
        let mut signatures: Vec<(Vec<bool>, Vec<&'d str>)> = Vec::new();
        for candidate in candidates {
            let signature: Vec<bool> = narrowing
                .iter()
                .map(|ty| *ty == candidate || self.is_possible(ty, candidate))
                .collect();
            match signatures.iter_mut().find(|(s, _)| *s == signature) {
                Some((_, types)) => types.push(candidate),
                None => signatures.push((signature, vec![candidate])),
            }
        }
        let mut groups: Vec<TypeGroup<'d>> = signatures
            .into_iter()
            .map(|(signature, types)| {
                let applies = |ty: &str| {
                    let at = narrowing.iter().position(|narrowed| *narrowed == ty);
                    ty == parent || at.is_some_and(|at| signature[at])
                };
                TypeGroup {
                    types,
                    fields: self.fields(sets, parent, level, &applies),
                }
            })
            .collect();
        let mut fallback = self.fields(sets, parent, level, &|ty| ty == parent);

        // A field no fragment touches is the same in every group. Compiled once per group, its
        // sub-selections would be too, as many times as there are groups at each level.
        let is_shared = |field: &MergedField<'d>| {
            let has = |fields: &[MergedField<'d>]| fields.iter().any(|other| other.same(field));
            groups.iter().all(|group| has(&group.fields)) && has(&fallback)
        };
        let shared_keys: Vec<&str> = fallback
            .iter()
            .filter(|field| is_shared(field))
            .map(|field| field.key)
            .collect();
        for group in &mut groups {
            group.fields.retain(|f| !shared_keys.contains(&f.key));
        }
        let shared = fallback
            .extract_if(.., |f| shared_keys.contains(&f.key))
            .collect();
        SelectionGroups {
            shared,
            groups,
            fallback: Some(fallback),
        }
    }

    /// The selections of `sels` the way the response has them: fields by response key and
    /// conditions (copies under different conditions count apart, like each copy's own), a
    /// fragment every `parent` object gets merged into it, other fragments by type. Each field
    /// and fragment set keeps its conditions: `on`, its fragments' `@include`/`@skip` and its
    /// own. A literal condition that leaves a selection out drops it.
    pub fn gather(
        self,
        sels: &'d [DocSel],
        parent: &str,
        level: SetLevel,
        on: &ConditionGroup,
        fields: &mut DocFields<'d>,
        fragments: &mut DocFragments<'d>,
    ) {
        let doc = self.doc;
        for &sel in sels {
            // `@include(if: $a)` inside `@skip(if: $a)` is never there
            let own = doc_conditions(doc, doc.sel_dirs(sel));
            let Some(when) = own.and_then(|own| on.and(&own)) else {
                continue;
            };
            if let DocSel::Field(i) = sel {
                let field = &doc.fields[i as usize];
                if level.is_left_out(doc, field, self.masked) {
                    continue;
                }
                let key = field.alias.unwrap_or(field.name);
                match fields
                    .iter_mut()
                    .find(|(k, copies)| *k == key && copies[0].0 == when)
                {
                    Some((_, copies)) => copies.push((when, field)),
                    None => fields.push((key, vec![(when, field)])),
                }
                continue;
            }
            let Some((condition, inner)) = self.fragment(sel) else {
                continue;
            };
            // `... on Shape` inside `... on Square` is on a `Square`
            let narrower = condition.filter(|c| *c != parent && !self.is_possible(c, parent));
            match narrower {
                None => self.gather(inner, parent, level, &when, fields, fragments),
                Some(c) => match fragments.iter_mut().find(|(t, _)| *t == c) {
                    Some((_, sets)) => sets.push((when, inner)),
                    None => fragments.push((c, vec![(when, inner)])),
                },
            }
        }
    }

    /// The type of `parent` objects that a fragment on `condition` applies to: an object stays
    /// what it is in `... on Shape`
    fn narrowed(self, parent: &'d str, condition: Option<&'d str>) -> &'d str {
        match condition {
            Some(condition) if !self.is_possible(condition, parent) => condition,
            _ => parent,
        }
    }

    fn is_possible(self, abstract_type: &str, concrete_type: &str) -> bool {
        self.schema
            .all_possible_types(abstract_type)
            .is_some_and(|types| types.contains(concrete_type))
    }

    /// The type condition and selections of a fragment. Operations are validated, spreads don't
    /// cycle.
    fn fragment(self, sel: DocSel) -> Option<(Option<&'d str>, &'d [DocSel])> {
        let doc = self.doc;
        match sel {
            DocSel::Field(_) => None,
            DocSel::Inline(i) => {
                let inline = &doc.inlines[i as usize];
                Some((inline.cond, doc.set(inline.set)))
            }
            DocSel::Spread(i) => {
                let name = doc.spreads[i as usize].name;
                let fragment = doc.frags.iter().rfind(|f| f.name == name)?;
                Some((Some(fragment.cond), doc.set(fragment.set)))
            }
        }
    }

    /// Calls `found` with the type condition of every fragment, nested ones too, not those
    /// under a field
    fn type_conditions(self, sels: &'d [DocSel], found: &mut dyn FnMut(&'d str)) {
        for &sel in sels {
            if let Some((condition, inner)) = self.fragment(sel) {
                if let Some(ty) = condition {
                    found(ty);
                }
                self.type_conditions(inner, found);
            }
        }
    }

    fn fields(
        self,
        sets: &[Scoped<'d>],
        parent: &'d str,
        level: SetLevel,
        applies: &dyn Fn(&str) -> bool,
    ) -> Vec<MergedField<'d>> {
        let mut merger = FieldMerger::default();
        for (when, set) in sets {
            self.collect(set, parent, level, applies, when, &mut merger);
        }
        for merged in &mut merger.fields {
            // selected under the same conditions every time, the field's own check covers them
            if merged.sets.windows(2).all(|pair| pair[0].0 == pair[1].0) {
                for (when, _) in &mut merged.sets {
                    *when = ConditionGroup::default();
                }
            }
        }
        merger.fields
    }

    fn collect(
        self,
        sels: &'d [DocSel],
        parent: &'d str,
        level: SetLevel,
        applies: &dyn Fn(&str) -> bool,
        on: &ConditionGroup,
        merger: &mut FieldMerger<'d>,
    ) {
        let doc = self.doc;
        for &sel in sels {
            // a literal condition can leave it out, or one that contradicts those around it
            let own = doc_conditions(doc, doc.sel_dirs(sel));
            let Some(when) = own.and_then(|own| on.and(&own)) else {
                continue;
            };
            if let DocSel::Field(i) = sel {
                let field = &doc.fields[i as usize];
                if !level.is_left_out(doc, field, self.masked) {
                    let definition = self.schema.definitions.get(parent);
                    let on_object = definition.is_some_and(|d| d.kind == Kind::Object);
                    merger.add(parent, on_object, field, doc.set(field.set), when);
                }
                continue;
            }
            let Some((condition, inner)) = self.fragment(sel) else {
                continue;
            };
            if condition.is_none_or(applies) {
                let parent = self.narrowed(parent, condition);
                self.collect(inner, parent, level, applies, &when, merger);
            }
        }
    }
}

#[derive(Default)]
struct FieldMerger<'d> {
    fields: Vec<MergedField<'d>>,
    /// Where each response key is in `fields`
    by_key: AHashMap<&'d str, usize>,
}

impl<'d> FieldMerger<'d> {
    /// Merges `field` into the field of its response key, whatever its conditions: a response
    /// holds a key once
    fn add(
        &mut self,
        parent: &'d str,
        on_object: bool,
        field: &'d DocField<'d>,
        set: &'d [DocSel],
        when: ConditionGroup,
    ) {
        let key = field.alias.unwrap_or(field.name);
        let at = *self.by_key.entry(key).or_insert(self.fields.len());
        let sets = if set.is_empty() {
            Vec::new()
        } else {
            vec![(when.clone(), set)]
        };
        let Some(merged) = self.fields.get_mut(at) else {
            self.fields.push(MergedField {
                key,
                parent,
                on_object,
                field,
                alternatives: if when.is_empty() {
                    Vec::new()
                } else {
                    vec![when]
                },
                sets,
            });
            return;
        };
        if on_object && !merged.on_object {
            merged.parent = parent;
            merged.on_object = true;
            merged.field = field;
        }
        if when.is_empty() {
            merged.alternatives.clear();
        } else if !merged.alternatives.is_empty() && !merged.alternatives.contains(&when) {
            merged.alternatives.push(when);
        }
        merged.sets.extend(sets);
    }
}
