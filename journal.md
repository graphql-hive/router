# Hive Router Fast engineering journal

## 2026-12-20 — Baseline and constraints

The reference for this refactoring work is `194e801c` on
`kamil-fast-port-perf-improvements`. It includes eight performance commits
starting after `1c03be91`. The goal is to make the implementation easier to
change safely while preserving throughput, CPU cost per request, and latency.

All comparisons below use standard release builds, no PGO, execution limit 64,
entity reuse and subgraph deduplication enabled. On the Ryzen 9 9950X the two
HTTP workers are individually pinned to CPUs 0 and 4 by the benchmark runner.
k6 uses `1-3,17-19` and the Hot Chocolate 16.8.0 subgraphs use `8-15,24-31`.
Worker pinning is external. It reduced p95 from 3.994 to 2.988 ms in the
original placement experiment. The separate local `BENCHMARKS.md` contains
the gateway comparison.

## First refactoring pass

`leanSafe` added checked arena offsets, removed the entity cache's `unwrap`,
borrowed static HTTP executors and made field-writing eligibility explicit.
`integratedA` also includes the first four-agent implementation pass: typed
field payloads, shared writer logic, one layout mask algorithm, explicit
entity sources, checked arena growth and consolidated fetch completion.
These names identify saved binaries and source snapshots, not Git commits.

The integrated build passed 1,863 tests, the Node addon compile check, and
27 byte-for-byte response comparisons. The earlier linker failure on temporary
storage was resolved by building on disk.

### Measurements

Each comparison ran reference, candidate, candidate, reference, sequentially.
Each row reports the arithmetic mean for two rounds per version. Percentiles
are means of per-round percentiles. CPU time is estimated from router process
ticks during the measurement interval. All requests passed the benchmark checks.

| Candidate | Scenario | RPS ref → candidate | p95 ms ref → candidate | CPU µs/request ref → candidate |
|---|---|---:|---:|---:|
| `leanSafe` | Constant | 23,025 → 22,978 | 3.013 → 3.062 | 81.91 → 81.62 |
| `leanSafe` | Constant-latency | 5,166 → 5,124 | 10.985 → 11.195 | 89.59 → 89.33 |
| `leanSafe` | Burst | 19,491 → 20,204 | 25.168 → 24.604 | 100.63 → 96.91 |
| `integratedA` | Constant | 23,244 → 23,033 | 2.981 → 3.005 | 80.88 → 81.60 |
| `integratedA` | Constant-latency | 5,118 → 5,142 | 11.227 → 11.097 | 89.91 → 90.03 |
| `integratedA` | Burst | 19,738 → 20,110 | 25.168 → 24.509 | 99.25 → 97.02 |

Constant throughput fell 0.91% in the first integrated comparison. Reversing
the order gave 22,859 → 23,140 RPS (+1.23%), p95 3.034 → 3.005 ms and CPU
82.68 → 80.85 µs/request. Across both orders (four rounds per binary), the
means were 23,052 → 23,086 RPS (+0.15%), median 1.993 → 1.991 ms, p95
3.007 → 3.005 ms and CPU 81.78 → 81.23 µs/request. The initial slowdown did
not reproduce. All eight rounds passed. These results apply to `integratedA`.

## Second review and implementation pass

Four Claude Opus 5.5 reviewers looked at the performance branch and the broader
fast-port implementation. The follow-up work is divided by responsibility:

- Resolve fixed child layouts during planning and check interface key placement.
- Simplify merge staging, retain overflow protection and distinguish oversized
  responses from malformed JSON.
- Consolidate repeated planning steps and operation selection.
- Share JSON extension handling, including whitespace and persisted queries.

The related `kamil-fast-port` branch has three fixes absent from this branch:
`efc63287`, `faecbbdb`, and `60ad21d6`. Demand-control changes need to account
for those differences. No rebase or change to that branch is part of this pass.
Replacing both schema models is a separate architectural decision.

### Decisions during integration

- Fixed object and list entries now carry their resolved child layout. The
  writer copies inline keys with safe slice operations. A compile-time check
  limits each field entry to 64 bytes. The interface placement review found
  no confirmed duplicate output, so the guard rules stayed unchanged.
- Planning now shares schema choice, operation conversion, masking, fetch
  selection and context checks. Execution retains its deadline and detailed
  errors. Normalization, plugins and demand control use `Doc::operation`.
