//! The response data a plugin's `on_execute` end hook gets.
//!
//! Plugins see the data the way the client will: only the fields the operation selected, under
//! their response keys, in the order the operation asked for them. A field the router fetched
//! for itself (an entity key, a `@requires` field) isn't there, and a field authorization or a
//! plugin filter took out is null. With `@defer` it's the primary part's data.
//!
//! There are two ways in:
//! - views: [`ResponseData::root`] and [`ResponseData::root_mut`] give the root object, and you
//!   go from there with `get`, `field_mut`, `as_object`, `as_list` and friends,
//! - [`ResponseData::walk_objects`] calls you with every object in the response, parents first,
//!   so a policy like "null `salary` unless `isPublic`" reads siblings and changes fields in one
//!   place.
//!
//! Changes keep the response matching the operation. A scalar or enum can be set to a new value,
//! and any value can be set to null, with an error if you want one. A null in a Non-Null
//! position bubbles up to the closest nullable parent when the response is written, like a null
//! from a subgraph does. Fields don't come or go, lists stay lists and objects stay objects, and
//! `__typename` can't change.
//!
//! Nothing is copied to give you this: the views read the subgraph responses where they are, and
//! the changes are written in place when the response is written. None of these types show how
//! the router stores the data, so that can change without breaking plugins.

use std::borrow::Cow;
use std::fmt;

use serde::Serialize;

use crate::executor::execution::plan::Run;
use crate::executor::operation_filter::PathSegment;
use crate::executor::projection::plan::layout::{Entry, EntryKind};
use crate::executor::projection::response::{
    self, entry_key, object_type, valid_enum, visible_entries, Change, Patch, PatchKey,
};
use crate::executor::response::graphql_error::{
    GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment,
};
use crate::executor::response::storage::Cell;
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::TypeId;

/// What kind of JSON value a value is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DataKind {
    Null,
    Boolean,
    Number,
    String,
    List,
    Object,
}

/// Why a change was refused. The value is left as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DataEditError {
    /// The value is an object or a list. Only scalars and enums can be set, but anything can be
    /// set to null.
    NotAScalar,
    /// The new value isn't one the field can have: an object or a list for a scalar, or a value
    /// the enum doesn't have
    WrongType,
    /// The router decides this value: `__typename`, or a field the subgraph didn't return
    RouterOwned,
}

impl fmt::Display for DataEditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAScalar => "only scalars and enums can be set",
            Self::WrongType => "the value isn't of the field's type",
            Self::RouterOwned => "the router decides this value",
        })
    }
}

impl std::error::Error for DataEditError {}

type Patches = Vec<(Vec<PatchKey>, Change)>;

/// What plugins changed so far
#[derive(Default)]
struct Edits {
    patches: Patches,
    /// Errors plugins attached to the nulls they set
    errors: Vec<GraphQLError>,
}

/// The response data, see the module docs.
///
/// An operation the router answers on its own (introspection and the root `__typename` only)
/// has no views: [`root`](Self::root) is `None` and [`walk_objects`](Self::walk_objects) visits
/// nothing. [`to_json`](Self::to_json) still gives its data.
pub struct ResponseData<'exec> {
    source: Source<'exec>,
    edits: Edits,
    /// Fields the router nulls when it writes the response (authorization, plugin filters):
    /// the views show them as null too
    rejected: Option<&'exec Trie<'exec>>,
}

// one per request with plugins, moved a couple of times: boxing it would cost more
#[allow(clippy::large_enum_variant)]
enum Source<'exec> {
    Run(Run<'exec, 'static>),
    /// Answered without a run, as JSON
    Local(Vec<u8>),
}

impl<'exec> ResponseData<'exec> {
    pub(crate) fn new(run: Run<'exec, 'static>, rejected: Option<&'exec Trie<'exec>>) -> Self {
        Self {
            source: Source::Run(run),
            edits: Edits::default(),
            rejected,
        }
    }

