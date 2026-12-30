use std::path::PathBuf;

use serde_json::json as sjson;
pub(super) use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value as SonicValue};

pub(super) use crate::testkit::{
    mock_subgraphs::mock_subgraphs, ClientResponseExt, TestRouter, TestSubgraphs,
};

/// Reasonable default max that should not be exceeded by any of these
/// tests; individual cases lower it to assert rejection paths.
pub(super) const MAX_COST: u64 = 10_000_000;

pub(super) fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("demand_control")
        .join(name)
}

pub(super) fn read_fixture(name: &str) -> String {
    std::fs::read_to_string(fixture_path(name))
        .unwrap_or_else(|e| panic!("must read fixture {name}: {e}"))
}

/// A fixture identifies a schema, an operation and the canned subgraph
/// responses to feed to the mock harness.
#[derive(Clone)]
pub(super) struct Fixture {
    pub(super) schema_file: &'static str,
    pub(super) query_file: &'static str,
    pub(super) subgraphs: serde_json::Value,
}

pub(super) fn radio_highlights() -> Fixture {
    Fixture {
        schema_file: "radio_schema.graphql",
        query_file: "radio_highlights.graphql",
        subgraphs: sjson!({
            "radio": { "query": { "station": {
                "onAir": {"__typename": "Interview", "title": "Night Shift", "guest": "Luz"},
                "editorsPick": {
                    "__typename": "Roundup",
                    "clips": [
                        {"__typename": "Interview", "title": "First Light"},
                        {"__typename": "Interview", "title": "High Tide"}
                    ]
                }
            }}}
        }),
    }
}

pub(super) fn archive_episode() -> Fixture {
    Fixture {
        schema_file: "radio_schema.graphql",
        query_file: "archive_episode.graphql",
        subgraphs: sjson!({"radio": {"mutation": {"archiveEpisode": true}}}),
    }
}

pub(super) fn hike_effort() -> Fixture {
    Fixture {
        schema_file: "hiking_schema.graphql",
        query_file: "hike_effort.graphql",
        subgraphs: sjson!({
            "trips": {
                "query": { "hikes": [
                    {"__typename": "Hike", "code": "AM", "route": {"__typename": "Trail", "slug": "ridge"}},
                    {"__typename": "Hike", "code": "PM", "route": {"__typename": "Trail", "slug": "lake"}}
                ]},
                "entities": [
                    {
                        "__typename": "Hike", "code": "AM",
                        "route": {"__typename": "Trail", "slug": "ridge", "segments": [{"climb": 90}, {"climb": 40}]},
                        "effort": {"minutes": 75}
                    },
                    {
                        "__typename": "Hike", "code": "PM",
                        "route": {"__typename": "Trail", "slug": "lake", "segments": [{"climb": 10}]},
                        "effort": {"minutes": 25}
                    }
                ]
            },
            "terrain": { "entities": [
                {"__typename": "Trail", "slug": "ridge", "segments": [{"climb": 90}, {"climb": 40}]},
                {"__typename": "Trail", "slug": "lake", "segments": [{"climb": 10}]}
            ]}
        }),
    }
}

pub(super) fn trail_maps() -> Fixture {
    Fixture {
        schema_file: "hiking_schema.graphql",
        query_file: "trail_maps.graphql",
        subgraphs: sjson!({
            "trips": { "query": { "hikes": [
                {"code": "A", "route": {"__typename": "Trail", "slug": "lake"}},
                {"code": "B", "route": {"__typename": "Trail", "slug": "ridge"}},
                {"code": "C", "route": {"__typename": "Trail", "slug": "lake"}}
            ]}},
            "terrain": {
                "query": {"nearbyTrails": [{"slug": "creek", "map": {"scale": 5000}}]},
                "entities": [
                    {"__typename": "Trail", "slug": "lake", "map": {"scale": 10000}},
                    {"__typename": "Trail", "slug": "ridge", "map": {"scale": 25000}}
                ]
            }
        }),
    }
}

