#[cfg(test)]
mod list_size_subgraph_inheritance_changes_estimates_tests {
    use super::super::common::*;

    async fn run_case(
        fixture: Fixture,
        subgraph: &'static str,
        list_size: u64,
        all_list_size: Option<u64>,
        subgraph_list_size: Option<u64>,
        expected_estimated: f64,
        expected_actual: f64,
    ) {
        // The global default list size, plus an optional `subgraph.all.list_size`
        // override, collapse into the new `default_list_size.all`: when both exist,
        // the per-subgraph-all value takes precedence (it applied to all subgraphs).
        let default_all = all_list_size.unwrap_or(list_size);
        let mut default_list_size_block = format!("default_list_size:\n  all: {default_all}\n");
        if let Some(n) = subgraph_list_size {
            default_list_size_block.push_str(&format!("  subgraphs:\n    {subgraph}: {n}\n"));
        }

        let yaml = format!(
            r#"
enabled: true
operation_cost:
  max: {MAX_COST}
  mode: enforce
  expose_headers:
    estimated: true
    actual: true
    max: true
subgraphs_budget:
  mode: enforce
actual_cost_mode: by_subgraph
{default_list_size_block}"#
        );

        let outcome = run_fixture(&fixture, &yaml).await;
        let json = &outcome.json;
        let label = format!(
            "{}_{list_size}_{}_{}",
            fixture.query_file,
            all_list_size
                .map(|n| n.to_string())
                .unwrap_or("null".into()),
            subgraph_list_size
                .map(|n| n.to_string())
                .unwrap_or("null".into()),
        );
        assert_accepted(json, &label);
        assert_cost(&outcome, &label, expected_estimated, expected_actual);
        assert_call_counts(&outcome, &label, expected_call_counts(&fixture));
    }

    // radio estimates three objects plus the clip list
    // the actual cost stays at five for two clips
    #[ntex::test]
    async fn radio_highlights_1_null_null() {
        run_case(radio_highlights(), "radio", 1, None, None, 4.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_1_2_null() {
        run_case(radio_highlights(), "radio", 1, Some(2), None, 5.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_1_null_3() {
        run_case(radio_highlights(), "radio", 1, None, Some(3), 6.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_1_2_3() {
        run_case(radio_highlights(), "radio", 1, Some(2), Some(3), 6.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_10_null_null() {
        run_case(radio_highlights(), "radio", 10, None, None, 13.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_10_2_null() {
        run_case(radio_highlights(), "radio", 10, Some(2), None, 5.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_10_null_3() {
        run_case(radio_highlights(), "radio", 10, None, Some(3), 6.0, 5.0).await
    }
    #[ntex::test]
    async fn radio_highlights_10_2_3() {
        run_case(radio_highlights(), "radio", 10, Some(2), Some(3), 6.0, 5.0).await
    }

    // the hike/route pairs use the trips override, and so does the terrain entity fetch that
    // extends the route of each hike; the terrain root fetch uses the default
    #[ntex::test]
    async fn trail_maps_1_null_null() {
        run_case(trail_maps(), "trips", 1, None, None, 6.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_1_2_null() {
        run_case(trail_maps(), "trips", 1, Some(2), None, 12.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_1_null_3() {
        run_case(trail_maps(), "trips", 1, None, Some(3), 14.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_1_2_3() {
        run_case(trail_maps(), "trips", 1, Some(2), Some(3), 16.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_10_null_null() {
        run_case(trail_maps(), "trips", 10, None, None, 60.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_10_2_null() {
        run_case(trail_maps(), "trips", 10, Some(2), None, 12.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_10_null_3() {
        run_case(trail_maps(), "trips", 10, None, Some(3), 32.0, 12.0).await
    }
    #[ntex::test]
    async fn trail_maps_10_2_3() {
        run_case(trail_maps(), "trips", 10, Some(2), Some(3), 16.0, 12.0).await
    }
}
