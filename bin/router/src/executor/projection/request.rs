use crate::query_planner::ast::requires::{RequiresSelection, RequiresSelectionSetRef};
use crate::query_planner::state::entity_keys::KeysByType;
use bytes::BufMut;
use smallvec::SmallVec;

use crate::executor::{
    introspection::schema::PossibleTypes,
    projection::response::serialize_value_to_buffer,
    response::value::Value,
    utils::consts::{
        CLOSE_BRACE, CLOSE_BRACKET, COLON, COMMA, OPEN_BRACE, OPEN_BRACKET, QUOTE,
        TYPENAME_FIELD_NAME,
    },
};

fn write_response_key(first: bool, response_key: Option<&str>, buffer: &mut Vec<u8>) {
    if !first {
        buffer.put(COMMA);
    }
    if let Some(response_key) = response_key {
        buffer.put(QUOTE);
        buffer.put(response_key.as_bytes());
        buffer.put(QUOTE);
        buffer.put(COLON);
    }
}

/// A representation is either written straight into a GraphQL request or built as a
/// connector input. Keep the same selection, key validation and rollback rules for both.
pub(crate) trait Projection {
    type Parent;
    fn start(&mut self, first: bool, key: Option<&str>, array: bool) -> Self::Parent;
    fn finish(&mut self, parent: Self::Parent, key: Option<&str>, array: bool);
    fn rewind(&mut self, parent: Self::Parent);
    fn value(&mut self, first: bool, key: Option<&str>, value: &Value);
}

impl Projection for Vec<u8> {
    type Parent = usize;

    fn start(&mut self, first: bool, key: Option<&str>, array: bool) -> usize {
        let offset = self.len();
        write_response_key(first, key, self);
        self.put(if array { OPEN_BRACKET } else { OPEN_BRACE });
        offset
    }

    fn finish(&mut self, _: usize, _: Option<&str>, array: bool) {
        self.put(if array { CLOSE_BRACKET } else { CLOSE_BRACE });
    }

    fn rewind(&mut self, offset: usize) {
        self.truncate(offset);
    }

    fn value(&mut self, first: bool, key: Option<&str>, value: &Value) {
        write_response_key(first, key, self);
        serialize_value_to_buffer(value, self);
    }
}

impl Projection for Option<serde_json::Value> {
    type Parent = Self;

    fn start(&mut self, _: bool, _: Option<&str>, array: bool) -> Self {
        self.replace(if array {
            serde_json::Value::Array(Vec::new())
        } else {
            serde_json::Value::Object(Default::default())
        })
    }

    fn finish(&mut self, parent: Self, key: Option<&str>, _: bool) {
        let value = std::mem::replace(self, parent);
        insert(self, key, value);
    }

    fn rewind(&mut self, parent: Self) {
        *self = parent;
    }

    fn value(&mut self, _: bool, key: Option<&str>, value: &Value) {
        insert(self, key, connector_value(value));
    }
}

fn insert(
    target: &mut Option<serde_json::Value>,
    key: Option<&str>,
    value: Option<serde_json::Value>,
) {
    let Some(value) = value else {
        *target = None;
        return;
    };
    let Some(target) = target else { return };
    match (target, key) {
        (serde_json::Value::Array(items), None) => items.push(value),
        (serde_json::Value::Object(fields), Some(key)) => {
            fields.insert(key.into(), value);
        }
        _ => unreachable!("representations contain array items or object fields"),
    }
}

pub(crate) fn connector_value(value: &Value) -> Option<serde_json::Value> {
    Some(match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => (*b).into(),
        Value::F64(n) => (*n).into(),
        Value::I64(n) => (*n).into(),
        Value::U64(n) => (*n).into(),
        Value::String(s) => s.as_ref().into(),
        Value::RawJson(raw) => serde_json::from_str(raw).ok()?,
        Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(connector_value).collect::<Option<_>>()?)
        }
        Value::Object(fields) => serde_json::Value::Object(
            fields
                .iter()
                .map(|(k, v)| Some((k.to_string(), connector_value(v)?)))
                .collect::<Option<_>>()?,
        ),
    })
}