    pub(crate) fn local(json: Vec<u8>) -> Self {
        Self {
            source: Source::Local(json),
            edits: Edits::default(),
            rejected: None,
        }
    }

    /// The run back, with the changes for the writer and the errors plugins attached
    pub(crate) fn into_parts(self) -> (Run<'exec, 'static>, Option<Patch>, Vec<GraphQLError>) {
        let patches = tree(&self.edits.patches);
        let Source::Run(run) = self.source else {
            unreachable!("only a run's data is taken apart");
        };
        (run, patches, self.edits.errors)
    }

    /// The data of an operation answered locally, as JSON
    pub(crate) fn into_local(self) -> Vec<u8> {
        match self.source {
            Source::Local(json) => json,
            Source::Run(_) => unreachable!("only local data is taken as JSON"),
        }
    }

    fn run(&self) -> Option<&Run<'exec, 'static>> {
        match &self.source {
            Source::Run(run) => Some(run),
            Source::Local(_) => None,
        }
    }

    fn root_obj(&self) -> Option<Obj<'exec>> {
        if change_at(&self.edits.patches, &[]).is_some() {
            return None;
        }
        let run = self.run()?;
        let Cell::Object { first, .. } = run.root else {
            return None;
        };
        Some(Obj {
            layout: run.program.root_layout,
            ty: run.program.root_ty,
            first,
            path: Vec::new(),
            rejected: self.rejected.map(|trie| (trie, PathIndex::root())),
        })
    }

    /// The root object, or `None` when the data is null
    pub fn root(&self) -> Option<ObjectRef<'_>> {
        let obj = self.root_obj()?;
        Some(ObjectRef {
            run: self.run()?,
            patches: &self.edits.patches,
            obj,
        })
    }

    /// The root object to change, or `None` when the data is null
    pub fn root_mut(&mut self) -> Option<ObjectMut<'_>> {
        let obj = self.root_obj()?;
        let Source::Run(run) = &self.source else {
            return None;
        };
        Some(ObjectMut {
            run,
            edits: &mut self.edits,
            obj,
        })
    }

    /// Calls `visit` with every object of the response, the root included, parents before
    /// their children. Changes count right away: the walk goes under what's there after
    /// `visit` returns, so nothing under an object set to null is visited.
    ///
    /// ```ignore
    /// payload.data.walk_objects(|user| {
    ///     if !user.is_a("User") {
    ///         return;
    ///     }
    ///     let public = user.get("isPublic").and_then(|v| v.as_bool()) == Some(true);
    ///     if !public {
    ///         if let Some(mut salary) = user.field_mut("salary") {
    ///             salary.set_null_with_error("salary is private");
    ///         }
    ///     }
    /// });
    /// ```
    pub fn walk_objects<F: FnMut(&mut ObjectMut<'_>)>(&mut self, mut visit: F) {
        let Some(root) = self.root_obj() else {
            return;
        };
        let Source::Run(run) = &self.source else {
            return;
        };
        walk(run, self.rejected, &mut self.edits, root, &mut visit);
    }

    /// The data as JSON, what the client gets under `data` with the changes so far. It writes
    /// the data out to get it, so it costs as much as writing the response does.
    pub fn to_json(&self) -> Vec<u8> {
        let run = match &self.source {
            Source::Run(run) => run,
            Source::Local(json) => return json.clone(),
        };
        let mut out = Vec::new();
        let patches = tree(&self.edits.patches);
        response::data(run, self.rejected, patches.as_ref(), &mut out);
        out
    }
}

fn walk<'r>(
    run: &'r Run<'r, 'static>,
    trie: Option<&'r Trie<'r>>,
    edits: &mut Edits,
    obj: Obj<'r>,
    visit: &mut dyn FnMut(&mut ObjectMut<'_>),
) {
    visit(&mut ObjectMut {
        run,
        edits,
        obj: obj.clone(),
    });
    if change_at(&edits.patches, &obj.path).is_some() {
        return;
    }
    let mut next = Vec::new();
    let view = ObjectRef {
        run,
        patches: &edits.patches,
        obj,
    };
    for value in view.fields() {
        objects_in(value, trie, &mut next);
    }
    for obj in next {
        walk(run, trie, edits, obj, visit);
    }
}

