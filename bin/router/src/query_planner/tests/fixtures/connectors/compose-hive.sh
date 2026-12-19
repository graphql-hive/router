#!/bin/sh
set -eu

fixtures=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
composition=$(cd "${HIVE_COMPOSITION:?set HIVE_COMPOSITION to the federation-composition-rs checkout}" && pwd)
cd "$tmp"
mkdir src
cat > Cargo.toml <<EOF
[package]
name = "compose-connectors"
version = "0.0.0"
edition = "2021"

[dependencies]
hive-federation-composition = { path = "$composition/crates/federation-composition" }
serde_yaml = "0.9"
EOF
cat > src/main.rs <<'EOF'
use hive_federation_composition::{compose_services, ServiceDefinition};
use std::{env, fs, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for path in env::args().skip(1) {
        let dir = Path::new(&path).parent().unwrap();
        let fixture = dir.file_name().unwrap().to_str().unwrap();
        let config: serde_yaml::Value = serde_yaml::from_str(&fs::read_to_string(&path)?)?;
        let mut services = Vec::new();
        for (name, graph) in config["subgraphs"].as_mapping().unwrap() {
            let mut sdl = fs::read_to_string(dir.join(graph["schema"]["file"].as_str().unwrap()))?;
            match fixture {
                "inventory" | "library" | "nodes" | "override" | "runtime" => {
                    sdl = sdl.replace("federation/v2.14", "federation/v2.13");
                }
                "nested-key" => sdl = sdl.replace("federation/v2.10", "federation/v2.11"),
                _ => {}
            }
            services.push(ServiceDefinition::new(name.as_str().unwrap(), sdl)
                .with_url(graph["routing_url"].as_str().unwrap()));
        }
        let result = compose_services(&services)?;
        let output = dir.join("supergraph.hive.graphql");
        match result.into_result() {
            Ok(graph) => {
                fs::write(output, format!("{}\n", graph.supergraph_sdl()))?;
                println!("{fixture}: composed");
            }
            Err(failure) => {
                for error in failure.errors() {
                    eprintln!("{fixture}: {error}");
                    assert!(match fixture {
                        "inventory" => error.extensions["code"] == "SATISFIABILITY_ERROR",
                        "reports" => error.message.contains("@cacheTag is not yet supported"),
                        _ => false,
                    });
                }
                assert!(!output.exists(), "stale fixture: {}", output.display());
            }
        }
    }
    Ok(())
}
EOF
cargo run --quiet -- "$fixtures"/*/supergraph.yaml