- Cost formulas hold typed conditions. They resolve synthetic variables while
  compiling the expression, removing the second tree walk and branch cloning.
  Prefixes remain in diagnostic output. A missing variable in a synthetic
  conjunction cannot match either polarity, consistent with the executor.
- Plugin extensions and persisted queries share insertion rules. Both handle
  whitespace and replace an existing `null` extensions value. The plugin
  flag `deduplicate_request` retains its existing inverted meaning: `true`
  bypasses deduplication. Changing that contract needs separate coordination.
- The merge path stages writes only for requests that may need shared copies.
  Staged writes and the per-alias bitmap reuse run buffers. A failed copy
  leaves previous targets unchanged. Arena capacity errors now produce
  `Completion::TooLarge`, which adds a router error and skips the driver's
  JSON reparse. Downstream exhaustive matches on `Completion` need the new
  variant. Boundary tests exercise the limit calculation; they do not
  allocate billions of cells to force a mid-merge overflow.

### Second-pass validation (`integratedB`)

The tested source was committed locally in five steps: planning (`5349a34a`),
cost conditions (`45990255`), transport (`5abb879d`), arena and entity
handling (`d4fcb9e7`), and writers (`5b1209b5`). The combined diff through
`5b1209b5` matches the benchmark snapshot. Only the combined version was
tested and benchmarked.

The standard release build and Node addon check passed. The test run passed
64 GraphQL tools unit tests, 1,831 router unit tests and 37 integration tests
across `fast_exec_conditions`, `fast_exec_edge_cases` and `fast_exec_null_errors`.
Both binaries matched all 27 reference responses byte for byte. The working
tree diff for `bin/router` and `lib` matched the saved build snapshot.

Local artifacts in `/tmp/opencode/hive-study` (SHA-256):

- `serial`: `6e7da689e5301416d8bf3865fbc1059d729e13c0be3f7bfa38fd897129c00c39`
- `integratedB`: `2041f8f2f06be03e5ede96851e4fffcf76cbc844b246523aed04cd705b3a41d5`
- `integratedB.patch`: `a5131db692afba6840b5f52d053affd1f3cd20b5011d141a941ba98e94f2a560`

### Second-pass measurements

The `boundLeanD` series compares `194e801c` → `integratedB` in the same
reference-first order as the initial comparisons.

| Scenario | RPS | Median ms | p95 ms | CPU µs/request | Success |
|---|---:|---:|---:|---:|---:|
| Constant | 23,221 → 23,165 | 1.982 → 1.984 | 2.969 → 2.992 | 81.33 → 81.35 | 100% |
| Constant-latency | 5,141 → 5,138 | 9.513 → 9.520 | 11.108 → 11.115 | 90.70 → 89.26 | 100% |
| Burst | 20,103 → 20,108 | 10.753 → 10.698 | 24.547 → 24.710 | 97.49 → 97.05 | 100% |

Burst throughput was essentially unchanged (+0.02%). Median latency fell
0.52% and process CPU per request fell 0.45%. The p95 rose 0.67%; the two
candidate rounds measured 24.554 and 24.866 ms.

With 4 ms added per subgraph request, throughput and both latency measures
changed by less than 0.1%. CPU per request fell 1.59% and was lower in both
candidate rounds than in either reference round. All 12 rounds passed.

### 2026-12-21 — Constant-load repeat and conclusion

`boundLeanE` ran candidate, reference, reference, candidate. Throughput was
23,170 → 23,205 RPS (+0.15%). Both binaries again matched all 27 responses.
All 16 measured rounds across the three scenarios passed.

Constant load, four rounds per binary across both orders:

| Metric | `194e801c` | `5b1209b5` | Change |
|---|---:|---:|---:|
| Requests/s | 23,195 | 23,185 | −0.04% |
| Median (ms) | 1.9825 | 1.9818 | −0.04% |
| p95 (ms) | 2.9795 | 2.9925 | +0.44% |
| CPU (µs/request) | 81.308 | 81.158 | −0.19% |

The throughput difference changed sign with run order. Mean p95 was slightly
higher in both orders, by 0.013 ms overall. These runs show no material
throughput or CPU regression on this host. They cannot establish equivalence
for other workloads or isolate the effect of any single commit.
