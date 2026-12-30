//! An entity fetch is sized by the objects at the response path it extends: the product
//! of the list sizes on its flatten path, one when the path holds no list.

#[cfg(test)]
mod entity_fetches_are_sized_by_their_path_tests {
    use super::super::common::*;

    async fn run(fixture: &Fixture, max: u64) -> RunOutcome {
        run_fixture(
            fixture,
            &format!(
                r#"
enabled: true
operation_cost:
  max: {max}
  mode: enforce
  expose_headers:
    estimated: true
    actual: true
    max: true
default_list_size:
  all: 10
subgraphs_budget:
  mode: enforce
actual_cost_mode: by_subgraph
"#
            ),
        )
        .await
    }

    async fn run_case(query_file: &'static str, expected_estimated: f64, expected_actual: f64) {
        let fixture = federated_movies(query_file);
        let outcome = run(&fixture, MAX_COST).await;
        assert_accepted(&outcome.json, query_file);
        assert_cost(&outcome, query_file, expected_estimated, expected_actual);
        assert_call_counts(&outcome, query_file, expected_call_counts(&fixture));
    }

    // `movie` is one object, so its entity fetch (path `movie`) is one entity:
    // movies 1 + ratings 1 × 1. Sized by `list_size` it would be 1 + 10.
    #[ntex::test]
    async fn single_parent_is_one_entity() {
        run_case("federated_movies_single_query.graphql", 2.0, 2.0).await
    }

    // `movies` has no `@listSize`, so its items and the entity fetch that extends them
    // (path `movies.@`) are both `list_size`: movies 10 + ratings 10 × 1.
    #[ntex::test]
    async fn unannotated_list_is_list_size_entities() {
        run_case("federated_movies_list_query.graphql", 20.0, 4.0).await
    }

    // `featuredMovies` has `@listSize(assumedSize: 3)`: movies 3 + ratings 3 × 1.
    #[ntex::test]
    async fn assumed_size_list_is_assumed_size_entities() {
        run_case("federated_movies_assumed_size_query.graphql", 6.0, 6.0).await
    }

    // `recentMovies(first: 2)` has `@listSize(slicingArguments: ["first"])`:
    // movies 2 + ratings 2 × 1.
    #[ntex::test]
    async fn sliced_list_is_slicing_argument_entities() {
        run_case("federated_movies_slicing_argument_query.graphql", 4.0, 4.0).await
    }

    // Path `theaters.@.movies.@` crosses two lists of `list_size` items:
    // movies 10 × (1 + 10) + ratings 10 × 10 × 1.
    #[ntex::test]
    async fn nested_lists_multiply() {
        run_case("federated_movies_nested_lists_query.graphql", 210.0, 8.0).await
    }

    // Sized by `list_size` alone the nested entity fetch was 10 entities and the
    // operation 120, under a max of 200. It is 210 now, so it is rejected.
    #[ntex::test]
    async fn nested_lists_count_for_enforcement() {
        let fixture = federated_movies("federated_movies_nested_lists_query.graphql");
        let outcome = run(&fixture, 200).await;
        assert_rejected_estimated(&outcome.json, fixture.query_file);
        assert_eq!(outcome.cost_estimated, Some(210));
        assert_call_counts(
            &outcome,
            fixture.query_file,
            &[("movies", 0), ("ratings", 0)],
        );
    }
}
