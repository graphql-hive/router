#!/usr/bin/env bash
# Thread-per-core POC bench harness. See bench/tpc/README.md.
#
#   bench/tpc/tpc.sh build     build router + replay subgraph (PROFILE, default bench-fast)
#   bench/tpc/tpc.sh record    record canned subgraph responses + expected router responses
#   bench/tpc/tpc.sh run       clean measurement matrix -> $OUT/results.jsonl
#   bench/tpc/tpc.sh profile   one perf record per config -> $OUT/profiles/
#   bench/tpc/tpc.sh env       machine description -> $OUT/env.txt
set -Eeuo pipefail # -E: the ERR trap below also fires inside functions

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd -- "$HERE/../.." && pwd)"
PROFILE="${PROFILE:-bench-fast}"
BIN="${BIN:-$ROOT/target/$PROFILE}"
DATA="$HERE/data"                         # generated, gitignored
OUT="${OUT:-$HERE/results/$(hostname -s)-$(date +%Y%m%d-%H%M%S)}"

# not 4000/4200, other sessions and the default bench use those
ROUTER_PORT="${ROUTER_PORT:-14000}"
REPLAY_PORT="${REPLAY_PORT:-14201}"
REAL_SUBGRAPHS_PORT="${REAL_SUBGRAPHS_PORT:-14200}"

# CPU placement (Linux). Router gets the first N CPUs of ROUTER_CPUS for an N-worker run.
# Put them on distinct physical cores; keep subgraph and load generator off them.
ROUTER_CPUS="${ROUTER_CPUS:-}"            # e.g. 2,3,4,5,6,7,8,9
SUBGRAPH_CPUS="${SUBGRAPH_CPUS:-}"        # e.g. 10-13
LOADGEN_CPUS="${LOADGEN_CPUS:-}"          # e.g. 14-19

# matrix
VARIANTS="${VARIANTS:-A0 A1}"             # see variant_env
WORKERS="${WORKERS:-1 4}"
WORKLOADS="${WORKLOADS:-small federation large h1tls h2}" # h1tls/h2: federation query over TLS
REPS="${REPS:-5}"
DURATION="${DURATION:-20}"                # seconds measured, after WARMUP
WARMUP="${WARMUP:-5}"
CONNECTIONS="${CONNECTIONS:-64}"          # h1 connections
H2_CONNECTIONS="${H2_CONNECTIONS:-4}"     # h2 connections...
H2_STREAMS="${H2_STREAMS:-32}"            # ...times concurrent streams each
LATENCY_FRACTION="${LATENCY_FRACTION:-0.7}" # fixed-rate latency pass at this share of max rps

die() { echo "error: $*" >&2; exit 1; }
is_linux() { [ "$(uname -s)" = Linux ]; }

# ntex only speaks HTTP/2 when TLS negotiates it (ALPN), there is no plaintext h2c.
# h1tls is the same query over HTTP/1.1 + TLS, so h2 can be compared without the TLS cost.
SCHEME=http
set_scheme() { case "$1" in h2|h1tls) SCHEME=https ;; *) SCHEME=http ;; esac; }
router_url() { echo "$SCHEME://127.0.0.1:$ROUTER_PORT$1"; }
expected_file() { case "$1" in h1tls|h2) echo "$DATA/expected-federation.json" ;; *) echo "$DATA/expected-$1.json" ;; esac; }

# ECDSA: an RSA handshake costs ~1.5 ms of router CPU, 64 of them at the start of a run
# queue up and set the p99 of a short run
ensure_cert() {
  [ -f "$DATA/cert-ec.pem" ] && return 0
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 -subj /CN=localhost \
    -addext subjectAltName=IP:127.0.0.1 -keyout "$DATA/key-ec.pem" -out "$DATA/cert-ec.pem" 2> /dev/null
}

