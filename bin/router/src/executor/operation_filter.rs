use ahash::HashMap;
use std::collections::hash_map::Entry;

use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::response::graphql_error::GraphQLError;
use crate::query_planner::planner::doc::{Dir as DocDir, Doc, Sel as DocSel, Value as DocValue};
use sonic_rs::JsonValueTrait;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OperationFilterError {
    #[error("Field `{field_name}` not found on type `{parent_type_name}` in schema")]
    FieldNotFound {
        parent_type_name: String,
        field_name: String,
    },
}

pub struct FieldInfo<'exec> {
    pub response_key: &'exec str,
    pub field_name: &'exec str,
    /// The type that declares the field
    pub parent_type_name: &'exec str,
    pub output_type_name: &'exec str,
    pub is_non_null: bool,
}

pub struct TypeConditionInfo<'exec> {
    /// `User` in `... on User { ... }`
    pub type_condition: &'exec str,
    /// The type the fragment is written inside before it becomes more specific
    /// `Node` in `node { ... on User { ... } }`
    pub parent_type_name: &'exec str,
}

impl Selection<'_> {
    pub const fn keep(&self) -> FilterDecision {
        FilterDecision::Keep
    }

    pub fn reject(&self, error: GraphQLError) -> FilterDecision {
        FilterDecision::Reject { error }
    }
}

pub enum Selection<'exec> {
    Field(FieldInfo<'exec>),
    Fragment(TypeConditionInfo<'exec>),
}

#[derive(Clone)]
pub enum FilterDecision {
    Keep,
    Reject { error: GraphQLError },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NullPropagation {
    /// Parent is unaffected.
    None,
    /// A non-null child was removed, the parent must be nullified too
    Propagate,
}

impl NullPropagation {
    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Propagate, _) | (_, Self::Propagate) => Self::Propagate,
            _ => Self::None,
        }
    }

    fn is_propagate(self) -> bool {
        matches!(self, Self::Propagate)
    }
}

/// A single step in a rejected-path trail: either a field's response key, or the
/// type condition of an inline fragment it was reached through
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathSegment<'exec> {
    Field(&'exec str),
    Fragment(&'exec str),
}

#[derive(Default)]
pub struct OperationFilterOutput<'exec> {
    /// Errors to report to the client, one per denied field or fragment.
    pub errors: Vec<GraphQLError>,
    pub rejected_paths: Vec<Vec<PathSegment<'exec>>>,
    /// The written fields the request goes without everywhere they're used, as indexes into
    /// the parse's field table, sorted. The planner leaves them out of the subgraph requests.
    pub(crate) rejected_fields: Vec<u32>,
}

impl<'exec> OperationFilterOutput<'exec> {
    pub fn has_changes(&self) -> bool {
        !self.errors.is_empty() || !self.rejected_paths.is_empty()
    }
}

/// The operation an operation filter walks
#[derive(Clone, Copy)]
pub struct FilterTarget<'exec> {
    pub doc: &'exec Doc<'exec>,
    /// Picks the operation in a document with more than one
    pub operation_name: Option<&'exec str>,
    pub root_type_name: &'exec str,
    /// Whether the router defers. When it doesn't, `@defer` doesn't count and a null goes
    /// right through it.
    pub defer: bool,
}

/// What an operation filter does with the selections `@skip` and `@include` leave out of this
/// request
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SkippedSelections {
    /// Walk them too, so a field rejected there is in `rejected_fields` (with no error or
    /// path). The plan then doesn't depend on the variables.
    Walk,
    /// Leave them out, like the request does
    Ignore,
}

