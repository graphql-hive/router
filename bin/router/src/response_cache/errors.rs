use crate::executor::response::{
    graphql_error::{GraphQLError, GraphQLErrorPathSegment},
    value::Value,
};
use crate::response_cache::ENTITIES;

/// Which entities of one `_entities` response can be stored, by their index in the request.
/// `None` means nothing can: the length doesn't match what was sent, or an error points to no
/// entity. `null` entities are never stored.
pub fn storable_entities(
    errors: Option<&[GraphQLError]>,
    entities: &[Value],
    sent: usize,
) -> Option<Vec<bool>> {
    if entities.len() != sent {
        return None;
    }
    let mut storable: Vec<bool> = entities.iter().map(|entity| !entity.is_null()).collect();
    for error in errors.unwrap_or_default() {
        let segments = error.path.as_ref().map(|path| path.segments.as_slice());
        match segments {
            Some([GraphQLErrorPathSegment::String(first), second, ..]) if first == ENTITIES => {
                match second {
                    GraphQLErrorPathSegment::Index(index) if *index < sent => {
                        storable[*index] = false
                    }
                    // a field of the only entity, without an index
                    GraphQLErrorPathSegment::String(_) if sent == 1 => storable[0] = false,
                    _ => return None,
                }
            }
            // no path, or a path outside `_entities`: it could be about any entity
            _ => return None,
        }
    }
    Some(storable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::response::graphql_error::GraphQLErrorPath;

    fn error(segments: Vec<GraphQLErrorPathSegment>) -> GraphQLError {
        let mut error = GraphQLError::from_message_and_code("boom", "X");
        error.path = Some(GraphQLErrorPath { segments });
        error
    }

    fn entities(n: usize) -> Vec<Value<'static>> {
        (0..n).map(|_| Value::Object(vec![])).collect()
    }

    use GraphQLErrorPathSegment::{Index, String as Key};

    /// Which entities can be stored, `None` for none.
    #[test]
    fn storable_entities_by_error_path() {
        let no_path = GraphQLError::from_message_and_code("boom", "X");
        let field = || error(vec![Key("_entities".into()), Key("name".into())]);
        for (row, errors, entities, sent, storable) in [
            (
                "an error blocks only its entity",
                Some(vec![error(vec![
                    Key("_entities".into()),
                    Index(1),
                    Key("name".into()),
                ])]),
                entities(3),
                3,
                Some(vec![true, false, true]),
            ),
            (
                "an error without a path",
                Some(vec![no_path]),
                entities(2),
                2,
                None,
            ),
            (
                "an error outside _entities",
                Some(vec![error(vec![Key("other".into())])]),
                entities(2),
                2,
                None,
            ),
            (
                "an index out of range",
                Some(vec![error(vec![Key("_entities".into()), Index(5)])]),
                entities(2),
                2,
                None,
            ),
            ("a length mismatch", None, entities(2), 3, None),
            (
                "a field without an index points to the only entity",
                Some(vec![field()]),
                entities(1),
                1,
                Some(vec![false]),
            ),
            (
                "a field without an index, of several entities",
                Some(vec![field()]),
                entities(2),
                2,
                None,
            ),
            (
                "null entities aren't stored",
                None,
                vec![Value::Null, Value::Object(vec![])],
                2,
                Some(vec![false, true]),
            ),
        ] {
            assert_eq!(
                storable_entities(errors.as_deref(), &entities, sent),
                storable,
                "{row}"
            );
        }
    }
}
