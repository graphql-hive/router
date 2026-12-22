//! The variables of one request, coerced.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;

use serde::ser::{Serialize, SerializeMap, Serializer};
use sonic_rs::{JsonValueTrait, Value};

use super::{
    InvalidValueReason, ValidationOptions, ValuePath, ValueSource, VariableCoercionError,
    VariableDefinition,
};
use crate::executor::introspection::schema::SchemaMetadata;

/// The variables an operation defines, in order. A variable's index is its slot in
/// `CoercedVariables`.
#[derive(Debug, Default)]
pub struct VariableDefinitions {
    list: Box<[VariableDefinition]>,
    /// The slots sorted by name, to find one of many. Empty when there are only a few.
    by_name: Box<[u32]>,
}

/// Up to this many definitions, looking at each one is the fastest way to find a name
const FEW: usize = 16;

impl VariableDefinitions {
    /// The slot of the variable `name`, without its `$`. The first one when it's defined twice.
    pub(crate) fn slot(&self, name: &str) -> Option<usize> {
        if self.list.len() <= FEW {
            return self.list.iter().position(|d| d.name == name);
        }
        let name_of = |slot: u32| self.list[slot as usize].name.as_str();
        let at = self.by_name.partition_point(|&slot| name_of(slot) < name);
        let slot = *self.by_name.get(at)?;
        (name_of(slot) == name).then_some(slot as usize)
    }
}

impl From<Vec<VariableDefinition>> for VariableDefinitions {
    fn from(list: Vec<VariableDefinition>) -> Self {
        let mut by_name = Vec::new();
        if list.len() > FEW {
            by_name.extend(0..list.len() as u32);
            // stable, so the first of two with one name stays first
            by_name.sort_by(|&a, &b| list[a as usize].name.cmp(&list[b as usize].name));
        }
        Self {
            list: list.into(),
            by_name: by_name.into(),
        }
    }
}

impl Deref for VariableDefinitions {
    type Target = [VariableDefinition];

    fn deref(&self) -> &[VariableDefinition] {
        &self.list
    }
}

/// A request's variables after coercion: what the client sent, the defaults of what it left out,
/// and the hard-coded arguments the router reads as variables (`_v0`, `_v1`, ...). A variable
/// without a value isn't in it, which is not the same as one with a `null` value.
///
/// There's no `Debug`: the values are user data, so they shouldn't end up in logs by accident.
/// Serialize it to get them all, for a cache key for example.
#[derive(Clone, Default)]
pub struct CoercedVariables {
    /// `None` for an operation without variables, the most common one: nothing to share or free
    definitions: Option<Arc<VariableDefinitions>>,
    /// One per definition, in the same order
    slots: Vec<Slot>,
    /// The values as JSON, when many runs send them, see `with_json`
    json: Option<Arc<WrittenValues>>,
}

pub(crate) static NO_VARIABLES: CoercedVariables = CoercedVariables {
    definitions: None,
    slots: Vec::new(),
    json: None,
};

struct WrittenValues {
    json: Vec<u8>,
    /// Where each slot's value ends in `json`, and the next one's starts
    ends: Vec<usize>,
}

/// Where a variable's value is
#[derive(Clone)]
enum Slot {
    /// The request left it out and it has no default
    Missing,
    /// In its definition: the default, or the hard-coded argument
    Defined,
    Sent(Value),
}

impl CoercedVariables {
    /// Takes the values the operation defines out of `sent`, checked against their types, and
    /// adds the operation's own for the ones the request doesn't have
    pub fn coerce(
        definitions: &Arc<VariableDefinitions>,
        sent: &mut HashMap<String, Value>,
        metadata: &SchemaMetadata,
        options: ValidationOptions,
    ) -> Result<Self, VariableCoercionError> {
        if definitions.is_empty() {
            return Ok(Self::default());
        }
        let mut slots = Vec::with_capacity(definitions.len());
        for definition in definitions.iter() {
            slots.push(definition.coerce(sent, metadata, options)?);
        }
        Ok(Self {
            definitions: Some(definitions.clone()),
            slots,
            json: None,
        })
    }

