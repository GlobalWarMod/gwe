#!/usr/bin/env python3
"""Scaling benchmark for `gwe-headless`: agents x worker threads x repeats.

Runs a matrix of `gwe-headless` configurations (ECS demo bench without
`--level`, and/or the world sim on a real level), parses the numbers the
binary prints (`tick time (ms): avg | p50 | p95 | p99 | max | min`, `total: ...`,
`budget: ...`, `phases (avg ms/tick): ...`, `load: ...`, `counters : ...`)
plus the optional `--profile metrics --metrics-out <json>` zone dump, and
aggregates them per (mode, level, agents, threads):

  * per-group mean / min / max / median across repeats (tick avg, p50, p95,
    max, min, total, ticks/s, budget %, headroom);
  * throughput (`ticks/s`, `agents/s` = agents * ticks/s, `us` per agent-tick);
  * scaling vs `--threads 1` (same mode/level/agents): speedup = t(1)/t(T),
    parallel efficiency = speedup / T (T = actual worker-pool thread count
    reported by the binary; `--threads 0` means "all logical cores" and is
    marked as such), overhead vs 1 thread in ms and % — computed both from
    the mean and from the median of the repeats (the median is the robust
    one on a shared machine; a single contaminated repeat skews the mean);
  * Amdahl serial fraction: free 2-parameter OLS of `1/speedup = a + b*T`
    plus a constrained 1-parameter least-squares fit of
    `1/speedup = s + (1-s)/T` (s, R^2) over the median-based speedups.

`gwe-headless` prints the p99 tick time since plan 51 rec 6 (`TickStats` in
`crates/gwe-headless/src/main.rs`, nearest-rank percentile of the tick
samples); `p99_ms` is `null` only for a binary that predates that field.

Outputs (written to `--outdir`, never into the repository unless you ask for
it): `perf_results.json`, `perf_results.csv` (one row per group),
`perf_runs.csv` (one row per process run), `perf_table.md` (Markdown tables),
plus raw `stdout.txt`, `stderr.txt` and `metrics.json` for every run under
`runs/`.

Usage (from the `gwe` repository root):
  python tools/perf_bench.py --quick
  python tools/perf_bench.py --mode world --levels factory,labx8 \\
      --agents 1000,5000,10000 --threads 1,2,4,8,16,0 --ticks 300 --warmup 30 --repeats 2
  python tools/perf_bench.py --mode world --levels factory --flags "--alife --combat"

Default `--outdir`: `$PI_SCRATCH_DIR/perf-bench` when the environment variable
is set, otherwise `./perf_out` (relative to the current directory). Standard
library only, Python 3.8+, Windows/Linux/macOS.
"""

import argparse
import csv
import datetime
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time

DEFAULT_BINARY_CANDIDATES = (
    "D:/Games/gwe-targets/main/release/gwe-headless.exe",
    "D:/Games/gwe-targets/main/release/gwe-headless",
    "target/release/gwe-headless.exe",
    "target/release/gwe-headless",
)
DEFAULT_ROOT = "D:/Games/GlobalWarRust"

# Binary output formats (crates/gwe-headless/src/main.rs:929-965 demo,
# 1223-1276 world) — keep in sync with the `println!` lines there.
RE_TICK = re.compile(
    r"tick time \(ms\):\s*avg\s+([0-9.]+)\s*\|\s*p50\s+([0-9.]+)\s*\|\s*p95\s+([0-9.]+)\s*\|"
    r"(?:\s*p99\s+([0-9.]+)\s*\|)?\s*max\s+([0-9.]+)\s*\|\s*min\s+([0-9.]+)"
)
RE_TOTAL = re.compile(
    r"total:\s*([0-9.]+)\s*ms for\s+(\d+)\s*ticks\s*\(\s*([0-9.]+)\s*ms/tick overall,\s*"
    r"([0-9.]+)\s*s simulated,\s*([0-9.]+)\s*ticks/s\)"
)
RE_BUDGET = re.compile(
    r"budget:\s*([0-9.]+)\s*ms/tick at\s+(\d+)\s*Hz ->\s*avg\s+([0-9.]+)%\s*"
    r"\(headroom\s+([0-9.]+)x\)(?:,\s*p95\s+([0-9.]+)%)?,\s*max\s+([0-9.]+)%"
)
RE_PHASES = re.compile(r"^phases \(avg ms/tick\):\s*(.+)$")
RE_COMBAT_PHASES = re.compile(r"^combat-phases \(avg ms/tick\):\s*(.+)$")
RE_WORLD_HEADER = re.compile(
    r"gwe-headless: world sim \| level=(\S+) agents=(\d+) ticks=(\d+) @ (\d+) Hz.*?\| (\d+) ECS worker threads"
)
RE_DEMO_HEADER = re.compile(
    r"gwe-headless: (\d+) agents, (\d+) ticks @ (\d+) Hz, (\d+) ECS worker threads"
)
RE_LOAD = re.compile(
    r"^load\s*:\s*read=([0-9.]+) ms \| parse=([0-9.]+) ms \| trimesh_prep=([0-9.]+) ms.*?"
    r"\| body=([0-9.]+) ms \| spawn=([0-9.]+) ms"
)
RE_SPAWN = re.compile(r"^spawn\s*:\s*agents=(\d+) walkable_points=(\d+) waypoints=(\d+)")
RE_COUNTERS = re.compile(r"^counters\s*:\s*(.+)$")
RE_ZONE_ROW = re.compile(
    r"^\s{2}(\S+)\s+(\d+)\s+([0-9.]+)\s+([0-9.]+)\s+([0-9.]+)\s+([0-9.]+)\s+([0-9.]+)\s+([0-9.]+)\s*$"
)
RE_NAV_PATH = re.compile(r"^nav-path\s*:\s*(.+)$")
RE_GOAP = re.compile(r"^goap\s*:\s*(.+)$")

NUM_RE = re.compile(r"^-?[0-9]+(?:\.[0-9]+)?$")


# --------------------------------------------------------------------------- #
# helpers
# --------------------------------------------------------------------------- #


def sha256_of(path):
    try:
        h = hashlib.sha256()
        with open(path, "rb") as fh:
            for chunk in iter(lambda: fh.read(1 << 20), b""):
                h.update(chunk)
        return h.hexdigest()
    except OSError:
        return None


def file_mtime_iso(path):
    try:
        ts = os.path.getmtime(path)
    except OSError:
        return None
    return datetime.datetime.fromtimestamp(ts).isoformat(timespec="seconds")


def parse_int_list(text):
    out = []
    for part in str(text).split(","):
        part = part.strip()
        if not part:
            continue
        out.append(int(part))
    return out


def parse_str_list(text):
    return [p.strip() for p in str(text).split(",") if p.strip()]


