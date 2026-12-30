//! What an entry is indexed under, so invalidation can find it: its subgraph, its type, the
//! entities it holds, and cache tags from `@cacheTag`.

use std::{fmt::Write as _, sync::Arc};

use ahash::{HashMap as AHashMap, HashSet as AHashSet};
use graphql_tools::{
    parser::query,
    static_graphql::schema::{self, Document as SchemaDocument, TypeDefinition},
};
use hive_federation_composition::cache::{self, TagFormatPart};
use smallvec::{smallvec, SmallVec};
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value as Json};
use tracing::warn;

use crate::{
    executor::{
        execution::plan::VariablesMap, introspection::schema::SchemaMetadata,
        response::value::Value,
    },
    query_planner::state::{
        entity_keys::{KeyField, KeyShapesByType},
        supergraph_state::SupergraphState,
    },
    telemetry::logging::targets,
};

use super::{
    operation::{Fragments, Operation, Selected, Set},
    supergraph::{join_directives, JoinGraphs},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tag {
    Subgraph(Arc<str>),
    /// Entity entries get their `__typename`, root entries their root type.
    Type {
        subgraph: Arc<str>,
        type_name: Arc<str>,
    },
    /// blake3 of the type name and the canonical `@key` field values. Not tied to a subgraph:
    /// invalidating an entity removes it from every subgraph.
    Entity([u8; 32]),
    CacheTag {
        subgraph: Arc<str>,
        tag: Box<str>,
    },
    /// The scope id of a private entry, in every subgraph. Lets one user's entries be dropped
    /// at once.
    Scope([u8; 32]),
}

/// The name of the tag's index, without the key prefix.
impl std::fmt::Display for Tag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tag::Subgraph(subgraph) => write!(f, "s:{subgraph}"),
            Tag::Type {
                subgraph,
                type_name,
            } => write!(f, "t:{subgraph}:{type_name}"),
            Tag::Entity(digest) => write!(f, "e:{}", blake3::Hash::from_bytes(*digest).to_hex()),
            // a subgraph name can hold `:`, so its length keeps `a` + `b:x` apart from `a:b` + `x`
            Tag::CacheTag { subgraph, tag } => write!(f, "c:{}:{subgraph}:{tag}", subgraph.len()),
            Tag::Scope(digest) => write!(f, "p:{}", blake3::Hash::from_bytes(*digest).to_hex()),
        }
    }
}

impl Tag {
    /// The tag of an entity with this `@key`. `key` holds the key's fields. Fields are sorted
    /// and written compactly, so `{ "id": "42" }` and `{"id":"42"}` give the same tag.
    pub fn entity(type_name: &str, key: &Json) -> Self {
        let mut buf = Vec::new();
        write_entity_prefix(type_name, &mut buf);
        write_canonical(key, &mut buf);
        Tag::Entity(*blake3::hash(&buf).as_bytes())
    }
}

/// What an entity tag's digest covers before the key: the type name with its length. The
/// digest is one `blake3::hash` over the whole buffer, cheaper than a streaming hasher on
/// inputs this small.
fn write_entity_prefix(type_name: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(&(type_name.len() as u64).to_le_bytes());
    out.extend_from_slice(type_name.as_bytes());
}

/// Compact JSON with object fields sorted, at every depth.
pub fn write_canonical(value: &Json, out: &mut Vec<u8>) {
    if let Some(object) = value.as_object() {
        let mut fields: Vec<(&str, &Json)> = object.iter().collect();
        fields.sort_unstable_by_key(|(name, _)| *name);
        out.push(b'{');
        for (index, (name, value)) in fields.into_iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            // straight into `out`: `to_vec` allocated per field and per leaf
            let _ = sonic_rs::to_writer(&mut *out, name);
            out.push(b':');
            write_canonical(value, out);
        }
        out.push(b'}');
    } else if let Some(items) = value.as_array() {
        out.push(b'[');
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            write_canonical(item, out);
        }
        out.push(b']');
    } else {
        let _ = sonic_rs::to_writer(&mut *out, value);
    }
}

/// What a `@key` value is read from: a representation, or response data.
pub trait KeySource {
    fn field(&self, name: &str) -> Option<&Self>;
    fn items(&self) -> Option<impl Iterator<Item = &Self>>;
    fn is_object(&self) -> bool;
    fn holds_null(&self) -> bool;
    /// A value taken whole, as `write_canonical` writes it.
    fn write_whole(&self, out: &mut Vec<u8>);
}

impl KeySource for Json {
    fn field(&self, name: &str) -> Option<&Self> {
        self.get(name)
    }
    fn items(&self) -> Option<impl Iterator<Item = &Self>> {
        self.as_array().map(|items| items.iter())
    }
    fn is_object(&self) -> bool {
        JsonValueTrait::is_object(self)
    }
    fn holds_null(&self) -> bool {
        JsonValueTrait::is_null(self)
    }
    fn write_whole(&self, out: &mut Vec<u8>) {
        write_canonical(self, out);
    }
}

impl KeySource for Value<'_> {
    fn field(&self, name: &str) -> Option<&Self> {
        match self {
            Value::Object(fields) => Value::object_get(fields, name),
            _ => None,
        }
    }
    fn items(&self) -> Option<impl Iterator<Item = &Self>> {
        match self {
            Value::Array(items) => Some(items.iter()),
            _ => None,
        }
    }
    fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }
    fn holds_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    fn write_whole(&self, out: &mut Vec<u8>) {
        match self {
            // a leaf is already canonical
            Value::Null
            | Value::Bool(_)
            | Value::I64(_)
            | Value::U64(_)
            | Value::F64(_)
            | Value::String(_) => {
                let _ = sonic_rs::to_writer(&mut *out, self);
            }
            // only fragment selections get here, so the copy stays small
            _ => {
                if let Ok(value) = sonic_rs::to_value(self) {
                    write_canonical(&value, out);
                }
            }
        }
    }
}

/// The entity tags of an object of `type_name`: one per `@key` whose fields it all has. Each
/// value is cut down to the key's own fields, so `id items { id }` tags `{"id":..,"items":[{"id":..}]}`
/// whatever else the data selected under `items`. The key is written straight from `object`
/// in the canonical form, since key shapes are sorted by name.
pub fn entity_tags_of(
    type_name: &str,
    object: &impl KeySource,
    keys: Option<&KeyShapesByType>,
    out: &mut Vec<Tag>,
) {
    let Some(type_keys) = keys.and_then(|keys| keys.get(type_name)) else {
        return;
    };
    let mut buf = Vec::with_capacity(64);
    write_entity_prefix(type_name, &mut buf);
    let prefix = buf.len();
    for key_fields in type_keys {
        buf.truncate(prefix);
        if write_key(object, key_fields, &mut buf).is_some() {
            out.push(Tag::Entity(*blake3::hash(&buf).as_bytes()));
        }
    }
}

/// `object` with only `fields`, recursively. `None` when a field is missing, at any depth.
fn write_key(object: &impl KeySource, fields: &[KeyField], out: &mut Vec<u8>) -> Option<()> {
    out.push(b'{');
    for (index, field) in fields.iter().enumerate() {
        let value = object.field(&field.name)?;
        if index > 0 {
            out.push(b',');
        }
        write_name(&field.name, out);
        write_projected(value, field.fields.as_deref(), out)?;
    }
    out.push(b'}');
    Some(())
}

/// A nested key value cut down to `fields`: objects keep only those, lists keep each item cut
/// down, `null` stays. `None` when an object is missing one of them, or a plain value is where
/// an object should be.
fn write_projected<S: KeySource>(
    value: &S,
    fields: Option<&[KeyField]>,
    out: &mut Vec<u8>,
) -> Option<()> {
    let Some(fields) = fields else {
        value.write_whole(out);
        return Some(());
    };
    if let Some(items) = value.items() {
        out.push(b'[');
        for (index, item) in items.enumerate() {
            if index > 0 {
                out.push(b',');
            }
            write_projected(item, Some(fields), out)?;
        }
        out.push(b']');
    } else if value.is_object() {
        write_key(value, fields, out)?;
    } else if value.holds_null() {
        value.write_whole(out);
    } else {
        return None;
    }
    Some(())
}

/// GraphQL names never need escaping.
fn write_name(name: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(b"\":");
}

/// Entity tags for an invalidation's `key`: one for each `@key` of the type, in any subgraph,
/// whose fields are all in `key`. Other fields are dropped, as they are from a representation,
/// so the tags match the entries'. Empty when no `@key` is complete.
pub fn key_entity_tags<'k>(
    type_name: &str,
    key: &Json,
    shapes: impl IntoIterator<Item = &'k KeyShapesByType>,
) -> Vec<Tag> {
    let mut tags = Vec::new();
    for keys in shapes {
        entity_tags_of(type_name, key, Some(keys), &mut tags);
    }
    tags
}