/// The objects in `value`, lists flattened, borrowing `trie` instead of what the value does
fn objects_in<'r>(value: ValueRef<'_>, trie: Option<&'r Trie<'r>>, out: &mut Vec<Obj<'r>>) {
    if let Some(obj) = value.as_object() {
        out.push(obj.obj.with_trie(trie));
        return;
    }
    if let Some(list) = value.as_list() {
        for item in list.iter() {
            objects_in(item, trie, out);
        }
    }
}

/// The patches as the writer follows them
fn tree(patches: &Patches) -> Option<Patch> {
    if patches.is_empty() {
        return None;
    }
    let mut tree = Patch::default();
    for (path, change) in patches {
        tree.insert(path, change.clone());
    }
    Some(tree)
}

/// The last change at `path`
// ponytail: a scan per read, a map by path if plugins ever make thousands of changes
fn change_at<'a>(patches: &'a Patches, path: &[PatchKey]) -> Option<&'a Change> {
    patches
        .iter()
        .rev()
        .find(|(p, _)| p == path)
        .map(|(_, c)| c)
}

fn error_path(path: &[PatchKey]) -> GraphQLErrorPath {
    GraphQLErrorPath {
        segments: path
            .iter()
            .map(|k| match k {
                PatchKey::Key(k) => GraphQLErrorPathSegment::String(k.to_string()),
                PatchKey::Index(i) => GraphQLErrorPathSegment::Index(*i as usize),
            })
            .collect(),
    }
}

fn with_key(path: &[PatchKey], key: PatchKey) -> Vec<PatchKey> {
    let mut path = path.to_vec();
    path.push(key);
    path
}

/// Where a value is in the rejected paths, `None` when nothing under it is rejected
type Rejected<'a> = Option<(&'a Trie<'a>, PathIndex)>;

/// An object in the run
#[derive(Clone)]
struct Obj<'a> {
    layout: u32,
    ty: TypeId,
    first: u32,
    path: Vec<PatchKey>,
    rejected: Rejected<'a>,
}

impl Obj<'_> {
    /// The same object, its place in the rejected paths kept, borrowing `trie` instead: a view's
    /// objects borrow the changes too, this lets them go
    fn with_trie<'b>(self, trie: Option<&'b Trie<'b>>) -> Obj<'b> {
        Obj {
            layout: self.layout,
            ty: self.ty,
            first: self.first,
            path: self.path,
            rejected: self.rejected.and_then(|(_, at)| Some((trie?, at))),
        }
    }
}

/// A value in the run: a field's, or an item of a list at `level`
#[derive(Clone)]
struct Val<'a> {
    e: &'a Entry,
    cell: Cell,
    level: u8,
    /// The type of the object the field is on, for `__typename`
    parent: TypeId,
    path: Vec<PatchKey>,
    rejected: Rejected<'a>,
}