    /// The same variables with their values written as JSON once, for a subscription: every event
    /// is a run of its own, and copies them into its requests
    #[doc(hidden)]
    pub fn with_json(&self) -> Self {
        let mut json = Vec::new();
        let ends = (0..self.slots.len())
            .map(|slot| {
                if let Some(value) = self.at(slot) {
                    sonic_rs::to_writer(&mut json, value).expect("a JSON value serializes");
                }
                json.len()
            })
            .collect();
        Self {
            json: Some(Arc::new(WrittenValues { json, ends })),
            ..self.clone()
        }
    }

    /// The value in `slot` as JSON, when `with_json` wrote them. Empty for a missing one.
    #[inline]
    pub(crate) fn json_at(&self, slot: usize) -> Option<&[u8]> {
        let written = self.json.as_deref()?;
        let start = slot.checked_sub(1).map_or(0, |before| written.ends[before]);
        Some(&written.json[start..written.ends[slot]])
    }

    /// The variables of the JSON object `json`, for tests and benches: nothing is checked
    #[doc(hidden)]
    pub fn unchecked(json: &str) -> Self {
        let sent: std::collections::BTreeMap<String, Value> =
            sonic_rs::from_str(json).expect("variables are a JSON object");
        let (definitions, slots): (Vec<_>, Vec<_>) = sent
            .into_iter()
            .map(|(name, value)| (VariableDefinition::unchecked(name), Slot::Sent(value)))
            .unzip();
        Self {
            definitions: Some(Arc::new(definitions.into())),
            slots,
            json: None,
        }
    }

    /// The variables `names`, in this order, with the values the JSON object `json` has for them.
    /// For tests and benches: nothing is checked.
    #[doc(hidden)]
    pub fn unchecked_for<'n>(names: impl Iterator<Item = &'n str>, json: &[u8]) -> Self {
        let mut sent: HashMap<String, Value> = match json {
            b"" => HashMap::new(),
            json => sonic_rs::from_slice(json).expect("variables are a JSON object"),
        };
        let (definitions, slots): (Vec<_>, Vec<_>) = names
            .map(|name| {
                let slot = sent.remove(name).map_or(Slot::Missing, Slot::Sent);
                (VariableDefinition::unchecked(name.to_string()), slot)
            })
            .unzip();
        Self {
            definitions: Some(Arc::new(definitions.into())),
            slots,
            json: None,
        }
    }

    /// Whether `names` starts with the names of these variables, in order
    pub(crate) fn are_first_in<'n>(&self, mut names: impl Iterator<Item = &'n str>) -> bool {
        let mut definitions = self.definitions().iter();
        definitions.all(|definition| names.next() == Some(definition.name.as_str()))
    }

    fn definitions(&self) -> &[VariableDefinition] {
        self.definitions.as_deref().map_or(&[], |list| list)
    }

    /// The value in `slot`, the variable's index in the operation's definitions
    #[inline]
    pub(crate) fn at(&self, slot: usize) -> Option<&Value> {
        match self.slots.get(slot)? {
            Slot::Sent(value) => Some(value),
            Slot::Missing => None,
            Slot::Defined => match &self.definitions()[slot].source {
                ValueSource::RequestOr(value) | ValueSource::Fixed(value) => Some(value),
                _ => None,
            },
        }
    }

    /// The value of the variable `name`, without its `$`. `None` when it has none.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.at(self.definitions.as_ref()?.slot(name)?)
    }

    /// The variables with a value and their values, in the order the operation defines them
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.definitions()
            .iter()
            .enumerate()
            .filter_map(|(slot, definition)| Some((definition.name.as_str(), self.at(slot)?)))
    }

    /// How many variables have a value
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }

    /// Whether the variable `name` is `true`
    pub(crate) fn is_true(&self, name: &str) -> bool {
        self.get(name).and_then(|value| value.as_bool()) == Some(true)
    }
}