/// A `@key`'s fields the way `@key(fields:)` writes them, like `id` or `id location { lat }`.
pub fn key_text(fields: &[KeyField]) -> String {
    fields
        .iter()
        .map(|field| match &field.fields {
            Some(nested) => format!("{} {{ {} }}", field.name, key_text(nested)),
            None => field.name.clone(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a root fetch's tags need from its operation: the fields that can lead to an entity,
/// for the entity walk, and the root fields' arguments, for `@cacheTag`. Compiled the first
/// time a root entry of the fetch is stored, then kept with the plan, so it's kept small:
/// leaf fields and fields that can't reach an entity of the subgraph are left out, the
/// selections sit in one flat list, and names are stored once in one string.
#[derive(Debug, Clone, Default)]
pub struct RootTagPlan {
    /// Every name the selections use, each once.
    text: Box<str>,
    /// All selections. A field's or fragment's children are one run of it.
    nodes: Box<[TagNode]>,
    /// The query's selections.
    root: Span,
    /// The fragments that have selections left. A spread points at one by its index.
    fragments: Box<[TagFragment]>,
    /// The top-level fields, for `@cacheTag`.
    root_fields: Box<[RootField]>,
    /// An alias renames a key field or `__typename`, or takes its name. Then `nodes` keeps
    /// those fields too, and keys are read through them.
    aliased: bool,
}

/// A run of `RootTagPlan::text` or `RootTagPlan::nodes`.
#[derive(Debug, Clone, Copy, Default)]
struct Span {
    start: u32,
    end: u32,
}

impl Span {
    fn range(self) -> std::ops::Range<usize> {
        self.start as usize..self.end as usize
    }
}

#[derive(Debug, Clone, Copy)]
enum TagNode {
    /// A field with a selection set. `key` is its alias, or its name.
    Field {
        name: Span,
        key: Span,
        children: Span,
    },
    Inline {
        condition: Option<Span>,
        children: Span,
    },
    Spread(u32),
}

#[derive(Debug, Clone, Copy)]
struct TagFragment {
    condition: Span,
    children: Span,
}

#[derive(Debug, Clone)]
struct RootField {
    name: Box<str>,
    arguments: Box<[(Box<str>, Argument)]>,
}

/// An argument value as an operation or a default writes it. Variables are read per request.
#[derive(Debug, Clone)]
enum Argument {
    Scalar(Scalar),
    Variable(Box<str>),
    /// A tag can't hold a list or reach into one.
    List,
    Object(Box<[(Box<str>, Argument)]>),
}

/// A literal. Enum values are strings, as in JSON.
#[derive(Debug, Clone)]
enum Scalar {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(Box<str>),
}

impl Argument {
    /// `None` for a number JSON can't hold, which leaves the argument out.
    fn compile<'a, T: query::Text<'a>>(value: &query::Value<'a, T>) -> Option<Self> {
        Some(match value {
            query::Value::Variable(name) => Argument::Variable(name.as_ref().into()),
            query::Value::Int(number) => Argument::Scalar(Scalar::Int(number.as_i64()?)),
            query::Value::Float(number) if number.is_finite() => {
                Argument::Scalar(Scalar::Float(*number))
            }
            query::Value::Float(_) => return None,
            query::Value::String(string) => {
                Argument::Scalar(Scalar::String(string.as_str().into()))
            }
            query::Value::Boolean(boolean) => Argument::Scalar(Scalar::Bool(*boolean)),
            query::Value::Null => Argument::Scalar(Scalar::Null),
            query::Value::Enum(name) => Argument::Scalar(Scalar::String(name.as_ref().into())),
            query::Value::List(_) => Argument::List,
            query::Value::Object(fields) => Argument::Object(
                fields
                    .iter()
                    .filter_map(|(name, value)| {
                        Some((name.as_ref().into(), Argument::compile(value)?))
                    })
                    .collect(),
            ),
        })
    }

    /// Whether it has a value in this request: a variable the request left out doesn't.
    fn is_set(&self, variables: Option<&VariablesMap>) -> bool {
        match self {
            Argument::Variable(name) => variables.is_some_and(|v| v.contains_key(&**name)),
            _ => true,
        }
    }

    /// The value at `path` inside this argument. `Ok(None)` when it's null or missing,
    /// itself or anywhere along the path. `Err` when the path runs into a list or a scalar.
    fn value_at<'v>(
        &'v self,
        path: &[Box<str>],
        variables: Option<&'v VariablesMap>,
    ) -> Result<Option<TagValue<'v>>, UnmatchedTags> {
        match self {
            Argument::Scalar(Scalar::Null) => Ok(None),
            Argument::Scalar(scalar) if path.is_empty() => Ok(Some(TagValue::Scalar(scalar))),
            Argument::Scalar(_) | Argument::List => Err(UnmatchedTags),
            // a variable the request left out leaves the field out
            Argument::Variable(name) => match variables.and_then(|v| v.get(&**name)) {
                Some(value) => json_argument_at(value, path),
                None => Ok(None),
            },
            Argument::Object(fields) => {
                let Some((name, rest)) = path.split_first() else {
                    return Ok(Some(TagValue::Object));
                };
                match fields.iter().find(|(field, _)| field == name) {
                    Some((_, field)) => field.value_at(rest, variables),
                    None => Ok(None),
                }
            }
        }
    }
}

/// The value at `path` of a root field's arguments: the operation's argument, or the
/// default the subgraph applies when the operation leaves it out. `Ok(None)` when it's null
/// or missing, and there's no default.
fn argument_value_at<'v>(
    arguments: &'v [(Box<str>, Argument)],
    defaults: &'v [(Box<str>, Argument)],
    variables: Option<&'v VariablesMap>,
    path: &[Box<str>],
) -> Result<Option<TagValue<'v>>, UnmatchedTags> {
    let Some((name, rest)) = path.split_first() else {
        return Err(UnmatchedTags);
    };
    let named = |list: &'v [(Box<str>, Argument)]| {
        list.iter()
            .find(|(argument, _)| argument == name)
            .map(|(_, value)| value)
    };
    // an explicit null is a value: the default only fills in an argument left out
    match named(arguments).filter(|value| value.is_set(variables)) {
        Some(value) => value.value_at(rest, variables),
        None => match named(defaults) {
            Some(value) => value.value_at(rest, None),
            None => Ok(None),
        },
    }
}

/// `json_at` for an argument: null or missing along the path is `Ok(None)`.
fn json_argument_at<'v>(
    mut value: &'v Json,
    path: &[Box<str>],
) -> Result<Option<TagValue<'v>>, UnmatchedTags> {
    for segment in path {
        if value.is_null() {
            return Ok(None);
        }
        if !JsonValueTrait::is_object(value) {
            return Err(UnmatchedTags);
        }
        match value.get(&**segment) {
            Some(inner) => value = inner,
            None => return Ok(None),
        }
    }
    Ok((!value.is_null()).then_some(TagValue::Json(value)))
}

/// A `$key` value of a representation. Unlike an argument, a missing or null one fails: a
/// `@key` field is never null, so one that is means the representation isn't what the
/// format expects.
fn key_value_at<'v>(
    representation: &'v Json,
    path: &[Box<str>],
) -> Result<Option<TagValue<'v>>, UnmatchedTags> {
    json_at(representation, path)
        .map(|value| Some(TagValue::Json(value)))
        .ok_or(UnmatchedTags)
}

fn json_at<'v>(mut value: &'v Json, path: &[Box<str>]) -> Option<&'v Json> {
    for segment in path {
        value = value.get(&**segment)?;
    }
    Some(value)
}

/// A value a tag format reads.
enum TagValue<'v> {
    Scalar(&'v Scalar),
    Json(&'v Json),
    /// An object literal, taken whole.
    Object,
}

impl TagValue<'_> {
    /// Strings go in without quotes, numbers and booleans as written. `null`, a list or an
    /// object can't be written.
    fn write(&self, tag: &mut String) -> Result<(), UnmatchedTags> {
        match self {
            TagValue::Object => return Err(UnmatchedTags),
            TagValue::Scalar(Scalar::String(string)) => tag.push_str(string),
            TagValue::Scalar(Scalar::Bool(boolean)) => {
                let _ = write!(tag, "{boolean}");
            }
            TagValue::Scalar(Scalar::Int(number)) => {
                let _ = write!(tag, "{number}");
            }
            TagValue::Scalar(Scalar::Float(number)) => {
                tag.push_str(&sonic_rs::to_string(number).map_err(|_| UnmatchedTags)?)
            }
            TagValue::Scalar(Scalar::Null) => return Err(UnmatchedTags),
            TagValue::Json(value) => {
                if let Some(string) = value.as_str() {
                    tag.push_str(string);
                } else if let Some(boolean) = value.as_bool() {
                    let _ = write!(tag, "{boolean}");
                } else if value.is_number() {
                    tag.push_str(&sonic_rs::to_string(value).map_err(|_| UnmatchedTags)?);
                } else {
                    return Err(UnmatchedTags);
                }
            }
        }
        Ok(())
    }
}

