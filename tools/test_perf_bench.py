#!/usr/bin/env python3
"""Self-test for `tools/perf_bench.py` (plan 53 M4).

Stdlib only (unittest). Covers:
  * old binary output (no `p99`, no `workload : ...` line) -> nulls, no crash;
  * new output (p99 + all 17 workload fields);
  * workload line with missing fields, zeros and a non-numeric token;
  * mismatched load (header `agents=N` vs the workload line);
  * the steady-state selector, the probe schedule and the collection window
    (pure functions);
  * the CSV/JSON/Markdown writers keep the declared column sets.

Run from the `gwe` repository root:
  python tools/test_perf_bench.py
  python -m py_compile tools/perf_bench.py tools/test_perf_bench.py
"""

import csv
import os
import sys
import tempfile
import types
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import perf_bench as pb  # noqa: E402


OLD_STDOUT = """\
gwe-headless: world sim | level=factory agents=1000 ticks=300 @ 60 Hz | plan budget 32 plans / 8000 us per tick | nav budget 32 paths / 8000 us per tick | 24 ECS worker threads
level    : root=D:/Games/GlobalWarRust path=levels/factory/level.cform bytes=1 (1.0 MB) verts=1 faces=1
load     : read=1.0 ms | parse=2.0 ms | trimesh_prep=3.0 ms (tris=1 verts=1) | body=4.0 ms | spawn=5.0 ms
spawn    : agents=1000 walkable_points=10 waypoints=20
tick time (ms): avg 1.218 | p50 1.100 | p95 1.708 | max 2.900 | min 0.900
total: 365.40 ms for 300 ticks (1.218 ms/tick overall, 5.00 s simulated, 821 ticks/s)
budget: 16.667 ms/tick at 60 Hz -> avg 7.3% (headroom 13.7x), p95 10.2%, max 17.4%
goap  : planned/tick 32.00 (max 32 in one tick) | solved/tick 32.00 | failed 0 | deferred backlog avg 0.00
"""

NEW_STDOUT = OLD_STDOUT.replace(
    "tick time (ms): avg 1.218 | p50 1.100 | p95 1.708 | max 2.900 | min 0.900",
    "tick time (ms): avg 1.218 | p50 1.100 | p95 1.708 | p99 2.495 | max 2.900 | min 0.900",
) + (
    "workload : tick=300 | agents=1000 alive=998 online=998 bodies=998 | planned_ever=1000 "
    "with_plan=989 plan_processed=32 plan_backlog=0 plan_age_max=0 | nav_waiting=3 nav_age_max=5 "
    "nav_processed=4 | in_combat=0 moved=894 | unique_agents=998 unique_planned_ever=1000\n"
)

PARTIAL_STDOUT = OLD_STDOUT + (
    "workload : tick=12 | agents=1000 alive=1000 | planned_ever=64 with_plan=0 plan_backlog=64 "
    "| moved=0 garbage=nan | agents_extra=1000\n"
)

MISMATCH_STDOUT = OLD_STDOUT + (
    "workload : tick=300 | agents=1200 alive=1200 online=1200 bodies=1200 | planned_ever=1200 "
    "with_plan=600 plan_processed=32 plan_backlog=0 plan_age_max=0 | nav_waiting=0 nav_age_max=0 "
    "nav_processed=0 | in_combat=0 moved=500 | unique_agents=1200 unique_planned_ever=1200\n"
)

# Plan 62 M2 workload line: real planning participants, no-goal rejections,
# external-order plans and the agreed eligible denominator.
M2_STDOUT = OLD_STDOUT + (
    "workload : tick=300 | agents=1000 alive=998 online=998 bodies=998 | planned_ever=990 "
    "with_plan=989 plan_processed=32 plan_solved=30 plan_failed=2 plan_no_goal=4 "
    "plan_external=3 plan_eligible=990 plan_backlog=0 plan_age_max=0 | nav_waiting=3 "
    "nav_age_max=5 nav_processed=4 | in_combat=0 moved=894 | unique_agents=998 "
    "unique_planned_ever=1000\n"
)