def find_binary(explicit):
    """Resolve the gwe-headless binary: --binary, $GWE_HEADLESS, known build
    dirs, then PATH."""
    if explicit:
        return explicit
    env = os.environ.get("GWE_HEADLESS")
    if env:
        return env
    here = os.path.dirname(os.path.abspath(__file__))
    repo = os.path.dirname(here)
    for cand in DEFAULT_BINARY_CANDIDATES:
        for path in (cand, os.path.join(repo, cand)):
            if os.path.isfile(path):
                return path
    found = shutil.which("gwe-headless")
    return found or ""


def default_outdir():
    scratch = os.environ.get("PI_SCRATCH_DIR")
    if scratch:
        return os.path.join(scratch, "perf-bench")
    return os.path.join(os.getcwd(), "perf_out")


def safe_name(text):
    return re.sub(r"[^A-Za-z0-9_.-]+", "_", str(text))


def mean(values):
    vals = [v for v in values if v is not None]
    if not vals:
        return None
    return sum(vals) / float(len(vals))


def median(values):
    vals = sorted(v for v in values if v is not None)
    if not vals:
        return None
    n = len(vals)
    mid = n // 2
    if n % 2:
        return vals[mid]
    return (vals[mid - 1] + vals[mid]) / 2.0


def rnd(value, digits=3):
    if value is None:
        return None
    return round(float(value), digits)


def fmt(value, digits=3):
    if value is None:
        return "—"
    if isinstance(value, str):
        return value
    return ("{:." + str(digits) + "f}").format(float(value))


# --------------------------------------------------------------------------- #
# parsing
# --------------------------------------------------------------------------- #


def parse_phase_line(payload):
    """`sensors 0.119 | planning 0.082 | ... | sum 2.484` -> {name: ms}."""
    out = {}
    for part in payload.split("|"):
        tokens = part.strip().split()
        if len(tokens) != 2:
            continue
        name, value = tokens
        try:
            out[name] = float(value)
        except ValueError:
            continue
    return out


def parse_stdout(text):
    """Extracts the numbers `gwe-headless` prints (see module docstring)."""
    info = {
        "header": {},
        "tick": {},
        "total": {},
        "budget": {},
        "phases": {},
        "combat_phases": {},
        "load": {},
        "spawn": {},
        "counters": {},
        "stdout_zones": [],
    }
    zones_section = False
    for raw in text.splitlines():
        line = raw.rstrip("\r\n")
        if line.startswith("gwe-headless: world sim"):
            m = RE_WORLD_HEADER.search(line)
            if m:
                info["header"] = {
                    "kind": "world",
                    "level": m.group(1),
                    "agents": int(m.group(2)),
                    "ticks": int(m.group(3)),
                    "hz": int(m.group(4)),
                    "pool_threads": int(m.group(5)),
                }
            continue
        if line.startswith("gwe-headless: "):
            m = RE_DEMO_HEADER.search(line)
            if m:
                info["header"] = {
                    "kind": "demo",
                    "level": None,
                    "agents": int(m.group(1)),
                    "ticks": int(m.group(2)),
                    "hz": int(m.group(3)),
                    "pool_threads": int(m.group(4)),
                }
            continue
        if not info["tick"]:
            m = RE_TICK.search(line)
            if m:
                info["tick"] = {
                    "avg_ms": float(m.group(1)),
                    "p50_ms": float(m.group(2)),
                    "p95_ms": float(m.group(3)),
                    # optional: older binaries print no p99
                    "p99_ms": float(m.group(4)) if m.group(4) else None,
                    "max_ms": float(m.group(5)),
                    "min_ms": float(m.group(6)),
                }
                continue
        if not info["total"]:
            m = RE_TOTAL.search(line)
            if m:
                info["total"] = {
                    "total_ms": float(m.group(1)),
                    "ticks": int(m.group(2)),
                    "ms_per_tick_overall": float(m.group(3)),
                    "simulated_s": float(m.group(4)),
                    "ticks_per_s": float(m.group(5)),
                }
                continue
        if not info["budget"]:
            m = RE_BUDGET.search(line)
            if m:
                info["budget"] = {
                    "budget_ms": float(m.group(1)),
                    "hz": int(m.group(2)),
                    "avg_pct": float(m.group(3)),
                    "headroom_x": float(m.group(4)),
                    "p95_pct": float(m.group(5)) if m.group(5) else None,
                    "max_pct": float(m.group(6)),
                }
                continue
        m = RE_PHASES.match(line)
        if m:
            info["phases"] = parse_phase_line(m.group(1))
            continue
        m = RE_COMBAT_PHASES.match(line)
        if m:
            info["combat_phases"] = parse_phase_line(m.group(1))
            continue
        if not info["load"]:
            m = RE_LOAD.match(line)
            if m:
                info["load"] = {
                    "read_ms": float(m.group(1)),
                    "parse_ms": float(m.group(2)),
                    "trimesh_prep_ms": float(m.group(3)),
                    "body_ms": float(m.group(4)),
                    "spawn_ms": float(m.group(5)),
                    "total_ms": sum(float(m.group(i)) for i in range(1, 6)),
                }
                continue
        if not info["spawn"]:
            m = RE_SPAWN.match(line)
            if m:
                info["spawn"] = {
                    "agents": int(m.group(1)),
                    "walkable_points": int(m.group(2)),
                    "waypoints": int(m.group(3)),
                }
                continue
        m = RE_COUNTERS.match(line)
        if m:
            counters = {}
            for token in m.group(1).split():
                if "=" not in token:
                    continue
                key, value = token.split("=", 1)
                if NUM_RE.match(value):
                    counters[key] = float(value) if "." in value else int(value)
            info["counters"] = counters
            continue
        if line.startswith("CPU zones"):
            zones_section = True
            continue
        if zones_section:
            if not line.strip():
                zones_section = False
                continue
            m = RE_ZONE_ROW.match(line)
            if m and m.group(1) not in ("zone",):
                info["stdout_zones"].append(
                    {
                        "name": m.group(1),
                        "calls": int(m.group(2)),
                        "total_ms": float(m.group(3)),
                        "avg_ms": float(m.group(4)),
                        "p50_ms": float(m.group(5)),
                        "p95_ms": float(m.group(6)),
                        "max_ms": float(m.group(7)),
                        "min_ms": float(m.group(8)),
                    }
                )
    return info


def load_metrics_json(path):
    """Reads `--metrics-out` JSON (`gwe-profiler` `to_json`):
    {"meta": {...}, "cpu": [{"name", "calls", "total_ms", "avg_ms", "p50_ms",
    "p95_ms", "max_ms", "min_ms"}], "gpu": [...]}."""
    try:
        with open(path, "r", encoding="utf-8") as fh:
            data = json.load(fh)
    except (OSError, ValueError):
        return None, None
    zones = []
    for entry in data.get("cpu", []) or []:
        zones.append(
            {
                "name": entry.get("name", "?"),
                "calls": entry.get("calls"),
                "total_ms": entry.get("total_ms"),
                "avg_ms": entry.get("avg_ms"),
                "p50_ms": entry.get("p50_ms"),
                "p95_ms": entry.get("p95_ms"),
                "max_ms": entry.get("max_ms"),
                "min_ms": entry.get("min_ms"),
            }
        )
    return zones, data.get("meta", {})