/// The root fields of `set`, through fragments too: the planner keeps a conditional
/// `... on Query @include(if: $x)` at the root, and its fields carry `@cacheTag`s all the same.
fn collect_root_fields<'d>(
    set: &'d Set<'d>,
    fragments: &Fragments<'d>,
    spread: &mut Vec<&'d str>,
    out: &mut Vec<RootField>,
) {
    for selected in fragments.selections(set) {
        match selected {
            Selected::Field(field) => out.push(RootField {
                name: field.name.into(),
                arguments: field
                    .arguments
                    .iter()
                    .filter_map(|(name, value)| Some(((*name).into(), Argument::compile(value)?)))
                    .collect(),
            }),
            Selected::Inline { set, .. } => collect_root_fields(set, fragments, spread, out),
            Selected::Spread { name, set, .. } => {
                // a fragment spread twice adds nothing new, and a cycle would never end
                if !spread.contains(&name) {
                    spread.push(name);
                    collect_root_fields(set, fragments, spread, out);
                }
            }
            Selected::Unknown(_) => {}
        }
    }
}

impl RootTagPlan {
    /// `None` when the operation doesn't parse. Only a query gets selections. `keys` are the
    /// subgraph's entity keys: without them there's no entity to find, so no selections. Only
    /// root fields with a `@cacheTag` of `subgraph` are kept.
    pub fn compile(
        operation: &str,
        metadata: &SchemaMetadata,
        keys: Option<&KeyShapesByType>,
        subgraph: &str,
    ) -> Option<Self> {
        let document = query::parse_query::<&str>(operation).ok()?;
        let Operation {
            root: Some(selection_set),
            fragments,
        } = Operation::of(&document)
        else {
            return Some(Self::default());
        };
        let mut root_fields = Vec::new();
        collect_root_fields(selection_set, &fragments, &mut Vec::new(), &mut root_fields);
        let formats = metadata.cache_tag_formats.subgraphs.get(subgraph);
        root_fields.retain(|field| {
            formats.is_some_and(|formats| formats.root_fields.contains_key(&*field.name))
        });
        let root_fields = root_fields.into_boxed_slice();
        let Some(keys) = keys.filter(|keys| !keys.is_empty()) else {
            return Some(Self {
                root_fields,
                ..Self::default()
            });
        };
        let mut key_names = AHashSet::from_iter(["__typename"]);
        for fields in keys.values().flatten() {
            collect_names(fields, &mut key_names);
        }
        let root_type = metadata.query_type();
        let build = |aliased| {
            let mut builder = Builder {
                metadata,
                keys,
                key_names: &key_names,
                aliased,
                found_alias: false,
                text: String::new(),
                names: AHashMap::default(),
                nodes: Vec::new(),
                definitions: &fragments,
                compiled: AHashMap::default(),
                fragments: Vec::new(),
            };
            let root = builder.selections(selection_set, Some(root_type));
            (root, builder)
        };
        let (mut root, mut builder) = build(false);
        // rare, so only then built again with the key fields kept
        let aliased = builder.found_alias;
        if aliased {
            (root, builder) = build(true);
        }
        Some(Self {
            text: builder.text.into_boxed_str(),
            nodes: builder.nodes.into_boxed_slice(),
            root,
            fragments: builder.fragments.into_boxed_slice(),
            root_fields,
            aliased,
        })
    }

    fn name(&self, span: Span) -> &str {
        &self.text[span.range()]
    }

    fn nodes(&self, span: Span) -> &[TagNode] {
        &self.nodes[span.range()]
    }

    /// Entity tags of a root entry: walks `data` with the selection and tags every object of
    /// an entity type that has a complete `@key`. At an abstract position, an object is only
    /// tagged when the subgraph sent its `__typename`.
    // ponytail: the router doesn't add `__typename` where the planner left it out, so objects
    // at abstract positions without it go untagged. Add it to the operation if that matters.
    pub fn entity_tags(
        &self,
        data: &Value,
        metadata: &SchemaMetadata,
        keys: Option<&KeyShapesByType>,
    ) -> Vec<Tag> {
        let mut tags = Vec::new();
        if self.nodes.is_empty() {
            return tags;
        }
        let root_type = metadata.query_type();
        self.walk(data, self.root, root_type, metadata, keys, &mut tags);
        tags.sort_unstable();
        tags.dedup();
        tags
    }

    fn walk(
        &self,
        value: &Value,
        selections: Span,
        type_name: &str,
        metadata: &SchemaMetadata,
        keys: Option<&KeyShapesByType>,
        tags: &mut Vec<Tag>,
    ) {
        match value {
            Value::Array(items) => {
                for item in items {
                    self.walk(item, selections, type_name, metadata, keys, tags);
                }
            }
            Value::Object(fields) => {
                let concrete = self.concrete_type(fields, &[selections], type_name, metadata);
                if let Some(concrete) = concrete {
                    match keys.and_then(|keys| keys.get(concrete)) {
                        // one view per `@key`: two of them can need different aliases
                        Some(type_keys) if self.aliased => {
                            for key_fields in type_keys {
                                let key = self.key_view(
                                    &[(fields.as_slice(), smallvec![selections])],
                                    concrete,
                                    key_fields,
                                    metadata,
                                );
                                entity_tags_of(concrete, &key, keys, tags);
                            }
                        }
                        _ => entity_tags_of(concrete, value, keys, tags),
                    }
                }
                let field_type = concrete.unwrap_or(type_name);
                self.walk_selections(fields, selections, field_type, metadata, keys, tags);
            }
            _ => {}
        }
    }

    fn walk_selections(
        &self,
        fields: &[(&str, Value)],
        selections: Span,
        type_name: &str,
        metadata: &SchemaMetadata,
        keys: Option<&KeyShapesByType>,
        tags: &mut Vec<Tag>,
    ) {
        for node in self.nodes(selections) {
            match *node {
                TagNode::Field {
                    name,
                    key,
                    children,
                } => {
                    let (Some(child), Some(child_type)) = (
                        Value::object_get(fields, self.name(key)),
                        metadata
                            .type_fields
                            .get(type_name)
                            .and_then(|type_fields| type_fields.get(self.name(name))),
                    ) else {
                        continue;
                    };
                    self.walk(
                        child,
                        children,
                        &child_type.output_type_name,
                        metadata,
                        keys,
                        tags,
                    );
                }
                TagNode::Inline {
                    condition,
                    children,
                } => {
                    if applies(condition.map(|c| self.name(c)), type_name, metadata) {
                        self.walk_selections(fields, children, type_name, metadata, keys, tags);
                    }
                }
                TagNode::Spread(index) => {
                    let fragment = self.fragments[index as usize];
                    if applies(Some(self.name(fragment.condition)), type_name, metadata) {
                        self.walk_selections(
                            fields,
                            fragment.children,
                            type_name,
                            metadata,
                            keys,
                            tags,
                        );
                    }
                }
            }
        }
    }

