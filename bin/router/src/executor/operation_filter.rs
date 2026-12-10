use ahash::HashMap;
use std::collections::hash_map::Entry;

use crate::query_planner::ast::{
    selection_item::SelectionItem,
    selection_set::{FieldSelection, InlineFragmentSelection, SelectionSet},
};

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

pub struct OperationFilter<'exec> {
    schema_metadata: &'exec SchemaMetadata<'exec>,
}

impl<'exec> OperationFilter<'exec> {
    pub fn new(schema_metadata: &'exec SchemaMetadata<'exec>) -> Self {
        Self { schema_metadata }
    }

    pub fn filter(
        &self,
        root_type_name: &'exec str,
        selection_set: &'exec SelectionSet,
        // We need variables to be able to evaluate `@skip`/`@include` directives,
        // and ignore selections that are not included.
        variable_payload: &'exec CoerceVariablesPayload,
        mut visitor: impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<OperationFilterOutput<'exec>, OperationFilterError> {
        let mut ctx = FilteringContext {
            schema_metadata: self.schema_metadata,
            variable_payload,
            decisions: HashMap::default(),
            path: Vec::new(),
            result: OperationFilterOutput::default(),
        };
        ctx.visit_selection_set(selection_set, root_type_name, &mut visitor)?;
        Ok(ctx.result)
    }
}

struct FilteringContext<'exec> {
    schema_metadata: &'exec SchemaMetadata<'exec>,
    variable_payload: &'exec CoerceVariablesPayload,
    decisions: HashMap<(&'exec str, &'exec str), FilterDecision>,
    path: Vec<PathSegment<'exec>>,
    result: OperationFilterOutput<'exec>,
}

impl<'exec> FilteringContext<'exec> {
    fn visit_selection_set(
        &mut self,
        selection_set: &'exec SelectionSet,
        parent_type_name: &'exec str,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<NullPropagation, OperationFilterError> {
        let mut null_propagation = NullPropagation::None;
        for item in &selection_set.items {
            match item {
                SelectionItem::Field(field) => {
                    if self.is_ignored(&field.skip_if, &field.include_if) {
                        continue;
                    }
                    null_propagation =
                        null_propagation.or(self.visit_field(field, parent_type_name, visitor)?);
                }
                SelectionItem::InlineFragment(fragment) => {
                    if self.is_ignored(&fragment.skip_if, &fragment.include_if) {
                        continue;
                    }
                    null_propagation = null_propagation.or(self.visit_inline_fragment(
                        fragment,
                        parent_type_name,
                        visitor,
                    )?);
                }
                SelectionItem::FragmentSpread(_) => {
                    // Fragment spreads are expected to have been expanded
                    // before this traversal runs.
                }
            }
        }
        Ok(null_propagation)
    }

    fn visit_field(
        &mut self,
        field: &'exec FieldSelection,
        parent_type_name: &'exec str,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<NullPropagation, OperationFilterError> {
        let field_name: &'exec str = field.name.as_str();
        let response_key: &'exec str = field.alias.as_deref().unwrap_or(field_name);

        if field_name == "__typename" {
            return Ok(NullPropagation::None);
        }

        let field_type_info = self
            .schema_metadata
            .get_type_fields(parent_type_name)
            .and_then(|fields| fields.get(field_name))
            .ok_or_else(|| OperationFilterError::FieldNotFound {
                parent_type_name: parent_type_name.to_string(),
                field_name: field_name.to_string(),
            })?;
        let output_type_name = field_type_info.output_type_name;
        let is_non_null = field_type_info.nullability.is_non_null();

        let decision = match self.decisions.entry((parent_type_name, field_name)) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => {
                let decision = visitor(&Selection::Field(FieldInfo {
                    response_key,
                    field_name,
                    parent_type_name,
                    output_type_name,
                    is_non_null,
                }));
                entry.insert(decision.clone());
                decision
            }
        };

        self.path.push(PathSegment::Field(response_key));
        let rejected = match decision {
            FilterDecision::Reject { error } => {
                self.record_rejected_path();
                self.record_error(error);
                true
            }
            FilterDecision::Keep => {
                let propagation = if field.selections.is_empty() {
                    NullPropagation::None
                } else {
                    self.visit_selection_set(&field.selections, output_type_name, visitor)?
                };
                if propagation.is_propagate() {
                    self.record_rejected_path();
                }
                propagation.is_propagate()
            }
        };
        self.path.pop();