pub(super) fn print_preview() -> Fixture {
    Fixture {
        schema_file: "print_shop_schema.graphql",
        query_file: "print_preview.graphql",
        subgraphs: sjson!({
            "press": {"query": {"proof": {"ink": 8, "finish": "MATTE"}}},
            "gallery": { "query": {
                "portfolio": {
                    "featured": [{"caption": "Dusk"}],
                    "archive": {"prints": [{"caption": "Fern"}, {"caption": "Pine"}]}
                },
                "reprints": [{"caption": "Wave"}, {"caption": "Mist"}],
                "samples": [{"colors": ["red", "blue"]}, {"colors": ["black"]}]
            }}
        }),
    }
}

/// One movie, two movies in a list, or two theaters showing three movies between them,
/// each movie with a rating in another subgraph. `query_file` picks which of those the
/// entity fetch for `rating` extends.
pub(super) fn federated_movies(query_file: &'static str) -> Fixture {
    let movie = |id: &str| sjson!({"__typename": "Movie", "id": id, "title": format!("Movie{id}")});
    Fixture {
        schema_file: "federated_movies_schema.graphql",
        query_file,
        subgraphs: sjson!({
            "movies": {
                "query": {
                    "movie": movie("1"),
                    "movies": [movie("1"), movie("2")],
                    "featuredMovies": [movie("1"), movie("2"), movie("3")],
                    "recentMovies": [movie("1"), movie("2")],
                    "theaters": [
                        {"name": "Theater1", "movies": [movie("1"), movie("2")]},
                        {"name": "Theater2", "movies": [movie("3")]},
                    ]
                }
            },
            "ratings": {
                "entities": [
                    {"__typename": "Movie", "id": "1", "rating": 4.5},
                    {"__typename": "Movie", "id": "2", "rating": 3.0},
                    {"__typename": "Movie", "id": "3", "rating": 5.0},
                ]
            }
        }),
    }
}

/// Expected subgraph call counts when the request is accepted and fully executed.
pub(super) fn expected_call_counts(fixture: &Fixture) -> &'static [(&'static str, usize)] {
    match fixture.query_file {
        "radio_highlights.graphql" | "archive_episode.graphql" => &[("radio", 1)],
        "hike_effort.graphql" => &[("terrain", 1), ("trips", 2)],
        "trail_maps.graphql" => &[("terrain", 2), ("trips", 1)],
        "print_preview.graphql" => &[("press", 1), ("gallery", 1)],
        "federated_movies_single_query.graphql"
        | "federated_movies_list_query.graphql"
        | "federated_movies_assumed_size_query.graphql"
        | "federated_movies_slicing_argument_query.graphql"
        | "federated_movies_nested_lists_query.graphql" => &[("movies", 1), ("ratings", 1)],
        other => panic!("expected_call_counts: unknown fixture {other}"),
    }
}

/// The GraphQL response body, cost headers and per-subgraph request counts
/// collected from the mock harness.
pub(super) struct RunOutcome {
    pub(super) json: SonicValue,
    pub(super) call_counts: std::collections::BTreeMap<String, usize>,
    pub(super) cost_estimated: Option<u64>,
    pub(super) cost_actual: Option<u64>,
}

/// Starts the mock subgraphs and a router with the given `demand_control`
/// configuration, then executes the fixture operation.
pub(super) async fn run_fixture(fixture: &Fixture, demand_control_yaml: &str) -> RunOutcome {
    let schema_path = fixture_path(fixture.schema_file);
    let query = read_fixture(fixture.query_file);

    let subgraphs = TestSubgraphs::builder()
        .with_on_request(mock_subgraphs(fixture.subgraphs.clone()))
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
            supergraph:
                source: file
                path: "{schema}"
            demand_control:
{dc}
            "#,
            schema = schema_path.to_string_lossy(),
            dc = indent_block(demand_control_yaml, "                    "),
        ))
        .build()
        .start()
        .await;

    let res = router.send_graphql_request(&query, None, None).await;
    let cost_estimated = res.cost_header("x-cost-estimated");
    let cost_actual = res.cost_header("x-cost-actual");
    let json = res.json_body().await;

    let mut call_counts = std::collections::BTreeMap::new();
    if let Some(map) = fixture.subgraphs.as_object() {
        for name in map.keys() {
            let count = subgraphs
                .get_requests_log(name)
                .map(|log| log.len())
                .unwrap_or(0);
            call_counts.insert(name.clone(), count);
        }
    }

    RunOutcome {
        json,
        call_counts,
        cost_estimated,
        cost_actual,
    }
}