# A dead slot that still holds a plan: old `planned_ever >= alive` passed, the
# plan 62 M2 eligible criterion (`plan_eligible` includes the unprocessed live
# agent, excludes the dead one) correctly reports the first pass incomplete.
M2_DEAD_SLOT_STDOUT = OLD_STDOUT + (
    "workload : tick=300 | agents=1000 alive=999 online=999 bodies=999 | planned_ever=999 "
    "with_plan=500 plan_processed=1 plan_solved=0 plan_failed=1 plan_no_goal=0 "
    "plan_external=1 plan_eligible=1000 plan_backlog=0 plan_age_max=0 | nav_waiting=0 "
    "nav_age_max=0 nav_processed=0 | in_combat=0 moved=500 | unique_agents=1000 "
    "unique_planned_ever=999\n"
)


def make_run(mode="world", level="factory", agents=1000, threads=24, repeat=0, warmup=None,
             ticks=120, tick_avg=1.2, planned_ever=1000, alive=1000, with_plan=900, ok=True,
             header_agents=None, role=None):
    window = None if warmup is None else {"from": warmup, "to": warmup + ticks}
    return {
        "mode": mode,
        "level": level,
        "agents": agents,
        "threads": threads,
        "threads_label": str(threads),
        "repeat": repeat,
        "warmup": warmup,
        "ticks": ticks,
        "window": window,
        "role": role,
        "ok": ok,
        "returncode": 0 if ok else 1,
        "error": None if ok else "boom",
        "wall_s": 1.0,
        "pool_threads": threads,
        "tick": {"avg_ms": tick_avg, "p50_ms": tick_avg * 0.9, "p95_ms": tick_avg * 1.3,
                 "p99_ms": tick_avg * 1.6, "max_ms": tick_avg * 2.0, "min_ms": tick_avg * 0.7},
        "total": {"total_ms": tick_avg * ticks, "ticks": ticks, "ticks_per_s": 1000.0 / tick_avg},
        "budget": {"avg_pct": tick_avg / 16.667 * 100.0, "headroom_x": 16.667 / tick_avg,
                   "p95_pct": None, "max_pct": None},
        "phases": {},
        "combat_phases": {},
        "load": {},
        "counters": {},
        "workload": pb.normalize_workload({
            "tick": 0 if warmup is None else warmup + ticks,
            "agents": agents, "alive": alive, "online": alive, "bodies": alive,
            "planned_ever": planned_ever, "with_plan": with_plan, "plan_processed": 32,
            "plan_backlog": 0, "plan_age_max": 0, "nav_waiting": 0, "nav_age_max": 0,
            "nav_processed": 0, "in_combat": 0, "moved": alive // 2,
            "unique_agents": alive, "unique_planned_ever": planned_ever,
        }),
        "workload_mismatch": [],
        "header": {"kind": "world", "level": level, "agents": header_agents or agents,
                   "ticks": ticks, "hz": 60, "pool_threads": threads,
                   "plan_budget": 32, "plan_budget_us": 8000, "nav_budget": 32, "nav_budget_us": 8000},
        "zones": [],
        "files": {"dir": "runs/x", "stdout": "runs/x/stdout.txt", "stderr": "runs/x/stderr.txt",
                  "metrics": None},
    }