# --------------------------------------------------------------------------- #
# running
# --------------------------------------------------------------------------- #


def build_command(binary, root, mode, level, agents, threads, ticks, warmup, profile, metrics_out, extra_flags):
    cmd = [binary]
    if mode == "world":
        cmd += ["--root", root, "--level", level]
    cmd += [
        "--agents",
        str(agents),
        "--ticks",
        str(ticks),
        "--warmup",
        str(warmup),
        "--threads",
        str(threads),
    ]
    if profile and profile != "off":
        cmd += ["--profile", profile]
        if metrics_out:
            cmd += ["--metrics-out", metrics_out]
    if extra_flags:
        cmd += list(extra_flags)
    return cmd


def run_one(cfg, mode, level, agents, threads, repeat, outdir, logical_cores):
    tag = "{}_{}_a{}_t{}_r{}".format(
        mode, safe_name(level or "demo"), agents, threads, repeat
    )
    run_dir = os.path.join(outdir, "runs", tag)
    os.makedirs(run_dir, exist_ok=True)
    metrics_path = os.path.join(run_dir, "metrics.json")
    use_metrics_json = bool(cfg["profile"]) and cfg["profile"] != "off"
    cmd = build_command(
        cfg["binary"],
        cfg["root"],
        mode,
        level,
        agents,
        threads,
        cfg["ticks"],
        cfg["warmup"],
        cfg["profile"],
        metrics_path if use_metrics_json else None,
        cfg["extra_flags"],
    )
    env = dict(os.environ)
    # Do not let the caller's environment pin rayon's global pool or the
    # profiler: `--threads` is the only knob of this benchmark.
    env.pop("RAYON_NUM_THREADS", None)
    env.pop("GWE_PROFILE", None)

    record = {
        "mode": mode,
        "level": level if mode == "world" else None,
        "agents": agents,
        "threads": threads,
        "threads_label": "all logical cores" if threads == 0 else str(threads),
        "repeat": repeat,
        "cmd": cmd,
        "started": datetime.datetime.now().isoformat(timespec="seconds"),
        "ok": False,
        "returncode": None,
        "error": None,
        "wall_s": None,
        "pool_threads": None,
        "tick": {},
        "total": {},
        "budget": {},
        "phases": {},
        "combat_phases": {},
        "load": {},
        "counters": {},
        "zones": [],
        "files": {
            "dir": os.path.relpath(run_dir, outdir),
            "stdout": os.path.relpath(os.path.join(run_dir, "stdout.txt"), outdir),
            "stderr": os.path.relpath(os.path.join(run_dir, "stderr.txt"), outdir),
            "metrics": os.path.relpath(metrics_path, outdir) if use_metrics_json else None,
        },
    }

    if cfg.get("dry_run"):
        record["ok"] = True
        record["error"] = "dry-run"
        return record

    started = time.perf_counter()
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=cfg["timeout"],
            env=env,
        )
        stdout, stderr, code = proc.stdout or "", proc.stderr or "", proc.returncode
    except subprocess.TimeoutExpired as exc:
        stdout = exc.stdout or ""
        stderr = exc.stderr or ""
        if isinstance(stdout, bytes):
            stdout = stdout.decode("utf-8", "replace")
        if isinstance(stderr, bytes):
            stderr = stderr.decode("utf-8", "replace")
        code = None
        record["error"] = "timeout after {} s".format(cfg["timeout"])
    except OSError as exc:
        stdout, stderr, code = "", "", None
        record["error"] = "cannot start binary: {}".format(exc)
    record["wall_s"] = time.perf_counter() - started
    record["returncode"] = code

    try:
        with open(os.path.join(run_dir, "stdout.txt"), "w", encoding="utf-8", newline="\n") as fh:
            fh.write(stdout)
        with open(os.path.join(run_dir, "stderr.txt"), "w", encoding="utf-8", newline="\n") as fh:
            fh.write(stderr)
    except OSError as exc:
        record["error"] = (record["error"] or "") + " write failed: {}".format(exc)

    parsed = parse_stdout(stdout)
    record["tick"] = parsed["tick"]
    record["total"] = parsed["total"]
    record["budget"] = parsed["budget"]
    record["phases"] = parsed["phases"]
    record["combat_phases"] = parsed["combat_phases"]
    record["load"] = parsed["load"]
    record["counters"] = parsed["counters"]
    header = parsed["header"]
    if header:
        record["pool_threads"] = header.get("pool_threads")
        record["header"] = header

    zones = None
    if use_metrics_json and os.path.isfile(metrics_path):
        zones, meta = load_metrics_json(metrics_path)
        record["metrics_meta"] = meta
    if zones:
        record["zones"] = zones
    elif parsed["stdout_zones"]:
        record["zones"] = parsed["stdout_zones"]

    if code != 0:
        if not record["error"]:
            record["error"] = "exit code {}".format(code)
        record["ok"] = False
    elif not record["tick"] or record["tick"].get("avg_ms") is None:
        if not record["error"]:
            record["error"] = "no tick-time line in stdout"
        record["ok"] = False
    else:
        record["ok"] = True

    if not record["pool_threads"] and record["ok"]:
        record["pool_threads"] = threads if threads > 0 else logical_cores
    return record


# --------------------------------------------------------------------------- #
# aggregation
# --------------------------------------------------------------------------- #


def group_key(rec):
    return (rec["mode"], rec["level"], rec["agents"], rec["threads"])


