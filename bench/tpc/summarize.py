#!/usr/bin/env python3
"""bench/tpc helpers.

  summarize.py row <run dir>        one JSON line for results.jsonl
  summarize.py table <results.jsonl> markdown medians + spread per config
  perf script | summarize.py categories   CPU split by area (self and inclusive)
"""
import json
import re
import statistics
import sys
from collections import Counter, defaultdict
from pathlib import Path


def read_kv(path):
    out = {}
    for line in Path(path).read_text().splitlines():
        k, _, v = line.partition("=")
        out[k] = v
    return out


def perf_counters(path):
    # perf stat -x, : value,unit,event,...
    out = {}
    if not path.exists():
        return out
    for line in path.read_text().splitlines():
        parts = line.split(",")
        if len(parts) < 3 or line.startswith("#"):
            continue
        try:
            out[parts[2]] = float(parts[0])
        except ValueError:
            pass  # <not supported> / <not counted>
    return out


def threads(path):
    out = {}
    if path.exists():
        for line in path.read_text().splitlines():
            tid, comm, ms = line.split("\t")
            out[tid] = (comm, float(ms))
    return out


def worker_metrics(log):
    # Debug dump of ntex ServerMetrics: pull items / active_connections per worker in order
    text = log.read_text(errors="replace") if log.exists() else ""
    dump = text[text.find("HIVE_BENCH_SERVER_METRICS"):] if "HIVE_BENCH_SERVER_METRICS" in text else ""
    return [int(x) for x in re.findall(r"\n\s+items: (\d+),", dump)]


def oha_latency(path):
    if not path.exists():
        return {}
    d = json.loads(path.read_text())
    p = d.get("latencyPercentiles", {})
    ms = lambda k: round(p[k] * 1000, 3) if p.get(k) is not None else None
    return {
        "lat_rps": d.get("summary", {}).get("requestsPerSec"),
        "lat_success": d.get("summary", {}).get("successRate"),
        "p50_ms": ms("p50"), "p95_ms": ms("p95"), "p99_ms": ms("p99"), "p999_ms": ms("p99.9"),
    }


def row(dirpath):
    d = Path(dirpath)
    meta = read_kv(d / "meta.txt")
    workload = meta["workload"]
    if (d / "sat.oha.json").exists():
        rps = json.loads((d / "sat.oha.json").read_text())["summary"]["requestsPerSec"]
    else:
        m = re.search(r"^Requests/sec:\s+([\d.]+)", (d / "sat.wrk.txt").read_text(), re.M)
        rps = float(m.group(1))
    pc = perf_counters(d / "perf.csv")
    r = {**meta, "rps": round(rps, 1)}
    # counters cover the measured window only; requests in it = whole-run rps * window.
    # ponytail: assumes steady state, fine since warmup is excluded from the window
    window_reqs = rps * float(meta["duration"])
    if (d / "ps_cpu.txt").exists():  # macOS smoke runs: only total CPU time
        secs = lambda t: sum(float(x) * 60 ** i for i, x in enumerate(reversed(t.split(":"))))
        a, b = (d / "ps_cpu.txt").read_text().split()
        r["cpu_us_per_req"] = round((secs(b) - secs(a)) * 1e6 / window_reqs, 2)
    if pc:
        per = lambda k: round(pc[k] / window_reqs, 2) if k in pc else None
        r.update({
            "cpu_us_per_req": round(pc["task-clock"] * 1000 / window_reqs, 2) if "task-clock" in pc else None,
            "cycles_per_req": per("cycles"),
            "instr_per_req": per("instructions"),
            "ipc": round(pc["instructions"] / pc["cycles"], 3) if pc.get("cycles") else None,
            "syscalls_per_req": per("raw_syscalls:sys_enter"),
            "ctx_per_req": per("context-switches"),
            "migrations": pc.get("cpu-migrations"),
            "cache_miss_per_req": per("cache-misses"),
        })
    before, after = threads(d / "threads.before"), threads(d / "threads.after")
    if after:
        per_thread = defaultdict(float)
        for tid, (comm, ms) in after.items():
            per_thread[f"{comm}#{tid}"] += ms - before.get(tid, (comm, 0.0))[1]
        busy = {k: round(v) for k, v in sorted(per_thread.items(), key=lambda kv: -kv[1]) if v > 1}
        r["thread_cpu_ms"] = busy
    r["worker_conns"] = worker_metrics(d / "router.log")
    mem = (d / "mem.txt").read_text() if (d / "mem.txt").exists() else ""
    hwm = re.search(r"VmHWM:\s+(\d+)", mem)
    r["rss_peak_mb"] = round(int(hwm.group(1)) / 1024, 1) if hwm else None
    r.update(oha_latency(d / "latency.oha.json"))
    print(json.dumps(r))


METRICS = ["rps", "lat_load", "cpu_us_per_req", "instr_per_req", "cycles_per_req", "ipc", "syscalls_per_req",
           "ctx_per_req", "migrations", "cache_miss_per_req", "p50_ms", "p99_ms", "p999_ms", "rss_peak_mb"]