class ParseTests(unittest.TestCase):
    def test_world_pool_owner_does_not_change_series_parsing(self):
        previous = pb.parse_stdout(NEW_STDOUT)
        output = NEW_STDOUT.replace("ECS worker threads", "Rayon worker threads")
        self.assertNotEqual(output, NEW_STDOUT)
        self.assertEqual(pb.parse_stdout(output)["header"], previous["header"])

    def test_old_output_has_nulls(self):
        info = pb.parse_stdout(OLD_STDOUT)
        self.assertEqual(info["tick"]["avg_ms"], 1.218)
        self.assertIsNone(info["tick"]["p99_ms"])
        self.assertEqual(info["workload"], {})
        self.assertEqual(info["header"]["plan_budget"], 32)
        self.assertEqual(info["header"]["nav_budget"], 32)
        wl = pb.normalize_workload(info["workload"])
        self.assertEqual(set(wl), set(pb.WORKLOAD_FIELDS))
        self.assertTrue(all(v is None for v in wl.values()))
        self.assertIsNone(pb.active_plan_share_pct(wl))
        self.assertIsNone(pb.first_pass_complete(wl))
        self.assertEqual(pb.workload_mismatch(info["header"], info["workload"]), [])

    def test_new_output_parses_p99_and_workload(self):
        info = pb.parse_stdout(NEW_STDOUT)
        self.assertEqual(info["tick"]["p99_ms"], 2.495)
        wl = pb.normalize_workload(info["workload"])
        self.assertEqual(wl["tick"], 300)
        self.assertEqual(wl["agents"], 1000)
        self.assertEqual(wl["alive"], 998)
        self.assertEqual(wl["bodies"], 998)
        self.assertEqual(wl["planned_ever"], 1000)
        self.assertEqual(wl["with_plan"], 989)
        self.assertEqual(wl["plan_processed"], 32)
        self.assertEqual(wl["plan_age_max"], 0)
        self.assertEqual(wl["nav_waiting"], 3)
        self.assertEqual(wl["nav_age_max"], 5)
        self.assertEqual(wl["nav_processed"], 4)
        self.assertEqual(wl["moved"], 894)
        self.assertEqual(wl["unique_agents"], 998)
        self.assertEqual(wl["unique_planned_ever"], 1000)
        self.assertAlmostEqual(pb.active_plan_share_pct(wl), 989.0 / 998.0 * 100.0, places=6)
        self.assertTrue(pb.first_pass_complete(wl))
        self.assertEqual(pb.workload_mismatch(info["header"], info["workload"]), [])

    def test_partial_workload_keeps_nulls_and_zeros(self):
        info = pb.parse_stdout(PARTIAL_STDOUT)
        raw = info["workload"]
        self.assertEqual(raw["tick"], 12)
        self.assertEqual(raw["moved"], 0)
        self.assertNotIn("garbage", raw)          # non-numeric token ignored
        self.assertEqual(raw["agents_extra"], 1000)  # unknown numeric key kept
        wl = pb.normalize_workload(raw)
        for field in ("online", "bodies", "plan_processed", "plan_age_max", "nav_waiting",
                      "nav_age_max", "nav_processed", "in_combat", "unique_agents",
                      "unique_planned_ever"):
            self.assertIsNone(wl[field], field)
        self.assertEqual(wl["moved"], 0)
        self.assertEqual(pb.active_plan_share_pct(wl), 0.0)
        self.assertFalse(pb.first_pass_complete(wl))
        self.assertEqual(pb.workload_mismatch(info["header"], raw), [])

    def test_mismatched_load_is_reported(self):
        info = pb.parse_stdout(MISMATCH_STDOUT)
        notes = pb.workload_mismatch(info["header"], info["workload"])
        self.assertTrue(any("differs from header agents=1000" in n for n in notes), notes)

    def test_share_without_alive_is_null(self):
        self.assertIsNone(pb.active_plan_share_pct({"with_plan": 5, "alive": 0, "agents": 0}))
        self.assertIsNone(pb.active_plan_share_pct({}))
        self.assertEqual(pb.active_plan_share_pct({"with_plan": 5, "alive": 0, "agents": 10}), 50.0)

    def test_m2_workload_fields_and_eligible_criterion(self):
        info = pb.parse_stdout(M2_STDOUT)
        wl = pb.normalize_workload(info["workload"])
        self.assertEqual(wl["plan_solved"], 30)
        self.assertEqual(wl["plan_failed"], 2)
        self.assertEqual(wl["plan_no_goal"], 4)
        self.assertEqual(wl["plan_external"], 3)
        self.assertEqual(wl["plan_eligible"], 990)
        self.assertEqual(wl["plan_processed"], 32)
        self.assertEqual(wl["planned_ever"], 990)
        self.assertEqual(pb.first_pass_basis(wl), "eligible")
        self.assertTrue(pb.first_pass_complete(wl))
        self.assertEqual(pb.workload_mismatch(info["header"], info["workload"]), [])

    def test_legacy_logs_report_alive_basis(self):
        info = pb.parse_stdout(NEW_STDOUT)
        basis = pb.first_pass_basis(info["workload"])
        self.assertEqual(basis, "alive-legacy")
        self.assertTrue(pb.first_pass_complete(info["workload"]))
        # Old log without the M2 keys normalizes them to absent/null.
        wl = pb.normalize_workload(info["workload"])
        for field in ("plan_solved", "plan_failed", "plan_no_goal", "plan_external", "plan_eligible"):
            self.assertIsNone(wl[field], field)
        self.assertIsNone(pb.first_pass_basis({}))

    def test_dead_slot_or_external_plan_does_not_satisfy_first_pass(self):
        info = pb.parse_stdout(M2_DEAD_SLOT_STDOUT)
        wl = pb.normalize_workload(info["workload"])
        self.assertEqual(pb.first_pass_basis(wl), "eligible")
        # alive=999, planned_ever=999 would pass the legacy `planned >= alive`,
        # but one live agent is still owed planning (plan_eligible=1000).
        self.assertFalse(pb.first_pass_complete(wl))
        self.assertEqual(pb.first_pass_basis({"planned_ever": 1000, "alive": 998}), "alive-legacy")
        # Dead slots are excluded from planned_ever: alive=0 is never complete.
        self.assertFalse(pb.first_pass_complete({"planned_ever": 0, "alive": 0, "plan_eligible": 0}))