        Ok(if rejected && is_non_null {
            NullPropagation::Propagate
        } else {
            NullPropagation::None
        })
    }

    fn visit_inline_fragment(
        &mut self,
        fragment: &'exec InlineFragmentSelection,
        parent_type_name: &'exec str,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<NullPropagation, OperationFilterError> {
        let decision = visitor(&Selection::Fragment(TypeConditionInfo {
            type_condition: &fragment.type_condition,
            parent_type_name,
        }));

        match decision {
            FilterDecision::Keep => {
                self.path
                    .push(PathSegment::Fragment(&fragment.type_condition));
                let result = self.visit_selection_set(
                    &fragment.selections,
                    &fragment.type_condition,
                    visitor,
                )?;
                self.path.pop();
                // a null stops at a deferred fragment: the deferred part fails, the data
                // around it stays
                let deferred = fragment
                    .defer
                    .as_ref()
                    .is_some_and(|marker| marker.is_active(&self.variable_payload.variables_map));
                Ok(if deferred {
                    NullPropagation::None
                } else {
                    result
                })
            }
            FilterDecision::Reject { error } => {
                self.record_error(error);
                self.path
                    .push(PathSegment::Fragment(&fragment.type_condition));
                self.collect_all_field_paths(&fragment.selections);
                self.path.pop();

                Ok(NullPropagation::None)
            }
        }
    }

    fn collect_all_field_paths(&mut self, selection_set: &'exec SelectionSet) {
        for item in &selection_set.items {
            match item {
                SelectionItem::Field(field) => {
                    let response_key: &'exec str =
                        field.alias.as_deref().unwrap_or(field.name.as_str());
                    self.path.push(PathSegment::Field(response_key));
                    self.record_rejected_path();
                    self.path.pop();
                }
                SelectionItem::InlineFragment(fragment) => {
                    self.path
                        .push(PathSegment::Fragment(&fragment.type_condition));
                    self.collect_all_field_paths(&fragment.selections);
                    self.path.pop();
                }
                SelectionItem::FragmentSpread(_) => {}
            }
        }
    }

    fn record_rejected_path(&mut self) {
        self.result.rejected_paths.push(self.path.clone());
    }

    fn record_error(&mut self, mut error: GraphQLError) {
        if error.extensions.affected_path.as_ref().is_none() {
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

    fn is_ignored(&self, skip_if: &Option<String>, include_if: &Option<String>) -> bool {
        if let Some(variable_name) = skip_if {
            if self.variable_payload.variable_equals_true(variable_name) {
                return true;
            }
        }

        if let Some(variable_name) = include_if {
            if !self.variable_payload.variable_equals_true(variable_name) {
                return true;
            }
        }

        false
    }
}

/// `OperationFilter::filter` over the parse stage's document instead of the normalized
/// operation: spreads are followed into their fragments, a fragment on the type it's already in
/// is see-through, nested fragments fold into the most specific type, and a field reached twice
/// gets one error. A rejected path names concrete types only, the ones the writer checks objects
/// against, so a fragment on an interface or union stands for each of its object types. A field
/// with nothing left under it is a rejected path too (without an error).
pub fn filter_doc<'exec>(
    schema_metadata: &'exec SchemaMetadata<'exec>,
    doc: &'exec Doc<'exec>,
    operation_name: Option<&str>,
    root_type_name: &'exec str,
    variable_payload: &'exec CoerceVariablesPayload,
    mut visitor: impl FnMut(&Selection<'exec>) -> FilterDecision,
) -> Result<OperationFilterOutput<'exec>, OperationFilterError> {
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
        decisions: HashMap::default(),
        seen: ahash::HashSet::default(),
        path: Vec::new(),
        result: OperationFilterOutput::default(),
        out: vec![false; doc.fields.len()],
        kept: vec![false; doc.fields.len()],
    };
    ctx.set(doc.set(op.set), root_type_name, &mut visitor)?;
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
    decisions: HashMap<(&'exec str, &'exec str), FilterDecision>,
    /// where errors were reported, so a field reached twice gets one
    seen: ahash::HashSet<Vec<PathSegment<'exec>>>,
    path: Vec<PathSegment<'exec>>,
    result: OperationFilterOutput<'exec>,
    /// Per written field: rejected at some place, kept at some place
    out: Vec<bool>,
    kept: Vec<bool>,
}

