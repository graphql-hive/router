//! What an entry is indexed under, so invalidation can find it: its subgraph, its type, the
//! entities it holds, and cache tags from `@cacheTag` and from response extensions.

use std::{fmt::Write as _, sync::Arc};

use ahash::HashMap as AHashMap;
use graphql_tools::{
    parser::query::{self, Definition, OperationDefinition, Selection, SelectionSet},
    static_graphql::schema::{self, Document as SchemaDocument, TypeDefinition},
};
use sonic_rs::{JsonContainerTrait, JsonValueMutTrait, JsonValueTrait, Value as Json};
use tracing::warn;

use crate::{
    executor::{introspection::schema::SchemaMetadata, response::value::Value},
    query_planner::state::entity_keys::{EntityKeys, KeyField, KeyShapesByType},
    telemetry::logging::targets,
};

use super::schema_hash::{argument, join_graphs};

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

impl Tag {
    /// The name of this tag's index, without the key prefix.
    pub fn index_name(&self) -> String {
        match self {
            Tag::Subgraph(subgraph) => format!("s:{subgraph}"),
            Tag::Type {
                subgraph,
                type_name,
            } => format!("t:{subgraph}:{type_name}"),
            Tag::Entity(digest) => format!("e:{}", blake3::Hash::from_bytes(*digest).to_hex()),
            // a subgraph name can hold `:`, so its length keeps `a` + `b:x` apart from `a:b` + `x`
            Tag::CacheTag { subgraph, tag } => format!("c:{}:{subgraph}:{tag}", subgraph.len()),
            Tag::Scope(digest) => format!("p:{}", blake3::Hash::from_bytes(*digest).to_hex()),
        }
    }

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
trait KeySource {
    fn field(&self, name: &str) -> Option<&Self>;
    fn items(&self) -> Option<impl Iterator<Item = &Self>>;
    fn is_object(&self) -> bool;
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
    fn write_whole(&self, out: &mut Vec<u8>) {
        // only leaves and fragment selections get here, so the copy stays small
        if let Ok(value) = sonic_rs::to_value(self) {
            write_canonical(&value, out);
        }
    }
}

/// The entity tags of an object of `type_name`: one per `@key` whose fields it all has. Each
/// value is cut down to the key's own fields, so `id items { id }` tags `{"id":..,"items":[{"id":..}]}`
/// whatever else the data selected under `items`. The key is written straight from `object`
/// in the canonical form, since key shapes are sorted by name.
fn entity_tags_of(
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
        if key_fields.is_empty() {
            continue;
        }
        buf.truncate(prefix);
        if write_key(object, key_fields, &mut buf).is_some() {
            out.push(Tag::Entity(*blake3::hash(&buf).as_bytes()));
        }
    }
}

/// `object` with only `fields`, recursively. `None` when a top-level field is missing.
fn write_key(object: &impl KeySource, fields: &[KeyField], out: &mut Vec<u8>) -> Option<()> {
    out.push(b'{');
    for (index, field) in fields.iter().enumerate() {
        let value = object.field(&field.name)?;
        if index > 0 {
            out.push(b',');
        }
        write_name(&field.name, out);
        write_projected(value, field.fields.as_deref(), out);
    }
    out.push(b'}');
    Some(())
}