class ScheduleTests(unittest.TestCase):
    def test_geometric_schedule_for_10k(self):
        pairs = pb.steady_schedule(313, 120, 2100)
        self.assertEqual(pairs, [(313, 433), (433, 553), (673, 793), (1153, 1273), (1860, 1980)])
        self.assertEqual(pairs[-1][1] + 120, 2100)

    def test_schedule_for_1k_and_fixed_step(self):
        pairs = pb.steady_schedule(32, 120, 2100)
        self.assertEqual(pairs[0], (32, 152))
        self.assertEqual(pairs[1], (152, 272))
        self.assertEqual(pairs[-1][1] + 120, 2100)
        fixed = pb.steady_schedule(32, 120, 600, step=120)
        self.assertEqual(fixed, [(32, 152), (152, 272), (272, 392), (360, 480)])
        self.assertEqual(pb.steady_schedule(32, 120, 100), [])
        # explicit start overrides first_pass
        self.assertEqual(pb.steady_schedule(32, 120, 400, start=100), [(100, 220), (160, 280)])


def windows_from_runs(runs):
    return [pb.window_metrics(r) for r in runs]


class SteadyTests(unittest.TestCase):
    def test_reaches_steady_at_second_pair(self):
        runs = [
            make_run(warmup=0, planned_ever=10, with_plan=1),
            make_run(warmup=313, planned_ever=1000, with_plan=500),
            make_run(warmup=433, planned_ever=1000, with_plan=520),
        ]
        res = pb.evaluate_steady(windows_from_runs(runs), 2.0)
        self.assertTrue(res["steady_reached"])
        self.assertEqual(res["steady_at_tick"], 553)
        self.assertEqual(res["steady_index"], 2)
        self.assertEqual(res["start_index"], 0)
        self.assertEqual(len(res["pairs"]), 2)
        self.assertFalse(res["pairs"][0]["adjacent"])

    def test_not_reached_keeps_trace_and_reason(self):
        runs = [
            make_run(warmup=0, planned_ever=1000, with_plan=100),
            make_run(warmup=313, planned_ever=1000, with_plan=500),
            make_run(warmup=433, planned_ever=1000, with_plan=600),
        ]
        res = pb.evaluate_steady(windows_from_runs(runs), 2.0)
        self.assertFalse(res["steady_reached"])
        self.assertIsNone(res["steady_at_tick"])
        self.assertIn("no adjacent pair", res["reason"])
        self.assertEqual(res["pairs"][-1]["diff_pct"], 10.0)

    def test_first_pass_incomplete_blocks_steady(self):
        runs = [
            make_run(warmup=0, planned_ever=10, with_plan=1),
            make_run(warmup=100, planned_ever=500, alive=1000, with_plan=500),
            make_run(warmup=220, planned_ever=500, alive=1000, with_plan=500),
        ]
        res = pb.evaluate_steady(windows_from_runs(runs), 2.0)
        self.assertFalse(res["steady_reached"])
        self.assertIn("first GOAP pass incomplete", res["pairs"][-1]["note"])

    def test_compute_steady_group(self):
        runs = [
            make_run(warmup=0, planned_ever=10, with_plan=1),
            make_run(warmup=313, planned_ever=1000, with_plan=500),
            make_run(warmup=433, planned_ever=1000, with_plan=520),
        ]
        groups = pb.compute_steady(runs, {"enabled": True, "window": 120, "max_ticks": 2100,
                                          "tol_pct": 2.0, "plan_budget": 32})
        self.assertEqual(len(groups), 1)
        g = groups[0]
        self.assertTrue(g["steady_reached"])
        self.assertEqual(g["steady_at_tick"], 553)
        self.assertEqual(g["first_pass_min_ticks"], 32)
        self.assertEqual(g["start"]["tick_to"], 120)
        self.assertEqual(g["steady"]["tick_to"], 553)
        self.assertAlmostEqual(g["delta"]["active_plan_share_pct"], 51.9, places=2)
        # windows are not treated as repeats of one config
        self.assertEqual(pb.aggregate(runs), [])
        self.assertEqual(g["steady_source"], "detect")   # no collect window was run
        self.assertIsNone(g["steady_collect"])
        self.assertEqual(g["repeats"][0]["steady_source"], "detect")

    def test_collect_window_is_quoted_and_never_paired(self):
        runs = [
            make_run(warmup=0, planned_ever=10, with_plan=1, role="start"),
            make_run(warmup=313, planned_ever=1000, with_plan=500, role="probe"),
            make_run(warmup=433, planned_ever=1000, with_plan=520, role="probe"),
            make_run(warmup=553, ticks=1800, planned_ever=1000, with_plan=525, role="collect"),
        ]
        cfg = {"enabled": True, "window": 120, "max_ticks": 3600, "tol_pct": 2.0,
               "plan_budget": 32, "collect": 1800}
        g = pb.compute_steady(runs, cfg)[0]
        self.assertTrue(g["steady_reached"])
        self.assertEqual(g["steady_at_tick"], 553)
        self.assertEqual(g["steady_source"], "collect")
        r = g["repeats"][0]
        self.assertEqual(r["steady_source"], "collect")
        self.assertEqual(r["steady_detect"]["tick_to"], 553)
        self.assertEqual(r["steady_detect"]["ticks"], 120)
        self.assertEqual(r["steady_collect"]["tick_from"], 553)
        self.assertEqual(r["steady_collect"]["ticks"], 1800)
        self.assertEqual(r["steady"]["ticks"], 1800)          # quoted window
        self.assertEqual(g["steady"]["ticks"], 1800)
        self.assertEqual(g["steady_detect"]["tick_to"], 553)
        # the collect window starts exactly at the detection window's end and
        # must not be paired with it
        self.assertEqual(len(r["pairs"]), 2)
        self.assertFalse(any(p["b_from"] == 553 for p in r["pairs"]))
        # evaluate_steady ignores collect windows even when handed the full chain
        res = pb.evaluate_steady(windows_from_runs(runs), 2.0)
        self.assertTrue(res["steady_reached"])
        self.assertEqual(res["steady_at_tick"], 553)
        self.assertEqual(len(res["pairs"]), 2)

    def test_not_reached_has_no_collect_window(self):
        runs = [
            make_run(warmup=0, planned_ever=1000, with_plan=100, role="start"),
            make_run(warmup=313, planned_ever=1000, with_plan=500, role="probe"),
            make_run(warmup=433, planned_ever=1000, with_plan=600, role="probe"),
        ]
        cfg = {"enabled": True, "window": 120, "max_ticks": 3600, "tol_pct": 2.0,
               "plan_budget": 32, "collect": 1800}
        g = pb.compute_steady(runs, cfg)[0]
        self.assertFalse(g["steady_reached"])
        self.assertIsNone(g["steady_at_tick"])
        self.assertIsNone(g["steady_source"])
        self.assertIsNone(g["steady"])
        self.assertIsNone(g["steady_collect"])
        r = g["repeats"][0]
        self.assertIsNone(r["steady_collect"])
        self.assertIsNone(r["steady_source"])
        self.assertIn("no adjacent pair", r["reason"])