def aggregate(runs):
    """One aggregate record per (mode, level, agents, threads)."""
    buckets = {}
    order = []
    for rec in runs:
        key = group_key(rec)
        if key not in buckets:
            buckets[key] = []
            order.append(key)
        buckets[key].append(rec)

    groups = []
    for key in order:
        recs = buckets[key]
        ok = [r for r in recs if r["ok"]]
        failed = [r for r in recs if not r["ok"]]
        mode, level, agents, threads = key
        group = {
            "mode": mode,
            "level": level,
            "agents": agents,
            "threads": threads,
            "threads_label": "all logical cores" if threads == 0 else str(threads),
            "repeats": len(recs),
            "ok_runs": len(ok),
            "failed_runs": len(failed),
            "pool_threads": None,
            "errors": [r["error"] for r in failed if r.get("error")],
            "tick": {},
            "total": {},
            "budget": {},
            "phases": {},
            "combat_phases": {},
            "load": {},
            "throughput": {},
            "zones": {},
        }
        if ok:
            pool = [r["pool_threads"] for r in ok if r.get("pool_threads")]
            group["pool_threads"] = pool[0] if pool else (threads if threads > 0 else None)

        def agg(field, sub="tick", digits=4):
            vals = [r.get(sub, {}).get(field) for r in ok]
            vals = [v for v in vals if v is not None]
            if not vals:
                return None
            return {
                "mean": rnd(mean(vals), digits),
                "min": rnd(min(vals), digits),
                "max": rnd(max(vals), digits),
                "median": rnd(median(vals), digits),
                "n": len(vals),
                "values": [rnd(v, digits) for v in vals],
            }

        for field in ("avg_ms", "p50_ms", "p95_ms", "p99_ms", "max_ms", "min_ms"):
            group["tick"][field] = agg(field)
        for field in ("total_ms", "ms_per_tick_overall", "ticks_per_s"):
            group["total"][field] = agg(field, "total")
        for field in ("avg_pct", "headroom_x", "p95_pct", "max_pct"):
            group["budget"][field] = agg(field, "budget", digits=2)
        group["load"]["total_ms"] = agg("total_ms", "load", digits=2)
        group["load"]["spawn_ms"] = agg("spawn_ms", "load", digits=2)

        phase_names = []
        for r in ok:
            for name in r.get("phases", {}):
                if name not in phase_names:
                    phase_names.append(name)
        for name in phase_names:
            vals = [r.get("phases", {}).get(name) for r in ok]
            group["phases"][name] = rnd(mean(vals), 4)
        combat_names = []
        for r in ok:
            for name in r.get("combat_phases", {}):
                if name not in combat_names:
                    combat_names.append(name)
        for name in combat_names:
            vals = [r.get("combat_phases", {}).get(name) for r in ok]
            group["combat_phases"][name] = rnd(mean(vals), 4)

        avg_ms = group["tick"].get("avg_ms")
        avg_mean = avg_ms["mean"] if avg_ms else None
        if avg_mean:
            tps = 1000.0 / avg_mean
            group["throughput"] = {
                "ticks_per_s_from_avg": rnd(tps, 1),
                "agents_per_s": rnd(agents * tps, 0),
                "us_per_agent_tick": rnd(avg_mean * 1000.0 / agents, 3) if agents else None,
            }
        else:
            group["throughput"] = {}

        zone_names = []
        zone_bucket = {}
        for r in ok:
            for z in r.get("zones", []):
                name = z["name"]
                if name not in zone_names:
                    zone_names.append(name)
                zone_bucket.setdefault(name, []).append(z)
        for name in zone_names:
            entries = zone_bucket[name]
            group["zones"][name] = {
                "avg_ms": rnd(mean([e.get("avg_ms") for e in entries]), 4),
                "p50_ms": rnd(mean([e.get("p50_ms") for e in entries]), 4),
                "p95_ms": rnd(mean([e.get("p95_ms") for e in entries]), 4),
                "max_ms": rnd(mean([e.get("max_ms") for e in entries]), 4),
                "calls": entries[0].get("calls"),
            }
        groups.append(group)
    return groups


def amdahl_fit(points):
    """Two fits of the Amdahl model `1/speedup = s + (1-s)/T`.

    points: [(T, speedup)]. Speedup <= 0 points are dropped; speedup < 1
    (negative scaling) is kept because it is the measured reality.

      * free OLS (`y = a + b*T`): `s_serial` = intercept a, `slope` = b,
        `serial_from_slope` = 1 - b; a and 1 - b agree only when the model
        holds (`a + b = 1`), so the mismatch is a model-quality signal.
      * constrained one-parameter fit (`y_i = s + (1-s)/T_i`): `s_fit` with
        its own R^2 — the estimate to quote when the free fit is inconsistent.
    """
    pts = [(float(t), float(sp)) for t, sp in points if t and t > 0 and sp and sp > 0]
    if len(pts) < 2:
        return None
    xs = [t for t, _ in pts]
    ys = [1.0 / sp for _, sp in pts]
    n = float(len(pts))
    mx = sum(xs) / n
    my = sum(ys) / n
    sxx = sum((x - mx) ** 2 for x in xs)
    sxy = sum((x - mx) * (y - my) for x, y in zip(xs, ys))
    if sxx == 0.0:
        return None
    slope = sxy / sxx
    intercept = my - slope * mx
    preds = [intercept + slope * x for x in xs]
    ss_res = sum((y - p) ** 2 for y, p in zip(ys, preds))
    ss_tot = sum((y - my) ** 2 for y in ys)
    r2 = 1.0 - ss_res / ss_tot if ss_tot > 0 else None
    s = intercept

    # Constrained: y_i - 1/T_i = s * (1 - 1/T_i) -> least squares in s.
    num = sum((y - 1.0 / x) * (1.0 - 1.0 / x) for x, y in zip(xs, ys))
    den = sum((1.0 - 1.0 / x) ** 2 for x in xs)
    s_fit = num / den if den > 0 else None
    r2_fit = None
    if s_fit is not None:
        preds_c = [s_fit + (1.0 - s_fit) / x for x in xs]
        ss_res_c = sum((y - p) ** 2 for y, p in zip(ys, preds_c))
        r2_fit = 1.0 - ss_res_c / ss_tot if ss_tot > 0 else None
    return {
        "s_serial": rnd(s, 4),
        "slope": rnd(slope, 4),
        "serial_from_slope": rnd(1.0 - slope, 4),
        "r2": rnd(r2, 4),
        "s_fit": rnd(s_fit, 4),
        "r2_fit": rnd(r2_fit, 4),
        "n_points": len(pts),
        "t_points": [rnd(t, 2) for t, _ in pts],
        "max_speedup_pred": rnd(1.0 / s, 2) if s and s > 0 else None,
        "max_speedup_pred_fit": rnd(1.0 / s_fit, 2) if s_fit and s_fit > 0 else None,
        "note": "free OLS of 1/speedup = a + b*T, plus constrained 1-param fit of 1/speedup = s + (1-s)/T",
    }


