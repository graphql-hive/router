#[cfg(test)]
mod demand_control_parity_tests {
    use super::super::common::*;

    /// Checks the estimate used for the acceptance boundary without starting subgraphs.
    /// With a maximum of zero, the router must reject the operation and report its
    /// estimated cost in the response header.
    async fn assert_estimated_cost_parity(fixture: Fixture, expected_cost: u64) {
        let schema_path = fixture_path(fixture.schema_file);
        let query_fixture = fixture.query_file;
        let query = read_fixture(query_fixture);

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: "{schema}"
                demand_control:
                    enabled: true
                    operation_cost:
                      max: 0
                      mode: enforce
                      expose_headers:
                        estimated: true
                        actual: true
                        max: true
                    subgraphs_budget:
                      mode: enforce
                    default_list_size:
                      all: 10
                "#,
                schema = schema_path.to_string_lossy(),
            ))
            .build()
            .start()
            .await;

        let res = router.send_graphql_request(&query, None, None).await;
        let json = res.json_body().await;

        assert_eq!(
            json["errors"][0]["extensions"]["code"].as_str(),
            Some("COST_ESTIMATED_TOO_EXPENSIVE"),
            "expected COST_ESTIMATED_TOO_EXPENSIVE rejection for {query_fixture}, got: {json}"
        );
        assert_eq!(
            json["errors"][0]["message"].as_str(),
            Some("Operation estimated cost exceeds max cost")
        );
        assert_eq!(
            res.cost_header("x-cost-estimated"),
            Some(expected_cost),
            "estimated cost parity drift for {query_fixture}"
        );
    }

    // at the acceptance boundary: station, broadcast, highlight and ten clips
    #[ntex::test]
    async fn estimated_cost_parity_radio_highlights() {
        assert_estimated_cost_parity(radio_highlights(), 13).await;
    }

    // only the mutation base cost applies to a boolean result
    #[ntex::test]
    async fn estimated_cost_parity_archive_episode() {
        assert_estimated_cost_parity(archive_episode(), 10).await;
    }

    // ten hikes with routes, ten trails with ten segments each, ten hikes with effort
    #[ntex::test]
    async fn estimated_cost_parity_hike_effort() {
        assert_estimated_cost_parity(hike_effort(), 20 + 110 + 20).await;
    }

    // ten hike/route pairs plus ten trail/map pairs in each terrain fetch
    #[ntex::test]
    async fn estimated_cost_parity_trail_maps() {
        assert_estimated_cost_parity(trail_maps(), 20 + 20 + 20).await;
    }

    // proof: field, argument, input, dpi, object, enum and scalar
    // gallery: two inputs, two containers, two lists of three, two codes and four samples
    #[ntex::test]
    async fn estimated_cost_parity_print_preview() {
        let proof = 2 + 3 + 1 + 5 + 7 + 11 + 13;
        let gallery = 2 + 2 + 2 * 3 + 2 + 4;
        assert_estimated_cost_parity(print_preview(), proof + gallery).await;
    }
}