# first N entries of a cpu list like "2,3,4" or "2-9"
first_cpus() {
  local list="$1" n="$2"
  # one awk, no head: an early-closed pipe is a SIGPIPE failure under pipefail
  awk -v list="$list" -v n="$n" 'BEGIN {
    c = split(list, parts, ","); out = ""; k = 0
    for (i = 1; i <= c && k < n; i++) {
      r = split(parts[i], ab, "-"); hi = (r == 2) ? ab[2] : ab[1]
      for (x = ab[1] + 0; x <= hi + 0 && k < n; x++) { out = out (k ? "," : "") x; k++ }
    }
    print out
  }'
}

pinned() { # pinned <cpus> cmd...
  local cpus="$1"; shift
  if [ -n "$cpus" ] && is_linux; then exec taskset -c "$cpus" "$@"; else exec "$@"; fi
}

wait_http() { # wait_http <url>
  for _ in $(seq 1 200); do
    curl -kfsS -o /dev/null "$1" 2>/dev/null && return 0
    sleep 0.1
  done
  die "$1 did not come up"
}

wait_port() {
  for _ in $(seq 1 200); do
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 0.1
  done
  die "port $1 did not come up"
}

stop_pid() {
  [ -n "${1:-}" ] || return 0
  kill -TERM "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}

cleanup() { stop_pid "${ROUTER_PID:-}"; stop_pid "${REPLAY_PID:-}"; stop_pid "${REAL_PID:-}"; }
trap cleanup EXIT
# set -e exits silently otherwise
trap 'echo "error: tpc.sh line $LINENO: $BASH_COMMAND" >&2' ERR

# variant -> router config bits + env. Keep each experiment one line here.
variant_env() {
  case "$1" in
    A0) CLIENT_MODE=shared;     VARIANT_ENV="" ;;
    A1) CLIENT_MODE=per_worker; VARIANT_ENV="" ;;
    # Phase 4: balancing and affinity, per-worker client
    LL) CLIENT_MODE=per_worker; VARIANT_ENV="HIVE_BENCH_LOAD_BALANCING=least_loaded" ;;
    RR_PIN) CLIENT_MODE=per_worker; VARIANT_ENV="HIVE_BENCH_AFFINITY=core" ;;
    LL_PIN) CLIENT_MODE=per_worker; VARIANT_ENV="HIVE_BENCH_LOAD_BALANCING=least_loaded HIVE_BENCH_AFFINITY=core" ;;
    ICPU_PIN) CLIENT_MODE=per_worker; VARIANT_ENV="HIVE_BENCH_LOAD_BALANCING=incoming_cpu HIVE_BENCH_AFFINITY=core" ;;
    *) die "unknown variant $1" ;;
  esac
}

write_router_config() { # write_router_config <dir> <workers> <client_mode>
  sed "s|http://0.0.0.0:4200|http://127.0.0.1:$REPLAY_PORT|g" "$ROOT/bench/supergraph.graphql" > "$1/supergraph.graphql"
  cat > "$1/router.config.yaml" <<EOF
supergraph:
  source: file
  path: ./supergraph.graphql
log:
  level: warn
http:
  host: 127.0.0.1
  port: $ROUTER_PORT
  workers: $2
traffic_shaping:
  http_client_mode: $3
EOF
  if [ "$SCHEME" = https ]; then
    cat >> "$1/router.config.yaml" <<EOF
  router:
    tls:
      cert_file: $DATA/cert-ec.pem
      key_file: $DATA/key-ec.pem
EOF
  fi
}

start_router() { # start_router <dir> <cpus> [ENV=V ...]
  local dir="$1" cpus="$2"; shift 2
  local pin=()
  if [ -n "$cpus" ] && is_linux; then pin=(taskset -c "$cpus"); fi
  ( cd "$dir" && exec env ROUTER_CONFIG_FILE_PATH="$dir/router.config.yaml" HIVE_BENCH_SERVER_METRICS=1 "$@" \
      ${pin[@]+"${pin[@]}"} "$BIN/hive_router" ) > "$dir/router.log" 2>&1 &
  ROUTER_PID=$!
  wait_http "$(router_url /readiness)"
}

start_replay() {
  pinned "$SUBGRAPH_CPUS" "$BIN/bench-replay-subgraph" serve "$DATA/replay.json" "127.0.0.1:$REPLAY_PORT" > "$1/replay.log" 2>&1 &
  REPLAY_PID=$!
  wait_port "$REPLAY_PORT"
}