/// What a value is written as
enum Resolved<'a> {
    Null,
    Bool(bool),
    /// A scalar or enum, as JSON
    Json(&'a [u8]),
    /// `__typename`
    Str(&'a str),
    Object(u32, TypeId, u32),
    List(u32, u32),
    /// A custom scalar that's an array
    ScalarList,
}

fn field<'a>(run: &Run<'a, 'static>, obj: &Obj<'a>, e: &'a Entry) -> Val<'a> {
    let mut cell =
        if e.field == crate::fast_exec::program::NO_FIELD || e.kind == EntryKind::Typename {
            Cell::Missing
        } else {
            run.arena.cells[(obj.first + e.field as u32) as usize]
        };
    // same lookups as the writer: the field under the object, and under a fragment on its type
    let mut below = None;
    if let Some((trie, at)) = obj.rejected {
        let typed = trie
            .find_segment_at_position(at, PathSegment::Fragment(run.schema.type_name(obj.ty)))
            .map(|(i, _)| i);
        for pos in [Some(at), typed].into_iter().flatten() {
            match trie.find_segment_at_position(pos, PathSegment::Field(entry_key(e))) {
                Some((_, true)) => cell = Cell::Missing,
                Some((child, false)) => below = Some((trie, child)),
                None => {}
            }
        }
    }
    Val {
        e,
        cell,
        level: 0,
        parent: obj.ty,
        path: with_key(&obj.path, PatchKey::Key(entry_key(e).into())),
        rejected: below,
    }
}

/// Same checks as the writer, in the same order, so what plugins see is what gets written
fn resolve<'a>(
    run: &'a Run<'a, 'static>,
    val: &Val<'a>,
    change: Option<&'a Change>,
) -> Resolved<'a> {
    match change {
        Some(Change::Null) => return Resolved::Null,
        Some(Change::Json(json)) => return Resolved::Json(json),
        None => {}
    }
    let e = val.e;
    if e.kind == EntryKind::Typename {
        return Resolved::Str(run.schema.type_name(val.parent));
    }
    match val.cell {
        Cell::Missing | Cell::Null => Resolved::Null,
        Cell::List { start, len } if val.level < e.depth => Resolved::List(start, len),
        _ if val.level < e.depth => Resolved::Null,
        Cell::Object { class, first } if e.kind == EntryKind::Object => {
            match object_type(run, e, class, first) {
                Some((layout, ty)) => Resolved::Object(layout, ty, first),
                None => Resolved::Null,
            }
        }
        Cell::Raw(span) if e.kind == EntryKind::Enum => {
            if valid_enum(run, e, val.cell) {
                Resolved::Json(run.arena.json(span))
            } else {
                Resolved::Null
            }
        }
        Cell::List { .. } if e.kind == EntryKind::Scalar => Resolved::ScalarList,
        Cell::Object { .. } | Cell::List { .. } => Resolved::Null,
        _ if e.kind == EntryKind::Object => Resolved::Null,
        Cell::True => Resolved::Bool(true),
        Cell::False => Resolved::Bool(false),
        Cell::Raw(span) => Resolved::Json(run.arena.json(span)),
    }
}

/// An object of the response, to read
#[derive(Clone)]
pub struct ObjectRef<'a> {
    run: &'a Run<'a, 'static>,
    patches: &'a Patches,
    obj: Obj<'a>,
}

impl<'a> ObjectRef<'a> {
    /// The object's type, like `__typename` gives it, even if the operation didn't select it
    pub fn type_name(&self) -> &'a str {
        self.run.schema.type_name(self.obj.ty)
    }

    /// Whether the object is of `type_name`: its type, or an interface or union it's part of
    pub fn is_a(&self, type_name: &str) -> bool {
        is_a(self.run, self.obj.ty, type_name)
    }

    /// The value under `response_key`, or `None` if the operation didn't select it on this
    /// object
    pub fn get(&self, response_key: &str) -> Option<ValueRef<'a>> {
        self.fields().find(|v| v.response_key() == response_key)
    }

    /// The fields the operation selected on this object, with their values, in the order the
    /// client gets them
    pub fn fields(&self) -> impl Iterator<Item = ValueRef<'a>> + 'a {
        let (run, patches, obj) = (self.run, self.patches, self.obj.clone());
        visible_entries(run, obj.layout, obj.ty)
            .into_iter()
            .map(move |e| value_ref(run, patches, field(run, &obj, e)))
    }

    /// The path of the object in the response, like a GraphQL error's
    pub fn path(&self) -> GraphQLErrorPath {
        error_path(&self.obj.path)
    }
}

fn is_a(run: &Run<'_, 'static>, ty: TypeId, type_name: &str) -> bool {
    let schema = run.schema;
    schema
        .type_by_name(type_name)
        .is_some_and(|t| t == ty || schema.possible_all(t).contains(&ty))
}