/// Walks the parse stage's document with `visitor` deciding on each field and fragment.
/// Spreads are followed into their fragments, a fragment on the type it's already in is
/// see-through, nested fragments fold into the most specific type, and a field reached twice
/// gets one error. A rejected path names concrete types only, the ones the writer checks
/// objects against, so a fragment on an interface or union stands for each of its object types.
pub fn filter_doc<'exec>(
    schema_metadata: &'exec SchemaMetadata<'exec>,
    target: FilterTarget<'exec>,
    variable_payload: &'exec CoerceVariablesPayload,
    skipped: SkippedSelections,
    mut visitor: impl FnMut(&Selection<'exec>) -> FilterDecision,
) -> Result<OperationFilterOutput<'exec>, OperationFilterError> {
    let FilterTarget {
        doc,
        operation_name,
        root_type_name,
        defer,
    } = target;
    let Some(op) = doc
        .ops
        .iter()
        .find(|op| operation_name.is_none() || op.name == operation_name)
    else {
        return Ok(OperationFilterOutput::default());
    };
    let mut ctx = DocContext {
        schema_metadata,
        doc,
        variable_payload,
        defer,
        decisions: HashMap::default(),
        seen: ahash::HashSet::default(),
        path: Vec::new(),
        result: OperationFilterOutput::default(),
        out: vec![false; doc.fields.len()],
        kept: vec![false; doc.fields.len()],
        kept_typed: ahash::HashSet::default(),
        abstract_out: Vec::new(),
        defer_id: 0,
        defers: 0,
        copies: has_repeated_keys(doc),
        merged: Vec::new(),
        quiet: false,
        walk_skipped: skipped == SkippedSelections::Walk,
    };
    ctx.set(doc.set(op.set), root_type_name, &mut visitor)?;
    ctx.keep_typed_ones();
    ctx.merge_same_path();
    // a field out at one place and in at another (a fragment spread twice) stays in the
    // requests, the writer nulls it where it's out
    ctx.result.rejected_fields = (0..doc.fields.len() as u32)
        .filter(|&i| ctx.out[i as usize] && !ctx.kept[i as usize])
        .collect();
    Ok(ctx.result)
}

struct DocContext<'exec> {
    schema_metadata: &'exec SchemaMetadata<'exec>,
    doc: &'exec Doc<'exec>,
    variable_payload: &'exec CoerceVariablesPayload,
    /// whether `@defer` defers at all
    defer: bool,
    decisions: HashMap<(&'exec str, &'exec str), FilterDecision>,
    /// where errors were reported, so a field reached twice gets one
    seen: ahash::HashSet<Vec<PathSegment<'exec>>>,
    path: Vec<PathSegment<'exec>>,
    result: OperationFilterOutput<'exec>,
    /// Per written field: rejected at some place, kept at some place
    out: Vec<bool>,
    kept: Vec<bool>,
    /// Kept fields right under an object type's fragment: `nodes|Img.label`
    kept_typed: ahash::HashSet<u64>,
    /// Fields denied on an interface or union, with that type: `... on Img { label }` next to
    /// a denied `Node.label` still gets Img's
    abstract_out: Vec<(Vec<PathSegment<'exec>>, &'exec str)>,
    /// which deferred fragment the walk is in, 0 for none. A deferred copy of a field fails
    /// on its own, so it never takes the primary one down with it
    defer_id: u32,
    defers: u32,
    /// whether two fields with a selection may share a response key, so `merged` is worth it
    copies: bool,
    /// Fields with a selection, per visit: (path, defer id, field, gone). Copies at one
    /// response path are one response field, so if one goes they all go
    merged: Vec<(u64, u32, u32, bool)>,
    /// in a selection `@skip`/`@include` leaves out of this request: a denied field is still
    /// out of the plan (plans don't depend on variable values), but nothing is reported or
    /// nulled, and nothing counts as kept
    quiet: bool,
    walk_skipped: bool,
}

impl<'exec> DocContext<'exec> {
    fn set(
        &mut self,
        sels: &'exec [DocSel],
        parent: &'exec str,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<NullPropagation, OperationFilterError> {
        let doc = self.doc;
        let mut out = NullPropagation::None;
        for &sel in sels {
            let dirs = doc.sel_dirs(sel);
            if self.is_ignored(dirs) {
                if !self.walk_skipped {
                    continue;
                }
                let quiet = std::mem::replace(&mut self.quiet, true);
                self.sel(sel, dirs, parent, visitor)?;
                self.quiet = quiet;
                continue;
            }
            out = out.or(self.sel(sel, dirs, parent, visitor)?);
        }
        Ok(out)
    }