operation_file() {
  case "$1" in
    federation|h1tls|h2) echo "$ROOT/bench/operation.graphql" ;;
    *) echo "$HERE/workloads/$1.graphql" ;;
  esac
}

request_body() { jq -cn --rawfile q "$(operation_file "$1")" '{query: $q}'; }

cmd_build() {
  cargo build --profile "$PROFILE" -p hive-router -p bench-replay-subgraph -p subgraphs
}

# Records what the router asks the subgraphs for each workload, then blows the Large
# products response up to 40k items (~3 MB) so the router has to parse and serialize megabytes.
cmd_record() {
  mkdir -p "$DATA"
  local dir; dir="$(mktemp -d)"
  rm -f "$DATA/replay.json"
  PORT="$REAL_SUBGRAPHS_PORT" "$BIN/subgraphs" > "$dir/subgraphs.log" 2>&1 &
  REAL_PID=$!
  wait_port "$REAL_SUBGRAPHS_PORT"
  "$BIN/bench-replay-subgraph" record "$DATA/replay.json" "127.0.0.1:$REPLAY_PORT" "http://127.0.0.1:$REAL_SUBGRAPHS_PORT" > "$dir/replay.log" 2>&1 &
  REPLAY_PID=$!
  wait_port "$REPLAY_PORT"
  write_router_config "$dir" 1 shared
  start_router "$dir" ""
  for w in small federation large; do
    request_body "$w" | curl -fsS -H 'content-type: application/json' --data-binary @- "$(router_url /graphql)" > /dev/null
  done
  stop_pid "$ROUTER_PID"; ROUTER_PID=""
  stop_pid "$REPLAY_PID"; REPLAY_PID=""
  stop_pid "$REAL_PID"; REAL_PID=""

  python3 - "$DATA/replay.json" <<'PY'
import json, sys
path = sys.argv[1]
m = json.load(open(path))
key = next(k for k in m if k.startswith("/products\n") and "20000" in k)
resp = json.loads(m[key])
items = resp["data"]["topProducts"]
assert items, "large: recorded no products"
big = [dict(items[i % len(items)], upc=f"{items[i % len(items)]['upc']}-{i}") for i in range(40000)]
resp["data"]["topProducts"] = big
m[key] = json.dumps(resp, separators=(",", ":"))
json.dump(m, open(path, "w"))
print(f"replay map: {len(m)} entries, large response {len(m[key]) / 1e6:.1f} MB")
PY

  # expected router responses, served from the replay map this time
  start_replay "$dir"
  start_router "$dir" ""
  for w in small federation large; do
    request_body "$w" | curl -fsS -H 'content-type: application/json' --data-binary @- "$(router_url /graphql)" > "$DATA/expected-$w.json"
    if grep -q '"errors"' "$DATA/expected-$w.json"; then die "$w: router returned errors, see $DATA/expected-$w.json"; fi
    echo "$w: $(wc -c < "$DATA/expected-$w.json") bytes"
  done
  cmp -s "$DATA/expected-federation.json" "$ROOT/bench/expected_response.json" \
    || echo "note: federation response differs from bench/expected_response.json (check before trusting)"
  rm -rf "$dir"
}