/// A nested key value cut down to `fields`: objects keep only those, lists keep each item cut
/// down, anything else is written whole.
fn write_projected<S: KeySource>(value: &S, fields: Option<&[KeyField]>, out: &mut Vec<u8>) {
    let Some(fields) = fields else {
        return value.write_whole(out);
    };
    if let Some(items) = value.items() {
        out.push(b'[');
        for (index, item) in items.enumerate() {
            if index > 0 {
                out.push(b',');
            }
            write_projected(item, Some(fields), out);
        }
        out.push(b']');
    } else if value.is_object() {
        out.push(b'{');
        let mut first = true;
        for field in fields {
            if let Some(inner) = value.field(&field.name) {
                if !first {
                    out.push(b',');
                }
                first = false;
                write_name(&field.name, out);
                write_projected(inner, field.fields.as_deref(), out);
            }
        }
        out.push(b'}');
    } else {
        value.write_whole(out);
    }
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
    tags.sort_unstable();
    tags.dedup();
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

/// Entity tags of an entity entry, from its representation.
pub fn representation_entity_tags(
    typename: &str,
    representation: &Json,
    keys: Option<&KeyShapesByType>,
) -> Vec<Tag> {
    let mut tags = Vec::new();
    entity_tags_of(typename, representation, keys, &mut tags);
    tags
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

/// An argument value, with its variables filled in per request.
#[derive(Debug, Clone)]
enum Argument {
    Literal(Json),
    Variable(Box<str>),
    List(Box<[Argument]>),
    Object(Box<[(Box<str>, Argument)]>),
}

impl Argument {
    /// `None` for a number JSON can't hold, which leaves the argument out.
    fn compile<'a, T: query::Text<'a>>(value: &query::Value<'a, T>) -> Option<Self> {
        Some(match value {
            query::Value::Variable(name) => Argument::Variable(name.as_ref().into()),
            query::Value::Int(number) => Argument::Literal(Json::from(number.as_i64()?)),
            query::Value::Float(number) => Argument::Literal(sonic_rs::to_value(number).ok()?),
            query::Value::String(string) => Argument::Literal(Json::from(string.as_str())),
            query::Value::Boolean(boolean) => Argument::Literal(Json::from(*boolean)),
            query::Value::Null => Argument::Literal(Json::default()),
            query::Value::Enum(name) => Argument::Literal(Json::from(name.as_ref())),
            query::Value::List(items) => Argument::List(
                items
                    .iter()
                    .map(|item| {
                        Argument::compile(item).unwrap_or(Argument::Literal(Json::default()))
                    })
                    .collect(),
            ),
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

    /// `None` for a variable the request left out, which leaves the argument out. In a list
    /// it's `null`.
    fn resolve(
        &self,
        variables: Option<&crate::executor::execution::plan::VariablesMap>,
    ) -> Option<Json> {
        Some(match self {
            Argument::Literal(value) => value.clone(),
            Argument::Variable(name) => variables?.get(&**name)?.clone(),
            Argument::List(items) => {
                let mut array = Json::new_array();
                for item in items {
                    array
                        .as_array_mut()
                        .expect("an array")
                        .push(item.resolve(variables).unwrap_or_default());
                }
                array
            }
            Argument::Object(fields) => {
                let mut object = Json::new_object();
                for (name, value) in fields {
                    if let Some(value) = value.resolve(variables) {
                        object
                            .as_object_mut()
                            .expect("an object")
                            .insert(&**name, value);
                    }
                }
                object
            }
        })
    }
}

/// The root fields of `selection_set`, through fragments too: the planner keeps a conditional
/// `... on Query @include(if: $x)` at the root, and its fields carry `@cacheTag`s all the same.
fn collect_root_fields<'d>(
    selection_set: &SelectionSet<'d, &'d str>,
    document: &query::Document<'d, &'d str>,
    spread: &mut Vec<&'d str>,
    out: &mut Vec<RootField>,
) {
    for selection in &selection_set.items {
        match selection {
            Selection::Field(field) => out.push(RootField {
                name: field.name.into(),
                arguments: field
                    .arguments
                    .iter()
                    .filter_map(|(name, value)| Some(((*name).into(), Argument::compile(value)?)))
                    .collect(),
            }),
            Selection::InlineFragment(fragment) => {
                collect_root_fields(&fragment.selection_set, document, spread, out)
            }
            Selection::FragmentSpread(fragment) => {
                // a fragment spread twice adds nothing new, and a cycle would never end
                if spread.contains(&fragment.fragment_name) {
                    continue;
                }
                spread.push(fragment.fragment_name);
                let definition =
                    document
                        .definitions
                        .iter()
                        .find_map(|definition| match definition {
                            Definition::Fragment(f) if f.name == fragment.fragment_name => Some(f),
                            _ => None,
                        });
                if let Some(definition) = definition {
                    collect_root_fields(&definition.selection_set, document, spread, out);
                }
            }
        }
    }
}

impl RootTagPlan {
    /// `None` when the operation doesn't parse. Only a query gets selections. `keys` are the
    /// subgraph's entity keys: without them there's no entity to find, so no selections.
    pub fn compile(
        operation: &str,
        metadata: &SchemaMetadata,
        keys: Option<&KeyShapesByType>,
    ) -> Option<Self> {
        let document = query::parse_query::<&str>(operation).ok()?;
        let Some(selection_set) =
            document
                .definitions
                .iter()
                .find_map(|definition| match definition {
                    Definition::Operation(OperationDefinition::Query(query)) => {
                        Some(&query.selection_set)
                    }
                    Definition::Operation(OperationDefinition::SelectionSet(set)) => Some(set),
                    _ => None,
                })
        else {
            return Some(Self::default());
        };
        let mut root_fields = Vec::new();
        collect_root_fields(selection_set, &document, &mut Vec::new(), &mut root_fields);
        let root_fields = root_fields.into_boxed_slice();
        let Some(keys) = keys.filter(|keys| !keys.is_empty()) else {
            return Some(Self {
                root_fields,
                ..Self::default()
            });
        };
        let definitions: Vec<_> = document
            .definitions
            .iter()
            .filter_map(|definition| match definition {
                Definition::Fragment(fragment) => Some(fragment),
                _ => None,
            })
            .collect();
        let mut builder = Builder {
            metadata,
            keys,
            text: String::new(),
            names: AHashMap::default(),
            nodes: Vec::new(),
            fragment_states: vec![FragmentState::Todo; definitions.len()],
            definitions,
            fragments: Vec::new(),
        };
        let root_type = metadata.query_type_name.as_deref().unwrap_or("Query");
        let root = builder.selections(selection_set, Some(root_type));
        Some(Self {
            text: builder.text.into_boxed_str(),
            nodes: builder.nodes.into_boxed_slice(),
            root,
            fragments: builder.fragments.into_boxed_slice(),
            root_fields,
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
        root_type: &str,
        metadata: &SchemaMetadata,
        keys: Option<&KeyShapesByType>,
    ) -> Vec<Tag> {
        let mut tags = Vec::new();
        if self.nodes.is_empty() {
            return tags;
        }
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
                let concrete = Value::object_get(fields, "__typename")
                    .and_then(Value::as_str)
                    .or_else(|| metadata.is_object_type(type_name).then_some(type_name));
                if let Some(concrete) = concrete {
                    entity_tags_of(concrete, value, keys, tags);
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

    /// `@cacheTag` tags of every root field the operation selects, once per alias.
    pub fn cache_tags(
        &self,
        formats: &CacheTagFormats,
        subgraph: &str,
        variables: Option<&crate::executor::execution::plan::VariablesMap>,
    ) -> Result<Vec<String>, UnmatchedTags> {
        let mut tags = Vec::new();
        let Some(formats) = formats.subgraphs.get(subgraph) else {
            return Ok(tags);
        };
        for field in &self.root_fields {
            let Some(entry) = formats.root_fields.get(&*field.name) else {
                continue;
            };
            let (field_formats, defaults) = entry.as_ref().map_err(|broken| *broken)?;
            // the subgraph applies a default the operation leaves out, so the tag does too
            let mut args = defaults.clone();
            for (name, value) in &field.arguments {
                if let Some(value) = value.resolve(variables) {
                    args.as_object_mut()
                        .expect("an object")
                        .insert(&**name, value);
                }
            }
            for format in field_formats {
                tags.push(format.render(&args)?);
            }
        }
        Ok(tags)
    }
}

#[derive(Clone, Copy)]
enum FragmentState {
    Todo,
    /// Being compiled. A spread back into it is left out.
    Busy,
    /// Its index in `RootTagPlan::fragments`, `None` when nothing was left.
    Done(Option<u32>),
}

struct Builder<'d, 'm> {
    metadata: &'m SchemaMetadata,
    keys: &'m KeyShapesByType,
    text: String,
    names: AHashMap<&'d str, Span>,
    nodes: Vec<TagNode>,
    definitions: Vec<&'d query::FragmentDefinition<'d, &'d str>>,
    fragment_states: Vec<FragmentState>,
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
    fn selections(&mut self, set: &'d SelectionSet<'d, &'d str>, type_name: Option<&str>) -> Span {
        let metadata = self.metadata;
        let mut kept = Vec::new();
        for selection in &set.items {
            match selection {
                Selection::Field(field) => {
                    if field.selection_set.items.is_empty() {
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
                    let leads_to_entity = children.start != children.end
                        || child_type.is_none_or(|child_type| self.may_be_entity(child_type));
                    if leads_to_entity {
                        kept.push(TagNode::Field {
                            name: self.name(field.name),
                            key: self.name(field.alias.unwrap_or(field.name)),
                            children,
                        });
                    }
                }
                Selection::InlineFragment(fragment) => {
                    let condition = fragment
                        .type_condition
                        .as_ref()
                        .map(|condition| *condition.as_ref());
                    let children =
                        self.selections(&fragment.selection_set, condition.or(type_name));
                    if children.start != children.end {
                        kept.push(TagNode::Inline {
                            condition: condition.map(|condition| self.name(condition)),
                            children,
                        });
                    }
                }
                Selection::FragmentSpread(spread) => {
                    if let Some(index) = self.fragment(spread.fragment_name) {
                        kept.push(TagNode::Spread(index));
                    }
                }
            }
        }
        let start = self.nodes.len() as u32;
        self.nodes.extend(kept);
        Span {
            start,
            end: self.nodes.len() as u32,
        }
    }

    /// The fragment's index, compiled once. `None` when the document doesn't have it or
    /// nothing of it is left.
    fn fragment(&mut self, name: &str) -> Option<u32> {
        let position = self
            .definitions
            .iter()
            .position(|definition| definition.name == name)?;
        match self.fragment_states[position] {
            FragmentState::Done(index) => return index,
            FragmentState::Busy => return None,
            FragmentState::Todo => {}
        }
        self.fragment_states[position] = FragmentState::Busy;
        let definition = self.definitions[position];
        let condition = *definition.type_condition.as_ref();
        let children = self.selections(&definition.selection_set, Some(condition));
        let index = (children.start != children.end).then(|| {
            let condition = self.name(condition);
            self.fragments.push(TagFragment {
                condition,
                children,
            });
            self.fragments.len() as u32 - 1
        });
        self.fragment_states[position] = FragmentState::Done(index);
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
type RootFieldFormats = (Vec<TagFormat>, Json);

#[derive(Debug, Clone, PartialEq)]
pub struct TagFormat {
    parts: Vec<FormatPart>,
}

#[derive(Debug, Clone, PartialEq)]
enum FormatPart {
    Text(Box<str>),
    /// `{$args.input.id}` or `{$key.country.name}`, as a path.
    Value(Vec<Box<str>>),
}

impl TagFormat {
    /// `product-{$key.id}`. `prefix` is `$key` or `$args`. `None` when it doesn't parse.
    fn parse(format: &str, prefix: &str) -> Option<Self> {
        let mut parts = Vec::new();
        let mut rest = format;
        while let Some(start) = rest.find('{') {
            if start > 0 {
                parts.push(FormatPart::Text(rest[..start].into()));
            }
            let end = rest[start..].find('}')? + start;
            let mut path = rest[start + 1..end].trim().split('.');
            if path.next()? != prefix {
                return None;
            }
            let path: Vec<Box<str>> = path.map(Into::into).collect();
            if path.is_empty() || path.iter().any(|segment| segment.is_empty()) {
                return None;
            }
            parts.push(FormatPart::Value(path));
            rest = &rest[end + 1..];
        }
        if rest.contains('}') {
            return None;
        }
        if !rest.is_empty() {
            parts.push(FormatPart::Text(rest.into()));
        }
        Some(Self { parts })
    }

    /// The first segment of every value path.
    fn roots(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|part| match part {
            FormatPart::Value(path) => path.first().map(|s| &**s),
            FormatPart::Text(_) => None,
        })
    }

    /// Strings go in without quotes, numbers and booleans as written. A missing value, `null`,
    /// a list or an object can't be written.
    fn render(&self, values: &Json) -> Result<String, UnmatchedTags> {
        let mut tag = String::new();
        for part in &self.parts {
            match part {
                FormatPart::Text(text) => tag.push_str(text),
                FormatPart::Value(path) => {
                    let mut value = values;
                    for segment in path {
                        value = value.get(&**segment).ok_or(UnmatchedTags)?;
                    }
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
        }
        Ok(tag)
    }
}

impl CacheTagFormats {
    /// Reads every `@join__directive(name: "federation__cacheTag")`. A format that names an
    /// argument the field doesn't have, or a field missing from one of the type's `@key`s,
    /// logs a warning, and what it would tag isn't cached. `query_type` is the schema's query
    /// root type.
    pub fn from_supergraph(
        document: &SchemaDocument,
        entity_keys: &EntityKeys,
        query_type: &str,
    ) -> Self {
        let graphs: AHashMap<String, String> = join_graphs(document).into_iter().collect();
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
            for (subgraph, format) in cache_tag_directives(directives, &graphs) {
                warn_reserved(&subgraph, type_name, &format);
                let keys = entity_keys
                    .of_subgraph(&subgraph)
                    .and_then(|keys| keys.get(type_name.as_str()));
                let parsed = TagFormat::parse(&format, "$key").filter(|parsed| {
                    keys.is_some_and(|keys| {
                        !keys.is_empty()
                            && parsed
                                .roots()
                                .all(|root| keys.iter().all(|key| key.iter().any(|f| f == root)))
                    })
                });
                formats.insert_entity(subgraph, type_name, &format, parsed);
            }
            if type_name.as_str() != query_type {
                continue;
            }
            for field in fields.into_iter().flatten() {
                for (subgraph, format) in cache_tag_directives(&field.directives, &graphs) {
                    warn_reserved(&subgraph, &field.name, &format);
                    let parsed = TagFormat::parse(&format, "$args").filter(|parsed| {
                        parsed
                            .roots()
                            .all(|root| field.arguments.iter().any(|arg| arg.name == root))
                    });
                    let mut defaults = Json::new_object();
                    for argument in &field.arguments {
                        // a default has no variables, so it resolves without any
                        if let Some(value) = argument
                            .default_value
                            .as_ref()
                            .and_then(Argument::compile)
                            .and_then(|value| value.resolve(None))
                        {
                            defaults
                                .as_object_mut()
                                .expect("an object")
                                .insert(&argument.name, value);
                        }
                    }
                    let entry = formats
                        .subgraphs
                        .entry(subgraph.as_str().into())
                        .or_default()
                        .root_fields
                        .entry(field.name.as_str().into())
                        .or_insert_with(|| Ok((Vec::new(), defaults)));
                    // a broken format leaves the entry `Err`, so later ones add nothing
                    match (parsed, entry.as_mut()) {
                        (Some(parsed), Ok((formats, _))) => formats.push(parsed),
                        (Some(_), Err(_)) => {}
                        (None, _) => {
                            warn_broken(&subgraph, &field.name, &format);
                            *entry = Err(UnmatchedTags);
                        }
                    }
                }
            }
        }
        formats
    }

    /// An entity type's format, or a broken one when it didn't parse.
    fn insert_entity(
        &mut self,
        subgraph: String,
        type_name: &str,
        format: &str,
        parsed: Option<TagFormat>,
    ) {
        let entry = self
            .subgraphs
            .entry(subgraph.as_str().into())
            .or_default()
            .entities
            .entry(type_name.into())
            .or_insert_with(|| Ok(Vec::new()));
        match (parsed, entry.as_mut()) {
            (Some(parsed), Ok(formats)) => formats.push(parsed),
            (Some(_), Err(_)) => {}
            (None, _) => {
                warn_broken(&subgraph, type_name, format);
                *entry = Err(UnmatchedTags);
            }
        }
    }

    /// `@cacheTag` tags of an entity. `Err` when a value is missing or can't be written, or
    /// the type's format is broken.
    pub fn entity_tags(
        &self,
        subgraph: &str,
        typename: &str,
        representation: &Json,
    ) -> Result<Vec<String>, UnmatchedTags> {
        match self
            .subgraphs
            .get(subgraph)
            .and_then(|formats| formats.entities.get(typename))
        {
            Some(formats) => formats
                .as_ref()
                .map_err(|broken| *broken)?
                .iter()
                .map(|format| format.render(representation))
                .collect(),
            None => Ok(Vec::new()),
        }
    }

    /// Whether any entity type of `subgraph` has a `@cacheTag`.
    pub fn has_entity_formats(&self, subgraph: &str) -> bool {
        self.subgraphs
            .get(subgraph)
            .is_some_and(|formats| !formats.entities.is_empty())
    }
}

/// Responses a broken format would tag aren't cached, since their tags can't be built.
fn warn_broken(subgraph: &str, coordinate: &str, format: &str) {
    warn!(
        target: targets::CORE,
        subgraph,
        coordinate,
        format,
        "@cacheTag format is invalid, responses it would tag aren't cached"
    );
}

/// The CDN header's own labels start with these. A tag spelled like one shares its purge: purging
/// either removes what both cover. Only more gets purged, so the tag still works.
const RESERVED_LABEL_PREFIXES: [&str; 2] = ["subgraph-", "type-"];

fn warn_reserved(subgraph: &str, coordinate: &str, format: &str) {
    if RESERVED_LABEL_PREFIXES
        .iter()
        .any(|prefix| format.starts_with(prefix))
    {
        warn!(
            target: targets::CORE,
            subgraph,
            coordinate,
            format,
            "@cacheTag format starts like the CDN header's own labels, a CDN purge by either one removes both"
        );
    }
}

/// `(subgraph, format)` of every `@cacheTag` in `directives`.
fn cache_tag_directives(
    directives: &[schema::Directive],
    graphs: &AHashMap<String, String>,
) -> Vec<(String, String)> {
    join_directives(directives, graphs, &["federation__cacheTag", "cacheTag"])
        .into_iter()
        .filter_map(
            |(subgraph, args)| match args.iter().find(|(name, _)| name == "format") {
                Some((_, schema::Value::String(format))) => Some((subgraph, format.clone())),
                _ => None,
            },
        )
        .collect()
}

/// `(subgraph name, args)` of every `@join__directive` in `directives` with one of `names`,
/// once per subgraph in its `graphs`.
pub(super) fn join_directives<'d>(
    directives: &'d [schema::Directive],
    graphs: &AHashMap<String, String>,
    names: &[&str],
) -> Vec<(String, &'d [(String, schema::Value)])> {
    let mut found = Vec::new();
    for directive in directives.iter().filter(|d| d.name == "join__directive") {
        let named = matches!(
            argument(directive, "name"),
            Some(schema::Value::String(name)) if names.contains(&name.as_str())
        );
        if !named {
            continue;
        }
        let Some(schema::Value::Object(args)) = argument(directive, "args") else {
            continue;
        };
        let graph_ids: Vec<&str> = match argument(directive, "graphs") {
            Some(schema::Value::List(items)) => items
                .iter()
                .filter_map(|item| match item {
                    schema::Value::Enum(id) => Some(id.as_str()),
                    _ => None,
                })
                .collect(),
            Some(schema::Value::Enum(id)) => vec![id.as_str()],
            _ => Vec::new(),
        };
        for id in graph_ids {
            if let Some(subgraph) = graphs.get(id) {
                found.push((subgraph.clone(), args.as_slice()));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(s: &str) -> Json {
        sonic_rs::from_str(s).unwrap()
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
            .index_name()
        };
        assert_ne!(index("a", "b:x"), index("a:b", "x"));
    }

    #[test]
    fn formats_render_values() {
        let format = TagFormat::parse("product-{$key.id}-{$key.country.name}", "$key").unwrap();
        assert_eq!(
            format.render(&json(r#"{"id":42,"country":{"name":"PL"}}"#)),
            Ok("product-42-PL".to_string())
        );
        assert_eq!(
            format.render(&json(r#"{"id":null,"country":{"name":"PL"}}"#)),
            Err(UnmatchedTags)
        );
        assert_eq!(
            format.render(&json(r#"{"id":[1],"country":{"name":"PL"}}"#)),
            Err(UnmatchedTags)
        );
        assert_eq!(
            format.render(&json(r#"{"country":{"name":"PL"}}"#)),
            Err(UnmatchedTags)
        );
        assert_eq!(
            TagFormat::parse("products", "$args")
                .unwrap()
                .render(&json("{}")),
            Ok("products".to_string())
        );
        assert!(TagFormat::parse("p-{$args.id}", "$key").is_none());
        assert!(TagFormat::parse("p-{$key.id", "$key").is_none());
        assert!(TagFormat::parse("p-{$key.}", "$key").is_none());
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
                "users(purpose: link__Purpose = SECURITY, filter: link__Import = {purpose: EXECUTION}): [User] @join__field(graph: ACCOUNTS) @join__directive(graphs: [ACCOUNTS], name: \"federation__cacheTag\", args: {format: \"users-{$args.purpose}-{$args.filter.purpose}\"})",
            );
        Supergraph::from_sdl("test", &sdl, SupergraphOptions::with_response_cache()).unwrap()
    }

    #[test]
    fn cache_tag_formats_are_read_per_subgraph() {
        let supergraph = supergraph();
        let formats = &supergraph.metadata.cache_tag_formats;
        let product = json(r#"{"__typename":"Product","upc":"1"}"#);
        assert_eq!(
            formats.entity_tags("products", "Product", &product),
            Ok(vec!["product-1".to_string()])
        );
        // only the subgraph that declared it
        assert_eq!(
            formats.entity_tags("inventory", "Product", &product),
            Ok(vec![])
        );
        assert_eq!(
            formats.entity_tags("products", "Product", &json(r#"{"__typename":"Product"}"#)),
            Err(UnmatchedTags)
        );

        let variables = Default::default();
        let tags = |operation: &str, subgraph: &str| {
            RootTagPlan::compile(operation, &supergraph.metadata, None)
                .unwrap()
                .cache_tags(formats, subgraph, Some(&variables))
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
        // a format naming an argument the field doesn't have is broken
        assert_eq!(
            tags(r#"{ user(id: "1") { id } }"#, "accounts"),
            Err(UnmatchedTags)
        );
        // enum and object defaults too
        assert_eq!(
            tags("{ users { id } }", "accounts"),
            Ok(vec!["users-SECURITY-EXECUTION".to_string()])
        );
        assert_eq!(tags("{ me { id } }", "accounts"), Ok(vec![]));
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
        let plan = RootTagPlan::compile("{ topProducts { upc } }", metadata, None).unwrap();
        assert!(plan.nodes.is_empty());
        assert_eq!(plan.root_fields.len(), 1);
        // root fields under a fragment keep their `@cacheTag`s
        let plan = RootTagPlan::compile(
            "query($x: Boolean) { ... on Query @include(if: $x) { topProducts { upc } } ...Q ...Q } \
             fragment Q on Query { me { id } }",
            metadata,
            None,
        )
        .unwrap();
        let names: Vec<_> = plan.root_fields.iter().map(|f| &*f.name).collect();
        assert_eq!(names, ["topProducts", "me"]);
    }

    #[test]
    fn root_entries_are_tagged_with_their_entities() {
        let supergraph = supergraph();
        let metadata = &supergraph.metadata;
        let operation = RootTagPlan::compile(
            "{ topProducts { upc name reviews { id } } }",
            metadata,
            metadata.entity_keys.shapes_of_subgraph("products"),
        )
        .unwrap();
        let data: Value = sonic_rs::from_str(
            r#"{"topProducts":[{"upc":"1","name":"a"},{"upc":"2","name":"b"},null]}"#,
        )
        .unwrap();
        let tags = operation.entity_tags(
            &data,
            "Query",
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
    fn representations_are_tagged_with_their_keys() {
        let supergraph = supergraph();
        let keys = supergraph
            .metadata
            .entity_keys
            .shapes_of_subgraph("inventory");
        let tags = representation_entity_tags(
            "Product",
            &json(r#"{"__typename":"Product","upc":"1","price":10,"weight":2}"#),
            keys,
        );
        assert_eq!(tags, vec![Tag::entity("Product", &json(r#"{"upc":"1"}"#))]);
    }
}