    #[inline(always)]
    fn sel(
        &mut self,
        sel: DocSel,
        dirs: &'exec [DocDir<'exec>],
        parent: &'exec str,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<NullPropagation, OperationFilterError> {
        let doc = self.doc;
        let (cond, inner) = match sel {
            DocSel::Field(i) => return self.field(i, parent, visitor),
            DocSel::Inline(i) => {
                let inl = &doc.inlines[i as usize];
                (inl.cond, inl.set)
            }
            DocSel::Spread(i) => {
                let name = doc.spreads[i as usize].name;
                let Some(frag) = doc.frags.iter().rfind(|f| f.name == name) else {
                    return Ok(NullPropagation::None);
                };
                (Some(frag.cond), frag.set)
            }
        };
        let deferred = self.is_deferred(dirs);
        let outer = self.defer_id;
        if deferred {
            self.defers += 1;
            self.defer_id = self.defers;
        }
        let w = self.fragment(cond, doc.set(inner), parent, deferred, visitor);
        self.defer_id = outer;
        w
    }

    fn fragment(
        &mut self,
        cond: Option<&'exec str>,
        sels: &'exec [DocSel],
        parent: &'exec str,
        deferred: bool,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<NullPropagation, OperationFilterError> {
        // the type the walk is narrowed to already, by a fragment right above
        let narrowed = match self.path.last() {
            Some(PathSegment::Fragment(t)) => Some(*t),
            _ => None,
        };
        // `... on User` inside `User` (or no type at all) adds nothing
        let Some(cond) = cond.filter(|c| *c != parent && Some(*c) != narrowed) else {
            let w = self.set(sels, parent, visitor)?;
            return Ok(self.stop_at_defer(w, deferred));
        };
        let sm = self.schema_metadata;
        // a fragment on an interface or union holds the fields of the object it turns out to be,
        // with that object's rules, never the abstract type's own
        if !sm.is_object_type(cond) {
            // `... on Node` inside a `Doc`: the fields are Doc's, with Doc's rules
            if sm.is_object_type(parent) {
                let w = self.set(sels, parent, visitor)?;
                return Ok(self.stop_at_defer(w, deferred));
            }
            // `... on Node` inside a union or another interface: one walk per object type it
            // can be, so a rule on `Doc.note` counts and not just the one on `Node.note`
            let mut objects: Vec<&'exec str> = sm
                .possible_types
                .of(cond)
                .filter(|t| {
                    sm.is_object_type(t)
                        && sm.possible_types.entity_satisfies_type_condition(t, parent)
                })
                .collect();
            if !objects.is_empty() {
                objects.sort_unstable();
                let mut out = NullPropagation::None;
                for t in objects {
                    out = out.or(self.fragment(Some(t), sels, parent, deferred, visitor)?);
                }
                return Ok(out);
            }
        }
        let decision = visitor(&Selection::Fragment(TypeConditionInfo {
            type_condition: cond,
            parent_type_name: parent,
        }));
        // one fragment segment between fields, the most specific type of the two
        let segment = match narrowed {
            Some(t) if !self.schema_metadata.is_object_type(cond) => t,
            _ => cond,
        };
        if narrowed.is_some() {
            self.path.pop();
        }
        self.path.push(PathSegment::Fragment(segment));
        let w = match decision {
            FilterDecision::Keep => {
                let w = self.set(sels, cond, visitor)?;
                self.stop_at_defer(w, deferred)
            }
            FilterDecision::Reject { error } => {
                self.error(error);
                self.reject_all(sels);
                NullPropagation::None
            }
        };
        self.path.pop();
        if let Some(t) = narrowed {
            self.path.push(PathSegment::Fragment(t));
        }
        Ok(w)
    }

    /// a null stops at a deferred fragment: the deferred part fails, the data around it stays
    fn stop_at_defer(&self, w: NullPropagation, deferred: bool) -> NullPropagation {
        if deferred {
            NullPropagation::None
        } else {
            w
        }
    }

    fn field(
        &mut self,
        i: u32,
        parent: &'exec str,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<NullPropagation, OperationFilterError> {
        let field = &self.doc.fields[i as usize];
        let field_name = field.name;
        let response_key = field.alias.unwrap_or(field_name);
        // introspection fields are answered by the router, not planned
        if field_name == "__typename" || field_name == "__schema" || field_name == "__type" {
            self.kept[i as usize] = true;
            return Ok(NullPropagation::None);
        }
        let info = self
            .schema_metadata
            .get_type_fields(parent)
            .and_then(|fields| fields.get(field_name))
            .ok_or_else(|| OperationFilterError::FieldNotFound {
                parent_type_name: parent.to_string(),
                field_name: field_name.to_string(),
            })?;
        let output_type_name = info.output_type_name;
        let is_non_null = info.nullability.is_non_null();
        let decision = match self.decisions.entry((parent, field_name)) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => entry
                .insert(visitor(&Selection::Field(FieldInfo {
                    response_key,
                    field_name,
                    parent_type_name: parent,
                    output_type_name,
                    is_non_null,
                })))
                .clone(),
        };
        let merged = !self.quiet
            && self.copies
            && field.set.0 != field.set.1
            && matches!(decision, FilterDecision::Keep);
        self.path.push(PathSegment::Field(response_key));
        let gone = match decision {
            FilterDecision::Reject { error } => {
                self.reject_here();
                self.error(error);
                if !self.quiet && !self.schema_metadata.is_object_type(parent) {
                    self.abstract_out.push((self.path.clone(), parent));
                }
                true
            }
            FilterDecision::Keep if field.set.0 == field.set.1 => false,
            FilterDecision::Keep => {
                // children that are out get nulled on their own, the field stays an object
                // around them. Only a non-null child's null takes it down.
                let w = self.set(self.doc.set(field.set), output_type_name, visitor)?;
                if w.is_propagate() {
                    self.reject_here();
                }
                // out or kept gets settled in `merge_same_path`, once every copy is seen
                if merged {
                    self.merged
                        .push((self.path_key(), self.defer_id, i, w.is_propagate()));
                }
                w.is_propagate()
            }
        };
        if !gone && !self.quiet && self.path.len() >= 2 {
            if let PathSegment::Fragment(t) = self.path[self.path.len() - 2] {
                if self.schema_metadata.is_object_type(t) {
                    self.kept_typed.insert(self.path_key());
                }
            }
        }
        self.path.pop();
        if merged {
            // settled later
        } else if gone {
            self.out[i as usize] = true;
        } else if !self.quiet {
            self.kept[i as usize] = true;
        }
        Ok(if gone && is_non_null {
            NullPropagation::Propagate
        } else {
            NullPropagation::None
        })
    }

    /// Every field under a denied fragment
    fn reject_all(&mut self, sels: &'exec [DocSel]) {
        let doc = self.doc;
        for &sel in sels {
            let inner = match sel {
                DocSel::Field(i) => {
                    let f = &doc.fields[i as usize];
                    self.path
                        .push(PathSegment::Field(f.alias.unwrap_or(f.name)));
                    self.reject_here();
                    self.path.pop();
                    self.out[i as usize] = true;
                    continue;
                }
                DocSel::Inline(i) => doc.inlines[i as usize].set,
                DocSel::Spread(i) => {
                    let name = doc.spreads[i as usize].name;
                    let Some(frag) = doc.frags.iter().rfind(|f| f.name == name) else {
                        continue;
                    };
                    frag.set
                }
            };
            // a nested fragment's fields go under the outer one's type: out for it anyway
            self.reject_all(doc.set(inner));
        }
    }

    /// The current path as rejected, once per object type its fragment segments stand for
    /// A field denied on an interface but kept under one of its object types' fragments at the
    /// same key: out for the other types only, the kept one shows
    fn keep_typed_ones(&mut self) {
        if self.kept_typed.is_empty() {
            return;
        }
        for (path, parent) in std::mem::take(&mut self.abstract_out) {
            let Some(possible) = self.schema_metadata.get_possible_types(parent) else {
                continue;
            };
            let typed = |t: &'exec str| {
                let mut p = path.clone();
                p.insert(p.len() - 1, PathSegment::Fragment(t));
                p
            };
            let kept = |p: &[PathSegment<'exec>]| self.kept_typed.contains(&hash_path(p));
            if !possible.iter().any(|t| kept(&typed(t))) {
                continue;
            }
            let out: Vec<_> = possible
                .iter()
                .map(|t| typed(t))
                .filter(|p| !kept(p))
                .collect();
            self.result.rejected_paths.retain(|p| *p != path);
            self.result.rejected_paths.extend(out);
        }
    }

    /// `create { name } create { id }` with `id` denied: the second copy goes, and the first
    /// one is the same response field, so it goes too. Kept, it would still run the mutation.
    fn merge_same_path(&mut self) {
        if !self.merged.iter().any(|m| m.3) {
            for &(.., i, _) in &self.merged {
                self.kept[i as usize] = true;
            }
            return;
        }
        let gone: ahash::HashSet<(u64, u32)> = self
            .merged
            .iter()
            .filter(|m| m.3)
            .map(|m| (m.0, m.1))
            .collect();
        for &(path, defer_id, i, _) in &self.merged {
            // a deferred copy goes with the primary one too, there's nothing left to fill in.
            // Not the other way around, a deferred failure never takes the primary one down.
            if gone.contains(&(path, defer_id)) || gone.contains(&(path, 0)) {
                self.out[i as usize] = true;
            } else {
                self.kept[i as usize] = true;
            }
        }
    }

    fn path_key(&self) -> u64 {
        hash_path(&self.path)
    }

    fn reject_here(&mut self) {
        if self.quiet {
            return;
        }
        let mut paths: Vec<Vec<PathSegment<'exec>>> = vec![Vec::with_capacity(self.path.len())];
        for &segment in &self.path {
            let possible = match segment {
                PathSegment::Fragment(t) if !self.schema_metadata.is_object_type(t) => {
                    self.schema_metadata.get_possible_types(t)
                }
                _ => None,
            };
            let Some(possible) = possible else {
                paths.iter_mut().for_each(|p| p.push(segment));
                continue;
            };
            paths = paths
                .into_iter()
                .flat_map(|p| {
                    possible.iter().map(move |t| {
                        let mut p = p.clone();
                        p.push(PathSegment::Fragment(t));
                        p
                    })
                })
                .collect();
        }
        self.result.rejected_paths.extend(paths);
    }

    /// An error for what the path ends at, a field or a fragment
    fn error(&mut self, mut error: GraphQLError) {
        if self.quiet {
            return;
        }
        if !self.seen.insert(self.path.clone()) {
            return;
        }
        if error.extensions.affected_path.is_none() {
            let field_path = self
                .path
                .iter()
                .filter_map(|segment| match segment {
                    PathSegment::Field(name) => Some(*name),
                    PathSegment::Fragment(_) => None,
                })
                .collect::<Vec<_>>()
                .join(".");
            error = error.add_affected_path(field_path);
        }
        self.result.errors.push(error);
    }

    fn if_arg(&self, dir: &DocDir<'exec>) -> Option<bool> {
        let arg = self.doc.args(dir.args).iter().find(|a| a.name == "if")?;
        match &arg.value {
            DocValue::Bool(b) => Some(*b),
            DocValue::Var(v) => Some(self.variable_payload.variable_equals_true(v)),
            _ => None,
        }
    }

    fn is_ignored(&self, dirs: &'exec [DocDir<'exec>]) -> bool {
        dirs.iter().any(|d| match d.name {
            "skip" => self.if_arg(d) == Some(true),
            "include" => self.if_arg(d) == Some(false),
            _ => false,
        })
    }

    fn is_deferred(&self, dirs: &'exec [DocDir<'exec>]) -> bool {
        if !self.defer {
            return false;
        }
        let Some(defer) = dirs.iter().find(|d| d.name == "defer") else {
            return false;
        };
        let arg = self.doc.args(defer.args).iter().find(|a| a.name == "if");
        match arg.map(|a| &a.value) {
            None => true,
            Some(DocValue::Bool(b)) => *b,
            Some(DocValue::Var(v)) => self
                .variable_payload
                .variable(v)
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            Some(_) => true,
        }
    }
}