cmd_env() {
  mkdir -p "$OUT"
  # best effort: missing files (no cpufreq in VMs, no numactl, ...) must not stop the run
  ( set +e +o pipefail
    echo "date: $(date -u +%FT%TZ)"
    echo "git: $(git -C "$ROOT" rev-parse HEAD) $(git -C "$ROOT" status --porcelain | wc -l | tr -d ' ') dirty files"
    echo "profile: $PROFILE"; grep -A6 "^\[profile.$PROFILE\]" "$ROOT/Cargo.toml" || true
    echo "rustc: $(rustc -vV | tr '\n' ' ')"
    echo "RUSTFLAGS: ${RUSTFLAGS:-}"; cat "$ROOT/.cargo/config.toml" 2>/dev/null | grep -i -A3 'rustflags' || true
    echo "uname: $(uname -a)"
    echo "cpus: ROUTER_CPUS=$ROUTER_CPUS SUBGRAPH_CPUS=$SUBGRAPH_CPUS LOADGEN_CPUS=$LOADGEN_CPUS"
    if is_linux; then
      echo "--- lscpu"; lscpu
      echo "--- lscpu -e"; lscpu -e=CPU,CORE,SOCKET,NODE,CACHE,ONLINE,MAXMHZ
      echo "--- numa"; numactl -H 2>/dev/null || echo "numactl missing"
      echo "--- memory"; free -h
      echo "--- governor"; cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor 2>/dev/null | sort | uniq -c
      echo "--- smt"; cat /sys/devices/system/cpu/smt/active 2>/dev/null
      echo "--- boost"; cat /sys/devices/system/cpu/cpufreq/boost /sys/devices/system/cpu/intel_pstate/no_turbo 2>/dev/null
      echo "--- affinity of this shell"; taskset -pc $$
      echo "--- cgroup"; cat /proc/self/cgroup; cat /sys/fs/cgroup/cpu.max /sys/fs/cgroup/cpuset.cpus.effective 2>/dev/null
      echo "--- perf_event_paranoid"; cat /proc/sys/kernel/perf_event_paranoid
      echo "--- io_uring_disabled"; cat /proc/sys/kernel/io_uring_disabled 2>/dev/null || echo n/a
      echo "--- container"; [ -f /.dockerenv ] && echo docker || echo "no /.dockerenv"
    fi
    echo "--- tools"; for t in wrk oha perf; do ($t --version || $t version) 2>&1 | head -1 || true; done
  ) > "$OUT/env.txt" 2>&1
  echo "wrote $OUT/env.txt"
}

# per-thread "tid comm cpu_ms" for a pid
thread_cpu() {
  local hz; hz="$(getconf CLK_TCK)"
  for t in /proc/"$1"/task/*; do
    [ -r "$t/stat" ] || continue
    # comm can contain spaces, take what is after the closing paren
    awk -v hz="$hz" -v tid="${t##*/}" -v comm="$(cat "$t/comm")" \
      '{ sub(/^.*\) /, ""); print tid "\t" comm "\t" ($12 + $13) * 1000 / hz }' "$t/stat"
  done
}

# fixed rate latency with oha, prints its json summary
oha_run() { # oha_run <workload> <rate|0> <duration>
  local w="$1" rate="$2" d="$3" args=()
  if [ "$w" = h2 ]; then args+=(--http2 -c "$H2_CONNECTIONS" -p "$H2_STREAMS"); else args+=(-c "$CONNECTIONS"); fi
  if [ "$rate" != 0 ]; then args+=(-q "$rate" --latency-correction); fi
  # subshell: pinned execs
  ( pinned "$LOADGEN_CPUS" oha --no-tui --insecure --output-format json -z "${d}s" "${args[@]}" \
    -m POST -H 'content-type: application/json' -d "$(request_body "$w")" \
    "$(router_url /graphql)" )
}

