#!/usr/bin/env python3
"""Scaling benchmark for `gwe-headless`: agents x worker threads x repeats.

Runs a matrix of `gwe-headless` configurations (ECS demo bench without
`--level`, and/or the world sim on a real level), parses the numbers the
binary prints (`tick time (ms): avg | p50 | p95 | p99 | max | min`, `total: ...`,
`budget: ...`, `phases (avg ms/tick): ...`, `load: ...`, `counters : ...`,
the world-sim `workload : ...` line of plan 53 M3) plus the optional
`--profile metrics --metrics-out <json>` zone dump, and aggregates them per
(mode, level, agents, threads):

  * per-group mean / min / max / median across repeats (tick avg, p50, p95,
    p99, max, min, total, ticks/s, budget %, headroom);
  * throughput (`ticks/s`, `agents/s` = agents * ticks/s, `us` per agent-tick);
  * scaling vs `--threads 1` (same mode/level/agents): speedup = t(1)/t(T),
    parallel efficiency = speedup / T (T = actual worker-pool thread count
    reported by the binary; `--threads 0` means "all logical cores" and is
    marked as such), overhead vs 1 thread in ms and % — computed both from
    the mean and from the median of the repeats (the median is the robust
    one on a shared machine; a single contaminated repeat skews the mean);
  * Amdahl serial fraction: free 2-parameter OLS of `1/speedup = a + b*T`
    plus a constrained 1-parameter least-squares fit of
    `1/speedup = s + (1-s)/T` (s, R^2) over the median-based speedups;
  * world-sim workload counters (plan 53 M3) per repeat (raw) and per group
    (mean / min / max / median of every field of the `workload : ...` line,
    plus the derived active-plan share `with_plan / alive * 100`).

`gwe-headless` prints the p99 tick time since plan 51 rec 6 (`TickStats` in
`crates/gwe-headless/src/main.rs`, nearest-rank percentile of the tick
samples); `p99_ms` is `null` only for a binary that predates that field.

Workload line (plan 53 M3, `crates/gwe-sim/src/workload.rs`):
`workload : tick=.. | agents=.. alive=.. online=.. bodies=.. |
planned_ever=.. with_plan=.. plan_processed=.. plan_backlog=.. plan_age_max=.. |
nav_waiting=.. nav_age_max=.. nav_processed=.. | in_combat=.. moved=.. |
unique_agents=.. unique_planned_ever=..` — the state of the *last measured
tick* of the run. Every field is optional in the parser: an old binary
without the line, or a truncated line, yields `null` (`None`) for the missing
fields and never an error; unknown `key=value` tokens are kept as-is. A
difference between the header (`agents=N`) and the workload line is recorded
in `workload_mismatch` (informational, the run is not failed).

Steady-state / long-run mode (`--steady`, plan 53 M3/M4)
--------------------------------------------------------
The binary prints final aggregates only, so the start window and the steady
window are measured by *separate process invocations* of
`gwe-headless --warmup W --ticks <window>` (the tool never edits the crates):

  * one invocation measures the ticks `W+1 .. W+window` (warm-up ticks are
    simulated by the binary but not timed); the printed `tick time` and
    `total` lines describe exactly that window, and the `workload` line is the
    world state after the last measured tick (its printed `tick=` is the
    0-based index `W+window-1`; a warm-up does not rewind `planned_ever`);
  * the **start window** is `--warmup 0 --ticks <window>` (ticks `1..window`);
  * the **steady check** is a pair of adjacent windows `(x, x+window]` and
    `(x+window, x+2*window]`. The chain stabilises at the end of the second
    window when, in both windows, the first GOAP pass is complete
    (`planned_ever >= alive`, `alive > 0`) and the active-plan share
    `with_plan / alive * 100` differs by at most `--steady-tol` percentage
    points (default 2.0);
  * the first pair starts at `--steady-start` (default: the minimum number of
    ticks of the first GOAP pass, `ceil(agents / plan_budget)` with the plan
    budget parsed from the binary header, 32 by default — 32 / 157 / 313 ticks
    for 1000 / 5000 / 10000 agents). After a failed pair the start of the next
    pair advances by `window, 2*window, 4*window, ...` (geometric probing;
    `--steady-step N` uses a fixed stride `N` instead), and a final pair ends
    exactly at `--steady-max-ticks` (default 3600) when that tick is not
    covered yet; `--steady-min-ticks` raises the limit to
    `first_pass + 2*window` when that is larger;
  * after the chain stabilises, one **collection window** of `--steady-collect`
    ticks (default and minimum 1800, `0` disables it) is measured from
    `--warmup <steady_at_tick>` — that is the steady-state measurement quoted
    in the summary (`steady_source: collect`). Without it (or when the chain
    never stabilised) the summary falls back to the 120-tick detection window
    and says so (`steady_source: detect` / `null`);
  * every window invocation is one run record (raw log under `runs/`, fields
    in `perf_runs.csv` and JSON) and is listed in the window trace of the
    group (`steady.repeats[].windows`, with its `role`: start / probe /
    collect). If no pair passes within `--steady-max-ticks`, the trace is
    kept, no collection window is run and the group is marked
    `steady_reached: false` with a reason — no "stabilized" mark;
  * repeats are **interleaved**: every repeat of the whole matrix runs before
    the next repeat starts, so slow drift of a shared machine hits all
    configurations of one repeat instead of one configuration only;
  * different warm-ups are different processes. The world is seeded
    identically, but `WorldSim` is not bit-deterministic on every thread count
    (plan 53 M1), so windows are comparable in workload and timing, not
    tick-for-tick identical to one long run.

Outputs (written to `--outdir`, never into the repository unless you ask for
it): `perf_results.json`, `perf_results.csv` (one row per group),
`perf_runs.csv` (one row per process run), `perf_windows.csv` (steady mode:
one row per measured window), `perf_table.md` (Markdown tables), plus raw
`stdout.txt`, `stderr.txt` and `metrics.json` for every run under `runs/`.

Usage (from the `gwe` repository root):
  python tools/perf_bench.py --quick
  python tools/perf_bench.py --mode world --levels factory,labx8 \\
      --agents 1000,5000,10000 --threads 1,2,4,8,16,0 --ticks 300 --warmup 30 --repeats 2
  python tools/perf_bench.py --mode world --levels factory --flags "--alife --combat"
  python tools/perf_bench.py --mode world --levels factory,labx8 \\
      --agents 1000,10000 --threads 1,24 --repeats 2 --steady \\
      --steady-window 120 --steady-max-ticks 3600 --steady-collect 1800
  python tools/perf_bench.py --from-json $PI_SCRATCH_DIR/perf-bench/perf_results.json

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
    r"gwe-headless: world sim \| level=(\S+) agents=(\d+) ticks=(\d+) @ (\d+) Hz.*?\| (\d+) (?:ECS|Rayon) worker threads"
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
# `workload : tick=.. | agents=.. alive=.. ...` (plan 53 M3, crates/gwe-headless
# main.rs `println!`; crates/gwe-sim/src/workload.rs). Optional for old binaries.
RE_WORKLOAD = re.compile(r"^workload\s*:\s*(.+)$")
RE_PLAN_BUDGET = re.compile(r"plan budget\s+(\d+)\s+plans\s*/\s*(\d+)\s*us per tick")
RE_NAV_BUDGET = re.compile(r"nav budget\s+(\d+)\s+paths\s*/\s*(\d+)\s*us per tick")

NUM_RE = re.compile(r"^-?[0-9]+(?:\.[0-9]+)?$")

# Fields of the `workload : ...` line, in print order (plan 53 M3, plan 62 M2).
WORKLOAD_FIELDS = (
    "tick",
    "agents",
    "alive",
    "online",
    "bodies",
    "planned_ever",
    "with_plan",
    "plan_processed",
    # Plan 62 M2 (optional in older logs: `None`): real planning participants
    # and their outcome, no-goal rejections, external-order plans and the
    # agreed eligible denominator (`planned_ever >= plan_eligible`).
    "plan_solved",
    "plan_failed",
    "plan_no_goal",
    "plan_external",
    "plan_eligible",
    "plan_backlog",
    "plan_age_max",
    "nav_waiting",
    "nav_age_max",
    "nav_processed",
    "in_combat",
    "moved",
    "unique_agents",
    "unique_planned_ever",
)

# Defaults of the steady-state protocol (plan 53 M3/M4).
STEADY_DEFAULT_WINDOW = 120
STEADY_MIN_WINDOW = 120
STEADY_DEFAULT_MAX_TICKS = 3600
STEADY_DEFAULT_TOL_PCT = 2.0
STEADY_DEFAULT_COLLECT = 1800
STEADY_MIN_COLLECT = 1800
DEFAULT_PLAN_BUDGET = 32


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


def parse_kv_line(payload):
    """`tick=5 | agents=1000 alive=998 ...` -> {key: int|float}.

    Groups separated by `|` are optional; every `key=value` token whose value
    is numeric is kept, anything else is ignored (never raises)."""
    out = {}
    for chunk in str(payload).split("|"):
        for token in chunk.split():
            if "=" not in token:
                continue
            key, value = token.split("=", 1)
            if NUM_RE.match(value):
                out[key] = float(value) if "." in value else int(value)
    return out


def normalize_workload(raw):
    """All WORKLOAD_FIELDS keys present, `None` for a field the binary did not
    print (old log or truncated line); unknown extra keys are kept."""
    raw = raw or {}
    out = {}
    for field in WORKLOAD_FIELDS:
        out[field] = raw.get(field)
    for key, value in raw.items():
        if key not in out:
            out[key] = value
    return out


def active_plan_share_pct(workload):
    """`with_plan / alive * 100` (falls back to `agents` when `alive` is 0 or
    absent); `None` when the workload line or the numbers are missing."""
    if not workload:
        return None
    with_plan = workload.get("with_plan")
    if with_plan is None:
        return None
    denom = workload.get("alive")
    if not denom:
        denom = workload.get("agents")
    if not denom:
        return None
    return float(with_plan) / float(denom) * 100.0


def first_pass_basis(workload):
    """Which denominator the first-pass criterion uses for this workload line
    (plan 62 M2): `"eligible"` when the binary printed `plan_eligible`
    (`planned_ever >= plan_eligible`, the agreed live set owed planning —
    dead/offline/no-goal/external-order agents excluded), `"alive-legacy"`
    for older logs without it (`planned_ever >= alive`, includes dead and
    external-order slots) or `None` when the line is missing."""
    if not workload:
        return None
    if workload.get("plan_eligible") is not None:
        return "eligible"
    if workload.get("planned_ever") is not None and workload.get("alive") is not None:
        return "alive-legacy"
    return None


def first_pass_complete(workload):
    """True when every live agent owed planning already had a real planning
    attempt. New logs (plan 62 M2): `planned_ever >= plan_eligible` with
    `alive > 0` (`plan_eligible` excludes dead, offline, no-goal and
    external-order agents); legacy logs without `plan_eligible`:
    `planned_ever >= alive > 0`. `None` when the workload line or the needed
    numbers are missing. See [`first_pass_basis`] for the provenance."""
    if not workload:
        return None
    planned = workload.get("planned_ever")
    alive = workload.get("alive")
    if planned is None:
        return None
    if workload.get("plan_eligible") is not None:
        if alive is not None and alive <= 0:
            return False
        return bool(planned >= workload.get("plan_eligible"))
    if alive is None:
        return None
    return bool(alive > 0 and planned >= alive)


def workload_mismatch(header, workload):
    """Consistency notes between the run header and the workload line (plan 53
    M4: fixture with mismatched load). Informational, never fails a run."""
    notes = []
    if not header or not workload:
        return notes
    agents = header.get("agents")
    wl_agents = workload.get("agents")
    if agents is not None and wl_agents is not None and wl_agents != agents:
        notes.append("workload agents={} differs from header agents={}".format(wl_agents, agents))
    if agents is not None:
        for field in ("alive", "online", "bodies", "unique_agents"):
            value = workload.get(field)
            if value is not None and value > agents:
                notes.append("workload {}={} > header agents={}".format(field, value, agents))
    alive, online, bodies = workload.get("alive"), workload.get("online"), workload.get("bodies")
    if alive is not None and online is not None and online > alive:
        notes.append("workload online={} > alive={}".format(online, alive))
    if alive is not None and bodies is not None and bodies > alive:
        notes.append("workload bodies={} > alive={}".format(bodies, alive))
    with_plan, planned_ever = workload.get("with_plan"), workload.get("planned_ever")
    if with_plan is not None and planned_ever is not None and with_plan > planned_ever:
        notes.append("workload with_plan={} > planned_ever={}".format(with_plan, planned_ever))
    eligible = workload.get("plan_eligible")
    if alive is not None and eligible is not None and eligible > alive:
        notes.append("workload plan_eligible={} > alive={}".format(eligible, alive))
    external = workload.get("plan_external")
    if alive is not None and external is not None and external > alive:
        notes.append("workload plan_external={} > alive={}".format(external, alive))
    return notes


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
        "workload": {},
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
                    "plan_budget": None,
                    "plan_budget_us": None,
                    "nav_budget": None,
                    "nav_budget_us": None,
                }
                pb = RE_PLAN_BUDGET.search(line)
                if pb:
                    info["header"]["plan_budget"] = int(pb.group(1))
                    info["header"]["plan_budget_us"] = int(pb.group(2))
                nb = RE_NAV_BUDGET.search(line)
                if nb:
                    info["header"]["nav_budget"] = int(nb.group(1))
                    info["header"]["nav_budget_us"] = int(nb.group(2))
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
        m = RE_WORKLOAD.match(line)
        if m:
            info["workload"] = parse_kv_line(m.group(1))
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


def run_one(cfg, mode, level, agents, threads, repeat, outdir, logical_cores,
            warmup=None, ticks=None, window_from=None, tag_suffix=None, role=None):
    if warmup is None:
        warmup = cfg["warmup"]
    if ticks is None:
        ticks = cfg["ticks"]
    tag = "{}_{}_a{}_t{}_r{}".format(
        mode, safe_name(level or "demo"), agents, threads, repeat
    )
    if window_from is not None:
        tag += "_w{}".format(window_from)
    if tag_suffix:
        tag += "_{}".format(tag_suffix)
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
        ticks,
        warmup,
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
        "warmup": warmup,
        "ticks": ticks,
        "window": {"from": window_from, "to": window_from + ticks} if window_from is not None else None,
        "role": role,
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
        "workload": {},
        "workload_mismatch": [],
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
    record["workload"] = normalize_workload(parsed["workload"])
    header = parsed["header"]
    if header:
        record["pool_threads"] = header.get("pool_threads")
        record["header"] = header
        record["workload_mismatch"] = workload_mismatch(header, parsed["workload"])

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
        if rec.get("window"):
            # steady-mode windows are single measurements, not repeats of a
            # config: they are aggregated by compute_steady() instead.
            continue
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
            "workload": {},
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

        for field in WORKLOAD_FIELDS:
            group["workload"][field] = agg(field, "workload", digits=2)
        shares = [active_plan_share_pct(r.get("workload")) for r in ok]
        shares = [v for v in shares if v is not None]
        if shares:
            group["workload"]["active_plan_share_pct"] = {
                "mean": rnd(mean(shares), 2),
                "min": rnd(min(shares), 2),
                "max": rnd(max(shares), 2),
                "median": rnd(median(shares), 2),
                "n": len(shares),
                "values": [rnd(v, 2) for v in shares],
            }
        else:
            group["workload"]["active_plan_share_pct"] = None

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
# steady-state protocol (plan 53 M3/M4)
# --------------------------------------------------------------------------- #


def steady_schedule(first_pass, window, max_ticks, start=None, step=None):
    """Pairs of adjacent windows to probe for the steady state (plan 53 M4).

    One pair is two adjacent measured windows `(x, x+window]` and
    `(x+window, x+2*window]`, i.e. `--warmup x --ticks window` and
    `--warmup x+window --ticks window`. `x` of the first pair is `start`
    (default `first_pass` = the minimum number of ticks of the first GOAP pass,
    `ceil(agents / plan_budget)`). After a failed pair `x` advances
    geometrically by `window, 2*window, 4*window, ...`; `step` uses a fixed
    stride instead. A final pair ends exactly at `max_ticks` when that tick is
    not covered yet. Returns a list of `(a_warmup, b_warmup)` pairs.
    """
    if window < 1 or max_ticks < 2 * window:
        return []
    x0 = int(first_pass if start is None else start)
    pairs = []
    x = x0
    k = 0
    while x + 2 * window <= max_ticks:
        pairs.append((x, x + window))
        if step:
            x += int(step)
        else:
            x = x0 + window * ((1 << (k + 1)) - 1)
        k += 1
    last_end = pairs[-1][0] + 2 * window if pairs else None
    if last_end != max_ticks:
        a = max_ticks - 2 * window
        if a >= 0 and a not in [p[0] for p in pairs]:
            pairs.append((a, a + window))
    return pairs


def window_metrics(rec):
    """Flat metrics of one measured window (steady mode): tick statistics of
    ticks `window.from+1 .. window.to` plus the workload counters printed for
    the last measured tick (`window.to`)."""
    tick = rec.get("tick") or {}
    total = rec.get("total") or {}
    wl = rec.get("workload") or {}
    window = rec.get("window") or {}
    out = {
        "role": rec.get("role"),
        "tick_from": window.get("from"),
        "tick_to": window.get("to"),
        "ticks": rec.get("ticks"),
        "warmup": rec.get("warmup"),
        "tick_avg_ms": tick.get("avg_ms"),
        "tick_p50_ms": tick.get("p50_ms"),
        "tick_p95_ms": tick.get("p95_ms"),
        "tick_p99_ms": tick.get("p99_ms"),
        "tick_max_ms": tick.get("max_ms"),
        "tick_min_ms": tick.get("min_ms"),
        "total_ms": total.get("total_ms"),
        "ticks_per_s": total.get("ticks_per_s"),
        "active_plan_share_pct": rnd(active_plan_share_pct(wl), 2),
        "first_pass_complete": first_pass_complete(wl),
        "first_pass_basis": first_pass_basis(wl),
        "workload_mismatch": list(rec.get("workload_mismatch") or []),
        "stdout": (rec.get("files") or {}).get("stdout"),
    }
    for field in WORKLOAD_FIELDS:
        out[field] = wl.get(field)
    return out


def evaluate_steady(windows, tol_pct):
    """Selects the start and steady windows of one chain (plan 53 M4).

    `windows`: window dicts (see `window_metrics`) of one repeat in tick order.
    Windows with `role == "collect"` (the long measurement taken after the
    chain stabilised) never take part in the pairing: they start exactly at
    the end of the detection window, so pairing them would be meaningless.
    The window with `tick_from == 0` is the start window. The chain stabilises
    at the end of the second window of the first adjacent pair
    (`a.tick_to == b.tick_from`) where the first GOAP pass is complete in both
    windows (`planned_ever >= alive > 0`) and the active-plan share
    (`with_plan / alive * 100`) differs by at most `tol_pct` percentage points.
    `start_index` / `steady_index` index the probe windows only (no collect
    windows). Pure function of the window records — no binary needed
    (self-test)."""
    result = {
        "steady_reached": False,
        "steady_at_tick": None,
        "reason": None,
        "start_index": None,
        "steady_index": None,
        "pairs": [],
    }
    windows = [w for w in (windows or []) if w.get("role") != "collect"]
    if not windows:
        result["reason"] = "no windows measured"
        return result
    start_index = next((i for i, w in enumerate(windows) if w.get("tick_from") == 0), None)
    if start_index is None:
        result["reason"] = "no start window (tick_from=0)"
        return result
    result["start_index"] = start_index
    order = [start_index] + [i for i in range(len(windows)) if i != start_index]
    for pos in range(1, len(order)):
        i, j = order[pos - 1], order[pos]
        a, b = windows[i], windows[j]
        entry = {
            "a_from": a.get("tick_from"),
            "a_to": a.get("tick_to"),
            "b_from": b.get("tick_from"),
            "b_to": b.get("tick_to"),
            "adjacent": a.get("tick_to") == b.get("tick_from"),
            "share_a_pct": rnd(active_plan_share_pct(a), 2),
            "share_b_pct": rnd(active_plan_share_pct(b), 2),
            "diff_pct": None,
            "first_pass_a": first_pass_complete(a),
            "first_pass_b": first_pass_complete(b),
            "ok": False,
            "note": "",
        }
        if not entry["adjacent"]:
            entry["note"] = "not adjacent (gap {} ticks)".format(
                (b.get("tick_from") or 0) - (a.get("tick_to") or 0))
        elif not (entry["first_pass_a"] and entry["first_pass_b"]):
            entry["note"] = "first GOAP pass incomplete (planned_ever {} -> {})".format(
                a.get("planned_ever"), b.get("planned_ever"))
        elif entry["share_a_pct"] is None or entry["share_b_pct"] is None:
            entry["note"] = "no workload line"
        else:
            entry["diff_pct"] = rnd(entry["share_b_pct"] - entry["share_a_pct"], 2)
            if abs(entry["share_b_pct"] - entry["share_a_pct"]) <= tol_pct:
                entry["ok"] = True
            else:
                entry["note"] = "|Δshare| {} p.p. > {} p.p.".format(abs(entry["diff_pct"]), tol_pct)
        result["pairs"].append(entry)
        if entry["ok"]:
            result["steady_reached"] = True
            result["steady_at_tick"] = b.get("tick_to")
            result["steady_index"] = j
            break
    if not result["steady_reached"]:
        last = result["pairs"][-1] if result["pairs"] else None
        if last is None:
            result["reason"] = "only the start window was measured"
        else:
            result["reason"] = (
                "no adjacent pair met |Δshare| <= {} p.p. with the first GOAP pass complete "
                "up to tick {}: last pair {}-{} vs {}-{}: {}".format(
                    tol_pct,
                    last["b_to"],
                    last["a_from"],
                    last["a_to"],
                    last["b_from"],
                    last["b_to"],
                    last["note"] or "|Δshare| {} p.p.".format(last["diff_pct"]),
                )
            )
    return result


def window_delta(start, steady):
    """Steady minus start for the fields quoted in the summary (None if a
    window is missing or a field is absent)."""
    if not start or not steady:
        return None
    keys = (
        "tick_avg_ms", "tick_p95_ms", "tick_p99_ms", "tick_max_ms", "active_plan_share_pct",
        "planned_ever", "with_plan", "plan_backlog", "plan_age_max", "nav_waiting",
        "nav_age_max", "in_combat", "moved",
    )
    out = {}
    for key in keys:
        a, b = start.get(key), steady.get(key)
        out[key] = None if (a is None or b is None) else rnd(float(b) - float(a), 3)
    return out


def _mean_field(windows, field):
    vals = [w.get(field) for w in windows if w.get(field) is not None]
    if not vals:
        return None
    return rnd(mean(vals), 4)


def _mean_window(windows):
    if not windows:
        return None
    fields = (
        "tick_from", "tick_to", "ticks", "tick_avg_ms", "tick_p50_ms", "tick_p95_ms",
        "tick_p99_ms", "tick_max_ms", "tick_min_ms", "total_ms", "ticks_per_s",
        "active_plan_share_pct",
    ) + WORKLOAD_FIELDS
    out = {field: _mean_field(windows, field) for field in fields}
    out["repeats"] = len(windows)
    return out


def compute_steady(runs, steady_cfg):
    """Steady-state summary per (mode, level, agents, threads) from the window
    runs. `steady_cfg` is `meta["steady"]`; everything else is derived from
    the run records, so `--from-json` reproduces the same summary."""
    cfg = steady_cfg or {}
    window = cfg.get("window") or STEADY_DEFAULT_WINDOW
    tol_pct = cfg.get("tol_pct")
    if tol_pct is None:
        tol_pct = STEADY_DEFAULT_TOL_PCT
    max_ticks = cfg.get("max_ticks") or STEADY_DEFAULT_MAX_TICKS
    buckets = {}
    order = []
    for rec in runs:
        if not rec.get("window"):
            continue
        key = group_key(rec)
        if key not in buckets:
            buckets[key] = []
            order.append(key)
        buckets[key].append(rec)
    groups = []
    for key in order:
        recs = buckets[key]
        mode, level, agents, threads = key
        by_repeat = {}
        for rec in recs:
            by_repeat.setdefault(rec.get("repeat", 0), []).append(rec)
        repeat_entries = []
        for repeat in sorted(by_repeat):
            chain = sorted(by_repeat[repeat], key=lambda r: (r["window"]["from"], r["window"]["to"]))
            windows = [window_metrics(r) for r in chain]
            # The collection window is measured after the chain stabilised and
            # is never part of the pairing (see evaluate_steady).
            probe = [w for w in windows if w.get("role") != "collect"]
            collect = next((w for w in windows if w.get("role") == "collect"), None)
            evalres = evaluate_steady(probe, tol_pct)
            start = probe[evalres["start_index"]] if evalres["start_index"] is not None else None
            detect = probe[evalres["steady_index"]] if evalres["steady_index"] is not None else None
            steady, source = None, None
            if evalres["steady_reached"]:
                if collect is not None:
                    steady, source = collect, "collect"
                elif detect is not None:
                    steady, source = detect, "detect"
            repeat_entries.append({
                "repeat": repeat,
                "ok": all(r.get("ok") for r in chain),
                "errors": [r.get("error") for r in chain if r.get("error")],
                "steady_reached": evalres["steady_reached"],
                "steady_at_tick": evalres["steady_at_tick"],
                "reason": evalres["reason"],
                "pairs": evalres["pairs"],
                "start": start,
                "steady_detect": detect,
                "steady_collect": collect,
                "steady": steady,
                "steady_source": source,
                "delta": window_delta(start, steady),
                "windows": windows,
            })
        reached = bool(repeat_entries) and all(r["steady_reached"] for r in repeat_entries)
        at_ticks = [r["steady_at_tick"] for r in repeat_entries if r["steady_at_tick"] is not None]
        if not reached:
            group_source = None
        elif all(r["steady_source"] == "collect" for r in repeat_entries):
            group_source = "collect"
        else:
            group_source = "detect"
        plan_budget = next(
            (p for p in ((r.get("header") or {}).get("plan_budget") for r in recs) if p),
            None,
        ) or cfg.get("plan_budget") or DEFAULT_PLAN_BUDGET
        group = {
            "mode": mode,
            "level": level,
            "agents": agents,
            "threads": threads,
            "threads_label": "all logical cores" if threads == 0 else str(threads),
            "window": window,
            "max_ticks": max_ticks,
            "tol_pct": tol_pct,
            "collect_ticks": cfg.get("collect"),
            "plan_budget": plan_budget,
            "first_pass_min_ticks": -(-int(agents) // int(plan_budget)) if plan_budget else None,
            "repeats": repeat_entries,
            "steady_reached": reached,
            "steady_at_tick": max(at_ticks) if (reached and at_ticks) else None,
            "steady_source": group_source,
            "reasons": [r["reason"] for r in repeat_entries if r["reason"]],
            "start": _mean_window([r["start"] for r in repeat_entries if r["start"]]),
            "steady": _mean_window([r["steady"] for r in repeat_entries if r["steady"]]) if reached else None,
            "steady_detect": _mean_window([r["steady_detect"] for r in repeat_entries if r["steady_detect"]]),
            "steady_collect": _mean_window([r["steady_collect"] for r in repeat_entries if r["steady_collect"]]),
        }
        group["delta"] = window_delta(group["start"], group["steady"])
        groups.append(group)
    return groups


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


def build_markdown(meta, groups, scaling_rows, amdahl, failures, steady_groups=None):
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
    steady_cfg = meta.get("steady") or {}
    if steady_cfg.get("enabled"):
        lines.append("- steady mode: window {} ticks | search up to tick {} | tol {} p.p. | start {} | step {} | min-ticks {} | plan budget fallback {} | collect {} ticks".format(
            steady_cfg.get("window"), steady_cfg.get("max_ticks"), steady_cfg.get("tol_pct"),
            steady_cfg.get("start") if steady_cfg.get("start") is not None else "first GOAP pass",
            steady_cfg.get("step") if steady_cfg.get("step") is not None else "geometric (window, 2*window, ...)",
            "on" if steady_cfg.get("min_ticks") else "off", steady_cfg.get("plan_budget"),
            steady_cfg.get("collect") if steady_cfg.get("collect") else "off"))
        lines.append("")
        lines.append("**Steady mode (`--steady`)**: sections 1–5 are empty on purpose — each measured window is one "
                     "process invocation (`--warmup W --ticks <window>`), not a repeat of one config. Start/steady "
                     "windows, the window trace and the workload counters are in §7–§8. Repeats are interleaved "
                     "(the whole matrix runs once per repeat).")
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

    workload_groups = [g for g in sorted(groups, key=group_sort_key) if g.get("workload")]
    if workload_groups:
        lines.append("## 7. Workload counters (world sim, mean across repeats, plan 53 M3)")
        lines.append("")

        def wcell(wl, field, digits=1):
            entry = wl.get(field)
            if not entry:
                return "—"
            if entry["n"] > 1 and entry["min"] != entry["max"]:
                return "{} [{}–{}]".format(fmt(entry["mean"], digits), fmt(entry["min"], digits), fmt(entry["max"], digits))
            return fmt(entry["mean"], digits)

        rows = []
        for g in workload_groups:
            wl = g["workload"]
            rows.append([
                g["level"] or "—", g["agents"], g["threads_label"],
                wcell(wl, "agents", 0), wcell(wl, "alive", 0), wcell(wl, "online", 0), wcell(wl, "bodies", 0),
                wcell(wl, "planned_ever", 0), wcell(wl, "with_plan", 0), wcell(wl, "plan_processed", 1),
                wcell(wl, "plan_backlog", 0), wcell(wl, "plan_age_max", 0),
                wcell(wl, "nav_waiting", 0), wcell(wl, "nav_age_max", 0), wcell(wl, "nav_processed", 1),
                wcell(wl, "in_combat", 0), wcell(wl, "moved", 0), wcell(wl, "active_plan_share_pct", 1),
            ])
        lines.append(md_table(
            ["level", "agents", "threads", "agents", "alive", "online", "bodies", "planned_ever",
             "with_plan", "plan_processed", "plan_backlog", "plan_age_max", "nav_waiting", "nav_age_max",
             "nav_processed", "in_combat", "moved", "active-plan share %"], rows))
        lines.append("")
        lines.append("`workload : ...` describes the **last measured tick** of a run (plan 53 M3 + plan 62 M2: " +
                     "`plan_solved / plan_failed / plan_no_goal / plan_external / plan_eligible` are optional in " +
                     "old logs); values are means over repeats (range in brackets when repeats differ). " +
                     "`active-plan share %` = `with_plan / alive * 100`. `—` = no workload line (old binary or demo mode).")
        lines.append("")

    if steady_groups:
        lines.append("## 8. Steady-state windows (`--steady`, plan 53 M3/M4)")
        lines.append("")
        lines.append("Each window is a separate `gwe-headless --warmup W --ticks <window>` process: the tick lines cover "
                     "ticks `W+1..W+window` and the `workload` line is the world state after the last measured "
                     "tick (`tick=` printed 0-based, `W+window-1`). Steady "
                     "condition: an adjacent pair `(x, x+window]` / `(x+window, x+2*window]` in which the first GOAP "
                     "pass is complete in both windows (`planned_ever >= plan_eligible` with `alive > 0` on plan 62 M2 "
                     "logs; legacy logs without `plan_eligible` fall back to `planned_ever >= alive > 0` — the "
                     "`first_pass_basis` field records `eligible` or `alive-legacy`) and "
                     "`|Δ active-plan share| <= tol` percentage points.")
        lines.append("")
        lines.append("### 8.1 Start vs steady window (tick time)")
        lines.append("")
        rows = []
        for g in sorted(steady_groups, key=group_sort_key):
            for r in g["repeats"]:
                s, st, d = r.get("start") or {}, r.get("steady") or {}, r.get("delta") or {}
                rows.append([
                    g["level"] or "—", g["agents"], g["threads_label"], r["repeat"],
                    "yes" if r["steady_reached"] else "no",
                    r["steady_at_tick"] if r["steady_at_tick"] is not None else "—",
                    "{}..{}".format(s.get("tick_from"), s.get("tick_to")) if s else "—",
                    fmt(s.get("tick_avg_ms"), 3), fmt(s.get("tick_p95_ms"), 3), fmt(s.get("tick_p99_ms"), 3), fmt(s.get("tick_max_ms"), 3),
                    r.get("steady_source") or "—",
                    "{}..{} ({} ticks)".format(st.get("tick_from"), st.get("tick_to"), st.get("ticks")) if st else "—",
                    fmt(st.get("tick_avg_ms"), 3), fmt(st.get("tick_p95_ms"), 3), fmt(st.get("tick_p99_ms"), 3), fmt(st.get("tick_max_ms"), 3),
                    fmt(d.get("tick_avg_ms"), 3), fmt(d.get("tick_p99_ms"), 3),
                ])
        lines.append(md_table(
            ["level", "agents", "threads", "rep", "steady reached", "steady at tick", "start window",
             "start avg ms", "start p95 ms", "start p99 ms", "start max ms", "steady source", "steady window",
             "steady avg ms", "steady p95 ms", "steady p99 ms", "steady max ms", "Δ avg ms", "Δ p99 ms"], rows))
        lines.append("")
        lines.append("`steady source` = `collect` (the `--steady-collect` window measured after stabilisation — the "
                     "number to quote) or `detect` (only the short detection window: `--steady-collect 0`); "
                     "`—` = the chain never stabilised.")
        lines.append("")
        reasons = []
        for g in sorted(steady_groups, key=group_sort_key):
            for r in g["repeats"]:
                if not r["steady_reached"] and r.get("reason"):
                    reasons.append("- `{}` agents {} threads {} rep {}: {}".format(
                        g["level"] or "—", g["agents"], g["threads_label"], r["repeat"], r["reason"]))
        if reasons:
            lines.append("Steady state **not reached** (trace kept, no stabilization mark):")
            lines.append("")
            lines.extend(reasons)
            lines.append("")
        lines.append("### 8.2 Start vs steady window (workload counters)")
        lines.append("")
        rows = []
        for g in sorted(steady_groups, key=group_sort_key):
            for r in g["repeats"]:
                for phase in ("start", "steady"):
                    w = r.get(phase)
                    if not w:
                        continue
                    rows.append([
                        g["level"] or "—", g["agents"], g["threads_label"], r["repeat"], phase,
                        "{}..{}".format(w.get("tick_from"), w.get("tick_to")),
                        fmt(w.get("agents"), 0), fmt(w.get("alive"), 0), fmt(w.get("online"), 0), fmt(w.get("bodies"), 0),
                        fmt(w.get("planned_ever"), 0), fmt(w.get("with_plan"), 0), fmt(w.get("plan_processed"), 1),
                        fmt(w.get("plan_backlog"), 0), fmt(w.get("plan_age_max"), 0),
                        fmt(w.get("nav_waiting"), 0), fmt(w.get("nav_age_max"), 0), fmt(w.get("nav_processed"), 1),
                        fmt(w.get("in_combat"), 0), fmt(w.get("moved"), 0), fmt(w.get("active_plan_share_pct"), 2),
                    ])
        lines.append(md_table(
            ["level", "agents", "threads", "rep", "phase", "window", "agents", "alive", "online", "bodies",
             "planned_ever", "with_plan", "plan_processed", "plan_backlog", "plan_age_max",
             "nav_waiting", "nav_age_max", "nav_processed", "in_combat", "moved", "active-plan share %"], rows))
        lines.append("")
        lines.append("### 8.3 Window trace")
        lines.append("")
        rows = []
        for g in sorted(steady_groups, key=group_sort_key):
            for r in g["repeats"]:
                pair_map = {(p["b_from"], p["b_to"]): p for p in r.get("pairs") or []}
                for w in r.get("windows") or []:
                    p = pair_map.get((w.get("tick_from"), w.get("tick_to")))
                    if w.get("role") == "collect":
                        verdict = "collect: steady measurement ({} ticks)".format(w.get("ticks"))
                    elif p is None:
                        verdict = "—"
                    elif p["ok"]:
                        verdict = "ok: |Δshare| {} p.p.".format(abs(p["diff_pct"]))
                    else:
                        verdict = p["note"]
                    rows.append([
                        g["level"] or "—", g["agents"], g["threads_label"], r["repeat"],
                        w.get("role") or "—", w.get("tick_from"), w.get("tick_to"),
                        fmt(w.get("tick_avg_ms"), 3), fmt(w.get("tick_p95_ms"), 3), fmt(w.get("tick_p99_ms"), 3), fmt(w.get("tick_max_ms"), 3),
                        fmt(w.get("planned_ever"), 0), fmt(w.get("with_plan"), 0), fmt(w.get("alive"), 0),
                        fmt(w.get("active_plan_share_pct"), 2), fmt(w.get("moved"), 0),
                        "yes" if w.get("first_pass_complete") else "no",
                        verdict,
                    ])
        lines.append(md_table(
            ["level", "agents", "threads", "rep", "role", "tick from", "tick to", "avg ms", "p95 ms", "p99 ms", "max ms",
             "planned_ever", "with_plan", "alive", "active-plan share %", "moved", "first pass", "pair verdict"], rows))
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
] + ["wl_" + field + "_mean" for field in WORKLOAD_FIELDS] + ["wl_active_plan_share_pct_mean"]


def write_csv(path, groups, scaling_rows):
    scaling_index = {}
    for r in scaling_rows:
        scaling_index[(r["mode"], r["level"], r["agents"], r["threads"])] = r
    with open(path, "w", encoding="utf-8", newline="") as fh:
        writer = csv.writer(fh)
        writer.writerow(CSV_COLUMNS)
        for g in sorted(groups, key=group_sort_key):
            tick, total, budget = g["tick"], g["total"], g["budget"]
            wl = g.get("workload") or {}
            sc = scaling_index.get((g["mode"], g["level"], g["agents"], g["threads"]), {})

            def m(sub, field):
                entry = sub.get(field)
                return entry["mean"] if entry else ""


            row = [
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
            ]
            row += [m(wl, field) for field in WORKLOAD_FIELDS]
            row += [m(wl, "active_plan_share_pct")]
            writer.writerow(row)


RUN_CSV_COLUMNS = [
    "mode", "level", "agents", "threads", "threads_label", "repeat", "warmup", "ticks", "window_from", "window_to",
    "ok", "returncode", "error", "wall_s",
    "pool_threads", "tick_avg_ms", "tick_p50_ms", "tick_p95_ms", "tick_p99_ms", "tick_max_ms", "tick_min_ms",
    "total_ms", "ticks_per_s", "budget_avg_pct", "headroom_x", "load_total_ms",
] + ["wl_" + field for field in WORKLOAD_FIELDS] + [
    "wl_active_plan_share_pct", "workload_mismatch", "stdout", "stderr", "metrics",
]


def write_runs_csv(path, runs):
    with open(path, "w", encoding="utf-8", newline="") as fh:
        writer = csv.writer(fh)
        writer.writerow(RUN_CSV_COLUMNS)
        for r in runs:
            tick, total, budget = r.get("tick", {}), r.get("total", {}), r.get("budget", {})
            wl = r.get("workload") or {}
            window = r.get("window") or {}
            share = active_plan_share_pct(wl)
            row = [
                r["mode"], r["level"] or "", r["agents"], r["threads"], r["threads_label"], r["repeat"],
                r.get("warmup", ""), r.get("ticks", ""),
                window.get("from", "") if window else "", window.get("to", "") if window else "",
                "1" if r["ok"] else "0", r["returncode"] if r["returncode"] is not None else "",
                r.get("error") or "", rnd(r.get("wall_s"), 3), r.get("pool_threads") or "",
                tick.get("avg_ms", ""), tick.get("p50_ms", ""), tick.get("p95_ms", ""),
                tick.get("p99_ms", ""), tick.get("max_ms", ""), tick.get("min_ms", ""),
                total.get("total_ms", ""), total.get("ticks_per_s", ""),
                budget.get("avg_pct", ""), budget.get("headroom_x", ""),
                r.get("load", {}).get("total_ms", ""),
            ]
            row += [wl.get(field) if wl.get(field) is not None else "" for field in WORKLOAD_FIELDS]
            row += [
                rnd(share, 2) if share is not None else "",
                "; ".join(r.get("workload_mismatch") or []),
                r["files"]["stdout"], r["files"]["stderr"], r["files"].get("metrics") or "",
            ]
            writer.writerow(row)


STEADY_CSV_COLUMNS = [
    "mode", "level", "agents", "threads", "threads_label", "repeat", "window_ticks",
    "steady_reached", "steady_at_tick", "reason", "steady_source",
    "detect_tick_from", "detect_tick_to", "detect_tick_avg_ms",
    "collect_tick_from", "collect_tick_to", "collect_ticks", "collect_tick_avg_ms", "collect_tick_p99_ms",
    "start_tick_from", "start_tick_to", "start_tick_avg_ms", "start_tick_p95_ms", "start_tick_p99_ms", "start_tick_max_ms",
    "steady_tick_from", "steady_tick_to", "steady_tick_avg_ms", "steady_tick_p95_ms", "steady_tick_p99_ms", "steady_tick_max_ms",
    "delta_tick_avg_ms", "delta_tick_p99_ms",
    "start_active_plan_share_pct", "steady_active_plan_share_pct", "delta_active_plan_share_pct",
] + ["start_" + field for field in WORKLOAD_FIELDS] + ["steady_" + field for field in WORKLOAD_FIELDS]


def write_steady_csv(path, steady_groups):
    with open(path, "w", encoding="utf-8", newline="") as fh:
        writer = csv.writer(fh)
        writer.writerow(STEADY_CSV_COLUMNS)
        for g in sorted(steady_groups, key=group_sort_key):
            for r in g["repeats"]:
                s, st, d = r.get("start") or {}, r.get("steady") or {}, r.get("delta") or {}
                det, col = r.get("steady_detect") or {}, r.get("steady_collect") or {}
                row = [
                    g["mode"], g["level"] or "", g["agents"], g["threads"], g["threads_label"], r["repeat"], g["window"],
                    "1" if r["steady_reached"] else "0",
                    r["steady_at_tick"] if r["steady_at_tick"] is not None else "",
                    r.get("reason") or "",
                    r.get("steady_source") or "",
                    det.get("tick_from", ""), det.get("tick_to", ""), det.get("tick_avg_ms", ""),
                    col.get("tick_from", ""), col.get("tick_to", ""), col.get("ticks", ""),
                    col.get("tick_avg_ms", ""), col.get("tick_p99_ms", ""),
                    s.get("tick_from", ""), s.get("tick_to", ""), s.get("tick_avg_ms", ""), s.get("tick_p95_ms", ""),
                    s.get("tick_p99_ms", ""), s.get("tick_max_ms", ""),
                    st.get("tick_from", ""), st.get("tick_to", ""), st.get("tick_avg_ms", ""), st.get("tick_p95_ms", ""),
                    st.get("tick_p99_ms", ""), st.get("tick_max_ms", ""),
                    d.get("tick_avg_ms", ""), d.get("tick_p99_ms", ""),
                    s.get("active_plan_share_pct", ""), st.get("active_plan_share_pct", ""),
                    d.get("active_plan_share_pct", ""),
                ]
                row += [s.get(field) if s.get(field) is not None else "" for field in WORKLOAD_FIELDS]
                row += [st.get(field) if st.get(field) is not None else "" for field in WORKLOAD_FIELDS]
                writer.writerow(row)


WINDOW_CSV_COLUMNS = [
    "mode", "level", "agents", "threads", "threads_label", "repeat", "role",
    "tick_from", "tick_to", "ticks", "warmup",
    "tick_avg_ms", "tick_p50_ms", "tick_p95_ms", "tick_p99_ms", "tick_max_ms", "tick_min_ms",
    "total_ms", "ticks_per_s", "active_plan_share_pct", "first_pass_complete", "pair_verdict",
] + list(WORKLOAD_FIELDS) + ["stdout"]


def write_windows_csv(path, steady_groups):
    with open(path, "w", encoding="utf-8", newline="") as fh:
        writer = csv.writer(fh)
        writer.writerow(WINDOW_CSV_COLUMNS)
        for g in sorted(steady_groups, key=group_sort_key):
            for r in g["repeats"]:
                pair_map = {(p["b_from"], p["b_to"]): p for p in r.get("pairs") or []}
                for w in r.get("windows") or []:
                    p = pair_map.get((w.get("tick_from"), w.get("tick_to")))
                    if w.get("role") == "collect":
                        verdict = "collect: steady measurement ({} ticks)".format(w.get("ticks"))
                    elif p is None:
                        verdict = ""
                    elif p["ok"]:
                        verdict = "ok: |share diff| {} p.p.".format(abs(p["diff_pct"]))
                    else:
                        verdict = p["note"]
                    row = [
                        g["mode"], g["level"] or "", g["agents"], g["threads"], g["threads_label"], r["repeat"],
                        w.get("role") or "",
                        w.get("tick_from", ""), w.get("tick_to", ""), w.get("ticks", ""), w.get("warmup", ""),
                        w.get("tick_avg_ms", ""), w.get("tick_p50_ms", ""), w.get("tick_p95_ms", ""),
                        w.get("tick_p99_ms", ""), w.get("tick_max_ms", ""), w.get("tick_min_ms", ""),
                        w.get("total_ms", ""), w.get("ticks_per_s", ""),
                        w.get("active_plan_share_pct", ""),
                        "1" if w.get("first_pass_complete") else "0",
                        verdict,
                    ]
                    row += [w.get(field) if w.get(field) is not None else "" for field in WORKLOAD_FIELDS]
                    row += [w.get("stdout") or ""]
                    writer.writerow(row)


def write_outputs(outdir, meta, groups, scaling_rows, amdahl, runs, failures, args, steady_groups=None):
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
            "steady": steady_groups or [],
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
        if steady_groups:
            path = os.path.join(outdir, "perf_steady.csv")
            write_steady_csv(path, steady_groups)
            written.append(path)
            path = os.path.join(outdir, "perf_windows.csv")
            write_windows_csv(path, steady_groups)
            written.append(path)
    if write_all or wanted["markdown"]:
        path = os.path.join(outdir, "perf_table.md")
        with open(path, "w", encoding="utf-8", newline="\n") as fh:
            fh.write(build_markdown(meta, groups, scaling_rows, amdahl, failures, steady_groups))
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
    steady_groups = compute_steady(runs, meta.get("steady"))
    failures = [r for r in runs if not r.get("ok")]
    written = write_outputs(outdir, meta, groups, scaling_rows, amdahl, runs, failures, args, steady_groups)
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
    parser.add_argument("--steady", action="store_true", help="long-run steady-state mode (plan 53 M3/M4): start window + adjacent window pairs, one process per window; world sim only")
    parser.add_argument("--steady-window", type=int, default=STEADY_DEFAULT_WINDOW, help="ticks per measured window in steady mode, >= %d (default %%default)s)" % STEADY_MIN_WINDOW)
    parser.add_argument("--steady-max-ticks", type=int, default=STEADY_DEFAULT_MAX_TICKS, help="last tick searched for the steady state (default %(default)s)")
    parser.add_argument("--steady-tol", type=float, default=STEADY_DEFAULT_TOL_PCT, help="max |active-plan share difference| between the two windows of a pair, percentage points (default %(default)s)")
    parser.add_argument("--steady-start", type=int, default=None, help="tick where the first window pair starts (default: first GOAP pass, ceil(agents / plan_budget))")
    parser.add_argument("--steady-step", type=int, default=None, help="fixed stride between window pairs in ticks (default: geometric window, 2*window, 4*window, ...)")
    parser.add_argument("--steady-min-ticks", action="store_true", help="raise the search limit per group to first_pass + 2*window when that is larger")
    parser.add_argument("--steady-collect", type=int, default=STEADY_DEFAULT_COLLECT, help="ticks of the steady measurement taken after stabilisation, >= %d, 0 disables it (default %%default)s)" % STEADY_MIN_COLLECT)
    parser.add_argument("--plan-budget", type=int, default=DEFAULT_PLAN_BUDGET, help="plans/tick fallback for the first-pass estimate when the binary header does not print the plan budget (default %(default)s)")
    return parser.parse_args(argv)


def run_steady(args, cfg, meta, modes, agents_list, threads_list, repeats, outdir, logical_cores):
    """Long-run steady-state protocol (plan 53 M3/M4): one process per window.

    The start window is `--warmup 0 --ticks <window>`; every probe pair is two
    more invocations with `--warmup x` and `--warmup x+window`. The chain stops
    at the first pair that satisfies `evaluate_steady`; one collection window
    of `--steady-collect` ticks is then measured from `--warmup
    <steady_at_tick>` — that is the steady-state measurement quoted in the
    summary. Repeats are interleaved: the whole matrix runs once per repeat."""
    window = args.steady_window
    tol_pct = args.steady_tol
    max_ticks = args.steady_max_ticks
    collect_ticks = args.steady_collect
    meta["steady"] = {
        "enabled": True,
        "window": window,
        "max_ticks": max_ticks,
        "tol_pct": tol_pct,
        "collect": collect_ticks,
        "start": args.steady_start,
        "step": args.steady_step,
        "min_ticks": bool(args.steady_min_ticks),
        "plan_budget": args.plan_budget,
    }
    meta["ticks"] = window
    meta["warmup"] = None
    world_modes = [(m, lv) for (m, lv) in modes if m == "world"]
    if len(world_modes) != len(modes):
        print("perf_bench: steady mode measures the world sim only; demo groups are skipped", file=sys.stderr)
    if args.list or args.dry_run:
        print("perf_bench: steady mode: the probe schedule is adaptive (first GOAP pass from the header plan "
              "budget, then pairs of adjacent {}-tick windows up to tick {}, then one {}-tick collection "
              "window); one process per window, start window first:".format(
                  window, max_ticks, collect_ticks if collect_ticks else 0))
        for (mode, level) in world_modes:
            for agents in agents_list:
                for threads in threads_list:
                    cmd = build_command(cfg["binary"], cfg["root"], mode, level, agents, threads, window, 0,
                                        args.profile, None, cfg["extra_flags"])
                    print("  " + " ".join(cmd))
        return 0
    os.makedirs(outdir, exist_ok=True)
    runs = []
    # Interleaved repeats: the whole matrix runs once per repeat, so slow
    # drift of a shared machine is spread over all configurations.
    chains = [
        (mode, level, agents, threads, repeat)
        for repeat in range(repeats)
        for (mode, level) in world_modes
        for agents in agents_list
        for threads in threads_list
    ]
    total_groups = len(chains)
    for done, (mode, level, agents, threads, repeat) in enumerate(chains, 1):
        label = "{}:{}:a{}:t{}:r{}".format(mode, level or "demo", agents, threads, repeat)
        print("[{}/{}] {} steady chain (window {} ticks, search up to tick {}, collect {} ticks)".format(
            done, total_groups, label, window, max_ticks, collect_ticks), flush=True)
        cache = {}

        def run_window(warmup_from, ticks=None, role="probe"):
            ticks = ticks or window
            key = (warmup_from, ticks, role)
            if key in cache:
                return cache[key]
            rec = run_one(cfg, mode, level, agents, threads, repeat, outdir, logical_cores,
                          warmup=warmup_from, ticks=ticks, window_from=warmup_from,
                          tag_suffix=None if role == "probe" else role, role=role)
            cache[key] = rec
            runs.append(rec)
            if rec["ok"]:
                wl = rec["workload"]
                print("    {:<8} w={:<5} ticks {}-{}: avg {:.3f} ms, p95 {:.3f} ms, p99 {} ms, "
                      "planned_ever={} with_plan={} alive={} moved={} (wall {:.1f} s)".format(
                          role, warmup_from, warmup_from, warmup_from + ticks,
                          rec["tick"].get("avg_ms") or 0.0, rec["tick"].get("p95_ms") or 0.0,
                          rec["tick"].get("p99_ms"), wl.get("planned_ever"), wl.get("with_plan"),
                          wl.get("alive"), wl.get("moved"), rec["wall_s"] or 0.0), flush=True)
            else:
                print("    {:<8} w={:<5} FAILED: {}".format(role, warmup_from, rec.get("error")), flush=True)
            return rec

        start_rec = run_window(0, role="start")
        plan_budget = ((start_rec.get("header") or {}).get("plan_budget")
                       or args.plan_budget or DEFAULT_PLAN_BUDGET)
        first_pass = -(-int(agents) // int(plan_budget)) if plan_budget else 0
        limit = max_ticks
        if args.steady_min_ticks:
            limit = max(limit, first_pass + 2 * window)
        pairs = steady_schedule(first_pass, window, limit, start=args.steady_start, step=args.steady_step)
        print("    plan budget {} -> first GOAP pass >= {} ticks; {} candidate pairs, last ends at tick {}".format(
            plan_budget, first_pass, len(pairs), pairs[-1][1] + window if pairs else 0), flush=True)
        ev = evaluate_steady([window_metrics(start_rec)], tol_pct)
        for (a, b) in pairs:
            run_window(a)
            run_window(b)
            chain = sorted(cache.values(), key=lambda r: (r["window"]["from"], r["window"]["to"]))
            ev = evaluate_steady([window_metrics(r) for r in chain], tol_pct)
            if ev["steady_reached"]:
                break
        if ev["steady_reached"]:
            print("    steady reached at tick {} (detection window {}-{})".format(
                ev["steady_at_tick"], ev["steady_at_tick"] - window, ev["steady_at_tick"]), flush=True)
            if collect_ticks:
                collect_rec = run_window(ev["steady_at_tick"], ticks=collect_ticks, role="collect")
                if collect_rec["ok"]:
                    print("    collect window {}-{}: avg {:.3f} ms, p95 {:.3f} ms, p99 {} ms".format(
                        ev["steady_at_tick"], ev["steady_at_tick"] + collect_ticks,
                        collect_rec["tick"].get("avg_ms") or 0.0, collect_rec["tick"].get("p95_ms") or 0.0,
                        collect_rec["tick"].get("p99_ms")), flush=True)
        else:
            print("    steady NOT reached: {} (trace kept, no collect window)".format(ev["reason"]), flush=True)

    groups = []
    scaling_rows, amdahl = [], []
    steady_groups = compute_steady(runs, meta["steady"])
    failures = [r for r in runs if not r["ok"]]
    written = write_outputs(outdir, meta, groups, scaling_rows, amdahl, runs, failures, args, steady_groups)
    print("perf_bench: wrote {}".format(", ".join(written)))
    if failures:
        print("perf_bench: {} of {} window runs failed".format(len(failures), len(runs)), file=sys.stderr)
        return 1
    return 0


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)

    if args.from_json:
        return rerender(args)
    if args.steady:
        if args.steady_window < STEADY_MIN_WINDOW:
            print("error: --steady-window must be >= {} ticks".format(STEADY_MIN_WINDOW), file=sys.stderr)
            return 2
        if args.steady_step is not None and args.steady_step < 1:
            print("error: --steady-step must be >= 1", file=sys.stderr)
            return 2
        if args.steady_max_ticks < 2 * args.steady_window:
            print("error: --steady-max-ticks must be >= 2 * --steady-window", file=sys.stderr)
            return 2
        if args.steady_collect != 0 and args.steady_collect < STEADY_MIN_COLLECT:
            print("error: --steady-collect must be 0 (off) or >= {} ticks".format(STEADY_MIN_COLLECT), file=sys.stderr)
            return 2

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
    if args.steady:
        return run_steady(args, cfg, meta, modes, agents_list, threads_list, repeats, outdir, logical_cores)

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
