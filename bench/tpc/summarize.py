#!/usr/bin/env python3
"""bench/tpc helpers.

  summarize.py row <run dir>        one JSON line for results.jsonl
  summarize.py table <results.jsonl> markdown medians + spread per config
  perf script | summarize.py fold          folded stacks (`root;...;leaf count`)
  summarize.py categories < folded         CPU split by area, syscalls and their callers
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


def frame_name(sym, dso):
    """Short frame name for folded stacks: owner path plus method, no generics, no offset.
    Kernel frames get a `[k]` suffix, frames perf couldn't resolve keep their dso."""
    if "kernel" in dso or dso.startswith("[") and dso != "[unknown]":
        return re.sub(r"\+0x[0-9a-f]+$", "", sym) + "[k]"
    if sym == "[unknown]":
        return f"[unknown {dso.rsplit('/', 1)[-1]}]"
    name = owner(sym)
    clean = re.sub(r"\+0x[0-9a-f]+$", "", sym)
    if clean.startswith("<") and ">::" in clean:
        name += "::" + clean.rsplit(">::", 1)[1]
    return name.replace(";", ",")


def fold(stream, sample_path=None):
    """perf script -> `root;...;leaf count`, one line per unique stack. Optionally keeps the
    first 400 raw lines, to see perf's exact format when a category looks off."""
    stacks = Counter()
    frames = []
    sample = open(sample_path, "w") if sample_path else None

    def flush():
        if frames:
            stacks[";".join(reversed(frames))] += 1
            frames.clear()

    for n, line in enumerate(stream):
        if sample and n < 400:
            sample.write(line)
        if not line.strip():
            flush()
        elif line[0] in " \t":
            # the dso in the trailing parens never has parens itself, symbols can (`<T, ()>`)
            m = re.match(r"\s+[0-9a-f]+\s+(.*)\s+\(([^()]*)\)\s*$", line)
            if m:
                frames.append(frame_name(m.group(1), m.group(2)))
        else:
            flush()
    flush()
    for stack, c in stacks.most_common():
        print(f"{stack} {c}")


def categorize(name):
    if name.endswith("[k]"):
        return "kernel"
    for cat, rx in COMPILED:
        if rx.search(name):
            return cat
    return "other"


def categories(stream):
    """Reads folded stacks. A sample belongs to the nearest frame, from the leaf up, that
    matches a category: inlined helpers (`push`, `as_ref`, `poll_read`) match nothing."""
    near_c, incl_c, sys_c, kfn_c = Counter(), Counter(), Counter(), Counter()
    callers, unmatched = defaultdict(Counter), Counter()
    total = 0
    for line in stream:
        stack, _, count = line.rstrip("\n").rpartition(" ")
        if not stack:
            continue
        c = int(count)
        total += c
        frames = stack.split(";")[::-1]  # leaf first
        cats = [categorize(f) for f in frames]
        mine = next((x for x in cats if x != "other"), "other")
        near_c[mine] += c
        incl_c.update({x: c for x in set(cats)})
        if mine == "kernel":
            sc = next((m for f in frames if (m := KERNEL_SYSCALL.search(f))), None)
            name = next(g for g in sc.groups() if g) if sc else "irq/other"
            sys_c[name] += c
            kfn_c[frames[0]] += c
            # who made the syscall: nearest user frame with a category
            user = [(f, x) for f, x in zip(frames, cats) if x != "kernel"]
            who = next((f"{x}: {f}" for f, x in user if x != "other"),
                       user[0][0] if user else "(no user frames)")
            callers[name][who] += c
        elif mine == "other":
            unmatched[" <- ".join(frames[:3])] += c
    if not total:
        print("no samples")
        return
    pct = lambda n: f"{n * 100 / total:5.1f}"
    print(f"{total} samples\n\ncategory          nearest%   inclusive%")
    for name in [n for n, _ in CATEGORIES] + ["kernel", "other"]:
        print(f"{name:16}   {pct(near_c[name])}      {pct(incl_c[name])}")
    print("\nkernel time by syscall (% of all samples), with its top user-space callers")
    for name, n in sys_c.most_common(10):
        print(f"  {name:24} {pct(n)}")
        for who, k in callers[name].most_common(3):
            print(f"      {pct(k)}  {who[:150]}")
    print("\nkernel time by function (% of all samples)")
    for name, n in kfn_c.most_common(15):
        print(f"  {name:40} {pct(n)}")
    print("\nuncategorized samples, top leaf frames (to fix the categories)")
    for name, n in unmatched.most_common(15):
        print(f"  {pct(n)}  {name[:200]}")


if __name__ == "__main__":
    cmd = sys.argv[1] if len(sys.argv) > 1 else ""
    if cmd == "row":
        row(sys.argv[2])
    elif cmd == "table":
        table(sys.argv[2])
    elif cmd == "fold":
        fold(sys.stdin, sys.argv[2] if len(sys.argv) > 2 else None)
    elif cmd == "categories":
        categories(sys.stdin)
    else:
        print(__doc__)
        sys.exit(1)
