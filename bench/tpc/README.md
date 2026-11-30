# Thread-per-core POC benchmarks

Question: can we cut the CPU cost of one GraphQL request (runtime, I/O model, worker
placement) without hurting correctness, latency, memory or operational simplicity?

Everything here is an experiment. The router changes are env knobs that do nothing unless set
(`bin/router/src/bench_knobs.rs`).

## Pieces

- `../replay-subgraph`: serves recorded subgraph responses from memory, so the router is
  the bottleneck, not the subgraphs.
- `workloads/`: `small` (one fetch), `large` (one fetch, ~3.4 MB response). `federation`,
  `h1tls` and `h2` use `bench/operation.graphql`, the existing realistic federation query.
  ntex has no plaintext HTTP/2 (it only picks h2 through TLS ALPN), so `h2` runs over TLS
  (few connections, many streams) and `h1tls` is the same query over HTTP/1.1 + TLS. Compare
  h2 with h1tls, not with federation, or the TLS cost reads as an h2 cost.
- `tpc.sh`: build / record / run / profile / env.
- `summarize.py`: per-run rows, the summary table, and the CPU-by-area split of profiles.

## Variants (`VARIANTS=...`)

| name | client | balancing | affinity |
|---|---|---|---|
| A0 | shared | round robin (today) | none (today) |
| A1 | per worker | round robin | none |
| LL | per worker | least loaded | none |
| RR_PIN | per worker | round robin | core |
| LL_PIN | per worker | least loaded | core |
| ICPU_PIN | per worker | incoming CPU (`SO_INCOMING_CPU`) | core |

`SO_REUSEPORT` (`HIVE_BENCH_LOAD_BALANCING=reuseport`) is not in the list: ntex only
supports it on its own neon runtimes (polling / io_uring). On the Tokio build it logs a
warning and falls back to the accept thread. It comes with the runtime experiment.

## Running on Linux

Needs: Rust toolchain, `wrk`, `oha` (`cargo install oha`), `jq`, `python3`, `perf`, `taskset`.

```bash
# perf counters + syscall tracepoint without root
sudo sysctl kernel.perf_event_paranoid=-1
sudo sysctl kernel.kptr_restrict=0          # kernel symbol names in profiles
sudo chmod -R a+rx /sys/kernel/tracing /sys/kernel/debug 2>/dev/null || true

bench/tpc/tpc.sh build          # PROFILE=release for final numbers
bench/tpc/tpc.sh record         # needs the real bench subgraphs, built by `build`
```

Pick CPUs so the router, the replay subgraph and the load generator never share a physical
core. Router CPUs should be one logical CPU per physical core (`lscpu -e` shows the CORE
column). Example for a 16-core / 32-thread box where CPU n and n+16 are siblings:

```bash
export ROUTER_CPUS=2,3,4,5,6,7,8,9 SUBGRAPH_CPUS=10-12 LOADGEN_CPUS=13-15,29-31
bench/tpc/tpc.sh run            # A0 vs A1, workers 1 and 4, 4 workloads, 5 reps
bench/tpc/tpc.sh profile        # separate pass: perf record, CPU split by area
```

Knobs: `VARIANTS`, `WORKERS`, `WORKLOADS`, `REPS`, `DURATION`, `WARMUP`, `CONNECTIONS`,
`H2_CONNECTIONS`, `H2_STREAMS`, `LATENCY_FRACTION`. Reps are interleaved across variants so
drift hits all of them.

Phase 4 run:

```bash
VARIANTS="A1 LL RR_PIN LL_PIN ICPU_PIN" WORKERS="2 4 8" bench/tpc/tpc.sh run
```

Results land in `bench/tpc/results/<host>-<time>/`: `env.txt`, `results.jsonl`,
`summary.md`, `runs/*` (raw logs) and `profiles/*` (text reports, the perf.data is deleted).
Commit that directory and push.

## What each run measures

1. Saturation pass (wrk for HTTP/1, validated by `bench/wrk.lua`; oha for h2). `perf stat`
   attaches to the router after `WARMUP` for `DURATION` seconds: task-clock, cycles,
   instructions, cache misses, context switches, migrations, syscalls. Per-request values
   divide by `rps * DURATION`. Per-thread CPU comes from `/proc/<pid>/task`, connections per
   worker from ntex's own server metrics.
2. Fixed-rate pass at `LATENCY_FRACTION` of the measured max, with oha and latency
   correction: p50 / p95 / p99 / p99.9. Latency at saturation is mostly queueing, so it is
   not reported from pass 1.
3. Peak RSS (`VmHWM`).

`profile` is separate so sampling overhead never touches the numbers above.

## Findings so far (macOS, smoke-test only)

### LeastLoaded leaving a worker idle (see #1921)

The cause is in ntex-server 4.6.3, `balance.rs`. LeastLoaded is "power of two choices": pick
two random workers and compare them, by **utilization first** (an average over ~250 ms,
resampled at most every 10 ms), and by open connections only when utilization differs by
less than 10%.

So a worker that was busy just before a burst of new connections loses every comparison
it's part of. Its utilization can't drop within the burst, and the connection counts that
would correct this are never looked at. With keep-alive clients (wrk, other routers, most
load balancers) the connections stay where they landed, so the worker stays idle.

Reproduced (4 workers): one connection loads one worker for 2 s, then 64 connections open.

| balancing | gap before burst | connections per worker |
|---|---|---|
| least loaded | 0 s | 23, **3**, 21, 22 |
| least loaded | 1 s | 19, 16, 16, 19 |
| round robin | 0 s | 18, 18, 17, 17 |

It's an accounting problem, not something inherent to the algorithm. Connections sent in
the current window aren't counted against a worker's utilization, and utilization outranks
connection count. Possible upstream fix: count connections handed out in the current sample
window into the load, or compare load first when both workers are below saturation.
Round robin (what the router ships) avoids it for connection storms. It still can't help
with uneven work per connection, e.g. one h2 connection carrying many streams.

### Verified facts (ntex 4.11.1, ntex-net 4.13.1, ntex-server 4.6.3)

- The `tokio` feature takes priority over everything; neon is picked only without `tokio` and
  `compio`. One reactor per build, not per subsystem.
- Without a neon feature, a Linux neon build tries io_uring and falls back to polling.
- ntex already does topology-aware pinning (`Affinity::Core` is its default: one physical
  core per worker, NUMA / L3 / P-core aware, respects the process affinity mask), plus
  `IncomingCpu` (`SO_INCOMING_CPU`) and `Reuseport` balancing. The router turns pinning off
  on purpose (`lib.rs`: cgroup quotas, several servers and pods starting on the same cores).
- Subgraph calls use hyper-util's legacy client with `TokioExecutor` / `TokioTimer` /
  `TokioIo`. They only work while the worker thread is inside a Tokio runtime, which is the
  case only for the `tokio` build.