def compute_scaling(groups):
    """Adds speedup/efficiency/overhead vs `--threads 1` and the Amdahl fit.

    Three bases are computed from the repeats of each cell: mean, median and
    min of the per-run tick avg. On a shared machine a contaminated repeat
    (another build, another bench) skews the mean, and a burst can skew the
    median too; the min is the closest thing to an uncontended measurement, so
    the Amdahl fit uses the min-based speedups. All three are reported.
    """
    by_base = {}
    for g in groups:
        by_base.setdefault((g["mode"], g["level"], g["agents"]), []).append(g)
    scaling_rows = []
    amdahl = []
    for base_key, members in by_base.items():
        mode, level, agents = base_key
        base = None
        for g in members:
            if g["threads"] == 1:
                base = g
                break
        base_avg = base_med = base_min = None
        if base and base["tick"].get("avg_ms"):
            base_avg = base["tick"]["avg_ms"]["mean"]
            base_med = base["tick"]["avg_ms"]["median"]
            base_min = base["tick"]["avg_ms"]["min"]
        points = []
        for g in members:
            entry = g["tick"].get("avg_ms")
            avg = entry["mean"] if entry else None
            med = entry["median"] if entry else None
            low = entry["min"] if entry else None
            T = g["pool_threads"] if g["pool_threads"] else (g["threads"] if g["threads"] > 0 else None)
            row = {
                "mode": mode,
                "level": level,
                "agents": agents,
                "threads": g["threads"],
                "threads_label": g["threads_label"],
                "pool_threads": T,
                "avg_ms": avg,
                "avg_ms_median": med,
                "avg_ms_min": low,
                "speedup_vs_1": None,
                "efficiency": None,
                "speedup_median_vs_1": None,
                "efficiency_median": None,
                "speedup_min_vs_1": None,
                "efficiency_min": None,
                "overhead_ms_vs_1": None,
                "overhead_pct_vs_1": None,
                "overhead_ms_min_vs_1": None,
                "overhead_pct_min_vs_1": None,
                "threads_note": "all logical cores" if g["threads"] == 0 else "",
            }
            if base_avg and avg:
                speedup = base_avg / avg
                row["speedup_vs_1"] = rnd(speedup, 3)
                if T:
                    row["efficiency"] = rnd(speedup / float(T), 3)
                row["overhead_ms_vs_1"] = rnd(avg - base_avg, 4)
                row["overhead_pct_vs_1"] = rnd((avg - base_avg) / base_avg * 100.0, 1)
            if base_med and med:
                speedup_med = base_med / med
                row["speedup_median_vs_1"] = rnd(speedup_med, 3)
                if T:
                    row["efficiency_median"] = rnd(speedup_med / float(T), 3)
            if base_min and low:
                speedup_min = base_min / low
                row["speedup_min_vs_1"] = rnd(speedup_min, 3)
                if T:
                    row["efficiency_min"] = rnd(speedup_min / float(T), 3)
                row["overhead_ms_min_vs_1"] = rnd(low - base_min, 4)
                row["overhead_pct_min_vs_1"] = rnd((low - base_min) / base_min * 100.0, 1)
                if g["threads"] != 1 and T:
                    points.append((T, speedup_min))
            scaling_rows.append(row)
        if points:
            fit = amdahl_fit(points)
            if fit:
                fit.update({"mode": mode, "level": level, "agents": agents, "basis": "min-of-repeats speedup"})
                amdahl.append(fit)
    return scaling_rows, amdahl


# --------------------------------------------------------------------------- #
# reporting
# --------------------------------------------------------------------------- #


def md_table(headers, rows):
    out = ["| " + " | ".join(headers) + " |", "|" + "|".join(["---"] * len(headers)) + "|"]
    for row in rows:
        out.append("| " + " | ".join(str(c) for c in row) + " |")
    return "\n".join(out)


def group_sort_key(g):
    return (g["mode"], g["level"] or "", g["agents"], g["threads"])