fn indent_block(block: &str, prefix: &str) -> String {
    block
        .lines()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Asserts the response was accepted (no top-level GraphQL errors and
/// `data` is present and non-null).
pub(super) fn assert_accepted(json: &SonicValue, label: &str) {
    let errors = json.get("errors");
    assert!(
        errors.is_none()
            || errors
                .unwrap()
                .as_array()
                .map(|a| a.is_empty())
                .unwrap_or(true),
        "[{label}] expected no top-level errors but got: {json}"
    );
    assert!(
        json.get("data").is_some_and(|d| !d.is_null()),
        "[{label}] expected data to be present and non-null: {json}"
    );
}

pub(super) fn assert_rejected_estimated(json: &SonicValue, label: &str) {
    let code = json["errors"][0]["extensions"]["code"].as_str();
    assert_eq!(
        code,
        Some("COST_ESTIMATED_TOO_EXPENSIVE"),
        "[{label}] expected COST_ESTIMATED_TOO_EXPENSIVE rejection: {json}"
    );
}

/// Asserts the `X-Cost-Estimated` and `X-Cost-Actual` response headers match
/// the expected costs exactly.
pub(super) fn assert_cost(
    outcome: &RunOutcome,
    label: &str,
    expected_estimated: f64,
    expected_actual: f64,
) {
    let est = outcome
        .cost_estimated
        .unwrap_or_else(|| panic!("[{label}] missing X-Cost-Estimated header"))
        as f64;
    let act = outcome
        .cost_actual
        .unwrap_or_else(|| panic!("[{label}] missing X-Cost-Actual header")) as f64;
    assert_eq!(
        est, expected_estimated,
        "[{label}] estimated cost drift (expected={expected_estimated}, ours={est})"
    );
    assert_eq!(
        act, expected_actual,
        "[{label}] actual cost drift (expected={expected_actual}, ours={act})"
    );
}

/// Checks the number of requests to each subgraph. This catches missing
/// or duplicated fetches that cost assertions alone would miss.
pub(super) fn assert_call_counts(outcome: &RunOutcome, label: &str, expected: &[(&str, usize)]) {
    for (subgraph, count) in expected {
        let actual = outcome.call_counts.get(*subgraph).copied().unwrap_or(0);
        assert_eq!(
            actual, *count,
            "[{label}] subgraph_call_count.{subgraph} drift \
             (expected={count}, ours={actual}); full counts: {:?}",
            outcome.call_counts
        );
    }
}

/// Emits one `#[ntex::test]` per fixture, calling the given async
/// `run_case(fixture)` body.
macro_rules! parametric_per_fixture {
    () => {
        #[ntex::test]
        async fn radio_highlights() {
            run_case(super::super::common::radio_highlights()).await
        }
        #[ntex::test]
        async fn archive_episode() {
            run_case(super::super::common::archive_episode()).await
        }
        #[ntex::test]
        async fn hike_effort() {
            run_case(super::super::common::hike_effort()).await
        }
        #[ntex::test]
        async fn trail_maps() {
            run_case(super::super::common::trail_maps()).await
        }
        #[ntex::test]
        async fn print_preview() {
            run_case(super::super::common::print_preview()).await
        }
    };
}
pub(super) use parametric_per_fixture;