    /// The object's type: its `__typename`, or the position's type when that's an object type.
    fn concrete_type<'v>(
        &self,
        data: &'v [(&str, Value)],
        selections: &[Span],
        type_name: &'v str,
        metadata: &SchemaMetadata,
    ) -> Option<&'v str> {
        let object_type = metadata.is_object_type(type_name).then_some(type_name);
        if !self.aliased {
            return Value::object_get(data, "__typename")
                .and_then(Value::as_str)
                .or(object_type);
        }
        object_type.or_else(|| {
            let mut candidates = FoundFields::new();
            for span in selections {
                self.fields_named(*span, None, "__typename", metadata, &mut candidates);
            }
            candidates.iter().find_map(|(key, _)| {
                let response_key = self.name(*key);
                let value = Value::object_get(data, response_key)?.as_str()?;
                if !applies(Some(type_name), value, metadata) {
                    return None;
                }
                // another type's fragment may use this response key for `__typename`, while
                // this object's own has some other field under it
                let mut found = FoundFields::new();
                for span in selections {
                    self.fields_named(*span, Some(value), "__typename", metadata, &mut found);
                }
                found
                    .iter()
                    .any(|(key, _)| self.name(*key) == response_key)
                    .then_some(value)
            })
        })
    }

    /// The response key and children of each selection of the field `name`, on an object of
    /// `type_name`. Every type condition applies when `type_name` is `None`.
    fn fields_named(
        &self,
        selections: Span,
        type_name: Option<&str>,
        name: &str,
        metadata: &SchemaMetadata,
        out: &mut FoundFields,
    ) {
        let applies = |condition: Option<Span>| {
            type_name.is_none_or(|type_name| {
                applies(condition.map(|c| self.name(c)), type_name, metadata)
            })
        };
        for node in self.nodes(selections) {
            match *node {
                TagNode::Field {
                    name: field,
                    key,
                    children,
                } => {
                    if self.name(field) == name {
                        out.push((key, children));
                    }
                }
                TagNode::Inline {
                    condition,
                    children,
                } => {
                    if applies(condition) {
                        self.fields_named(children, type_name, name, metadata, out);
                    }
                }
                TagNode::Spread(index) => {
                    let fragment = self.fragments[index as usize];
                    if applies(Some(fragment.condition)) {
                        self.fields_named(fragment.children, type_name, name, metadata, out);
                    }
                }
            }
        }
    }

    /// The fields of a `@key` in one object, under their schema names whatever the operation
    /// called them. Sorted by name, like [`Value::object_get`] needs, as key shapes are.
    ///
    /// `objects` is that object as each alias leading to it has it, with the alias's own
    /// sub-selections. A leaf is read from the first one that has it, a nested field is
    /// combined from all of them.
    fn key_view<'v>(
        &self,
        objects: &[AliasedValue<'v, &'v [(&'v str, Value<'v>)]>],
        type_name: &str,
        key_fields: &'v [KeyField],
        metadata: &SchemaMetadata,
    ) -> Value<'v> {
        let mut view = Vec::with_capacity(key_fields.len());
        for key_field in key_fields {
            let name = key_field.name.as_str();
            let mut values: SmallVec<[AliasedValue<'v, &'v Value<'v>>; 2]> = SmallVec::new();
            for (data, selections) in objects {
                let data = *data;
                let mut found = FoundFields::new();
                for span in selections {
                    self.fields_named(*span, Some(type_name), name, metadata, &mut found);
                }
                for (index, (key, _)) in found.iter().enumerate() {
                    let response_key = self.name(*key);
                    if found[..index]
                        .iter()
                        .any(|(key, _)| self.name(*key) == response_key)
                    {
                        continue;
                    }
                    let Some(value) = Value::object_get(data, response_key) else {
                        continue;
                    };
                    let children = found
                        .iter()
                        .filter(|(key, _)| self.name(*key) == response_key)
                        .map(|(_, children)| *children)
                        .collect();
                    values.push((value, children));
                }
            }
            let projects = |value: &Value| {
                write_projected(value, key_field.fields.as_deref(), &mut Vec::new()).is_some()
            };
            let field_type = metadata
                .type_fields
                .get(type_name)
                .and_then(|fields| fields.get(name));
            let value = match (field_type, key_field.fields.as_deref()) {
                (Some(field_type), Some(nested)) => {
                    let type_name = &field_type.output_type_name;
                    self.nested_view(&values, type_name, nested, metadata)
                        .filter(projects)
                }
                _ => values
                    .iter()
                    .find(|(value, _)| projects(value))
                    .map(|(value, _)| (*value).clone()),
            };
            if let Some(value) = value {
                view.push((name, value));
            }
        }
        Value::Object(view)
    }

    /// The value of a nested `@key` field, combined from what each alias has of it. Lists are
    /// combined item by item, as the aliases name the same list.
    fn nested_view<'v>(
        &self,
        values: &[AliasedValue<'v, &'v Value<'v>>],
        type_name: &str,
        key_fields: &'v [KeyField],
        metadata: &SchemaMetadata,
    ) -> Option<Value<'v>> {
        // an alias can be null on its own, when resolving it failed
        let (first, _) = values
            .iter()
            .find(|(value, _)| !matches!(value, Value::Null))
            .or_else(|| values.first())?;
        Some(match first {
            Value::Array(items) => Value::Array(
                (0..items.len())
                    .map(|index| {
                        let items: SmallVec<[_; 2]> = values
                            .iter()
                            .filter_map(|(value, selections)| match value {
                                Value::Array(items) => {
                                    Some((items.get(index)?, selections.clone()))
                                }
                                _ => None,
                            })
                            .collect();
                        self.nested_view(&items, type_name, key_fields, metadata)
                            .unwrap_or(Value::Null)
                    })
                    .collect(),
            ),
            Value::Object(_) => {
                let objects: SmallVec<[_; 2]> = values
                    .iter()
                    .filter_map(|(value, selections)| match value {
                        Value::Object(data) => Some((data.as_slice(), selections.clone())),
                        _ => None,
                    })
                    .collect();
                let concrete = objects.iter().find_map(|(data, selections)| {
                    self.concrete_type(data, selections, type_name, metadata)
                });
                let type_name = concrete.unwrap_or(type_name);
                self.key_view(&objects, type_name, key_fields, metadata)
            }
            value => (*value).clone(),
        })
    }

    /// Adds the `@cacheTag` tags of every root field the operation selects to `out`, once per
    /// alias.
    pub fn cache_tags(
        &self,
        formats: &CacheTagFormats,
        subgraph: &Arc<str>,
        variables: Option<&VariablesMap>,
        out: &mut Vec<Tag>,
    ) -> Result<(), UnmatchedTags> {
        let Some(formats) = formats.subgraphs.get(&**subgraph) else {
            return Ok(());
        };
        for field in &self.root_fields {
            let Some(entry) = formats.root_fields.get(&*field.name) else {
                continue;
            };
            let (field_formats, defaults) = entry.as_ref().map_err(|broken| *broken)?;
            for format in field_formats {
                let tag = format.render(|path| {
                    argument_value_at(&field.arguments, defaults, variables, path)
                })?;
                out.push(Tag::CacheTag {
                    subgraph: Arc::clone(subgraph),
                    tag: tag.into(),
                });
            }
        }
        Ok(())
    }
}

/// A value under one response key, and the sub-selections made there.
type AliasedValue<'v, T> = (T, SmallVec<[Span; 2]>);

/// `(response key, children)` of the selections of one field.
type FoundFields = SmallVec<[(Span, Span); 2]>;

/// Every field name of a `@key`, at any depth.
fn collect_names<'k>(fields: &'k [KeyField], names: &mut AHashSet<&'k str>) {
    for field in fields {
        names.insert(&field.name);
        collect_names(field.fields.as_deref().unwrap_or_default(), names);
    }
}

struct Builder<'d, 'm> {
    metadata: &'m SchemaMetadata,
    keys: &'m KeyShapesByType,
    /// The names in any `@key`, and `__typename`.
    key_names: &'m AHashSet<&'m str>,
    /// Keep every field named in `key_names`.
    aliased: bool,
    /// An alias involves one of `key_names`.
    found_alias: bool,
    text: String,
    names: AHashMap<&'d str, Span>,
    nodes: Vec<TagNode>,
    definitions: &'m Fragments<'d>,
    /// Each fragment's index in `fragments` once it's compiled, `None` when nothing of it was
    /// left.
    compiled: AHashMap<&'d str, Option<u32>>,
    fragments: Vec<TagFragment>,
}