def build_markdown(meta, groups, scaling_rows, amdahl, failures):
    lines = []
    lines.append("# gwe-headless scaling benchmark")
    lines.append("")
    lines.append("- generated: {}".format(meta["generated"]))
    lines.append("- binary: `{}`".format(meta["binary"]))
    lines.append("- binary sha256: `{}` (mtime {})".format(meta.get("binary_sha256"), meta.get("binary_mtime")))
    lines.append("- root: `{}`".format(meta["root"]))
    lines.append("- host: {} | logical cores {} | Python {} | {}".format(
        meta.get("cpu_name") or "unknown CPU", meta.get("logical_cores"), meta.get("python"), meta.get("platform")))
    lines.append("- ticks {} | warmup {} | repeats {} | profile `{}` | extra flags `{}`".format(
        meta["ticks"], meta["warmup"], meta["repeats"], meta["profile"], " ".join(meta.get("extra_flags") or []) or "—"))
    lines.append("- `--threads 0` = all logical cores ({} on this host); `T` in the scaling tables is the worker-pool thread count reported by the binary".format(meta.get("logical_cores")))
    lines.append("")

    lines.append("## 1. Per-config aggregate (mean / min / max across repeats)")
    lines.append("")
    rows = []
    for g in sorted(groups, key=group_sort_key):
        tick = g["tick"]
        total = g["total"]
        budget = g["budget"]

        def cell(sub, field, digits=3):
            entry = sub.get(field)
            if not entry:
                return "—"
            if entry["n"] > 1 and entry["min"] != entry["max"]:
                return "{} [{}–{}]".format(fmt(entry["mean"], digits), fmt(entry["min"], digits), fmt(entry["max"], digits))
            return fmt(entry["mean"], digits)

        rows.append([
            g["mode"],
            g["level"] or "—",
            g["agents"],
            g["threads_label"],
            "{}/{}".format(g["ok_runs"], g["repeats"]),
            cell(tick, "avg_ms", 3),
            cell(tick, "p50_ms", 3),
            cell(tick, "p95_ms", 3),
            cell(tick, "p99_ms", 3),
            cell(tick, "max_ms", 3),
            cell(tick, "min_ms", 3),
            cell(total, "total_ms", 1),
            fmt(g["throughput"].get("ticks_per_s_from_avg"), 0),
            fmt(g["throughput"].get("agents_per_s"), 0),
            cell(budget, "avg_pct", 1),
            cell(budget, "headroom_x", 1),
            cell(budget, "max_pct", 1),
        ])
    lines.append(md_table(
        ["mode", "level", "agents", "threads", "ok/rep", "tick avg ms", "p50 ms", "p95 ms", "p99 ms", "max ms", "min ms",
         "total ms", "ticks/s", "agents/s", "budget avg %", "headroom x", "budget max %"],
        rows))
    lines.append("")
    lines.append("`tick avg/p50/p95/p99/max/min` are the numbers printed by `gwe-headless` (`tick time (ms): ...`); "
                 "`agents/s` = agents x ticks/s; `budget %` is the share of the 16.667 ms 60 Hz tick. "
                 "`p99` is the nearest-rank 99th percentile of the tick samples (plan 51 rec 6); "
                 "a binary that predates the field shows `—`.")
    lines.append("")

    lines.append("## 2. Scaling vs `--threads 1`")
    lines.append("")
    rows = []
    for r in scaling_rows:
        rows.append([
            r["mode"],
            r["level"] or "—",
            r["agents"],
            r["threads_label"],
            r["pool_threads"] if r["pool_threads"] is not None else "—",
            fmt(r["avg_ms"], 3),
            fmt(r["avg_ms_median"], 3),
            fmt(r["avg_ms_min"], 3),
            fmt(r["speedup_median_vs_1"], 2),
            fmt(r["speedup_min_vs_1"], 2),
            fmt(r["efficiency_min"], 2),
            fmt(r["overhead_ms_min_vs_1"], 3),
            fmt(r["overhead_pct_min_vs_1"], 1),
        ])
    lines.append(md_table(
        ["mode", "level", "agents", "threads", "T (pool)", "tick avg ms (mean)", "tick avg ms (median)",
         "tick avg ms (min)", "speedup (median)", "speedup (min)", "efficiency (min)", "overhead ms (min)",
         "overhead % (min)"],
        rows))
    lines.append("")
    lines.append("speedup = t(threads=1) / t(threads=T) of the tick avg, computed on the median and on the min "
                 "across repeats (the min is the least-contended measurement — use it on a shared machine); "
                 "efficiency = speedup / T; overhead = t(T) - t(1). Negative overhead = faster than 1 thread.")
    lines.append("")

    lines.append("## 3. Amdahl serial fraction (`1/speedup = s + (1-s)/T`)")
    lines.append("")
    rows = []
    for a in amdahl:
        rows.append([
            a["mode"],
            a["level"] or "—",
            a["agents"],
            a["n_points"],
            fmt(a["s_serial"], 3),
            fmt(a["serial_from_slope"], 3),
            fmt(a["r2"], 3),
            fmt(a.get("s_fit"), 3),
            fmt(a.get("r2_fit"), 3),
            fmt(a.get("max_speedup_pred_fit"), 2),
            ",".join(str(int(t)) if float(t).is_integer() else str(t) for t in a["t_points"]),
        ])
    lines.append(md_table(
        ["mode", "level", "agents", "points", "s (intercept)", "1-slope", "R²", "s (fit)", "R² fit",
         "1/s (max speedup)", "T points"], rows))
    lines.append("")
    lines.append("`s (intercept)` / `1-slope` come from the free 2-parameter OLS of `1/speedup = a + b*T`; "
                 "they agree only if the Amdahl model holds (a + b = 1). `s (fit)` is the constrained "
                 "one-parameter least-squares fit of `1/speedup = s + (1-s)/T` with its own `R² fit` — "
                 "quote it when the free fit is inconsistent. The fit uses the min-of-repeats speedups. "
                 "Low R² means the points are noisy or the scaling is not Amdahl-like (e.g. negative scaling "
                 "from thread-pool overhead; `s (fit)` > 1 means the Amdahl model does not apply at all — "
                 "the parallel work is smaller than the pool dispatch overhead, as in the demo bench). "
                 "`--threads 0` (all logical cores) is included with T = logical cores.")
    lines.append("")

    world_groups = [g for g in sorted(groups, key=group_sort_key) if g["phases"]]
    if world_groups:
        lines.append("## 4. World-sim phases (avg ms/tick, mean across repeats)")
        lines.append("")
        names = []
        for g in world_groups:
            for name in g["phases"]:
                if name not in names:
                    names.append(name)
        rows = []
        for g in world_groups:
            rows.append([
                g["level"] or "—",
                g["agents"],
                g["threads_label"],
            ] + [fmt(g["phases"].get(n), 3) for n in names])
        lines.append(md_table(["level", "agents", "threads"] + names, rows))
        lines.append("")

    zone_groups = [g for g in sorted(groups, key=group_sort_key) if g["zones"]]
    if zone_groups:
        # Zones for threads=1 and for the widest configuration of every
        # (mode, level, agents) triple: shows what serialises.
        picked = []
        seen = {}
        for g in zone_groups:
            key = (g["mode"], g["level"], g["agents"])
            seen.setdefault(key, []).append(g)
        for key, members in seen.items():
            t1 = next((m for m in members if m["threads"] == 1), None)
            wide = None
            for m in members:
                if m["threads"] == 0:
                    wide = m
                    break
            if wide is None:
                wide = max(members, key=lambda m: m["threads"])
            if t1:
                picked.append(t1)
            if wide is not None and wide is not t1:
                picked.append(wide)
        if picked:
            lines.append("## 5. Profiler zones (avg ms per call, mean across repeats)")
            lines.append("")
            names = []
            for g in picked:
                for name in g["zones"]:
                    if name not in names:
                        names.append(name)
            names.sort(key=lambda n: -(max((g["zones"].get(n, {}).get("avg_ms") or 0.0) for g in picked)))
            headers = ["zone"] + [
                "{}:{}:a{}:t{}".format(g["mode"], g["level"] or "demo", g["agents"], g["threads_label"].replace(" ", "_"))
                for g in picked
            ]
            rows = []
            for name in names:
                row = [name]
                for g in picked:
                    entry = g["zones"].get(name)
                    row.append(fmt(entry["avg_ms"], 4) if entry else "—")
                rows.append(row)
            lines.append(md_table(headers, rows))
            lines.append("")

    lines.append("## 6. Failed / missing runs")
    lines.append("")
    if failures:
        rows = [[f["mode"], f["level"] or "—", f["agents"], f["threads"], f["repeat"], f.get("returncode"), f.get("error")] for f in failures]
        lines.append(md_table(["mode", "level", "agents", "threads", "repeat", "exit", "error"], rows))
    else:
        lines.append("None — every run exited 0 and printed a tick-time line.")
    lines.append("")
    return "\n".join(lines) + "\n"


CSV_COLUMNS = [
    "mode", "level", "agents", "threads", "threads_label", "pool_threads", "repeats", "ok_runs", "failed_runs",
    "tick_avg_ms_mean", "tick_avg_ms_min", "tick_avg_ms_max", "tick_avg_ms_median",
    "tick_p50_ms_mean", "tick_p95_ms_mean", "tick_p99_ms_mean", "tick_max_ms_mean", "tick_min_ms_mean",
    "total_ms_mean", "ticks_per_s_mean", "ticks_per_s_from_avg", "agents_per_s", "us_per_agent_tick",
    "budget_avg_pct_mean", "headroom_x_mean", "budget_p95_pct_mean", "budget_max_pct_mean",
    "load_total_ms_mean", "speedup_vs_1", "efficiency", "speedup_median_vs_1", "efficiency_median",
    "speedup_min_vs_1", "efficiency_min", "overhead_ms_vs_1", "overhead_pct_vs_1",
    "overhead_ms_min_vs_1", "overhead_pct_min_vs_1",
]


