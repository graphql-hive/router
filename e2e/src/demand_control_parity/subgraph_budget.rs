#[cfg(test)]
mod requests_exceeding_one_subgraph_cost_are_accepted_tests {
    use super::super::common::*;

    async fn run_case(fixture: Fixture, subgraph: &'static str, expected_calls: &[(&str, usize)]) {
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
  subgraphs:
    {subgraph}: 1
"#
            ),
        )
        .await;
        let json = &outcome.json;

        // the subgraph budget must reject the fetch, not the operation
        let code = json["errors"][0]["extensions"]["code"].as_str();
        assert_eq!(
            code,
            Some("SUBGRAPH_COST_ESTIMATED_TOO_EXPENSIVE"),
            "[{}] expected a subgraph-level rejection: {json}",
            fixture.query_file
        );

        assert_call_counts(&outcome, fixture.query_file, expected_calls);
    }

    // each fixture throttles one subgraph
    // the expected call counts include independent root fields
    // but not entity fetches that lost their parent list
    #[ntex::test]
    async fn radio_highlights() {
        run_case(
            super::super::common::radio_highlights(),
            "radio",
            &[("radio", 0)],
        )
        .await
    }
    #[ntex::test]
    async fn archive_episode() {
        run_case(
            super::super::common::archive_episode(),
            "radio",
            &[("radio", 0)],
        )
        .await
    }
    #[ntex::test]
    async fn hike_effort() {
        run_case(
            super::super::common::hike_effort(),
            "terrain",
            &[("terrain", 0), ("trips", 2)],
        )
        .await
    }
    #[ntex::test]
    async fn trail_maps() {
        run_case(
            super::super::common::trail_maps(),
            "trips",
            &[("terrain", 1), ("trips", 0)],
        )
        .await
    }
    #[ntex::test]
    async fn print_preview() {
        run_case(
            super::super::common::print_preview(),
            "gallery",
            &[("press", 1), ("gallery", 0)],
        )
        .await
    }
}