impl<'d> Builder<'d, '_> {
    fn name(&mut self, name: &'d str) -> Span {
        *self.names.entry(name).or_insert_with(|| {
            let start = self.text.len() as u32;
            self.text.push_str(name);
            Span {
                start,
                end: self.text.len() as u32,
            }
        })
    }

    /// Whether an object at a position of this type can be an entity of the subgraph.
    fn may_be_entity(&self, type_name: &str) -> bool {
        self.keys.contains_key(type_name)
            || self
                .metadata
                .get_possible_types(type_name)
                .is_some_and(|types| types.iter().any(|name| self.keys.contains_key(name)))
    }

    /// The selections the walk needs, at a position of `type_name`. `None` when the type isn't
    /// known here, so nothing under it is left out.
    fn selections(&mut self, set: &'d Set<'d>, type_name: Option<&str>) -> Span {
        let metadata = self.metadata;
        let mut kept = Vec::new();
        let definitions = self.definitions;
        for selected in definitions.selections(set) {
            match selected {
                Selected::Field(field) => {
                    let is_key = self.key_names.contains(field.name);
                    if let Some(alias) = field.alias.filter(|alias| *alias != field.name) {
                        self.found_alias |= is_key || self.key_names.contains(alias);
                    }
                    let keep = self.aliased && is_key;
                    if field.selection_set.items.is_empty() && !keep {
                        continue;
                    }
                    let child_type = type_name.and_then(|type_name| {
                        Some(
                            metadata
                                .type_fields
                                .get(type_name)?
                                .get(field.name)?
                                .output_type_name
                                .as_str(),
                        )
                    });
                    let children = self.selections(&field.selection_set, child_type);
                    let leads_to_entity = keep
                        || children.start != children.end
                        || child_type.is_none_or(|child_type| self.may_be_entity(child_type));
                    if leads_to_entity {
                        kept.push(TagNode::Field {
                            name: self.name(field.name),
                            key: self.name(field.alias.unwrap_or(field.name)),
                            children,
                        });
                    }
                }
                Selected::Inline { condition, set } => {
                    let children = self.selections(set, condition.or(type_name));
                    if children.start != children.end {
                        kept.push(TagNode::Inline {
                            condition: condition.map(|condition| self.name(condition)),
                            children,
                        });
                    }
                }
                Selected::Spread {
                    name,
                    condition,
                    set,
                } => {
                    if let Some(index) = self.fragment(name, condition, set) {
                        kept.push(TagNode::Spread(index));
                    }
                }
                Selected::Unknown(_) => {}
            }
        }
        let start = self.nodes.len() as u32;
        self.nodes.extend(kept);
        Span {
            start,
            end: self.nodes.len() as u32,
        }
    }

    /// The fragment's index, compiled once. `None` when nothing of it is left.
    fn fragment(&mut self, name: &'d str, condition: &'d str, set: &'d Set<'d>) -> Option<u32> {
        if let Some(index) = self.compiled.get(name) {
            return *index;
        }
        // a spread back into it while it's compiled is left out
        self.compiled.insert(name, None);
        let children = self.selections(set, Some(condition));
        let index = (children.start != children.end).then(|| {
            let condition = self.name(condition);
            self.fragments.push(TagFragment {
                condition,
                children,
            });
            self.fragments.len() as u32 - 1
        });
        self.compiled.insert(name, index);
        index
    }
}

fn applies(condition: Option<&str>, type_name: &str, metadata: &SchemaMetadata) -> bool {
    condition.is_none_or(|condition| {
        condition == type_name
            || metadata
                .possible_types
                .entity_satisfies_type_condition(type_name, condition)
    })
}

/// Tags that can't be matched to entities, or a `@cacheTag` that can't be built. The
/// entities they'd cover aren't stored, so they can't survive an invalidation by tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnmatchedTags;

/// `@cacheTag` formats from the supergraph, parsed once per load.
#[derive(Debug, Default)]
pub struct CacheTagFormats {
    subgraphs: AHashMap<Box<str>, SubgraphFormats>,
}

/// One subgraph's formats. `Err` for a field or type with a format that failed the check:
/// what it would tag isn't cached.
#[derive(Debug, Default)]
struct SubgraphFormats {
    /// Root `Query` field -> its formats, and its arguments' default values.
    root_fields: AHashMap<Box<str>, Result<RootFieldFormats, UnmatchedTags>>,
    /// Entity type -> its formats.
    entities: AHashMap<Box<str>, Result<Vec<TagFormat>, UnmatchedTags>>,
}

/// A root field's formats, and its arguments' default values.
type RootFieldFormats = (Vec<TagFormat>, Box<[(Box<str>, Argument)]>);

/// A `@cacheTag` format. Composition parses formats the same way, with the same
/// [`cache::TagFormat`], and rejects any that don't parse, so every format of a supergraph it
/// composed does.
#[derive(Debug, Clone, PartialEq)]
pub struct TagFormat(cache::TagFormat);

impl TagFormat {
    /// `product-{$key.id}`. Every value has to use `namespace`, `$key` or `$args`: rendering
    /// reads only the path. Composition checks the paths exist. A `$key` value missing from a
    /// representation leaves the tag unbuilt, so the data isn't cached, while a null or
    /// missing `$args` value is written as nothing. `Err` says why it can't be used.
    fn parse(format: &str, namespace: &str) -> Result<Self, String> {
        let parsed = cache::TagFormat::parse(format)?;
        if let Some((used, _)) = parsed.values().find(|(used, _)| *used != namespace) {
            return Err(format!("`{used}` can't be used here, only `{namespace}`"));
        }
        Ok(Self(parsed))
    }

    /// The tag, with each value from `value_at`. A value it gives as `None` is written as
    /// nothing. `Err` when `value_at` fails or a value can't be written.
    fn render<'v>(
        &self,
        value_at: impl Fn(&[Box<str>]) -> Result<Option<TagValue<'v>>, UnmatchedTags>,
    ) -> Result<String, UnmatchedTags> {
        let mut tag = String::new();
        for part in self.0.parts() {
            match part {
                TagFormatPart::Text(text) => tag.push_str(text),
                TagFormatPart::Value { path, .. } => {
                    if let Some(value) = value_at(path)? {
                        value.write(&mut tag)?;
                    }
                }
            }
        }
        Ok(tag)
    }
}

impl CacheTagFormats {
    /// Reads every `@join__directive(name: "federation__cacheTag")`. A format the router can't
    /// read logs a warning, and what it would tag isn't cached.
    pub fn from_supergraph(document: &SchemaDocument, supergraph: &SupergraphState) -> Self {
        let graphs = &supergraph.known_subgraphs;
        let query_type = supergraph.query_type.as_str();
        let mut formats = Self::default();
        for definition in &document.definitions {
            let schema::Definition::TypeDefinition(type_definition) = definition else {
                continue;
            };
            let (type_name, directives, fields) = match type_definition {
                TypeDefinition::Object(t) => (&t.name, &t.directives, Some(&t.fields)),
                TypeDefinition::Interface(t) => (&t.name, &t.directives, Some(&t.fields)),
                _ => continue,
            };
            for (subgraph, format) in cache_tag_directives(directives, graphs) {
                warn_reserved(&subgraph, type_name, &format);
                let parsed = TagFormat::parse(&format, "$key");
                let entry = formats
                    .subgraphs
                    .entry(subgraph.as_str().into())
                    .or_default()
                    .entities
                    .entry(type_name.as_str().into())
                    .or_insert_with(|| Ok(Vec::new()));
                add_format(
                    entry,
                    parsed,
                    |formats| formats,
                    &subgraph,
                    type_name,
                    &format,
                );
            }
            if type_name.as_str() != query_type {
                continue;
            }
            for field in fields.into_iter().flatten() {
                for (subgraph, format) in cache_tag_directives(&field.directives, graphs) {
                    warn_reserved(&subgraph, &field.name, &format);
                    // a missing argument is written as nothing, so one the field doesn't
                    // have would never fail on its own
                    let parsed = TagFormat::parse(&format, "$args").and_then(|parsed| {
                        let unknown = parsed.0.values().find_map(|(_, path)| {
                            let name = path.first()?;
                            (!field.arguments.iter().any(|a| *a.name == **name))
                                .then(|| format!("`{name}` isn't an argument of the field"))
                        });
                        unknown.map_or(Ok(parsed), Err)
                    });
                    let defaults = field
                        .arguments
                        .iter()
                        .filter_map(|argument| {
                            let value = Argument::compile(argument.default_value.as_ref()?)?;
                            Some((argument.name.as_str().into(), value))
                        })
                        .collect();
                    let entry = formats
                        .subgraphs
                        .entry(subgraph.as_str().into())
                        .or_default()
                        .root_fields
                        .entry(field.name.as_str().into())
                        .or_insert_with(|| Ok((Vec::new(), defaults)));
                    add_format(
                        entry,
                        parsed,
                        |(formats, _)| formats,
                        &subgraph,
                        &field.name,
                        &format,
                    );
                }
            }
        }
        formats
    }

    /// Adds an entity's `@cacheTag` tags to `out`. `Err` when a value is missing or can't be
    /// written, or the type's format is broken.
    pub fn entity_tags(
        &self,
        subgraph: &Arc<str>,
        typename: &str,
        representation: &Json,
        out: &mut Vec<Tag>,
    ) -> Result<(), UnmatchedTags> {
        let Some(formats) = self
            .subgraphs
            .get(&**subgraph)
            .and_then(|formats| formats.entities.get(typename))
        else {
            return Ok(());
        };
        for format in formats.as_ref().map_err(|broken| *broken)? {
            out.push(Tag::CacheTag {
                subgraph: Arc::clone(subgraph),
                tag: format
                    .render(|path| key_value_at(representation, path))?
                    .into(),
            });
        }
        Ok(())
    }

    /// Whether any entity type of `subgraph` has a `@cacheTag`.
    pub fn has_entity_formats(&self, subgraph: &str) -> bool {
        self.subgraphs
            .get(subgraph)
            .is_some_and(|formats| !formats.entities.is_empty())
    }
}

