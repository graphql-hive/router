#[cfg(test)]
mod requests_within_max_are_accepted_tests {
    use super::super::common::*;

    async fn run_eq(fixture: Fixture, max: u64, expected_estimated: f64, expected_actual: f64) {
        let outcome = run_fixture(
            &fixture,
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
        .await;
        let json = &outcome.json;
        let label = format!("{} eq max={max}", fixture.query_file);
        assert_accepted(json, &label);
        assert_cost(&outcome, &label, expected_estimated, expected_actual);
        assert_call_counts(&outcome, &label, expected_call_counts(&fixture));
    }

    #[ntex::test]
    async fn radio_highlights_eq() {
        run_eq(radio_highlights(), 13, 13.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_lt() {
        run_eq(radio_highlights(), 15, 13.0, 5.0).await
    }

    // archive_episode: estimated=10, actual=0
    #[ntex::test]
    async fn archive_episode_eq() {
        run_eq(archive_episode(), 10, 10.0, 0.0).await
    }
    #[ntex::test]
    async fn archive_episode_lt() {
        run_eq(archive_episode(), 15, 10.0, 0.0).await
    }

    // hike_effort: estimated=150, actual=13
    #[ntex::test]
    async fn hike_effort_eq() {
        run_eq(hike_effort(), 150, 150.0, 13.0).await
    }
    #[ntex::test]
    async fn hike_effort_lt() {
        run_eq(hike_effort(), 160, 150.0, 13.0).await
    }

    // trail_maps: estimated=60, actual=12
    #[ntex::test]
    async fn trail_maps_eq() {
        run_eq(trail_maps(), 60, 60.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_lt() {
        run_eq(trail_maps(), 70, 60.0, 12.0).await
    }

    // print_preview: estimated=58, actual=53
    #[ntex::test]
    async fn print_preview_eq() {
        run_eq(print_preview(), 58, 58.0, 53.0).await
    }
    #[ntex::test]
    async fn print_preview_lt() {
        run_eq(print_preview(), 60, 58.0, 53.0).await
    }
}