class CliTests(unittest.TestCase):
    def test_steady_collect_default_and_bounds(self):
        args = pb.parse_args(["--steady"])
        self.assertEqual(args.steady_collect, pb.STEADY_DEFAULT_COLLECT)
        self.assertEqual(args.steady_collect, 1800)
        self.assertEqual(args.steady_max_ticks, 3600)
        self.assertEqual(args.steady_window, 120)
        # a shorter collection is refused, 0 turns it off
        self.assertEqual(pb.main(["--steady", "--steady-collect", "100"]), 2)
        self.assertEqual(pb.main(["--steady", "--steady-window", "60"]), 2)
        self.assertEqual(pb.main(["--steady", "--steady-max-ticks", "200"]), 2)
        self.assertEqual(pb.parse_args(["--steady", "--steady-collect", "0"]).steady_collect, 0)

    def test_run_one_tags_role_and_window(self):
        cfg = {"binary": "x", "root": "r", "ticks": 120, "warmup": 0, "profile": "off",
               "extra_flags": [], "timeout": 5, "dry_run": True}
        with tempfile.TemporaryDirectory() as tmp:
            probe = pb.run_one(cfg, "world", "factory", 1000, 24, 0, tmp, 24,
                               warmup=313, ticks=120, window_from=313, role="probe")
            collect = pb.run_one(cfg, "world", "factory", 1000, 24, 0, tmp, 24,
                                 warmup=553, ticks=1800, window_from=553,
                                 tag_suffix="collect", role="collect")
        self.assertEqual(probe["role"], "probe")
        self.assertNotIn("_collect", probe["files"]["dir"])
        self.assertEqual(collect["role"], "collect")
        self.assertEqual(collect["window"], {"from": 553, "to": 2353})
        self.assertIn("_w553_collect", collect["files"]["dir"])


