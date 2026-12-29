//! The JSON values mappings work with.
//!
//! What a mapping reads are documents parsed by `sonic_rs`, which live for `'v`: at least as long
//! as the mapping's output. The output only refers to them, so selecting a subtree copies nothing.
//! What a mapping builds is a [`Json`], which keeps the order its fields are written in. A
//! `sonic_rs` object that isn't parsed is a hash map, so it's never used for that.

use std::{
    borrow::Cow,
    hash::{Hash, Hasher},
};

use ahash::HashMap;
use sonic_rs::{
    JsonContainerTrait, JsonNumberTrait, JsonValueTrait, Number, Object, Value, ValueRef,
};

use super::Literal;

/// Documents that have to outlive the call that parsed them, because the output refers to them.
pub(crate) type Documents = boxcar::Vec<Value>;

pub(crate) fn keep(documents: &Documents, value: Value) -> &Value {
    &documents[documents.push(value)]
}

/// The output of a mapping, or an intermediate result.
#[derive(Clone, Debug)]
pub(crate) enum Json<'v> {
    Null,
    Bool(bool),
    Number(Number),
    String(Cow<'v, str>),
    /// Any part of a parsed document.
    Doc(&'v Value),
    Array(Vec<Json<'v>>),
    /// Built with [`ObjectBuilder`].
    Object(Vec<Field<'v>>),
}

pub(crate) type Field<'v> = (Cow<'v, str>, Json<'v>);

/// Borrows a value from a document or from a [`Json`] that may not live as long.
#[derive(Clone, Copy)]
pub(crate) enum At<'a, 'v> {
    Doc(&'v Value),
    /// Never a `Json::Doc`, see [`Json::at`].
    Built(&'a Json<'v>),
}

/// A borrowed or an owned value. As the key of a hash map, it's compared like in [`same`].
#[derive(Clone)]
pub(crate) enum Val<'a, 'v> {
    Doc(&'v Value),
    Built(&'a Json<'v>),
    /// Never a `Json::Doc`.
    Owned(Json<'v>),
}

/// What an [`At`] refers to, wherever it comes from.
pub(crate) enum View<'a, 'v> {
    Null,
    Bool(bool),
    Number(Number),
    String(&'a str),
    Array(Items<'a, 'v>),
    Object(Fields<'a, 'v>),
}

#[derive(Clone, Copy)]
pub(crate) enum Items<'a, 'v> {
    Doc(&'v [Value]),
    Built(&'a [Json<'v>]),
}

#[derive(Clone, Copy)]
pub(crate) enum Fields<'a, 'v> {
    Doc(&'v Object),
    Built(&'a [Field<'v>]),
}

impl<'v> Json<'v> {
    #[inline]
    pub(crate) fn at<'a>(&'a self) -> At<'a, 'v> {
        match self {
            Json::Doc(value) => At::Doc(value),
            value => At::Built(value),
        }
    }

    /// The items of an array, and none for another value.
    pub(crate) fn into_items(self) -> Vec<Json<'v>> {
        match self {
            Json::Array(items) => items,
            Json::Doc(value) => value
                .as_array()
                .map(|items| items.iter().map(Json::Doc).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// The fields of an object, and none for another value.
    pub(crate) fn into_fields(self) -> Vec<Field<'v>> {
        match self {
            Json::Object(fields) => fields,
            Json::Doc(value) => value
                .as_object()
                .map(|fields| {
                    let fields = fields.iter();
                    fields
                        .map(|(key, value)| (Cow::Borrowed(key), Json::Doc(value)))
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

impl<'v> From<&'v Literal> for Json<'v> {
    #[inline]
    fn from(value: &'v Literal) -> Self {
        match value {
            Literal::Null => Json::Null,
            Literal::Bool(value) => Json::Bool(*value),
            Literal::Unsigned(value) => Json::Number((*value).into()),
            Literal::Negative(value) => Json::Number((*value).into()),
            Literal::Float(value) => Number::from_f64(*value).map_or(Json::Null, Json::Number),
            Literal::String(text) => Json::String(Cow::Borrowed(text)),
        }
    }
}

impl<'a, 'v> From<At<'a, 'v>> for Val<'a, 'v> {
    #[inline]
    fn from(value: At<'a, 'v>) -> Self {
        match value {
            At::Doc(value) => Val::Doc(value),
            At::Built(value) => Val::Built(value),
        }
    }
}

impl<'v> From<Json<'v>> for Val<'_, 'v> {
    #[inline]
    fn from(value: Json<'v>) -> Self {
        match value {
            Json::Doc(value) => Val::Doc(value),
            value => Val::Owned(value),
        }
    }
}

impl<'v> Val<'_, 'v> {
    #[inline]
    pub(crate) fn at(&self) -> At<'_, 'v> {
        match self {
            Val::Doc(value) => At::Doc(value),
            Val::Built(value) => At::Built(value),
            Val::Owned(value) => At::Built(value),
        }
    }
}

impl<'a, 'v> At<'a, 'v> {
    #[inline]
    pub(crate) fn view(self) -> View<'a, 'v> {
        match self {
            At::Doc(value) => match value.as_ref() {
                ValueRef::Null => View::Null,
                ValueRef::Bool(value) => View::Bool(value),
                ValueRef::Number(number) => View::Number(number),
                ValueRef::String(text) => View::String(text),
                ValueRef::Array(items) => View::Array(Items::Doc(items.as_slice())),
                ValueRef::Object(fields) => View::Object(Fields::Doc(fields)),
            },
            At::Built(value) => match value {
                Json::Null => View::Null,
                Json::Bool(value) => View::Bool(*value),
                Json::Number(number) => View::Number(number.clone()),
                Json::String(text) => View::String(text),
                Json::Doc(value) => At::Doc(value).view(),
                Json::Array(items) => View::Array(Items::Built(items)),
                Json::Object(fields) => View::Object(Fields::Built(fields)),
            },
        }
    }

    /// The same value on its own. Doesn't copy the content of documents.
    pub(crate) fn to_json(self) -> Json<'v> {
        match self {
            At::Doc(value) => Json::Doc(value),
            At::Built(value) => value.clone(),
        }
    }

    #[inline]
    pub(crate) fn is_null(self) -> bool {
        match self {
            At::Doc(value) => value.is_null(),
            At::Built(value) => matches!(value, Json::Null),
        }
    }

    #[inline]
    pub(crate) fn as_bool(self) -> Option<bool> {
        match self {
            At::Doc(value) => value.as_bool(),
            At::Built(Json::Bool(value)) => Some(*value),
            At::Built(_) => None,
        }
    }

    #[inline]
    pub(crate) fn as_str(self) -> Option<&'a str> {
        match self {
            At::Doc(value) => value.as_str(),
            At::Built(Json::String(text)) => Some(text),
            At::Built(_) => None,
        }
    }

    #[inline]
    pub(crate) fn as_number(self) -> Option<Number> {
        match self {
            At::Doc(value) => value.as_number(),
            At::Built(Json::Number(number)) => Some(number.clone()),
            At::Built(_) => None,
        }
    }

    pub(crate) fn as_i64(self) -> Option<i64> {
        self.as_number()?.as_i64()
    }

    pub(crate) fn as_u64(self) -> Option<u64> {
        self.as_number()?.as_u64()
    }

    pub(crate) fn as_items(self) -> Option<Items<'a, 'v>> {
        match self.view() {
            View::Array(items) => Some(items),
            _ => None,
        }
    }

    pub(crate) fn as_fields(self) -> Option<Fields<'a, 'v>> {
        match self.view() {
            View::Object(fields) => Some(fields),
            _ => None,
        }
    }

    /// Part of a string, without copying the text of a document.
    pub(crate) fn substring(self, part: impl Fn(&str) -> &str) -> Option<Cow<'v, str>> {
        match self {
            At::Doc(value) => value.as_str().map(|text| Cow::Borrowed(part(text))),
            At::Built(Json::String(Cow::Borrowed(text))) => Some(Cow::Borrowed(part(text))),
            At::Built(Json::String(text)) => Some(Cow::Owned(part(text).to_owned())),
            At::Built(_) => None,
        }
    }
}

impl<'a, 'v> Items<'a, 'v> {
    pub(crate) fn len(self) -> usize {
        match self {
            Items::Doc(items) => items.len(),
            Items::Built(items) => items.len(),
        }
    }

    #[inline]
    pub(crate) fn get(self, index: usize) -> Option<At<'a, 'v>> {
        match self {
            Items::Doc(items) => items.get(index).map(At::Doc),
            Items::Built(items) => items.get(index).map(Json::at),
        }
    }

    #[inline]
    pub(crate) fn iter(self) -> impl ExactSizeIterator<Item = At<'a, 'v>> {
        (0..self.len()).map(move |index| match self {
            Items::Doc(items) => At::Doc(&items[index]),
            Items::Built(items) => items[index].at(),
        })
    }
}

impl<'a, 'v> Fields<'a, 'v> {
    pub(crate) fn len(self) -> usize {
        match self {
            Fields::Doc(fields) => fields.len(),
            Fields::Built(fields) => fields.len(),
        }
    }

    #[inline]
    pub(crate) fn get(self, key: &str) -> Option<At<'a, 'v>> {
        match self {
            Fields::Doc(fields) => fields.get(&key).map(At::Doc),
            Fields::Built(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.at()),
        }
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = (&'a str, At<'a, 'v>)> {
        let (doc, built) = match self {
            Fields::Doc(fields) => (Some(fields.iter()), None),
            Fields::Built(fields) => (None, Some(fields.iter())),
        };
        let doc = doc.into_iter().flatten();
        let built = built.into_iter().flatten();
        doc.map(|(key, value)| (key, At::Doc(value)))
            .chain(built.map(|(key, value)| (key.as_ref(), value.at())))
    }

    /// Like [`Self::iter`], with keys that can become part of the output.
    pub(crate) fn iter_owned(self) -> impl Iterator<Item = (Cow<'v, str>, At<'a, 'v>)> {
        let (doc, built) = match self {
            Fields::Doc(fields) => (Some(fields.iter()), None),
            Fields::Built(fields) => (None, Some(fields.iter())),
        };
        let doc = doc.into_iter().flatten();
        let built = built.into_iter().flatten();
        doc.map(|(key, value)| (Cow::Borrowed(key), At::Doc(value)))
            .chain(built.map(|(key, value)| (key.clone(), value.at())))
    }
}

impl serde::Serialize for At<'_, '_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            At::Doc(value) => value.serialize(serializer),
            At::Built(value) => value.serialize(serializer),
        }
    }
}

impl serde::Serialize for Json<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Json::Null => serializer.serialize_unit(),
            Json::Bool(value) => serializer.serialize_bool(*value),
            Json::Number(number) => number.serialize(serializer),
            Json::String(text) => serializer.serialize_str(text),
            Json::Doc(value) => value.serialize(serializer),
            Json::Array(items) => serializer.collect_seq(items),
            Json::Object(fields) => serializer.collect_map(fields.iter().map(|(k, v)| (k, v))),
        }
    }
}

/// `left == right` as `serde_json` compares values: the order of fields doesn't matter, and `1`
/// differs from `1.0`. Calls `spend` for the parts that are compared, and stops when it's `None`.
pub(super) fn same(
    left: At<'_, '_>,
    right: At<'_, '_>,
    spend: &mut impl FnMut(usize) -> Option<()>,
) -> Option<bool> {
    spend(1)?;
    Some(match (left.view(), right.view()) {
        (View::Null, View::Null) => true,
        (View::Bool(left), View::Bool(right)) => left == right,
        (View::Number(left), View::Number(right)) => left == right,
        (View::String(left), View::String(right)) => {
            if left.len() != right.len() {
                return Some(false);
            }
            spend(left.len() / 16)?;
            left == right
        }
        (View::Array(left), View::Array(right)) => {
            if left.len() != right.len() {
                return Some(false);
            }
            for (left, right) in left.iter().zip(right.iter()) {
                if !same(left, right, spend)? {
                    return Some(false);
                }
            }
            true
        }
        (View::Object(left), View::Object(right)) => {
            if left.len() != right.len() {
                return Some(false);
            }
            // lookups scan the object, so both have to have the same order to be fast
            let mut fields = right.iter();
            for (key, left) in left.iter() {
                let right = match fields.next() {
                    Some((name, value)) if name == key => value,
                    _ => {
                        spend(right.len())?;
                        match right.get(key) {
                            Some(value) => value,
                            None => return Some(false),
                        }
                    }
                };
                spend(key.len())?;
                if !same(left, right, spend)? {
                    return Some(false);
                }
            }
            true
        }
        _ => false,
    })
}

impl PartialEq for Val<'_, '_> {
    fn eq(&self, other: &Self) -> bool {
        same(self.at(), other.at(), &mut |_| Some(())) == Some(true)
    }
}

impl Eq for Val<'_, '_> {}

impl Hash for Val<'_, '_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        fn hash<H: Hasher>(value: At<'_, '_>, state: &mut H) {
            match value.view() {
                View::Null => 0u8.hash(state),
                View::Bool(value) => (1u8, value).hash(state),
                View::Number(number) => (2u8, number).hash(state),
                View::String(text) => (3u8, text).hash(state),
                View::Array(items) => {
                    (4u8, items.len()).hash(state);
                    items.iter().for_each(|item| hash(item, state));
                }
                View::Object(fields) => {
                    (5u8, fields.len()).hash(state);
                    let mut fields: Vec<_> = fields.iter().collect();
                    fields.sort_unstable_by_key(|(key, _)| *key);
                    for (key, value) in fields {
                        key.hash(state);
                        hash(value, state);
                    }
                }
            }
        }
        hash(self.at(), state);
    }
}

