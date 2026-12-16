#[cfg(test)]
mod actual_cost_can_vary_based_on_mode_tests {
    use super::super::common::*;

    async fn run_case(fixture: Fixture, mode: &str, expected_estimated: f64, expected_actual: f64) {
        let outcome = run_fixture(
            &fixture,
            &format!(
                r#"
enabled: true
operation_cost:
  max: {MAX_COST}
  mode: enforce
  expose_headers:
    estimated: true
    actual: true
    max: true
default_list_size:
  all: 10
subgraphs_budget:
  mode: enforce
actual_cost_mode: {mode}
"#
            ),
        )
        .await;
        let json = &outcome.json;
        let label = format!("{}_{mode}", fixture.query_file);
        assert_accepted(json, &label);
        assert_cost(&outcome, &label, expected_estimated, expected_actual);
        assert_call_counts(&outcome, &label, expected_call_counts(&fixture));
    }

    // radio returned two clips instead of ten
    #[ntex::test]
    async fn radio_highlights_by_subgraph() {
        run_case(radio_highlights(), "by_subgraph", 13.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_by_response_shape() {
        run_case(radio_highlights(), "by_response_shape", 13.0, 5.0).await
    }

    // the mutation surcharge only applies to the estimate
    #[ntex::test]
    async fn archive_episode_by_subgraph() {
        run_case(archive_episode(), "by_subgraph", 10.0, 0.0).await
    }
    #[ntex::test]
    async fn archive_episode_by_response_shape() {
        run_case(archive_episode(), "by_response_shape", 10.0, 0.0).await
    }

    // hike_effort:
    // trips returns two hikes with routes, then two hikes with effort (4 + 4)
    // terrain adds two trails and three segments, but only hikes and effort reach the client
    #[ntex::test]
    async fn hike_effort_by_subgraph() {
        run_case(hike_effort(), "by_subgraph", 150.0, 13.0).await
    }
    #[ntex::test]
    async fn hike_effort_by_response_shape() {
        run_case(hike_effort(), "by_response_shape", 150.0, 4.0).await
    }

    // trail_maps:
    // trips returns three hike/route pairs, terrain returns one nearby and two unique trail/map pairs
    // the response repeats the lake map but doesn't count the entity wrappers
    #[ntex::test]
    async fn trail_maps_by_subgraph() {
        run_case(trail_maps(), "by_subgraph", 60.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_by_response_shape() {
        run_case(trail_maps(), "by_response_shape", 60.0, 11.0).await
    }

    // print_preview:
    // press costs 42 in both modes
    // gallery returns seven prints instead of twelve, plus two inputs and two containers
    // there are no entity fetches, so the two actual costs agree
    #[ntex::test]
    async fn print_preview_by_subgraph() {
        run_case(print_preview(), "by_subgraph", 58.0, 53.0).await
    }
    #[ntex::test]
    async fn print_preview_by_response_shape() {
        run_case(print_preview(), "by_response_shape", 58.0, 53.0).await
    }
}