fn value_ref<'a>(run: &'a Run<'a, 'static>, patches: &'a Patches, val: Val<'a>) -> ValueRef<'a> {
    let change = change_at(patches, &val.path);
    ValueRef {
        run,
        patches,
        val,
        change,
    }
}

/// A list of the response, to read
pub struct ListRef<'a> {
    run: &'a Run<'a, 'static>,
    patches: &'a Patches,
    /// The list itself, its cell a `Cell::List`
    val: Val<'a>,
    start: u32,
    len: u32,
}

impl<'a> ListRef<'a> {
    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<ValueRef<'a>> {
        let val = item(self.run, &self.val, self.start, self.len, index)?;
        Some(value_ref(self.run, self.patches, val))
    }

    pub fn iter(&self) -> impl Iterator<Item = ValueRef<'a>> + '_ {
        (0..self.len()).filter_map(|i| self.get(i))
    }
}

fn item<'a>(
    run: &Run<'a, 'static>,
    list: &Val<'a>,
    start: u32,
    len: u32,
    index: usize,
) -> Option<Val<'a>> {
    if index >= len as usize {
        return None;
    }
    Some(Val {
        e: list.e,
        cell: run.arena.items[start as usize + index],
        level: list.level + 1,
        parent: list.parent,
        path: with_key(&list.path, PatchKey::Index(index as u32)),
        rejected: list.rejected,
    })
}

/// A value of the response, to read: a field's value or an item of a list
#[derive(Clone)]
pub struct ValueRef<'a> {
    run: &'a Run<'a, 'static>,
    patches: &'a Patches,
    val: Val<'a>,
    change: Option<&'a Change>,
}

impl<'a> ValueRef<'a> {
    fn resolved(&self) -> Resolved<'a> {
        resolve(self.run, &self.val, self.change)
    }

    /// The field's response key: its alias, or its name
    pub fn response_key(&self) -> &'a str {
        entry_key(self.val.e)
    }

    /// Whether the position is Non-Null: a null here bubbles up
    pub fn is_non_null(&self) -> bool {
        self.val.e.non_null & (1 << self.val.level) != 0
    }

    pub fn kind(&self) -> DataKind {
        match self.resolved() {
            Resolved::Null => DataKind::Null,
            Resolved::Bool(_) => DataKind::Boolean,
            Resolved::Str(_) => DataKind::String,
            Resolved::Object(..) => DataKind::Object,
            Resolved::List(..) | Resolved::ScalarList => DataKind::List,
            Resolved::Json(json) => match json.first() {
                Some(b'"') => DataKind::String,
                Some(b't' | b'f') => DataKind::Boolean,
                Some(b'n') | None => DataKind::Null,
                Some(b'[') => DataKind::List,
                Some(b'{') => DataKind::Object,
                Some(_) => DataKind::Number,
            },
        }
    }

    pub fn is_null(&self) -> bool {
        self.kind() == DataKind::Null
    }

    /// The value as a string, for a string or an enum
    pub fn as_str(&self) -> Option<Cow<'a, str>> {
        match self.resolved() {
            Resolved::Str(s) => Some(Cow::Borrowed(s)),
            Resolved::Json(json) if json.first() == Some(&b'"') => {
                let inner = &json[1..json.len() - 1];
                if !inner.contains(&b'\\') {
                    return std::str::from_utf8(inner).ok().map(Cow::Borrowed);
                }
                sonic_rs::from_slice::<String>(json).ok().map(Cow::Owned)
            }
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.resolved() {
            Resolved::Bool(b) => Some(b),
            Resolved::Json(b"true") => Some(true),
            Resolved::Json(b"false") => Some(false),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.number()?.parse().ok()
    }

    pub fn as_f64(&self) -> Option<f64> {
        self.number()?.parse().ok()
    }

    fn number(&self) -> Option<&'a str> {
        match self.resolved() {
            Resolved::Json(json) if self.kind() == DataKind::Number => {
                std::str::from_utf8(json).ok()
            }
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<ObjectRef<'a>> {
        let Resolved::Object(layout, ty, first) = self.resolved() else {
            return None;
        };
        Some(ObjectRef {
            run: self.run,
            patches: self.patches,
            obj: Obj {
                layout,
                ty,
                first,
                path: self.val.path.clone(),
                rejected: self.val.rejected,
            },
        })
    }

    pub fn as_list(&self) -> Option<ListRef<'a>> {
        let Resolved::List(start, len) = self.resolved() else {
            return None;
        };
        Some(ListRef {
            run: self.run,
            patches: self.patches,
            val: self.val.clone(),
            start,
            len,
        })
    }

    /// The path of the value in the response, like a GraphQL error's
    pub fn path(&self) -> GraphQLErrorPath {
        error_path(&self.val.path)
    }
}