# saturation pass: wrk (h1, validated by wrk.lua) or oha (h2), perf stat on the router meanwhile.
# Writes rps + counters into $1/sat.*
saturate() { # saturate <dir> <workload>
  local dir="$1" w="$2" total=$((WARMUP + DURATION + 1))
  if [ "$w" = h2 ]; then
    oha_run h2 0 "$total" > "$dir/sat.oha.json" &
  else
    BENCH_OPERATION_FILE="$(operation_file "$w")" BENCH_EXPECTED_RESPONSE_FILE="$(expected_file "$w")" \
      pinned "$LOADGEN_CPUS" wrk -t"$(nproc_loadgen)" -c"$CONNECTIONS" -d"${total}s" --latency \
      -s "$ROOT/bench/wrk.lua" "$(router_url /graphql)" > "$dir/sat.wrk.txt" 2>&1 &
  fi
  local lg=$!
  sleep "$WARMUP"
  if is_linux; then
    thread_cpu "$ROUTER_PID" > "$dir/threads.before"
    # requests during the window come from the router's own access count isn't available,
    # so the window's rps is taken from the load generator's whole-run average
    perf stat -x, -o "$dir/perf.csv" \
      -e task-clock,cycles,instructions,cache-references,cache-misses,context-switches,cpu-migrations,raw_syscalls:sys_enter \
      -p "$ROUTER_PID" -- sleep "$DURATION" 2>/dev/null \
      || perf stat -x, -o "$dir/perf.csv" -e task-clock,cycles,instructions,context-switches,cpu-migrations \
           -p "$ROUTER_PID" -- sleep "$DURATION"
    thread_cpu "$ROUTER_PID" > "$dir/threads.after"
  else
    local c0; c0="$(ps -o time= -p "$ROUTER_PID")"
    sleep "$DURATION"
    echo "$c0 $(ps -o time= -p "$ROUTER_PID")" > "$dir/ps_cpu.txt"
  fi
  wait "$lg"
  if [ "$w" = h2 ]; then oha_ok "$dir/sat.oha.json"; fi
  if [ "$w" != h2 ] && grep -qE 'VALIDATION_(STATUS_FAILURES|GRAPHQL_ERRORS|RESPONSE_STRUCTURE_FAILURES)=[1-9]' "$dir/sat.wrk.txt"; then
    die "validation failures in $dir/sat.wrk.txt"
  fi
}

# oha counts failed requests as completed, a broken setup looks fast instead of failing
oha_ok() { # oha_ok <json>
  local rate; rate="$(jq '.summary.successRate' "$1")"
  awk -v r="$rate" 'BEGIN { exit !(r >= 0.999) }' || die "$1: success rate $rate, see its errorDistribution"
}

sat_rps() { # sat_rps <dir> <workload>
  if [ "$2" = h2 ]; then jq '.summary.requestsPerSec' "$1/sat.oha.json"
  else awk '/^Requests\/sec:/ { print $2 }' "$1/sat.wrk.txt"; fi
}

nproc_loadgen() {
  if [ -n "$LOADGEN_CPUS" ]; then first_cpus "$LOADGEN_CPUS" 999 | tr ',' '\n' | wc -l | tr -d ' '
  else echo 4; fi
}

one_run() { # one_run <variant> <workers> <workload> <rep>
  local v="$1" n="$2" w="$3" rep="$4"
  local dir="$OUT/runs/$v-w$n-$w-r$rep"
  mkdir -p "$dir"
  variant_env "$v"
  set_scheme "$w"
  write_router_config "$dir" "$n" "$CLIENT_MODE"
  local cpus=""; [ -n "$ROUTER_CPUS" ] && cpus="$(first_cpus "$ROUTER_CPUS" "$n")"
  start_replay "$dir"
  # shellcheck disable=SC2086
  start_router "$dir" "$cpus" $VARIANT_ENV
  echo "== $v workers=$n $w rep=$rep cpus=${cpus:-any}"

  saturate "$dir" "$w"
  local rps; rps="$(sat_rps "$dir" "$w")"
  local rate; rate="$(awk -v r="$rps" -v f="$LATENCY_FRACTION" 'BEGIN { printf "%d", r * f }')"
  if command -v oha > /dev/null; then oha_run "$w" "$rate" "$DURATION" > "$dir/latency.oha.json"; oha_ok "$dir/latency.oha.json"; fi
  grep -E 'Vm(HWM|RSS)' "/proc/$ROUTER_PID/status" > "$dir/mem.txt" 2>/dev/null || ps -o rss= -p "$ROUTER_PID" > "$dir/mem.txt"

  stop_pid "$ROUTER_PID"; ROUTER_PID=""
  stop_pid "$REPLAY_PID"; REPLAY_PID=""
  printf 'variant=%s\nworkers=%s\nworkload=%s\nrep=%s\ncpus=%s\nenv=%s\nclient_mode=%s\nduration=%s\n' \
    "$v" "$n" "$w" "$rep" "$cpus" "$VARIANT_ENV" "$CLIENT_MODE" "$DURATION" > "$dir/meta.txt"
  python3 "$HERE/summarize.py" row "$dir" >> "$OUT/results.jsonl"
}

