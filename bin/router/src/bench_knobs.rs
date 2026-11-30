//! Experiment-only env overrides for the thread-per-core POC (bench/tpc).
//! Not config, not documented, not for production. Unset = today's behavior.
//!
//! - `HIVE_BENCH_AFFINITY`: disabled (default) | cpu | core
//! - `HIVE_BENCH_LOAD_BALANCING`: round_robin (default) | least_loaded | incoming_cpu | reuseport
//! - `HIVE_BENCH_SERVER_METRICS=1`: print ntex's per-worker metrics to stderr when the server stops

use ntex::server::{Affinity, LoadBalancing, Server};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn affinity() -> Affinity {
    match var("HIVE_BENCH_AFFINITY").as_deref() {
        None | Some("disabled") => Affinity::Disabled,
        Some("cpu") => Affinity::Cpu,
        Some("core") => Affinity::Core,
        Some(other) => panic!("HIVE_BENCH_AFFINITY: unknown value {other:?}"),
    }
}

pub fn load_balancing() -> LoadBalancing {
    match var("HIVE_BENCH_LOAD_BALANCING").as_deref() {
        None | Some("round_robin") => LoadBalancing::RoundRobin,
        Some("least_loaded") => LoadBalancing::LeastLoaded,
        Some("incoming_cpu") => LoadBalancing::IncomingCpu,
        Some("reuseport") => LoadBalancing::Reuseport,
        Some(other) => panic!("HIVE_BENCH_LOAD_BALANCING: unknown value {other:?}"),
    }
}

pub fn dump_server_metrics(server: &Server) {
    if var("HIVE_BENCH_SERVER_METRICS").is_some() {
        eprintln!("HIVE_BENCH_SERVER_METRICS {:#?}", server.metrics());
    }
}