def table(path):
    groups = defaultdict(list)
    for line in Path(path).read_text().splitlines():
        r = json.loads(line)
        # share of max rps the latency pass really achieved; well below LATENCY_FRACTION means
        # the router fell behind, and its latency is queueing, not service time
        if r.get("lat_rps") and r.get("rps"):
            r["lat_load"] = r["lat_rps"] / r["rps"]
        groups[(r["workload"], int(r["workers"]), r["variant"])].append(r)
    print("median over reps; ± is (max-min)/2/median, in %\n")
    print("| workload | workers | variant | n | " + " | ".join(METRICS) + " | conns/worker |")
    print("|" + "---|" * (len(METRICS) + 5))
    for (w, n, v), rows in sorted(groups.items()):
        cells = []
        for m in METRICS:
            vals = [r[m] for r in rows if r.get(m) is not None]
            if not vals:
                cells.append("–")
                continue
            med = statistics.median(vals)
            spread = (max(vals) - min(vals)) / 2 / med * 100 if med else 0
            cells.append(f"{med:.4g} ±{spread:.1f}%")
        conns = rows[-1].get("worker_conns") or []
        print(f"| {w} | {n} | {v} | {len(rows)} | " + " | ".join(cells) + f" | {conns} |")


# first match wins, checked against the symbol and its dso
CATEGORIES = [
    ("alloc", r"(^|_)mi_|mimalloc|\bmalloc|\bfree\b|realloc|__rust_alloc|__rust_dealloc|__rdl_|jemalloc|\bje_|_int_malloc|_int_free"),
    ("json", r"sonic_rs|serde_json|simd_json|\bryu\b|itoa|serde::de|serde::ser"),
    ("tls", r"^rustls|ntex_tls|^ring::|aws_lc"),
    ("sync", r"futex|pthread_mutex|parking_lot|std::sync::|drop_slow|crossbeam|thread_local::"),
    ("outbound_http", r"\bhyper::|hyper_util|\bh2::|reqwest|HttpClient|connection_age"),
    ("inbound_http", r"ntex_service|ntex_http|ntex::http|ntex_h2|httparse|ntex_io|ntex_codec|ntex::web|ntex_dispatcher|ntex_router"),
    ("reactor_sched", r"tokio::runtime|tokio::io|tokio::net|ntex_rt|ntex_net|\bmio::|polling::|ntex_server|ntex_util|ntex_neon|io_uring"),
    ("graphql_exec", r"hive_router|executor|query_planner|graphql|projection|pipeline"),
    ("std_other", r"core::|alloc::|std::|memcpy|memmove|memset|__memcpy|__memmove"),
]
COMPILED = [(n, re.compile(p)) for n, p in CATEGORIES]
KERNEL_SYSCALL = re.compile(r"__x64_sys_(\w+)|__arm64_sys_(\w+)|__se_sys_(\w+)")


def owner(sym):
    """The path a frame belongs to, without generic arguments: generics name other crates
    (`as_ref<alloc::rc::Rc<ntex::web::..>>`) and would put the frame in the wrong bucket."""
    sym = re.sub(r"\+0x[0-9a-f]+$", "", sym)
    if sym.startswith("<"):  # `<Type as Trait>::method` or `<Type>::method`: the type owns it
        return re.split(r" as |<|>", sym[1:], maxsplit=1)[0]
    return sym.split("<", 1)[0]


def categorize(sym, dso):
    if "kernel" in dso or dso.startswith("[") and dso != "[unknown]":
        return "kernel"
    path = owner(sym)
    for name, rx in COMPILED:
        if rx.search(path):
            return name
    return "other"


def categories(stream):
    self_c, incl_c, sys_c, kfn_c = Counter(), Counter(), Counter(), Counter()
    total = 0
    frames = []

    def flush():
        nonlocal total
        if not frames:
            return
        total += 1
        cats = [categorize(s, d) for s, d in frames]
        # inlined helpers (`push`, `as_ref`, `poll_read`) match nothing, so a sample belongs to
        # the nearest frame from the leaf up that does
        mine = next((c for c in cats if c != "other"), "other")
        if mine == "kernel":
            # attribute kernel time to the syscall it runs under, if any
            sc = next((m for s, _ in frames if (m := KERNEL_SYSCALL.search(s))), None)
            sys_c[next(g for g in sc.groups() if g) if sc else "irq/other"] += 1
            kfn_c[owner(frames[0][0])] += 1
        self_c[mine] += 1
        incl_c.update(set(cats))
        frames.clear()

    for line in stream:
        if not line.strip():
            flush()
            continue
        if line[0] in " \t":
            m = re.match(r"\s+[0-9a-f]+\s+(.*?)\s+\((.*)\)\s*$", line)
            if m:
                frames.append((m.group(1), m.group(2)))
        else:
            flush()
    flush()
    if not total:
        print("no samples")
        return
    print(f"{total} samples\n\ncategory          nearest%   inclusive%")
    for name in [n for n, _ in CATEGORIES] + ["kernel", "other"]:
        print(f"{name:16} {self_c[name] * 100 / total:6.1f}   {incl_c[name] * 100 / total:6.1f}")
    print("\nkernel self time by syscall (% of all samples)")
    for name, c in sys_c.most_common(15):
        print(f"  {name:24} {c * 100 / total:5.1f}")
    print("\nkernel self time by function (% of all samples)")
    for name, c in kfn_c.most_common(20):
        print(f"  {name:40} {c * 100 / total:5.1f}")


if __name__ == "__main__":
    cmd = sys.argv[1] if len(sys.argv) > 1 else ""
    if cmd == "row":
        row(sys.argv[2])
    elif cmd == "table":
        table(sys.argv[2])
    elif cmd == "categories":
        categories(sys.stdin)
    else:
        print(__doc__)
        sys.exit(1)