/// Builds an object in insertion order. Scans the keys of small objects, and hashes them once
/// there are more than `SCANNED_FIELDS`, since keys can come from the data.
pub(crate) struct ObjectBuilder<'v> {
    pub(crate) fields: Vec<Field<'v>>,
    index: Option<HashMap<Cow<'v, str>, usize>>,
}

const SCANNED_FIELDS: usize = 32;

impl<'v> From<Vec<Field<'v>>> for ObjectBuilder<'v> {
    fn from(fields: Vec<Field<'v>>) -> Self {
        Self {
            fields,
            index: None,
        }
    }
}

impl<'v> ObjectBuilder<'v> {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Vec::with_capacity(capacity).into()
    }

    /// Returns the value of `key`, or gives `value` back if there is one. Otherwise adds it.
    pub(crate) fn entry(
        &mut self,
        key: Cow<'v, str>,
        value: Json<'v>,
    ) -> Option<(&mut Json<'v>, Json<'v>)> {
        let fields = &mut self.fields;
        let position = if fields.len() <= SCANNED_FIELDS {
            fields.iter().position(|(name, _)| *name == key)
        } else {
            let index = self.index.get_or_insert_with(|| {
                let names = fields.iter().map(|(name, _)| name.clone());
                names.zip(0..).collect()
            });
            let position = index.get(&key).copied();
            if position.is_none() {
                index.insert(key.clone(), fields.len());
            }
            position
        };
        match position {
            Some(position) => Some((&mut fields[position].1, value)),
            None => {
                fields.push((key, value));
                None
            }
        }
    }

    /// Sets the value of `key`, which keeps its place if it's already there. Returns whether it
    /// was.
    pub(crate) fn insert(&mut self, key: Cow<'v, str>, value: Json<'v>) -> bool {
        self.entry(key, value)
            .map(|(existing, value)| *existing = value)
            .is_some()
    }

    pub(crate) fn finish(self) -> Json<'v> {
        Json::Object(self.fields)
    }
}

/// Encodes and parses a value, so that the result is a document that keeps the order of fields.
pub(crate) fn to_document(value: &impl serde::Serialize) -> Value {
    let json = sonic_rs::to_vec(value).expect("JSON value serializes");
    sonic_rs::from_slice(&json).expect("serialized JSON parses")
}