/// Writes the representation of `entity`. Returns `false`, and writes nothing, when the entity
/// can't be sent: it has no complete @key, or it's of none of the selection's types.
/// `nested` is whether `entity` is inside the representation, in one of its fields.
/// `subgraph_keys` are the keys of each entity type in the subgraph the representation goes to.
/// An entity with a complete key is sent, and a field it misses, like a `@requires` field whose
/// subgraph returned `null` for the entity, is sent as `null`. Without them, any missing field
/// leaves the entity out.
#[allow(clippy::too_many_arguments)]
pub fn project_requires(
    possible_types: &PossibleTypes,
    requires_selections: RequiresSelectionSetRef<'_>,
    entity: &Value,
    buffer: &mut Vec<u8>,
    first: bool,
    response_key: Option<&str>,
    nested: bool,
    subgraph_keys: Option<&KeysByType>,
) -> bool {
    project(
        possible_types,
        requires_selections,
        entity,
        buffer,
        first,
        response_key,
        nested,
        subgraph_keys,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn project(
    possible_types: &PossibleTypes,
    requires_selections: RequiresSelectionSetRef<'_>,
    entity: &Value,
    buffer: &mut impl Projection,
    first: bool,
    response_key: Option<&str>,
    nested: bool,
    subgraph_keys: Option<&KeysByType>,
) -> bool {
    match entity {
        Value::Null => {
            return false;
        }
        Value::Array(entity_array) => {
            let parent = buffer.start(first, response_key, true);

            let mut first = true;
            for entity_item in entity_array {
                let projected = project(
                    possible_types,
                    requires_selections,
                    entity_item,
                    buffer,
                    first,
                    None,
                    nested,
                    subgraph_keys,
                );
                if projected {
                    // Only update `first` if we actually write something
                    first = false;
                } else if nested {
                    // An item of a list inside the representation keeps its place, the subgraph
                    // may read the list's length or positions. One with nothing to send, like a
                    // `null`, is sent as `null`. A list of entities still leaves out the ones
                    // that can't be sent.
                    buffer.value(first, None, &Value::Null);
                    first = false;
                }
            }
            buffer.finish(parent, response_key, true);
        }
        Value::Object(entity_obj) => {
            if requires_selections.is_empty() {
                // It is probably a scalar with an object value, so we write it directly
                buffer.value(first, response_key, entity);
                return true;
            }
            if entity_obj.is_empty() {
                return false;
            }

            let parent_first = first;
            let mut first = true;
            let type_keys = subgraph_keys.and_then(|subgraph_keys| {
                Value::object_get(entity_obj, TYPENAME_FIELD_NAME)
                    .and_then(Value::as_str)
                    .and_then(|type_name| subgraph_keys.get(type_name))
            });
            let mut parent = None;
            let applied = project_requires_map_mut(
                possible_types,
                requires_selections,
                entity_obj,
                buffer,
                &mut parent,
                &mut first,
                response_key,
                parent_first,
                type_keys.is_some(),
            );
            // The subgraph finds an entity by any one of its keys. Without a complete one, it's
            // left out, whatever was written for it.
            // A key field counts when the representation got it from the entity. Not when the
            // entity has something under the field's name: a key field can sit under
            // `_internal_qp_alias_0`, with the client's own `id: x` under `id`.
            if let Some(type_keys) = type_keys {
                let has_complete_key = type_keys.iter().any(|key_fields| {
                    key_fields
                        .iter()
                        .all(|field| applied.found_response_keys.contains(&field.as_str()))
                });
                if !has_complete_key {
                    if let Some(parent) = parent {
                        buffer.rewind(parent);
                    }
                    return false;
                }
            }
            if nested && applied.missing_field {
                if let Some(parent) = parent {
                    buffer.rewind(parent);
                }
                buffer.value(parent_first, response_key, &Value::Null);
                return true;
            }
            // `__typename` is written along with the object's first field. When nothing else
            // applies, it's written alone: for an object inside the representation, like a Bird in
            // `pet { ... on Dog { tricks } ... on Cat { whiskers } }`, and for an entity whose
            // selection asks for `__typename`.
            // An object that misses a selected field, like an entity without its key when its
            // keys aren't known, is left out, and so is an entity of none of the selection's types.
            let typename_finds_it =
                type_keys.is_none_or(|type_keys| type_keys.iter().any(|key| key.is_empty()));
            if first
                && !applied.missing_field
                && (nested || (applied.typename && typename_finds_it))
            {
                if let Some(type_name) =
                    Value::object_get(entity_obj, TYPENAME_FIELD_NAME).and_then(Value::as_str)
                {
                    parent = Some(buffer.start(parent_first, response_key, false));
                    buffer.value(
                        true,
                        Some(TYPENAME_FIELD_NAME),
                        &Value::String(type_name.into()),
                    );
                    first = false;
                }
            }

            if first {
                // If no fields were projected, "first" is still true,
                // so we skip writing the closing brace
                return false;
            } else {
                buffer.finish(parent.expect("started object"), response_key, false);
            }
        }
        _ => buffer.value(first, response_key, entity),
    };
    true
}

/// What the selections that apply to an object ask for.
#[derive(Default)]
struct AppliedSelections<'r> {
    /// `__typename` is one of them.
    typename: bool,
    /// One of the fields isn't in the object.
    missing_field: bool,
    /// Response keys whose source field was in the object, `null` included. With
    /// `id: _internal_qp_alias_0`, it gets `id` when `_internal_qp_alias_0` was there.
    found_response_keys: SmallVec<[&'r str; 4]>,
}

/// `keys_known` is whether `entity_obj` is the entity and its subgraph's keys are known. It has
/// a complete key then, so a field it misses is sent as `null`.
#[allow(clippy::too_many_arguments)]
fn project_requires_map_mut<'r, P: Projection>(
    possible_types: &PossibleTypes,
    requires_selections: RequiresSelectionSetRef<'r>,
    entity_obj: &Vec<(&str, Value<'_>)>,
    buffer: &mut P,
    parent: &mut Option<P::Parent>,
    first: &mut bool,
    parent_response_key: Option<&str>,
    parent_first: bool,
    keys_known: bool,
) -> AppliedSelections<'r> {
    // First, check if __typename is present in the entity object, we'll use it later
    let type_name = Value::object_get(entity_obj, TYPENAME_FIELD_NAME).and_then(Value::as_str);
    let mut applied = AppliedSelections::default();

    for requires_selection in requires_selections.iter() {
        match requires_selection {
            RequiresSelection::Field {
                name: field_name,
                alias,
                selections,
                ..
            } => {
                let response_key = alias.unwrap_or(field_name);
                if response_key == TYPENAME_FIELD_NAME {
                    applied.typename = true;
                    continue;
                }

                // Only where the fetch wrote it. With `price: _internal_qp_alias_0`, whatever
                // sits under `price` is some other field, like the client's own `price`.
                let original = match Value::object_get(entity_obj, field_name) {
                    Some(original) => {
                        applied.found_response_keys.push(response_key);
                        original
                    }
                    // A `@requires` field whose subgraph returned `null` for the entity. The
                    // entity has a complete key, so the subgraph can still find it.
                    None if keys_known => &Value::Null,
                    None => {
                        applied.missing_field = true;
                        continue;
                    }
                };

                // In most requests, required fields are present and projection succeeds.
                // If projection ends up writing nothing, we rewind to this offset.
                if *first {
                    *parent = Some(buffer.start(parent_first, parent_response_key, false));
                    // Write __typename only if the object has other fields,
                    // and if it wasn't written before (first=true)
                    if let Some(type_name) = type_name {
                        buffer.value(
                            true,
                            Some(TYPENAME_FIELD_NAME),
                            &Value::String(type_name.into()),
                        );
                        *first = false;
                    }
                }

                if original.is_null() {
                    // The field exists and is null, so keep it in the representation.
                    buffer.value(*first, Some(response_key), &Value::Null);
                    *first = false;
                    continue;
                }

                let projected = project(
                    possible_types,
                    selections,
                    original,
                    buffer,
                    *first,
                    Some(response_key),
                    true,
                    None,
                );

                if projected {
                    *first = false;
                } else if *first {
                    // We opened '{' but produced no field output.
                    // Roll back to keep valid JSON and avoid malformed '{...'.
                    if let Some(parent) = parent.take() {
                        buffer.rewind(parent);
                    }
                }
            }
            RequiresSelection::InlineFragment {
                type_condition,
                selections,
                ..
            } => {
                let type_name = type_name.unwrap_or(type_condition);
                // For projection, both sides of the condition are valid
                if possible_types.entity_satisfies_type_condition(type_name, type_condition)
                    || possible_types.entity_satisfies_type_condition(type_condition, type_name)
                {
                    let fragment = project_requires_map_mut(
                        possible_types,
                        selections,
                        entity_obj,
                        buffer,
                        parent,
                        first,
                        parent_response_key,
                        parent_first,
                        keys_known,
                    );
                    applied.typename |= fragment.typename;
                    applied.missing_field |= fragment.missing_field;
                    applied
                        .found_response_keys
                        .extend(fragment.found_response_keys);
                }
            }
            RequiresSelection::FragmentSpread(_) => {
                // We only minify the queries to subgraphs, so we never have fragment spreads here.
            }
        }
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::project_requires;
    use crate::executor::{introspection::schema::PossibleTypes, response::value::Value};
    use crate::query_planner::ast::{requires::RequiresSelectionSet, selection_set::SelectionSet};
    use crate::query_planner::state::entity_keys::KeysByType;
    use crate::query_planner::utils::parsing::parse_operation;
    use graphql_tools::parser::query;
    use sonic_rs::json;

    fn requires_from_str(requires: &str) -> RequiresSelectionSet {
        let operation = parse_operation(&format!("query {{ {requires} }}"));

        let selection_set = operation
            .definitions
            .into_iter()
            .find_map(|def| {
                let query::Definition::Operation(op) = def else {
                    return None;
                };

                match op {
                    query::OperationDefinition::SelectionSet(sel) => Some(sel),
                    query::OperationDefinition::Query(q) => Some(q.selection_set),
                    query::OperationDefinition::Mutation(m) => Some(m.selection_set),
                    query::OperationDefinition::Subscription(s) => Some(s.selection_set),
                }
            })
            .expect("operation must contain a selection set");

        let selection_set: SelectionSet = selection_set.into();
        RequiresSelectionSet::from(&selection_set)
    }

    fn project_requires_pretty(requires: &str, entity_json: sonic_rs::Value) -> Option<String> {
        project_requires_pretty_with_keys(requires, entity_json, None)
    }

    /// `keys` are the keys of each type in the subgraph the representation goes to.
    fn project_requires_pretty_with_keys(
        requires: &str,
        entity_json: sonic_rs::Value,
        keys: Option<&KeysByType>,
    ) -> Option<String> {
        let requires = requires_from_str(requires);
        let entity = Value::from(entity_json.as_ref());

        let mut buffer = Vec::new();
        let projected = project_requires(
            &PossibleTypes::default(),
            requires.root_selections(),
            &entity,
            &mut buffer,
            true,
            None,
            false,
            keys,
        );

        let mut values = Some(serde_json::json!([]));
        let added = super::project(
            &PossibleTypes::default(),
            requires.root_selections(),
            &entity,
            &mut values,
            true,
            None,
            false,
            keys,
        );
        let values = values.unwrap();
        assert_eq!(projected, added);
        if !projected {
            assert_eq!(values, serde_json::json!([]));
            return None;
        }
        assert_eq!(
            values[0],
            serde_json::from_slice::<serde_json::Value>(&buffer).unwrap()
        );

        let json: Value = sonic_rs::from_slice(&buffer).unwrap();
        Some(sonic_rs::to_string_pretty(&json).unwrap())
    }

    #[test]
    fn project_requires_preserves_aliases_at_each_depth() {
        let projected = project_requires_pretty(
            "key: id nested { renamed: value } ... on Product { code: upc }",
            json!({
                "__typename": "Product",
                "id": "original",
                "key": "fallback",
                "nested": { "value": 2, "renamed": 3 },
                "upc": "123"
            }),
        )
        .expect("projection should produce output");

        let actual: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(
            actual,
            serde_json::json!({
                "__typename": "Product",
                "key": "original",
                "nested": { "renamed": 2 },
                "code": "123"
            })
        );
    }

    #[test]
    fn project_requires_variants() {
        insta::assert_snapshot!(
          &project_requires_pretty(
            "contactOptions id",
            json!({
                "__typename": "Ad",
                "contactOptions": null,
                "id": "1"
            }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Ad",
            "contactOptions": null,
            "id": "1"
          }
        "#);

        insta::assert_snapshot!(
          &project_requires_pretty(
            "id contactOptions",
            json!({
                "__typename": "Ad",
                "contactOptions": null,
                "id": "1"
            }),
          ).expect("projection should produce output"),
          @r#"
          {
            "__typename": "Ad",
            "id": "1",
            "contactOptions": null
          }
        "#);

        insta::assert_snapshot!(
          &project_requires_pretty(
              "contactOptions id",
              json!({
                  "__typename": "Ad",
                  "id": "1"
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Ad",
            "id": "1"
          }
        "#);

        insta::assert_snapshot!(
          &project_requires_pretty(
              "branch { contactOptions { email } } id",
              json!({
                  "__typename": "Ad",
                  "branch": {
                      "contactOptions": {}
                  },
                  "id": "1"
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Ad",
            "id": "1"
          }
        "#);

        insta::assert_snapshot!(
          &project_requires_pretty(
              "branch { contactOptions { email user { id name } } } id",
              json!({
                  "__typename": "Ad",
                  "branch": {
                      "__typename": "Branch",
                      "contactOptions": null
                  },
                  "id": "1"
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Ad",
            "branch": {
              "__typename": "Branch",
              "contactOptions": null
            },
            "id": "1"
          }
        "#);

        let pretty = project_requires_pretty("contactOptions", json!({}));
        assert_eq!(pretty, None);
    }

    /// A list inside the representation keeps its length and every item's place: a `null`, and
    /// an item with nothing to send, are sent as `null`, in nested lists too.
    #[test]
    fn project_requires_list_items_keep_their_place() {
        insta::assert_snapshot!(
          &project_requires_pretty(
              "id items { value } grid { value }",
              json!({
                  "__typename": "Product",
                  "id": "1",
                  "items": [null, { "value": "v1" }, null, { "value": "v2" }, {}],
                  "grid": [[null, { "value": "v3" }], null, []]
              }),
          )
          .expect("projection should produce output"),
          @r#"
        {
          "__typename": "Product",
          "id": "1",
          "items": [
            null,
            {
              "value": "v1"
            },
            null,
            {
              "value": "v2"
            },
            null
          ],
          "grid": [
            [
              null,
              {
                "value": "v3"
              }
            ],
            null,
            []
          ]
        }
        "#
        );
    }

    /// Entities with the same hash share one representation, so lists whose items sit in
    /// different places, or that have a different number of them, can't hash the same.
    #[test]
    fn list_items_in_different_places_hash_differently() {
        let requires = requires_from_str("id items { value }");
        let hash = |entity_json: sonic_rs::Value| {
            Value::from(entity_json.as_ref())
                .to_hash(requires.root_selections(), &PossibleTypes::default())
        };

        assert_ne!(
            hash(json!({ "id": "1", "items": [{}, { "value": "v1" }] })),
            hash(json!({ "id": "1", "items": [{ "value": "v1" }, {}] })),
        );
        assert_ne!(
            hash(json!({ "id": "1", "items": [{}] })),
            hash(json!({ "id": "1", "items": [] })),
        );
        assert_eq!(
            hash(json!({ "id": "1", "items": [{}, { "value": "v1" }] })),
            hash(json!({ "id": "1", "items": [{}, { "value": "v1" }] })),
        );
    }

    /// Regression testt for https://github.com/graphql-hive/router/issues/1099:
    /// a key that has only `__typename` must still produce a
    /// representation, and using `__typename` alongside another field (in
    /// either order) must not duplicate it, or drop any of the field/__typename
    #[test]
    fn project_requires_typename_key() {
        // Only `__typename` in the key — must still build the representation and return a valid JSON
        insta::assert_snapshot!(
          &project_requires_pretty(
              "__typename", // @key(fields: ["__typename"])
              json!({
                  "__typename": "CatalogEntry",
                  "sku": "SKU-REPRO-001"
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "CatalogEntry"
          }
        "#);

        // `__typename` is first, then another field
        insta::assert_snapshot!(
          &project_requires_pretty(
              "__typename id", // @key(fields: ["__typename", "id"])
              json!({
                  "__typename": "CatalogEntry",
                  "id": "1"
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "CatalogEntry",
            "id": "1"
          }
        "#);

        // Another field listed first, then `__typename` — same result, no duplicates
        insta::assert_snapshot!(
          &project_requires_pretty(
              "id __typename", // @key(fields: ["id", "__typename"])
              json!({
                  "__typename": "CatalogEntry",
                  "id": "1"
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "CatalogEntry",
            "id": "1"
          }
        "#);
    }

    /// An object of none of its fragments' types still has `__typename`, which is all the
    /// selection asks of it, so it's kept, in a field or in a list. An object that misses a
    /// selected field is sent as `null`, and an entity without its key isn't sent.
    #[test]
    fn project_requires_object_of_none_of_the_fragment_types() {
        let requires = "... on Listing { __typename pet { __typename ... on Dog { tricks } ... on Cat { whiskers } } id }";

        // A Bird is neither a Dog nor a Cat
        insta::assert_snapshot!(
          &project_requires_pretty(
              requires,
              json!({
                  "__typename": "Listing",
                  "id": "l3",
                  "pet": { "__typename": "Bird", "id": "b1" }
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Listing",
            "pet": {
              "__typename": "Bird"
            },
            "id": "l3"
          }
        "#);

        // In a list, the Bird keeps its place
        insta::assert_snapshot!(
          &project_requires_pretty(
              "... on Shelter { __typename pets { __typename ... on Dog { tricks } ... on Cat { whiskers } } id }",
              json!({
                  "__typename": "Shelter",
                  "id": "s1",
                  "pets": [
                      { "__typename": "Cat", "id": "c1", "whiskers": 12 },
                      { "__typename": "Bird", "id": "b1" },
                      { "__typename": "Dog", "id": "d1", "tricks": 3 }
                  ]
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Shelter",
            "pets": [
              {
                "__typename": "Cat",
                "whiskers": 12
              },
              {
                "__typename": "Bird"
              },
              {
                "__typename": "Dog",
                "tricks": 3
              }
            ],
            "id": "s1"
          }
        "#);

        // A Cat without its whiskers is `null`
        insta::assert_snapshot!(
          &project_requires_pretty(
              requires,
              json!({
                  "__typename": "Listing",
                  "id": "l1",
                  "pet": { "__typename": "Cat", "id": "c1" }
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Listing",
            "pet": null,
            "id": "l1"
          }
        "#);

        // A Book without its key isn't sent
        let pretty = project_requires_pretty(
            "... on Book { __typename id }",
            json!({ "__typename": "Book", "upc": "b3" }),
        );
        assert_eq!(pretty, None);
    }

    /// The same when the selection doesn't ask for `__typename`: an object inside the
    /// representation is kept with the `__typename` the other objects get too. An entity of none
    /// of the selection's types still isn't sent.
    #[test]
    fn project_requires_object_of_none_of_the_fragment_types_without_typename() {
        // A Bird is neither a Dog nor a Cat
        insta::assert_snapshot!(
          &project_requires_pretty(
              "... on Listing { __typename pet { ... on Dog { tricks } ... on Cat { whiskers } } id }",
              json!({
                  "__typename": "Listing",
                  "id": "l3",
                  "pet": { "__typename": "Bird", "id": "b1" }
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Listing",
            "pet": {
              "__typename": "Bird"
            },
            "id": "l3"
          }
        "#);

        // In a list, the Bird keeps its place
        insta::assert_snapshot!(
          &project_requires_pretty(
              "... on Shelter { __typename pets { ... on Dog { tricks } ... on Cat { whiskers } } id }",
              json!({
                  "__typename": "Shelter",
                  "id": "s1",
                  "pets": [
                      { "__typename": "Cat", "id": "c1", "whiskers": 12 },
                      { "__typename": "Bird", "id": "b1" },
                      { "__typename": "Dog", "id": "d1", "tricks": 3 }
                  ]
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Shelter",
            "pets": [
              {
                "__typename": "Cat",
                "whiskers": 12
              },
              {
                "__typename": "Bird"
              },
              {
                "__typename": "Dog",
                "tricks": 3
              }
            ],
            "id": "s1"
          }
        "#);

        // A Dog isn't sent for a selection on cats
        let pretty = project_requires_pretty(
            "... on Cat { __typename id }",
            json!({ "__typename": "Dog", "id": "d1" }),
        );
        assert_eq!(pretty, None);
    }

    /// The keys of each type, each as the `fields` argument of its `@key`: `"id"`, `"__typename"`.
    fn keys_of(types: &[(&str, &[&str])]) -> KeysByType {
        types
            .iter()
            .map(|(type_name, keys)| {
                let keys = keys
                    .iter()
                    .map(|key| {
                        key.split_whitespace()
                            .filter(|field| *field != "__typename")
                            .map(str::to_string)
                            .collect()
                    })
                    .collect();
                (type_name.to_string(), keys)
            })
            .collect()
    }

    /// https://github.com/graphql-hive/router/issues/1669
    ///
    /// The subgraph that has `petCount` returned `null` for the page, so the page has no
    /// `petCount`. It isn't a key field, so the subgraph can still find the page, and it gets
    /// `petCount: null`.
    #[test]
    fn project_requires_missing_requires_field_is_null() {
        // The page is keyed by `__typename` alone
        insta::assert_snapshot!(
          &project_requires_pretty_with_keys(
              "... on FavoritesPage { __typename petCount }",
              json!({ "__typename": "FavoritesPage" }),
              Some(&keys_of(&[("FavoritesPage", &["__typename"])])),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "FavoritesPage",
            "petCount": null
          }
        "#);

        // The same with a key that isn't `__typename`
        insta::assert_snapshot!(
          &project_requires_pretty_with_keys(
              "... on FavoritesPage { __typename id petCount }",
              json!({ "__typename": "FavoritesPage", "id": "p1" }),
              Some(&keys_of(&[("FavoritesPage", &["id"])])),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "FavoritesPage",
            "id": "p1",
            "petCount": null
          }
        "#);
    }

    /// The fetch for `fullCriteria` failed, so `searchCriteria` has no `fullCriteria`.
    /// It goes out as `null`
    #[test]
    fn project_requires_nested_object_missing_a_field_is_null() {
        let requires =
            "... on Result { __typename searchCriteria { partialCriteria fullCriteria } }";
        let keys = keys_of(&[("Result", &["searchCriteria"])]);

        insta::assert_snapshot!(
          &project_requires_pretty_with_keys(
              requires,
              json!({ "__typename": "Result", "searchCriteria": { "partialCriteria": "p1" } }),
              Some(&keys),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Result",
            "searchCriteria": null
          }
        "#);

        // In a list, only the item that misses it
        insta::assert_snapshot!(
          &project_requires_pretty(
              "... on Result { __typename id criteria { partialCriteria fullCriteria } }",
              json!({
                  "__typename": "Result",
                  "id": "r1",
                  "criteria": [
                      { "partialCriteria": "p1", "fullCriteria": "f1" },
                      { "partialCriteria": "p2" }
                  ]
              }),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Result",
            "id": "r1",
            "criteria": [
              {
                "partialCriteria": "p1",
                "fullCriteria": "f1"
              },
              null
            ]
          }
        "#);
    }

    /// The selection only asks for Dogs and Cats, so a Bird would go as `__typename` alone, and
    /// the subgraph can't find a Bird by that.
    #[test]
    fn project_requires_entity_of_none_of_the_asked_types_is_left_out() {
        // What `... on Animal` holds, the tests have no possible types for `Animal` itself
        let requires = "__typename ... on Dog { id } ... on Cat { id }";
        let keys = keys_of(&[("Dog", &["id"]), ("Cat", &["id"]), ("Bird", &["id"])]);

        let pretty = project_requires_pretty_with_keys(
            requires,
            json!({ "__typename": "Bird", "id": "b1" }),
            Some(&keys),
        );
        assert_eq!(pretty, None);

        insta::assert_snapshot!(
          &project_requires_pretty_with_keys(
              requires,
              json!({ "__typename": "Dog", "id": "d1" }),
              Some(&keys),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Dog",
            "id": "d1"
          }
        "#);

        // A Bird keyed by `__typename` alone is still sent
        let keys = keys_of(&[("Bird", &["__typename"])]);
        insta::assert_snapshot!(
          &project_requires_pretty_with_keys(
              requires,
              json!({ "__typename": "Bird", "id": "b1" }),
              Some(&keys),
          )
          .expect("projection should produce output"),
          @r#"
          {
            "__typename": "Bird"
          }
        "#);
    }

    #[test]
    fn project_requires_missing_alternative_key_field_is_null() {
        use crate::query_planner::{
            state::supergraph_state::SupergraphState, utils::parsing::parse_schema,
        };

        let supergraph = SupergraphState::new(&parse_schema(
            r#"
            enum join__Graph {
              CONTENT @join__graph(name: "content", url: "")
              SEARCH @join__graph(name: "search", url: "")
            }
            type Query @join__type(graph: CONTENT) {
              favoritesPage: FavoritesPage @join__field(graph: CONTENT)
            }
            type FavoritesPage
              @join__type(graph: CONTENT, key: "id")
              @join__type(graph: SEARCH, key: "id")
              @join__type(graph: SEARCH, key: "petCount") {
              id: ID!
              petCount: Int @join__field(graph: CONTENT) @join__field(graph: SEARCH, external: true)
              placeholder: String @join__field(graph: SEARCH, requires: "petCount")
            }
            "#,
        ));
        let keys = supergraph.entity_keys.of_subgraph("search").unwrap();
        assert_eq!(keys["FavoritesPage"].len(), 2);

        insta::assert_snapshot!(
          &project_requires_pretty_with_keys(
              "... on FavoritesPage { __typename id petCount }",
              json!({ "__typename": "FavoritesPage", "id": "p1" }),
              Some(keys),
          )
          .expect("the complete id key should keep the entity resolvable"),
          @r#"
          {
            "__typename": "FavoritesPage",
            "id": "p1",
            "petCount": null
          }
        "#);
    }

    /// `{ t { x: id  id: x  y } }`: the client's `id: x` sits under `id`, so the key `id` is
    /// fetched as `_internal_qp_alias_0`. The representation reads the key from there, so it
    /// doesn't matter whether the fetch with the client's `id` merged first, or at all.
    #[test]
    fn project_requires_aliased_key_ignores_what_sits_under_its_name() {
        let requires = "... on T { __typename id: _internal_qp_alias_0 }";
        let keys = keys_of(&[("T", &["id"])]);
        let expected = Some(
            r#"{
  "__typename": "T",
  "id": "1"
}"#,
        );

        for entity in [
            json!({ "__typename": "T", "x": "1", "_internal_qp_alias_0": "1" }),
            json!({ "__typename": "T", "x": "1", "_internal_qp_alias_0": "1", "id": null }),
        ] {
            let pretty = project_requires_pretty_with_keys(requires, entity.clone(), Some(&keys));
            assert_eq!(pretty.as_deref(), expected, "{entity}");
        }

        // Without `_internal_qp_alias_0` there's no key, and the client's `id` isn't one.
        let pretty = project_requires_pretty_with_keys(
            requires,
            json!({ "__typename": "T", "x": "1", "id": 7 }),
            Some(&keys),
        );
        assert_eq!(pretty, None);
    }

    /// A Book without its key `id`, like when the subgraph that has `id` returned `null` for it,
    /// isn't sent: the subgraph couldn't find it.
    #[test]
    fn project_requires_missing_key_field_leaves_entity_out() {
        let pretty = project_requires_pretty_with_keys(
            "... on Book { __typename id }",
            json!({ "__typename": "Book", "upc": "b3" }),
            Some(&keys_of(&[("Book", &["id"])])),
        );
        assert_eq!(pretty, None);
    }

    /// The same when the selection has `@requires` fields too: a Product without its key `upc`
    /// isn't sent, neither with `price` and `weight` missing as well, nor with `price` present.
    #[test]
    fn project_requires_missing_key_field_leaves_entity_out_with_other_fields() {
        let requires = "... on Product { __typename upc price weight }";
        let keys = keys_of(&[("Product", &["upc"])]);

        let pretty = project_requires_pretty_with_keys(
            requires,
            json!({ "__typename": "Product" }),
            Some(&keys),
        );
        assert_eq!(pretty, None);

        let pretty = project_requires_pretty_with_keys(
            requires,
            json!({ "__typename": "Product", "price": 899 }),
            Some(&keys),
        );
        assert_eq!(pretty, None);

        // In a list, the products with their key are still sent, in their order
        insta::assert_snapshot!(
          &project_requires_pretty_with_keys(
              requires,
              json!([
                  { "__typename": "Product", "upc": "1", "price": 899, "weight": 100 },
                  { "__typename": "Product", "price": 899 },
                  { "__typename": "Product", "upc": "2" }
              ]),
              Some(&keys),
          )
          .expect("projection should produce output"),
          @r#"
          [
            {
              "__typename": "Product",
              "upc": "1",
              "price": 899,
              "weight": 100
            },
            {
              "__typename": "Product",
              "upc": "2",
              "price": null,
              "weight": null
            }
          ]
        "#);
    }
}