/// What a walk of a selection set found: whether a null has to go up, and whether anything of
/// it is left
struct Walked {
    null: NullPropagation,
    left: bool,
}

impl<'exec> DocContext<'exec> {
    fn set(
        &mut self,
        sels: &'exec [DocSel],
        parent: &'exec str,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<Walked, OperationFilterError> {
        let doc = self.doc;
        let mut out = Walked {
            null: NullPropagation::None,
            left: false,
        };
        for &sel in sels {
            let dirs = doc.sel_dirs(sel);
            if self.is_ignored(dirs) {
                // still counts as left, like it does for the normalized walk
                out.left = true;
                continue;
            }
            let (cond, inner) = match sel {
                DocSel::Field(i) => {
                    let w = self.field(i, parent, visitor)?;
                    out.null = out.null.or(w.null);
                    out.left |= w.left;
                    continue;
                }
                DocSel::Inline(i) => {
                    let inl = &doc.inlines[i as usize];
                    (inl.cond, inl.set)
                }
                DocSel::Spread(i) => {
                    let name = doc.spreads[i as usize].name;
                    let Some(frag) = doc.frags.iter().find(|f| f.name == name) else {
                        continue;
                    };
                    (Some(frag.cond), frag.set)
                }
            };
            let deferred = self.is_deferred(dirs);
            let w = self.fragment(cond, doc.set(inner), parent, deferred, visitor)?;
            out.null = out.null.or(w.null);
            out.left |= w.left;
        }
        Ok(out)
    }

    fn fragment(
        &mut self,
        cond: Option<&'exec str>,
        sels: &'exec [DocSel],
        parent: &'exec str,
        deferred: bool,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<Walked, OperationFilterError> {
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
                Walked {
                    null: NullPropagation::None,
                    left: false,
                }
            }
        };
        self.path.pop();
        if let Some(t) = narrowed {
            self.path.push(PathSegment::Fragment(t));
        }
        Ok(w)
    }

    /// a null stops at a deferred fragment: the deferred part fails, the data around it stays
    fn stop_at_defer(&self, w: Walked, deferred: bool) -> Walked {
        if deferred {
            Walked {
                null: NullPropagation::None,
                left: w.left,
            }
        } else {
            w
        }
    }

    fn field(
        &mut self,
        i: u32,
        parent: &'exec str,
        visitor: &mut impl FnMut(&Selection<'exec>) -> FilterDecision,
    ) -> Result<Walked, OperationFilterError> {
        let field = &self.doc.fields[i as usize];
        let field_name = field.name;
        let response_key = field.alias.unwrap_or(field_name);
        // introspection fields are answered by the router, not planned
        if field_name == "__typename" || field_name == "__schema" || field_name == "__type" {
            self.kept[i as usize] = true;
            return Ok(Walked {
                null: NullPropagation::None,
                left: true,
            });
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
        self.path.push(PathSegment::Field(response_key));
        let gone = match decision {
            FilterDecision::Reject { error } => {
                self.reject_here();
                self.error(error);
                true
            }
            FilterDecision::Keep if field.set.0 == field.set.1 => false,
            FilterDecision::Keep => {
                let w = self.set(self.doc.set(field.set), output_type_name, visitor)?;
                let gone = w.null.is_propagate() || !w.left;
                if gone {
                    self.reject_here();
                }
                gone
            }
        };
        self.path.pop();
        if gone {
            self.out[i as usize] = true;
        } else {
            self.kept[i as usize] = true;
        }
        Ok(Walked {
            null: if gone && is_non_null {
                NullPropagation::Propagate
            } else {
                NullPropagation::None
            },
            left: !gone,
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
                    let Some(frag) = doc.frags.iter().find(|f| f.name == name) else {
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
    fn reject_here(&mut self) {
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