/// An object of the response, to read and change
pub struct ObjectMut<'a> {
    run: &'a Run<'a, 'static>,
    edits: &'a mut Edits,
    obj: Obj<'a>,
}

impl<'a> ObjectMut<'a> {
    fn view(&self) -> ObjectRef<'_> {
        ObjectRef {
            run: self.run,
            patches: &self.edits.patches,
            obj: self.obj.clone(),
        }
    }

    /// See [`ObjectRef::type_name`]
    pub fn type_name(&self) -> &'a str {
        self.run.schema.type_name(self.obj.ty)
    }

    /// See [`ObjectRef::is_a`]
    pub fn is_a(&self, type_name: &str) -> bool {
        is_a(self.run, self.obj.ty, type_name)
    }

    /// See [`ObjectRef::get`]
    pub fn get(&self, response_key: &str) -> Option<ValueRef<'_>> {
        self.view().get(response_key)
    }

    /// See [`ObjectRef::fields`]
    pub fn fields(&self) -> impl Iterator<Item = ValueRef<'_>> + '_ {
        self.view().fields()
    }

    /// The value under `response_key` to change, or `None` if the operation didn't select it
    /// on this object
    pub fn field_mut(&mut self, response_key: &str) -> Option<ValueMut<'_>> {
        let e = visible_entries(self.run, self.obj.layout, self.obj.ty)
            .into_iter()
            .find(|e| entry_key(e) == response_key)?;
        Some(ValueMut {
            run: self.run,
            val: field(self.run, &self.obj, e),
            edits: self.edits,
        })
    }

    /// Sets the object to null. In a Non-Null position the null bubbles up when the response
    /// is written.
    pub fn set_null(&mut self) {
        self.edits
            .patches
            .push((self.obj.path.clone(), Change::Null));
    }

    /// [`set_null`](Self::set_null), and adds `error` to the response's errors with the path
    /// of this object
    pub fn set_null_with_error(&mut self, error: impl Into<GraphQLError>) {
        self.set_null();
        let mut error = error.into();
        error.path = Some(self.path());
        self.edits.errors.push(error);
    }

    /// The path of the object in the response, like a GraphQL error's
    pub fn path(&self) -> GraphQLErrorPath {
        error_path(&self.obj.path)
    }
}

/// A list of the response, to read and change its items
pub struct ListMut<'a> {
    run: &'a Run<'a, 'static>,
    edits: &'a mut Edits,
    val: Val<'a>,
    start: u32,
    len: u32,
}

impl<'a> ListMut<'a> {
    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<ValueRef<'_>> {
        let val = item(self.run, &self.val, self.start, self.len, index)?;
        Some(value_ref(self.run, &self.edits.patches, val))
    }

    pub fn item_mut(&mut self, index: usize) -> Option<ValueMut<'_>> {
        let val = item(self.run, &self.val, self.start, self.len, index)?;
        Some(ValueMut {
            run: self.run,
            edits: self.edits,
            val,
        })
    }
}

/// A value of the response, to read and change: a field's value or an item of a list
pub struct ValueMut<'a> {
    run: &'a Run<'a, 'static>,
    edits: &'a mut Edits,
    val: Val<'a>,
}