cmd_run() {
  [ -f "$DATA/replay.json" ] || die "no replay map, run: $0 record"
  ensure_cert
  if ! command -v oha > /dev/null; then
    is_linux && die "oha missing (cargo install oha)"
    echo "warning: oha missing, skipping h2 and the fixed-rate latency pass" >&2
    WORKLOADS="${WORKLOADS/h2/}"
  fi
  command -v wrk > /dev/null || die "wrk missing"
  is_linux || echo "warning: not Linux, no perf counters / pinning; smoke test only" >&2
  cmd_env
  # interleave reps so drift (thermal, noisy neighbours) spreads over all variants
  for rep in $(seq 1 "$REPS"); do
    for n in $WORKERS; do
      for w in $WORKLOADS; do
        for v in $VARIANTS; do one_run "$v" "$n" "$w" "$rep"; done
      done
    done
  done
  python3 "$HERE/summarize.py" table "$OUT/results.jsonl" | tee "$OUT/summary.md"
}

# One perf record per config, kept apart from the clean runs above.
cmd_profile() {
  [ -f "$DATA/replay.json" ] || die "no replay map, run: $0 record"
  is_linux || die "profile needs Linux perf"
  [ "$(cat /proc/sys/kernel/kptr_restrict)" = 0 ] \
    || die "kernel symbols are hidden, run: sudo sysctl kernel.kptr_restrict=0"
  ensure_cert
  cmd_env
  for n in $WORKERS; do
    for w in $WORKLOADS; do
      for v in $VARIANTS; do
        local dir="$OUT/profiles/$v-w$n-$w"
        mkdir -p "$dir"
        variant_env "$v"
        set_scheme "$w"
        write_router_config "$dir" "$n" "$CLIENT_MODE"
        local cpus=""; [ -n "$ROUTER_CPUS" ] && cpus="$(first_cpus "$ROUTER_CPUS" "$n")"
        start_replay "$dir"
        # shellcheck disable=SC2086
        start_router "$dir" "$cpus" $VARIANT_ENV
        echo "== profile $v workers=$n $w"
        oha_run "$w" 0 $((WARMUP + DURATION + 2)) > /dev/null &
        local lg=$!
        sleep "$WARMUP"
        perf record -e cpu-clock -F 999 -g --call-graph dwarf,16384 -o "$dir/perf.data" -p "$ROUTER_PID" -- sleep "$DURATION" 2> "$dir/perf-record.log"
        perf trace -s -p "$ROUTER_PID" -o "$dir/syscalls.txt" -- sleep 3 2> /dev/null || echo "perf trace unavailable" > "$dir/syscalls.txt"
        wait "$lg"
        stop_pid "$ROUTER_PID"; ROUTER_PID=""
        stop_pid "$REPLAY_PID"; REPLAY_PID=""
        perf report -i "$dir/perf.data" --no-children --sort dso,sym --stdio --percent-limit 0.2 2> /dev/null > "$dir/self.txt"
        perf report -i "$dir/perf.data" --stats 2> /dev/null | grep -iE 'lost|samples' > "$dir/perf-stats.txt" || true
        # folded stacks (one line per unique stack + count) are small enough to commit and can be
        # re-analysed offline; perf.data and the raw script output are hundreds of MB
        perf script -i "$dir/perf.data" 2> /dev/null \
          | python3 "$HERE/summarize.py" fold "$dir/script-sample.txt" | gzip -9 > "$dir/stacks.folded.gz"
        gzip -dc "$dir/stacks.folded.gz" | python3 "$HERE/summarize.py" categories > "$dir/categories.txt"
        rm -f "$dir/perf.data"
        cat "$dir/categories.txt"
      done
    done
  done
}

case "${1:-}" in
  build) cmd_build ;;
  record) cmd_record ;;
  run) cmd_run ;;
  profile) cmd_profile ;;
  env) cmd_env ;;
  *) sed -n '2,9p' "$0"; exit 1 ;;
esac