class WriterTests(unittest.TestCase):
    def test_normal_mode_outputs(self):
        runs = [make_run(warmup=None, ticks=300, repeat=0, tick_avg=1.2),
                make_run(warmup=None, ticks=300, repeat=1, tick_avg=1.4)]
        groups = pb.aggregate(runs)
        self.assertEqual(len(groups), 1)
        wl = groups[0]["workload"]
        self.assertEqual(wl["with_plan"]["mean"], 900)
        self.assertAlmostEqual(wl["active_plan_share_pct"]["mean"], 90.0)
        scaling, amdahl = pb.compute_scaling(groups)
        meta = {"generated": "now", "binary": "x", "root": "r", "ticks": 300, "warmup": 30,
                "repeats": 2, "profile": "metrics", "extra_flags": [], "logical_cores": 24}
        md = pb.build_markdown(meta, groups, scaling, amdahl, [], [])
        self.assertIn("## 7. Workload counters", md)
        self.assertIn("active-plan share %", md)
        with tempfile.TemporaryDirectory() as tmp:
            args = types.SimpleNamespace(json=True, csv=True, markdown=True)
            written = pb.write_outputs(tmp, meta, groups, scaling, amdahl, runs, [], args, [])
            names = sorted(os.path.basename(p) for p in written)
            self.assertEqual(names, ["perf_results.csv", "perf_results.json", "perf_runs.csv", "perf_table.md"])
            for name, cols in (("perf_results.csv", pb.CSV_COLUMNS), ("perf_runs.csv", pb.RUN_CSV_COLUMNS)):
                with open(os.path.join(tmp, name), newline="", encoding="utf-8") as fh:
                    rows = list(csv.reader(fh))
                self.assertEqual(rows[0], cols, name)
                for row in rows[1:]:
                    self.assertEqual(len(row), len(cols), name)

    def test_old_binary_run_aggregates_with_nulls(self):
        info = pb.parse_stdout(OLD_STDOUT)
        rec = make_run(warmup=None, ticks=300)
        rec["tick"] = info["tick"]
        rec["workload"] = pb.normalize_workload(info["workload"])
        groups = pb.aggregate([rec])
        self.assertIsNone(groups[0]["workload"]["with_plan"])
        self.assertIsNone(groups[0]["workload"]["active_plan_share_pct"])

    def test_steady_mode_outputs(self):
        runs = [
            make_run(warmup=0, planned_ever=10, with_plan=1),
            make_run(warmup=313, planned_ever=1000, with_plan=500),
            make_run(warmup=433, planned_ever=1000, with_plan=520),
        ]
        cfg = {"enabled": True, "window": 120, "max_ticks": 2100, "tol_pct": 2.0,
               "start": None, "step": None, "min_ticks": False, "plan_budget": 32}
        steady = pb.compute_steady(runs, cfg)
        meta = {"generated": "now", "binary": "x", "root": "r", "ticks": 120, "warmup": None,
                "repeats": 1, "profile": "metrics", "extra_flags": [], "logical_cores": 24,
                "steady": cfg}
        md = pb.build_markdown(meta, [], [], [], [], steady)
        for heading in ("## 8. Steady-state windows", "### 8.1", "### 8.2", "### 8.3"):
            self.assertIn(heading, md)
        with tempfile.TemporaryDirectory() as tmp:
            args = types.SimpleNamespace(json=True, csv=True, markdown=True)
            written = pb.write_outputs(tmp, meta, [], [], [], runs, [], args, steady)
            names = sorted(os.path.basename(p) for p in written)
            self.assertEqual(names, ["perf_results.csv", "perf_results.json", "perf_runs.csv",
                                     "perf_steady.csv", "perf_table.md", "perf_windows.csv"])
            for name, cols in (("perf_steady.csv", pb.STEADY_CSV_COLUMNS),
                               ("perf_windows.csv", pb.WINDOW_CSV_COLUMNS),
                               ("perf_runs.csv", pb.RUN_CSV_COLUMNS)):
                with open(os.path.join(tmp, name), newline="", encoding="utf-8") as fh:
                    rows = list(csv.reader(fh))
                self.assertEqual(rows[0], cols, name)
                for row in rows[1:]:
                    self.assertEqual(len(row), len(cols), name)

    def test_steady_outputs_with_collect_window(self):
        runs = [
            make_run(warmup=0, planned_ever=10, with_plan=1, role="start"),
            make_run(warmup=313, planned_ever=1000, with_plan=500, role="probe"),
            make_run(warmup=433, planned_ever=1000, with_plan=520, role="probe"),
            make_run(warmup=553, ticks=1800, planned_ever=1000, with_plan=525, role="collect"),
        ]
        cfg = {"enabled": True, "window": 120, "max_ticks": 3600, "tol_pct": 2.0,
               "start": None, "step": None, "min_ticks": False, "plan_budget": 32, "collect": 1800}
        steady = pb.compute_steady(runs, cfg)
        meta = {"generated": "now", "binary": "x", "root": "r", "ticks": 120, "warmup": None,
                "repeats": 1, "profile": "metrics", "extra_flags": [], "logical_cores": 24,
                "steady": cfg}
        md = pb.build_markdown(meta, [], [], [], [], steady)
        self.assertIn("steady source", md)
        self.assertIn("| collect |", md)
        self.assertIn("collect: steady measurement (1800 ticks)", md)
        self.assertIn("collect 1800 ticks", md)
        with tempfile.TemporaryDirectory() as tmp:
            args = types.SimpleNamespace(json=True, csv=True, markdown=True)
            written = pb.write_outputs(tmp, meta, [], [], [], runs, [], args, steady)
            self.assertIn("perf_steady.csv", " ".join(written))
            with open(os.path.join(tmp, "perf_steady.csv"), newline="", encoding="utf-8") as fh:
                rows = list(csv.reader(fh))
            self.assertEqual(rows[0], pb.STEADY_CSV_COLUMNS)
            self.assertEqual(len(rows), 2)
            row = dict(zip(pb.STEADY_CSV_COLUMNS, rows[1]))
            self.assertEqual(row["steady_source"], "collect")
            self.assertEqual(row["steady_at_tick"], "553")
            self.assertEqual(row["collect_ticks"], "1800")
            self.assertEqual(row["steady_tick_to"], "2353")
            self.assertEqual(row["detect_tick_to"], "553")
            with open(os.path.join(tmp, "perf_windows.csv"), newline="", encoding="utf-8") as fh:
                wrows = list(csv.reader(fh))
            self.assertEqual(wrows[0], pb.WINDOW_CSV_COLUMNS)
            roles = [dict(zip(pb.WINDOW_CSV_COLUMNS, r))["role"] for r in wrows[1:]]
            self.assertEqual(roles, ["start", "probe", "probe", "collect"])
            verdicts = [dict(zip(pb.WINDOW_CSV_COLUMNS, r))["pair_verdict"] for r in wrows[1:]]
            self.assertEqual(verdicts[-1], "collect: steady measurement (1800 ticks)")


if __name__ == "__main__":
    unittest.main(verbosity=2)
