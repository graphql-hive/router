use crate::executor::response::{
    graphql_error::{GraphQLError, GraphQLErrorPathSegment},
    value::Value,
};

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
            Some([GraphQLErrorPathSegment::String(first), second, ..]) if first == "_entities" => {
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

    #[test]
    fn errors_block_only_their_entity() {
        let errors = vec![error(vec![
            Key("_entities".into()),
            Index(1),
            Key("name".into()),
        ])];
        assert_eq!(
            storable_entities(Some(&errors), &entities(3), 3),
            Some(vec![true, false, true])
        );
    }

    #[test]
    fn unmatched_errors_and_length_mismatch_block_everything() {
        let no_path = GraphQLError::from_message_and_code("boom", "X");
        assert_eq!(storable_entities(Some(&[no_path]), &entities(2), 2), None);
        let outside = error(vec![Key("other".into())]);
        assert_eq!(storable_entities(Some(&[outside]), &entities(2), 2), None);
        let out_of_range = error(vec![Key("_entities".into()), Index(5)]);
        assert_eq!(
            storable_entities(Some(&[out_of_range]), &entities(2), 2),
            None
        );
        assert_eq!(storable_entities(None, &entities(2), 3), None);
    }

    #[test]
    fn field_without_index_points_to_the_only_entity() {
        let errors = vec![error(vec![Key("_entities".into()), Key("name".into())])];
        assert_eq!(
            storable_entities(Some(&errors), &entities(1), 1),
            Some(vec![false])
        );
        assert_eq!(storable_entities(Some(&errors), &entities(2), 2), None);
    }

    #[test]
    fn null_entities_are_not_stored() {
        let values = vec![Value::Null, Value::Object(vec![])];
        assert_eq!(storable_entities(None, &values, 2), Some(vec![false, true]));
    }
}
