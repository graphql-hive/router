use std::path::Path;
use std::process::Command;

#[test]
fn graph_shows_synthetic_connector_subgraphs() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../router/src/query_planner/tests/fixtures/connectors/inventory/supergraph.graphql");
    let output = Command::new(env!("CARGO_BIN_EXE_qp-dev-cli"))
        .arg("graph")
        .arg(fixture)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let graph = String::from_utf8(output.stdout).unwrap();
    assert!(graph.contains("Query/rest_Query_stock_0"), "{graph}");
    assert!(!graph.contains("\"Query/rest\""), "{graph}");
}