def write_csv(path, groups, scaling_rows):
    scaling_index = {}
    for r in scaling_rows:
        scaling_index[(r["mode"], r["level"], r["agents"], r["threads"])] = r
    with open(path, "w", encoding="utf-8", newline="") as fh:
        writer = csv.writer(fh)
        writer.writerow(CSV_COLUMNS)
        for g in sorted(groups, key=group_sort_key):
            tick, total, budget = g["tick"], g["total"], g["budget"]
            sc = scaling_index.get((g["mode"], g["level"], g["agents"], g["threads"]), {})

            def m(sub, field):
                entry = sub.get(field)
                return entry["mean"] if entry else ""


            writer.writerow([
                g["mode"], g["level"] or "", g["agents"], g["threads"], g["threads_label"],
                g["pool_threads"] if g["pool_threads"] is not None else "",
                g["repeats"], g["ok_runs"], g["failed_runs"],
                m(tick, "avg_ms"), tick.get("avg_ms", {}).get("min", "") if tick.get("avg_ms") else "",
                tick.get("avg_ms", {}).get("max", "") if tick.get("avg_ms") else "",
                tick.get("avg_ms", {}).get("median", "") if tick.get("avg_ms") else "",
                m(tick, "p50_ms"), m(tick, "p95_ms"), m(tick, "p99_ms"), m(tick, "max_ms"), m(tick, "min_ms"),
                m(total, "total_ms"), m(total, "ticks_per_s"),
                g["throughput"].get("ticks_per_s_from_avg", ""), g["throughput"].get("agents_per_s", ""),
                g["throughput"].get("us_per_agent_tick", ""),
                m(budget, "avg_pct"), m(budget, "headroom_x"), m(budget, "p95_pct"), m(budget, "max_pct"),
                m(g["load"], "total_ms"),
                sc.get("speedup_vs_1", ""), sc.get("efficiency", ""),
                sc.get("speedup_median_vs_1", ""), sc.get("efficiency_median", ""),
                sc.get("speedup_min_vs_1", ""), sc.get("efficiency_min", ""),
                sc.get("overhead_ms_vs_1", ""), sc.get("overhead_pct_vs_1", ""),
                sc.get("overhead_ms_min_vs_1", ""), sc.get("overhead_pct_min_vs_1", ""),
            ])


RUN_CSV_COLUMNS = [
    "mode", "level", "agents", "threads", "threads_label", "repeat", "ok", "returncode", "error", "wall_s",
    "pool_threads", "tick_avg_ms", "tick_p50_ms", "tick_p95_ms", "tick_p99_ms", "tick_max_ms", "tick_min_ms",
    "total_ms", "ticks_per_s", "budget_avg_pct", "headroom_x", "load_total_ms", "stdout", "stderr", "metrics",
]


def write_runs_csv(path, runs):
    with open(path, "w", encoding="utf-8", newline="") as fh:
        writer = csv.writer(fh)
        writer.writerow(RUN_CSV_COLUMNS)
        for r in runs:
            tick, total, budget = r.get("tick", {}), r.get("total", {}), r.get("budget", {})
            writer.writerow([
                r["mode"], r["level"] or "", r["agents"], r["threads"], r["threads_label"], r["repeat"],
                "1" if r["ok"] else "0", r["returncode"] if r["returncode"] is not None else "",
                r.get("error") or "", rnd(r.get("wall_s"), 3), r.get("pool_threads") or "",
                tick.get("avg_ms", ""), tick.get("p50_ms", ""), tick.get("p95_ms", ""),
                tick.get("p99_ms", ""), tick.get("max_ms", ""), tick.get("min_ms", ""),
                total.get("total_ms", ""), total.get("ticks_per_s", ""),
                budget.get("avg_pct", ""), budget.get("headroom_x", ""),
                r.get("load", {}).get("total_ms", ""),
                r["files"]["stdout"], r["files"]["stderr"], r["files"].get("metrics") or "",
            ])


def write_outputs(outdir, meta, groups, scaling_rows, amdahl, runs, failures, args):
    """Writes the requested result formats (all three unless a selector flag
    was given) and returns the list of written paths."""
    wanted = {"json": args.json, "csv": args.csv, "markdown": args.markdown}
    write_all = not any(wanted.values())
    written = []
    if write_all or wanted["json"]:
        path = os.path.join(outdir, "perf_results.json")
        payload = {
            "meta": meta,
            "groups": groups,
            "scaling": scaling_rows,
            "amdahl": amdahl,
            "runs": runs,
        }
        with open(path, "w", encoding="utf-8", newline="\n") as fh:
            json.dump(payload, fh, ensure_ascii=False, indent=2)
        written.append(path)
    if write_all or wanted["csv"]:
        path = os.path.join(outdir, "perf_results.csv")
        write_csv(path, groups, scaling_rows)
        written.append(path)
        path = os.path.join(outdir, "perf_runs.csv")
        write_runs_csv(path, runs)
        written.append(path)
    if write_all or wanted["markdown"]:
        path = os.path.join(outdir, "perf_table.md")
        with open(path, "w", encoding="utf-8", newline="\n") as fh:
            fh.write(build_markdown(meta, groups, scaling_rows, amdahl, failures))
        written.append(path)
    return written


def rerender(args):
    """`--from-json`: re-aggregate saved runs without re-running the binary."""
    path = os.path.abspath(args.from_json)
    try:
        with open(path, "r", encoding="utf-8") as fh:
            payload = json.load(fh)
    except (OSError, ValueError) as exc:
        print("error: cannot read {}: {}".format(path, exc), file=sys.stderr)
        return 2
    runs = payload.get("runs") or []
    if not runs:
        print("error: {} has no runs".format(path), file=sys.stderr)
        return 2
    meta = payload.get("meta") or {}
    outdir = os.path.abspath(args.outdir) if args.outdir else os.path.dirname(path)
    os.makedirs(outdir, exist_ok=True)
    meta["outdir"] = outdir
    meta["regenerated"] = datetime.datetime.now().isoformat(timespec="seconds")
    groups = aggregate(runs)
    scaling_rows, amdahl = compute_scaling(groups)
    failures = [r for r in runs if not r.get("ok")]
    written = write_outputs(outdir, meta, groups, scaling_rows, amdahl, runs, failures, args)
    print("perf_bench: re-aggregated {} runs from {}".format(len(runs), path))
    print("perf_bench: wrote {}".format(", ".join(written)))
    return 1 if failures else 0

# --------------------------------------------------------------------------- #
# main
# --------------------------------------------------------------------------- #