/// Whether a selection set may hold two fields with a selection under one response key, looking
/// through its fragments. A 64-bit filter per set, no allocation: a false yes only costs the
/// copy tracking.
fn has_repeated_keys(doc: &Doc<'_>) -> bool {
    let mut sets = (doc.ops.iter().map(|op| op.set))
        .chain(doc.fields.iter().map(|f| f.set).filter(|s| s.0 != s.1));
    sets.any(|set| repeated_key(doc, doc.set(set), &mut 0, 0))
}

fn repeated_key(doc: &Doc<'_>, sels: &[DocSel], seen: &mut u64, depth: u8) -> bool {
    if depth > 8 {
        return true;
    }
    for &sel in sels {
        let inner = match sel {
            DocSel::Field(i) => {
                let f = &doc.fields[i as usize];
                if f.set.0 == f.set.1 {
                    continue;
                }
                let key = f.alias.unwrap_or(f.name).as_bytes();
                let bit = key.len() * 31 + key[0] as usize * 7 + key[key.len() - 1] as usize;
                let mask = 1u64 << (bit & 63);
                if *seen & mask != 0 {
                    return true;
                }
                *seen |= mask;
                continue;
            }
            DocSel::Inline(i) => doc.inlines[i as usize].set,
            DocSel::Spread(i) => {
                let name = doc.spreads[i as usize].name;
                let Some(frag) = doc.frags.iter().rfind(|f| f.name == name) else {
                    continue;
                };
                frag.set
            }
        };
        if repeated_key(doc, doc.set(inner), seen, depth + 1) {
            return true;
        }
    }
    false
}

fn hash_path(path: &[PathSegment<'_>]) -> u64 {
    ahash::RandomState::with_seeds(1, 2, 3, 4).hash_one(path)
}