impl VariableDefinition {
    /// The variable's slot for a request that has `sent`
    fn coerce(
        &self,
        sent: &mut HashMap<String, Value>,
        metadata: &SchemaMetadata,
        options: ValidationOptions,
    ) -> Result<Slot, VariableCoercionError> {
        // the request doesn't set these: a variable it sends under the same name is undeclared
        match &self.source {
            ValueSource::Fixed(_) => return Ok(Slot::Defined),
            ValueSource::InvalidFixed(err) => return Err((**err).clone()),
            _ => {}
        }
        let invalid = |(path, reason)| VariableCoercionError::InvalidValue {
            name: self.name.clone(),
            path,
            reason,
        };
        // hashing the name of every variable left out isn't free
        let value = if sent.is_empty() {
            None
        } else {
            sent.remove(self.name.as_str())
        };
        if let Some(value) = value {
            self.check(&value, metadata, options).map_err(invalid)?;
            return Ok(Slot::Sent(value));
        }
        match &self.source {
            ValueSource::RequestOr(_) => Ok(Slot::Defined),
            ValueSource::RequestOrInvalid(err) => Err((**err).clone()),
            _ if self.ty.is_non_null() => {
                let type_name = self.ty.to_string();
                let reason = InvalidValueReason::MissingNonNullValue { type_name };
                Err(invalid((ValuePath::default(), Box::new(reason))))
            }
            _ => Ok(Slot::Missing),
        }
    }
}

/// A JSON object of the variables with a value, in the order the operation defines them
impl Serialize for CoercedVariables {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (name, value) in self.iter() {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definitions(count: usize) -> VariableDefinitions {
        // not in order of name
        let names = (0..count).map(|i| format!("v{}", (i * 7) % count));
        let list: Vec<_> = names.map(VariableDefinition::unchecked).collect();
        list.into()
    }

    #[test]
    fn finds_every_name_with_few_and_with_many_definitions() {
        for count in [0, 1, FEW, FEW + 1, 100] {
            let definitions = definitions(count);
            for (slot, definition) in definitions.iter().enumerate() {
                assert_eq!(definitions.slot(&definition.name), Some(slot));
            }
            for name in ["", "a", "v", "v1x", "z"] {
                assert_eq!(definitions.slot(name), None, "{name} of {count}");
            }
        }
    }

    /// Validation rejects a variable defined twice; past it, the first one counts.
    #[test]
    fn a_name_defined_twice_is_the_first() {
        for others in [0, FEW] {
            let mut list = vec![
                VariableDefinition::unchecked("twice".to_string()),
                VariableDefinition::unchecked("twice".to_string()),
            ];
            list.extend((0..others).map(|i| VariableDefinition::unchecked(format!("o{i}"))));
            assert_eq!(VariableDefinitions::from(list).slot("twice"), Some(0));
        }
    }

    #[test]
    fn written_values_are_found_by_slot() {
        let names = ["a", "missing", "b", "none"].into_iter();
        let variables = CoercedVariables::unchecked_for(names, br#"{"b":{"x":[1]},"a":null}"#);
        assert_eq!(variables.json_at(0), None);
        let written = variables.with_json();
        let json = |slot| std::str::from_utf8(written.json_at(slot).unwrap()).unwrap();
        assert_eq!([0, 1, 2, 3].map(json), ["null", "", r#"{"x":[1]}"#, ""]);
        assert!(written.at(1).is_none());
        assert_eq!(written.at(2), variables.at(2));
    }

    #[test]
    fn serializes_in_definition_order_without_missing_ones() {
        let list: Vec<_> = ["z", "missing", "a"]
            .map(|name| VariableDefinition::unchecked(name.to_string()))
            .into();
        let coerced = CoercedVariables::coerce(
            &Arc::new(list.into()),
            &mut sonic_rs::from_str(r#"{"a":null,"undeclared":1,"z":[1]}"#).unwrap(),
            &SchemaMetadata::default(),
            ValidationOptions::default(),
        );
        let Ok(coerced) = coerced else {
            panic!("the values fit");
        };
        assert_eq!(
            sonic_rs::to_string(&coerced).unwrap(),
            r#"{"z":[1],"a":null}"#
        );
        assert_eq!(coerced.len(), 2);
        assert!(coerced.get("missing").is_none());
        assert!(coerced.get("undeclared").is_none());
    }
}