impl<'a> ValueMut<'a> {
    /// The value to read, see [`ValueRef`]
    pub fn view(&self) -> ValueRef<'_> {
        value_ref(self.run, &self.edits.patches, self.val.clone())
    }

    /// Sets the value to `value`. Only scalars and enums can be set: a scalar to anything but
    /// an object or a list (a custom scalar to any JSON), an enum to one of its values. `null`
    /// works like [`set_null`](Self::set_null).
    // ponytail: a scalar's own type (Int, String, ...) isn't checked, the writer's layout
    // doesn't keep it
    pub fn set<T: Serialize>(&mut self, value: T) -> Result<(), DataEditError> {
        let e = self.val.e;
        if e.kind == EntryKind::Typename || matches!(self.val.cell, Cell::Missing) {
            return Err(DataEditError::RouterOwned);
        }
        if e.kind == EntryKind::Object || self.val.level < e.depth {
            return Err(DataEditError::NotAScalar);
        }
        let json = sonic_rs::to_vec(&value).map_err(|_| DataEditError::WrongType)?;
        if json == b"null" {
            self.set_null();
            return Ok(());
        }
        let fits = match e.kind {
            EntryKind::Enum => self.run.program.enums[e.child as usize]
                .iter()
                .any(|v| **v == *json),
            _ => !matches!(json.first(), Some(b'{' | b'[')) || is_custom(self.val.cell),
        };
        if !fits {
            return Err(DataEditError::WrongType);
        }
        self.edits
            .patches
            .push((self.val.path.clone(), Change::Json(json.into())));
        Ok(())
    }

    /// Sets the value to null, whatever it is. In a Non-Null position the null bubbles up to the
    /// closest nullable parent when the response is written. `__typename` stays as it is.
    pub fn set_null(&mut self) {
        if self.val.e.kind == EntryKind::Typename {
            return;
        }
        self.edits
            .patches
            .push((self.val.path.clone(), Change::Null));
    }

    /// [`set_null`](Self::set_null), and adds `error` to the response's errors with the path
    /// of this value
    pub fn set_null_with_error(&mut self, error: impl Into<GraphQLError>) {
        self.set_null();
        let mut error = error.into();
        error.path = Some(self.path());
        self.edits.errors.push(error);
    }

    /// The path of the value in the response, like a GraphQL error's
    pub fn path(&self) -> GraphQLErrorPath {
        error_path(&self.val.path)
    }

    pub fn as_object_mut(&mut self) -> Option<ObjectMut<'_>> {
        let trie = self.val.rejected.map(|(trie, _)| trie);
        let obj = self.view().as_object()?.obj.with_trie(trie);
        Some(ObjectMut {
            run: self.run,
            edits: self.edits,
            obj,
        })
    }

    /// Like [`as_object_mut`](Self::as_object_mut), keeping the borrow this value has
    pub fn into_object_mut(self) -> Option<ObjectMut<'a>> {
        let trie = self.val.rejected.map(|(trie, _)| trie);
        let obj = self.view().as_object()?.obj.with_trie(trie);
        Some(ObjectMut {
            run: self.run,
            edits: self.edits,
            obj,
        })
    }

    pub fn as_list_mut(&mut self) -> Option<ListMut<'_>> {
        let (start, len) = self.list()?;
        Some(ListMut {
            run: self.run,
            edits: self.edits,
            val: self.val.clone(),
            start,
            len,
        })
    }

    /// Like [`as_list_mut`](Self::as_list_mut), keeping the borrow this value has
    pub fn into_list_mut(self) -> Option<ListMut<'a>> {
        let (start, len) = self.list()?;
        Some(ListMut {
            run: self.run,
            edits: self.edits,
            val: self.val,
            start,
            len,
        })
    }

    fn list(&self) -> Option<(u32, u32)> {
        let list = self.view().as_list()?;
        Some((list.start, list.len))
    }
}

/// A custom scalar the subgraph sent as an object or a list: it takes any JSON
fn is_custom(cell: Cell) -> bool {
    matches!(cell, Cell::List { .. } | Cell::Object { .. })
}