def cpu_name():
    try:
        if sys.platform.startswith("win"):
            import winreg  # noqa: F401 (stdlib, Windows only)

            with winreg.OpenKey(
                winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"
            ) as key:
                return str(winreg.QueryValueEx(key, "ProcessorNameString")[0]).strip()
        with open("/proc/cpuinfo", "r", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                if line.lower().startswith("model name"):
                    return line.split(":", 1)[1].strip()
    except Exception:  # noqa: BLE001 — best effort, never fail the bench
        pass
    return platform.processor() or "unknown CPU"


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Scaling benchmark for gwe-headless (agents x threads x repeats).",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=__doc__.split("Usage (from the `gwe` repository root):")[-1],
    )
    parser.add_argument("--binary", default=None, help="path to gwe-headless (default: $GWE_HEADLESS, D:/Games/gwe-targets/main/release/gwe-headless.exe, target/release, PATH)")
    parser.add_argument("--root", default=DEFAULT_ROOT, help="asset root for --level (default %(default)s)")
    parser.add_argument("--mode", choices=["demo", "world", "both"], default="both")
    parser.add_argument("--levels", default="factory,labx8", help="world-sim levels (default %(default)s)")
    parser.add_argument("--agents", default="1000,5000,10000")
    parser.add_argument("--threads", default="1,2,4,8,16,0", help="worker thread counts, 0 = all logical cores")
    parser.add_argument("--ticks", type=int, default=300)
    parser.add_argument("--warmup", type=int, default=30)
    parser.add_argument("--repeats", type=int, default=2)
    parser.add_argument("--profile", default="metrics", help="gwe-headless --profile mode (off|metrics|tracy|all); off disables zone metrics")
    parser.add_argument("--flags", default="", help='extra gwe-headless flags, e.g. --flags "--alife --combat"')
    parser.add_argument("--outdir", default=None, help="results directory (default: $PI_SCRATCH_DIR/perf-bench or ./perf_out)")
    parser.add_argument("--timeout", type=float, default=900.0, help="per-run timeout in seconds (default %(default)s)")
    parser.add_argument("--quick", action="store_true", help="fast set: agents 1000,5000 x threads 1,4,16 x 1 repeat, 100 ticks, warmup 10, factory only")
    parser.add_argument("--json", action="store_true", help="write perf_results.json (default: all formats)")
    parser.add_argument("--csv", action="store_true", help="write perf_results.csv + perf_runs.csv")
    parser.add_argument("--markdown", action="store_true", help="write perf_table.md")
    parser.add_argument("--dry-run", action="store_true", help="print the matrix without running the binary")
    parser.add_argument("--list", action="store_true", help="print the planned runs and exit")
    parser.add_argument("--from-json", default=None, help="re-aggregate an existing perf_results.json instead of running the binary (re-renders the tables/CSV/JSON)")
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)

    if args.from_json:
        return rerender(args)

    binary = find_binary(args.binary)
    if not binary or not os.path.isfile(binary):
        print("error: gwe-headless binary not found (use --binary <path> or set GWE_HEADLESS)", file=sys.stderr)
        return 2

    if args.quick:
        agents_list = parse_int_list(args.agents) if args.agents != "1000,5000,10000" else [1000, 5000]
        threads_list = parse_int_list(args.threads) if args.threads != "1,2,4,8,16,0" else [1, 4, 16]
        levels = parse_str_list(args.levels) if args.levels != "factory,labx8" else ["factory"]
        ticks = args.ticks if args.ticks != 300 else 100
        warmup = args.warmup if args.warmup != 30 else 10
        repeats = args.repeats if args.repeats != 2 else 1
    else:
        agents_list = parse_int_list(args.agents)
        threads_list = parse_int_list(args.threads)
        levels = parse_str_list(args.levels)
        ticks = args.ticks
        warmup = args.warmup
        repeats = args.repeats

    if not agents_list or not threads_list:
        print("error: empty --agents or --threads list", file=sys.stderr)
        return 2

    extra_flags = []
    if args.flags.strip():
        extra_flags = args.flags.split()

    modes = []
    if args.mode in ("demo", "both"):
        modes.append(("demo", None))
    if args.mode in ("world", "both"):
        for level in levels:
            modes.append(("world", level))

    outdir = args.outdir or default_outdir()
    outdir = os.path.abspath(outdir)
    logical_cores = os.cpu_count() or 1

    cfg = {
        "binary": os.path.abspath(binary),
        "root": args.root,
        "ticks": ticks,
        "warmup": warmup,
        "profile": args.profile,
        "extra_flags": extra_flags,
        "timeout": args.timeout,
        "dry_run": args.dry_run,
    }

    matrix = []
    for mode, level in modes:
        for agents in agents_list:
            for threads in threads_list:
                for repeat in range(repeats):
                    matrix.append((mode, level, agents, threads, repeat))

    meta = {
        "generated": datetime.datetime.now().isoformat(timespec="seconds"),
        "binary": cfg["binary"],
        "binary_sha256": sha256_of(cfg["binary"]),
        "binary_mtime": file_mtime_iso(cfg["binary"]),
        "root": args.root,
        "hostname": platform.node(),
        "cpu_name": cpu_name(),
        "logical_cores": logical_cores,
        "platform": platform.platform(),
        "python": platform.python_version(),
        "ticks": ticks,
        "warmup": warmup,
        "repeats": repeats,
        "profile": args.profile,
        "extra_flags": extra_flags,
        "agents": agents_list,
        "threads": threads_list,
        "modes": [{"mode": m, "level": lv} for m, lv in modes],
        "outdir": outdir,
        "quick": bool(args.quick),
        "timeout_s": args.timeout,
    }

    print("perf_bench: binary {}".format(cfg["binary"]))
    print("perf_bench: sha256 {}".format(meta["binary_sha256"]))
    print("perf_bench: {} runs ({} modes x {} agents x {} threads x {} repeats), ticks={} warmup={} profile={}".format(
        len(matrix), len(modes), len(agents_list), len(threads_list), repeats, ticks, warmup, args.profile))
    print("perf_bench: outdir {}".format(outdir))

    if args.list or args.dry_run:
        for mode, level, agents, threads, repeat in matrix:
            cmd = build_command(cfg["binary"], cfg["root"], mode, level, agents, threads, ticks, warmup,
                                args.profile, os.path.join(outdir, "runs", "<tag>", "metrics.json"), extra_flags)
            print("  " + " ".join(cmd))
        if args.dry_run and not args.list:
            return 0
        if args.list:
            return 0

    os.makedirs(outdir, exist_ok=True)

    runs = []
    total_runs = len(matrix)
    for index, (mode, level, agents, threads, repeat) in enumerate(matrix, 1):
        label = "{}:{}:a{}:t{}:r{}".format(mode, level or "demo", agents, threads, repeat)
        rec = run_one(cfg, mode, level, agents, threads, repeat, outdir, logical_cores)
        runs.append(rec)
        if rec["ok"]:
            avg = rec["tick"].get("avg_ms")
            print("[{}/{}] {} -> ok, tick avg {:.3f} ms, p95 {:.3f} ms, wall {:.2f} s".format(
                index, total_runs, label, avg, rec["tick"].get("p95_ms") or 0.0, rec["wall_s"] or 0.0), flush=True)
        else:
            print("[{}/{}] {} -> FAILED: {}".format(index, total_runs, label, rec.get("error")), flush=True)

    groups = aggregate(runs)
    scaling_rows, amdahl = compute_scaling(groups)
    failures = [r for r in runs if not r["ok"]]

    written = write_outputs(outdir, meta, groups, scaling_rows, amdahl, runs, failures, args)
    print("perf_bench: wrote {}".format(", ".join(written)))
    if failures:
        print("perf_bench: {} of {} runs failed".format(len(failures), total_runs), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