/// Adds a format to what `entry` holds. A broken one leaves the entry `Err`, so later ones
/// add nothing, and responses it would tag aren't cached, since their tags can't be built.
fn add_format<T>(
    entry: &mut Result<T, UnmatchedTags>,
    parsed: Result<TagFormat, String>,
    formats: impl FnOnce(&mut T) -> &mut Vec<TagFormat>,
    subgraph: &str,
    coordinate: &str,
    format: &str,
) {
    match (parsed, entry.as_mut()) {
        (Ok(parsed), Ok(held)) => formats(held).push(parsed),
        (Ok(_), Err(_)) => {}
        (Err(reason), _) => {
            warn!(
                target: targets::CORE,
                subgraph,
                coordinate,
                format,
                reason,
                "@cacheTag format is invalid, responses it would tag aren't cached"
            );
            *entry = Err(UnmatchedTags);
        }
    }
}

/// Warns about a format that starts like the CDN tags the router adds itself, for subgraphs and
/// types. A tag spelled like one
/// shares its purge: purging either removes what both cover. Only more gets purged, so the tag
/// still works.
fn warn_reserved(subgraph: &str, coordinate: &str, format: &str) {
    if cache::reserved_prefix(format).is_some() {
        warn!(
            target: targets::CORE,
            subgraph,
            coordinate,
            format,
            "@cacheTag format starts like the router's own CDN tags, a CDN purge by either one removes both"
        );
    }
}

/// `(subgraph, format)` of every `@cacheTag` in `directives`, which composition writes as
/// `federation__cacheTag`.
fn cache_tag_directives(
    directives: &[schema::Directive],
    graphs: &JoinGraphs,
) -> Vec<(String, String)> {
    join_directives(directives, graphs, &[cache::CACHE_TAG_JOIN_DIRECTIVE])
        .into_iter()
        .filter_map(
            |(subgraph, args)| match args.iter().find(|(name, _)| name == "format") {
                Some((_, schema::Value::String(format))) => Some((subgraph, format.clone())),
                _ => None,
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(s: &str) -> Json {
        sonic_rs::from_str(s).unwrap()
    }

    fn names(tags: &[Tag]) -> Vec<String> {
        tags.iter()
            .filter_map(|tag| match tag {
                Tag::CacheTag { tag, .. } => Some(tag.to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn entity_tags_ignore_field_order_and_whitespace() {
        assert_eq!(
            Tag::entity("Product", &json(r#"{ "id": "42", "sku": {"b":1,"a":2} }"#)),
            Tag::entity("Product", &json(r#"{"sku":{"a":2,"b":1},"id":"42"}"#))
        );
        assert_ne!(
            Tag::entity("Product", &json(r#"{"id":"42"}"#)),
            Tag::entity("Product", &json(r#"{"id":42}"#))
        );
        assert_ne!(
            Tag::entity("Product", &json(r#"{"id":"42"}"#)),
            Tag::entity("User", &json(r#"{"id":"42"}"#))
        );
    }

    #[test]
    fn cache_tag_indexes_dont_collide_across_subgraph_names_with_colons() {
        let index = |subgraph: &str, tag: &str| {
            Tag::CacheTag {
                subgraph: subgraph.into(),
                tag: tag.into(),
            }
            .to_string()
        };
        assert_ne!(index("a", "b:x"), index("a:b", "x"));
    }

    fn render_json(format: &TagFormat, value: &Json) -> Result<String, UnmatchedTags> {
        format.render(|path| key_value_at(value, path))
    }

    #[test]
    fn null_or_missing_arguments_are_written_as_nothing() {
        let format = TagFormat::parse("p-{$args.input.id}", "$args").unwrap();
        let render = |value: &str| {
            let value = json(value);
            format.render(|path| json_argument_at(&value, path))
        };
        assert_eq!(render(r#"{"input":{"id":"1"}}"#), Ok("p-1".to_string()));
        assert_eq!(render(r#"{"input":{"id":null}}"#), Ok("p-".to_string()));
        assert_eq!(render(r#"{"input":{}}"#), Ok("p-".to_string()));
        assert_eq!(render(r#"{"input":null}"#), Ok("p-".to_string()));
        assert_eq!(render("{}"), Ok("p-".to_string()));
        // a list or an object still can't be written, or reached into
        assert_eq!(render(r#"{"input":{"id":[1]}}"#), Err(UnmatchedTags));
        assert_eq!(render(r#"{"input":{"id":{}}}"#), Err(UnmatchedTags));
        assert_eq!(render(r#"{"input":[{"id":1}]}"#), Err(UnmatchedTags));
    }

    #[test]
    fn formats_render_values() {
        let format = TagFormat::parse("product-{$key.id}-{$key.country.name}", "$key").unwrap();
        assert_eq!(
            render_json(&format, &json(r#"{"id":42,"country":{"name":"PL"}}"#)),
            Ok("product-42-PL".to_string())
        );
        assert_eq!(
            render_json(&format, &json(r#"{"id":null,"country":{"name":"PL"}}"#)),
            Err(UnmatchedTags)
        );
        assert_eq!(
            render_json(&format, &json(r#"{"id":[1],"country":{"name":"PL"}}"#)),
            Err(UnmatchedTags)
        );
        assert_eq!(
            render_json(&format, &json(r#"{"country":{"name":"PL"}}"#)),
            Err(UnmatchedTags)
        );
        assert_eq!(
            render_json(&TagFormat::parse("products", "$args").unwrap(), &json("{}")),
            Ok("products".to_string())
        );
        assert_eq!(
            TagFormat::parse("p-{$args.id}", "$key"),
            Err("`$args` can't be used here, only `$key`".to_string())
        );
    }

    use crate::executor::plugins::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};

    /// The e2e supergraph with `@cacheTag`s, written the way composition keeps them.
    fn supergraph() -> Supergraph {
        let sdl = include_str!("../../../../e2e/supergraph.graphql")
            .replace(
                "@join__type(graph: PRODUCTS, key: \"upc\")",
                "@join__type(graph: PRODUCTS, key: \"upc\") @join__directive(graphs: [PRODUCTS], name: \"federation__cacheTag\", args: {format: \"product-{$key.upc}\"})",
            )
            .replace(
                "topProducts(first: Int = 5): [Product] @join__field(graph: PRODUCTS)",
                "topProducts(first: Int = 5): [Product] @join__field(graph: PRODUCTS) @join__directive(graphs: [PRODUCTS], name: \"federation__cacheTag\", args: {format: \"top-{$args.first}\"})",
            )
            .replace(
                "user(id: ID!): User @join__field(graph: ACCOUNTS)",
                "user(id: ID!): User @join__field(graph: ACCOUNTS) @join__directive(graphs: [ACCOUNTS], name: \"federation__cacheTag\", args: {format: \"user-{$args.missing}\"})",
            )
            .replace(
                "users: [User] @join__field(graph: ACCOUNTS)",
                "users(purpose: link__Purpose = SECURITY, filter: link__Import = {purpose: EXECUTION}, limit: Int): [User] @join__field(graph: ACCOUNTS) @join__directive(graphs: [ACCOUNTS], name: \"federation__cacheTag\", args: {format: \"users-{$args.purpose}-{$args.filter.purpose}-{$args.limit}\"})",
            );
        Supergraph::from_sdl("test", &sdl, SupergraphOptions::with_response_cache()).unwrap()
    }

    #[test]
    fn cache_tag_formats_are_read_per_subgraph() {
        let supergraph = supergraph();
        let formats = &supergraph.metadata.cache_tag_formats;
        let entity = |subgraph: &str, representation: &str| {
            let mut out = Vec::new();
            formats
                .entity_tags(&subgraph.into(), "Product", &json(representation), &mut out)
                .map(|()| names(&out))
        };
        let product = r#"{"__typename":"Product","upc":"1"}"#;
        assert_eq!(
            entity("products", product),
            Ok(vec!["product-1".to_string()])
        );
        // only the subgraph that declared it
        assert_eq!(entity("inventory", product), Ok(vec![]));
        assert_eq!(
            entity("products", r#"{"__typename":"Product"}"#),
            Err(UnmatchedTags)
        );

        let variables = Default::default();
        let tags = |operation: &str, subgraph: &str| {
            let mut out = Vec::new();
            RootTagPlan::compile(operation, &supergraph.metadata, None, subgraph)
                .unwrap()
                .cache_tags(formats, &subgraph.into(), Some(&variables), &mut out)
                .map(|()| names(&out))
        };
        assert_eq!(
            tags("{ topProducts(first: 2) { upc } }", "products"),
            Ok(vec!["top-2".to_string()])
        );
        // the argument's default value, like the subgraph uses
        assert_eq!(
            tags("{ topProducts { upc } }", "products"),
            Ok(vec!["top-5".to_string()])
        );
        // a format naming an argument the field doesn't have is broken, so it's never built
        assert_eq!(
            tags(r#"{ user(id: "1") { id } }"#, "accounts"),
            Err(UnmatchedTags)
        );
        // enum and object defaults too, and `limit`, left out without one, is written as nothing
        assert_eq!(
            tags("{ users { id } }", "accounts"),
            Ok(vec!["users-SECURITY-EXECUTION-".to_string()])
        );
        // an explicit null is written as nothing, the default only fills in what's left out
        assert_eq!(
            tags("{ topProducts(first: null) { upc } }", "products"),
            Ok(vec!["top-".to_string()])
        );
        // a field missing from an object, or a null object, is written as nothing
        assert_eq!(
            tags("{ users(filter: {}, limit: 3) { id } }", "accounts"),
            Ok(vec!["users-SECURITY--3".to_string()])
        );
        assert_eq!(
            tags("{ users(filter: null) { id } }", "accounts"),
            Ok(vec!["users-SECURITY--".to_string()])
        );
        assert_eq!(tags("{ me { id } }", "accounts"), Ok(vec![]));

        let variables: VariablesMap = [
            ("first", "3"),
            ("null", "null"),
            ("purpose", r#""EXECUTION""#),
            ("filter", r#"{"purpose":"SECURITY"}"#),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), json(value)))
        .collect();
        let tags = |operation: &str, subgraph: &str| {
            let mut out = Vec::new();
            RootTagPlan::compile(operation, &supergraph.metadata, None, subgraph)
                .unwrap()
                .cache_tags(formats, &subgraph.into(), Some(&variables), &mut out)
                .map(|()| names(&out))
        };
        assert_eq!(
            tags(
                "query($first: Int) { topProducts(first: $first) { upc } }",
                "products"
            ),
            Ok(vec!["top-3".to_string()])
        );
        // a variable the request left out leaves the argument to its default
        assert_eq!(
            tags(
                "query($none: Int) { topProducts(first: $none) { upc } }",
                "products"
            ),
            Ok(vec!["top-5".to_string()])
        );
        // a variable set to null is written as nothing
        assert_eq!(
            tags(
                "query($null: Int) { topProducts(first: $null) { upc } }",
                "products"
            ),
            Ok(vec!["top-".to_string()])
        );
        // a variable the request left out, inside an object, leaves its field out
        assert_eq!(
            tags(
                "query($none: link__Purpose) { users(filter: {purpose: $none}) { id } }",
                "accounts"
            ),
            Ok(vec!["users-SECURITY--".to_string()])
        );
        // a variable inside an object, next to the other argument's default
        assert_eq!(
            tags(
                "query($purpose: link__Purpose) { users(filter: {purpose: $purpose}) { id } }",
                "accounts"
            ),
            Ok(vec!["users-SECURITY-EXECUTION-".to_string()])
        );
        // a whole object from a variable
        assert_eq!(
            tags(
                "query($filter: link__Import) { users(filter: $filter) { id } }",
                "accounts"
            ),
            Ok(vec!["users-SECURITY-SECURITY-".to_string()])
        );
        assert_eq!(
            tags("{ topProducts(first: 2.5) { upc } }", "products"),
            Ok(vec!["top-2.5".to_string()])
        );
        // a list can't be written
        assert_eq!(
            tags("{ topProducts(first: [1]) { upc } }", "products"),
            Err(UnmatchedTags)
        );
    }

    #[test]
    fn root_tag_plans_keep_only_what_can_reach_an_entity() {
        let supergraph = supergraph();
        let metadata = &supergraph.metadata;
        let compile = |operation: &str| {
            RootTagPlan::compile(
                operation,
                metadata,
                metadata.entity_keys.shapes_of_subgraph("products"),
                "products",
            )
            .unwrap()
        };
        // `Review` and `User` aren't entities of products, so only `topProducts` is left
        let plan = compile("{ topProducts { upc reviews { id author { name } } } }");
        assert_eq!(plan.nodes.len(), 1);
        assert_eq!(&*plan.text, "topProducts");
        // a fragment is kept once, a spread of one with nothing left is dropped
        let plan = compile(
            "{ ...Q } fragment Q on Query { topProducts { ...P } } fragment P on Product { upc }",
        );
        assert_eq!(plan.fragments.len(), 1);
        assert_eq!(plan.nodes.len(), 2);
        // a subgraph without entities gets no selections, only the root fields
        let plan =
            RootTagPlan::compile("{ topProducts { upc } }", metadata, None, "products").unwrap();
        assert!(plan.nodes.is_empty());
        assert_eq!(plan.root_fields.len(), 1);
        // root fields under a fragment keep their `@cacheTag`s, the ones without are left out
        let plan = RootTagPlan::compile(
            "query($x: Boolean) { ... on Query @include(if: $x) { topProducts { upc } } ...Q ...Q } \
             fragment Q on Query { me { id } top: topProducts { upc } }",
            metadata,
            None,
            "products",
        )
        .unwrap();
        let names: Vec<_> = plan.root_fields.iter().map(|f| &*f.name).collect();
        assert_eq!(names, ["topProducts", "topProducts"]);
    }

    #[test]
    fn root_entries_are_tagged_with_their_entities() {
        let supergraph = supergraph();
        let metadata = &supergraph.metadata;
        let operation = RootTagPlan::compile(
            "{ topProducts { upc name reviews { id } } }",
            metadata,
            metadata.entity_keys.shapes_of_subgraph("products"),
            "products",
        )
        .unwrap();
        let data: Value = sonic_rs::from_str(
            r#"{"topProducts":[{"upc":"1","name":"a"},{"upc":"2","name":"b"},null]}"#,
        )
        .unwrap();
        let tags = operation.entity_tags(
            &data,
            metadata,
            metadata.entity_keys.shapes_of_subgraph("products"),
        );
        let mut expected = vec![
            Tag::entity("Product", &json(r#"{"upc":"1"}"#)),
            Tag::entity("Product", &json(r#"{"upc":"2"}"#)),
        ];
        expected.sort_unstable();
        assert_eq!(tags, expected);
    }

    #[test]
    fn root_tags_read_key_fields_by_their_response_keys() {
        let supergraph = supergraph();
        let metadata = &supergraph.metadata;
        let leaf = |name: &str| KeyField {
            name: name.into(),
            fields: None,
        };
        // `reviews { id } upc`, so there's a nested key field too
        let shapes = KeyShapesByType::from_iter([(
            "Product".to_string(),
            vec![vec![
                KeyField {
                    name: "reviews".into(),
                    fields: Some(vec![leaf("id")]),
                },
                leaf("upc"),
            ]],
        )]);
        let tags = |operation: &str, data: &str| {
            let plan =
                RootTagPlan::compile(operation, metadata, Some(&shapes), "products").unwrap();
            let data: Value = sonic_rs::from_str(data).unwrap();
            plan.entity_tags(&data, metadata, Some(&shapes))
        };
        let expected = vec![Tag::entity(
            "Product",
            &json(r#"{"upc":"1","reviews":[{"id":"r"}]}"#),
        )];
        for (operation, data) in [
            (
                "{ topProducts { code: upc all: reviews { key: id } } }",
                r#"{"topProducts":[{"all":[{"key":"r"}],"code":"1"}]}"#,
            ),
            // selected across fragments
            (
                "{ topProducts { ...F ... on Product { reviews { key: id } } } } \
                 fragment F on Product { code: upc reviews { body } }",
                r#"{"topProducts":[{"code":"1","reviews":[{"body":"b","key":"r"}]}]}"#,
            ),
        ] {
            assert_eq!(tags(operation, data), expected, "{operation}");
        }
        // selected under several response keys: the one in the data that has the whole key
        for (operation, data) in [
            (
                "query($skip: Boolean!) { topProducts { first: upc @skip(if: $skip) second: upc reviews { id } } }",
                r#"{"topProducts":[{"reviews":[{"id":"r"}],"second":"1"}]}"#,
            ),
            (
                "{ topProducts { upc a: reviews { body } b: reviews { id } } }",
                r#"{"topProducts":[{"a":[{"body":"x"}],"b":[{"id":"r"}],"upc":"1"}]}"#,
            ),
            (
                "{ topProducts { upc a: reviews { body } ... on Product { ...F } } } \
                 fragment F on Product { b: reviews { key: body } b: reviews { id } }",
                r#"{"topProducts":[{"a":[{"body":"x"}],"b":[{"id":"r","key":"x"}],"upc":"1"}]}"#,
            ),
        ] {
            assert_eq!(tags(operation, data), expected, "{operation}");
        }
        // another field under a key field's name isn't the key field
        for (operation, data) in [
            (
                "{ topProducts { upc: name reviews { id } } }",
                r#"{"topProducts":[{"reviews":[{"id":"r"}],"upc":"1"}]}"#,
            ),
            (
                "{ topProducts { upc reviews { id: body } } }",
                r#"{"topProducts":[{"reviews":[{"id":"r"}],"upc":"1"}]}"#,
            ),
        ] {
            assert_eq!(tags(operation, data), vec![], "{operation}");
        }
    }

    #[test]
    fn root_tags_combine_a_nested_key_split_across_aliases() {
        let supergraph = supergraph();
        let metadata = &supergraph.metadata;
        let leaf = |name: &str| KeyField {
            name: name.into(),
            fields: None,
        };
        let nested = |name: &str, fields| KeyField {
            name: name.into(),
            fields: Some(fields),
        };
        // an object under a list, and a list under an object
        for (type_name, key, unaliased, unaliased_data, aliased) in [
            (
                "Review",
                vec![nested("product", vec![leaf("name"), leaf("upc")])],
                "{ topProducts { reviews { product { name upc } } } }",
                r#"{"topProducts":[{"reviews":[{"product":{"name":"n","upc":"1"}}]}]}"#,
                [
                    (
                        "{ topProducts { reviews { a: product { name } b: product { upc } } } }",
                        r#"{"topProducts":[{"reviews":[{"a":{"name":"n"},"b":{"upc":"1"}}]}]}"#,
                    ),
                    (
                        "{ topProducts { reviews { a: product { n: name } ... on Review { b: product { u: upc } } } } }",
                        r#"{"topProducts":[{"reviews":[{"a":{"n":"n"},"b":{"u":"1"}}]}]}"#,
                    ),
                ],
            ),
            (
                "Product",
                vec![nested("reviews", vec![leaf("body"), leaf("id")])],
                "{ topProducts { reviews { body id } } }",
                r#"{"topProducts":[{"reviews":[{"body":"x","id":"r"},{"body":"y","id":"s"}]}]}"#,
                [
                    (
                        "{ topProducts { a: reviews { body } b: reviews { id } } }",
                        r#"{"topProducts":[{"a":[{"body":"x"},{"body":"y"}],"b":[{"id":"r"},{"id":"s"}]}]}"#,
                    ),
                    (
                        "{ topProducts { a: reviews { t: body } b: reviews { key: id } } }",
                        r#"{"topProducts":[{"a":[{"t":"x"},{"t":"y"}],"b":[{"key":"r"},{"key":"s"}]}]}"#,
                    ),
                ],
            ),
        ] {
            let shapes = KeyShapesByType::from_iter([(type_name.to_string(), vec![key])]);
            let tags = |operation: &str, data: &str| {
                let plan =
                    RootTagPlan::compile(operation, metadata, Some(&shapes), "products").unwrap();
                let data: Value = sonic_rs::from_str(data).unwrap();
                plan.entity_tags(&data, metadata, Some(&shapes))
            };
            let expected = tags(unaliased, unaliased_data);
            assert_eq!(expected.len(), 1, "{unaliased}");
            for (operation, data) in aliased {
                assert_eq!(tags(operation, data), expected, "{operation}");
            }
        }
    }

    // another type's fragment can use a response key this type has its own field under
    #[test]
    fn root_tags_take_typename_only_from_a_fragment_on_that_type() {
        let sdl = include_str!("../../../../e2e/supergraph.graphql").replace(
            "users: [User] @join__field(graph: ACCOUNTS)",
            "users: [User] @join__field(graph: ACCOUNTS)\n  search: [SearchResult] @join__field(graph: PRODUCTS)",
        ) + r#"
            union SearchResult
              @join__type(graph: PRODUCTS)
              @join__unionMember(graph: PRODUCTS, member: "Review")
              @join__unionMember(graph: PRODUCTS, member: "Product")
              = Review | Product
        "#;
        let supergraph =
            Supergraph::from_sdl("test", &sdl, SupergraphOptions::with_response_cache()).unwrap();
        let metadata = &supergraph.metadata;
        let keys = metadata.entity_keys.shapes_of_subgraph("products");
        let plan = RootTagPlan::compile(
            "{ search { ... on Review { x: __typename } ... on Product { x: upc t: __typename } } }",
            metadata,
            keys,
            "products",
        )
        .unwrap();
        let data: Value =
            sonic_rs::from_str(r#"{"search":[{"x":"Review"},{"t":"Product","x":"1"}]}"#).unwrap();
        assert_eq!(
            plan.entity_tags(&data, metadata, keys),
            vec![Tag::entity("Product", &json(r#"{"upc":"1"}"#))]
        );
    }

    #[test]
    fn nested_key_values_keep_only_the_key_fields() {
        let leaf = |name: &str| KeyField {
            name: name.into(),
            fields: None,
        };
        // `id items { id } meta`, sorted by name like the key shapes
        let key = [
            leaf("id"),
            KeyField {
                name: "items".into(),
                fields: Some(vec![leaf("id")]),
            },
            leaf("meta"),
        ];
        let text = r#"{"meta":{"b":1,"a":2},"id":"1","name":"x","items":[{"name":"A","id":"a"},{"id":"b"}]}"#;
        let expected = br#"{"id":"1","items":[{"id":"a"},{"id":"b"}],"meta":{"a":2,"b":1}}"#;
        let written = |source: &dyn Fn(&mut Vec<u8>) -> Option<()>| {
            let mut out = Vec::new();
            source(&mut out).map(|()| out)
        };
        let data: Json = sonic_rs::from_str(text).unwrap();
        let value: Value = sonic_rs::from_str(text).unwrap();
        // the same bytes from a representation and from response data
        assert_eq!(
            written(&|out| write_key(&data, &key, out)).as_deref(),
            Some(&expected[..])
        );
        assert_eq!(
            written(&|out| write_key(&value, &key, out)).as_deref(),
            Some(&expected[..])
        );
        // and the same tag as an invalidation request's key
        let mut tags = Vec::new();
        let shapes = KeyShapesByType::from_iter([("Product".to_string(), vec![key.to_vec()])]);
        entity_tags_of("Product", &value, Some(&shapes), &mut tags);
        assert_eq!(
            tags,
            vec![Tag::entity(
                "Product",
                &sonic_rs::from_slice(expected).unwrap()
            )]
        );
        // a missing top-level field means no tag
        let partial: Json = sonic_rs::from_str(r#"{"id":"1"}"#).unwrap();
        assert_eq!(written(&|out| write_key(&partial, &key, out)), None);
    }

    #[test]
    fn a_missing_nested_key_field_means_no_tag() {
        let leaf = |name: &str| KeyField {
            name: name.into(),
            fields: None,
        };
        let nested = |name: &str, fields| KeyField {
            name: name.into(),
            fields: Some(fields),
        };
        // `items { id } location { lat lon }`
        let key = vec![
            nested("items", vec![leaf("id")]),
            nested("location", vec![leaf("lat"), leaf("lon")]),
        ];
        let shapes = KeyShapesByType::from_iter([("Place".to_string(), vec![key])]);
        let tags = |key: &str| key_entity_tags("Place", &json(key), [&shapes]).len();
        assert_eq!(
            tags(r#"{"items":[{"id":1}],"location":{"lat":1,"lon":2}}"#),
            1
        );
        // a null is a value, a field left out isn't
        assert_eq!(tags(r#"{"items":[],"location":null}"#), 1);
        assert_eq!(tags(r#"{"items":[{"id":1}],"location":{"lat":1}}"#), 0);
        assert_eq!(
            tags(r#"{"items":[{"id":1},{}],"location":{"lat":1,"lon":2}}"#),
            0
        );
        // a plain value where the key needs an object
        assert_eq!(tags(r#"{"items":[],"location":"bad"}"#), 0);
        assert_eq!(tags(r#"{"items":[],"location":1}"#), 0);
        assert_eq!(tags(r#"{"items":true,"location":null}"#), 0);
        assert_eq!(tags(r#"{"items":[{"id":1},"bad"],"location":null}"#), 0);
        assert_eq!(tags(r#"{"items":[[null]],"location":null}"#), 1);
        // the same from response data
        for data in [
            r#"{"items":[{"id":1}],"location":{"lat":1}}"#,
            r#"{"items":[{"id":1}],"location":"bad"}"#,
        ] {
            let data: Value = sonic_rs::from_str(data).unwrap();
            let mut out = Vec::new();
            entity_tags_of("Place", &data, Some(&shapes), &mut out);
            assert_eq!(out, vec![]);
        }
    }
}
