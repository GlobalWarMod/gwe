"""Run with python -B tools/test_mt_baseline.py."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import mt_baseline as mt


LOG = """cvars: 100 registered | 10 changed from default (g_sim=1, g_sim_agents=10000, g_sim_combat=1, g_play=1, r_resolution=1920x1080, r_vsync=0, r_showfps=3, ui_lua=ui_demo, ui_hud=1, cutaway_all_npcs=1, r_backend=vulkan) | archive x
adapter: Test | backend: Vulkan | type: DiscreteGpu | driver: test
sim build: level=factory agents=10000 hz=60 | cform bytes=1234 (sample)
sim spawn: spawned=10000 walkable=12345 | nav: level.ai bytes=1234 (sample)
sim budgets: plan=32 plan_us=0 nav=32 nav_us=0 combat=true
sim inputs: spawn_seed=0x123456789abcdef1 los=64 acquire=32 fire_reserve=32 stale=512 fire_detail=256
view Primary   target 1920x1080 interval 1 resolution_scale 1.00
view ScopeLens target  320x320  interval 1 resolution_scale 1.00
view RearView  target  320x180  interval 2 resolution_scale 1.00
sim workload: rayon=24 alive=9990 online=10000 in_combat=200 moved=3 plan_backlog=1 nav_age=0 nav_queries=12 los=10 shots=3 candidates=350 corrections=13 residual=0 invalid=0 rejected=0
sim npcs: rendered 64.0 avg (last frame 64 of up to 64) of 10000 agents
sim npcs in view: 63 of 64 rendered actors
water: on | mode: high | camera override: none
shadows: on | test | extra shadow passes 6
ui_lua: HUD overlay attached
weather runtime: 1 sample(s), dynamic on
profile: off | GPU timestamps: false
frames: 20 | avg draw calls 42 | wall 451.2 ms (44 FPS)
sim: level=factory | 10000 agents online (10000 spawned) | 20 ticks @ 60 Hz | tick avg 18.0 ms p95 19.0 ms p99 20.0 ms max 20.0 ms (window 20 of 4096 samples)
sim agents: moving(last tick) 4 | grounded 99.9% | resnapped 4622 | arrivals 108 reached-goal 257 stuck 7 | phases avg
sim tick detail (ms/tick): workload 0.495 contacts 9.607 (collect 0.130 resolve 9.235 apply 0.241)
"""


def parse(log, legacy=False):
    return mt.parse_log(log, "vulkan", 20, "off", 24, legacy)


class BaselineTests(unittest.TestCase):
    def test_paired_runs_control_only_the_compared_phases(self):
        order = list(mt.run_order(3, True))
        self.assertEqual(order, [(1, "serial"), (1, "auto"), (2, "auto"), (2, "serial"),
                                 (3, "serial"), (3, "auto")])
        self.assertEqual(list(mt.run_order(2, False)), [(1, "current"), (2, "current")])
        base = dict(RAYON_NUM_THREADS="24", GWE_MT_CONTACTS="parallel", GWE_MT_COMBAT_MOVES="parallel")
        for mode, writes in (("auto", "changed"), ("serial", "all")):
            env = mt.variant_env(base, mode)
            self.assertEqual(env["GWE_MT_CONTACTS"], mode)
            self.assertEqual(env["GWE_MT_PROJECTION"], mode)
            self.assertEqual(env["GWE_MT_BODY_WRITES"], writes)
            self.assertEqual(env["GWE_MT_COMBAT_MOVES"], "serial")
            self.assertEqual(env["RAYON_NUM_THREADS"], "24")
        self.assertEqual(mt.variant_env(base, "current"), base)
        self.assertEqual(base["GWE_MT_CONTACTS"], "parallel")

    def test_paired_report_requires_complete_equal_work_and_preserves_outliers(self):
        pairs = [{"serial": parse(LOG), "auto": parse(LOG)} for _ in range(3)]
        for pair, saving in zip(pairs, (1.0, -4.0, 2.0)):
            pair["auto"]["timings_ms"]["tick_avg"] -= saving
        result = mt.paired_summary(pairs)
        self.assertEqual(result["runs"], 6)
        self.assertEqual(result["paired"]["tick_avg"]["auto_faster_pairs"], 2)
        self.assertEqual(result["paired"]["tick_avg"]["median_saved_ms"], 1.0)
        self.assertEqual(result["paired"]["tick_avg"]["saved_ms"], [1.0, -4.0, 2.0])
        for pair in pairs:
            pair["auto"]["work"]["shots"] += 1
        with self.assertRaisesRegex(ValueError, "work"):
            mt.paired_summary(pairs)
        del pairs[0]["serial"]
        with self.assertRaisesRegex(ValueError, "complete"):
            mt.paired_summary(pairs)

    def test_require_complete_work(self):
        row = parse(LOG)
        self.assertEqual(row["work"]["shots"], 3)
        self.assertEqual(row["sim_inputs"]["acquire"], 32)
        self.assertEqual(len(row["views"]), 3)
        self.assertEqual(mt.summarize([row] * 3)["resolve"]["median"], 9.235)
        for before, after in (("Vulkan", "Dx12"), ("factory", "other"), ("10000", "1000"),
                              ("shots=3 ", ""), ("shots=3", "shots=3 shots=4"),
                              ("abcdef1", "abcdef2"), ("los=64", "los=32"),
                              ("acquire=32", "acquire=31"), ("view RearView", "removed"),
                              ("sim inputs:", "missing:"),
                              ("level.ai", "fallback"), ("sim workload:", "missing:"),
                              ("rejected=0", "rejected=1"), ("rayon=24", "rayon=4"),
                              ("20 ticks", "19 ticks"), ("window 20", "window 19"),
                              ("frames: 20", "frames: 18"), ("plan_us=0", "plan_us=500")):
            with self.subTest(before=before), self.assertRaises(ValueError):
                parse(LOG.replace(before, after))

    def test_legacy_is_explicit(self):
        old = "\n".join(s for s in LOG.splitlines() if not s.startswith(("sim budgets:", "sim workload:")))
        self.assertFalse(parse(old, True)["extended"])
        with self.assertRaises(ValueError):
            parse(old)

    def test_measure_child_resources_and_check_status(self):
        cmd = [sys.executable, "-B", "-c"]
        usage = mt.run_measured(cmd + ["a = bytearray(1024 * 1024); sum(range(1000000))"], timeout=10)
        if sys.platform in ("win32", "linux", "darwin"):
            self.assertGreaterEqual(usage["cpu_seconds"], 0)
            self.assertGreater(usage["peak_rss_bytes"], 0)
        with self.assertRaises(subprocess.CalledProcessError) as fail:
            mt.run_measured(cmd + ["raise SystemExit(7)"], timeout=10)
        self.assertEqual(fail.exception.returncode, 7)
        with self.assertRaises(subprocess.TimeoutExpired):
            mt.run_measured(cmd + ["import time; time.sleep(10)"], timeout=0.1)

    def test_missing_counter_is_excluded_across_variants(self):
        costs = {"serial": [{"cpu_seconds": 1, "peak_rss_bytes": 100}, {"cpu_seconds": 5}],
                 "auto": [{"cpu_seconds": 2, "peak_rss_bytes": 200}]}
        self.assertEqual(mt.process_summary(costs),
                         {"serial": {"cpu_seconds": 3}, "auto": {"cpu_seconds": 2}})

    def test_skipped_or_changed_run(self):
        row = parse(LOG)
        with self.assertRaises(ValueError):
            mt.summarize([row, row])
        with self.assertRaises(ValueError):
            mt.summarize([row, row, parse(LOG.replace("shots=3", "shots=4"))])

    def test_metrics_require_frame_and_tick(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "metrics.json"
            data = {"meta": {"mode": "metrics", "frames": 20},
                    "cpu": [dict(name=name, calls=20, samples=20) for name in ("frame", "sim/tick")]}
            path.write_text(json.dumps(data))
            mt.check_metrics(path, 20)
            with self.assertRaises(ValueError):
                mt.check_metrics(path, 21)
            data["cpu"].pop()
            path.write_text(json.dumps(data))
            with self.assertRaises(ValueError):
                mt.check_metrics(path, 20)

    def test_missing_map_stale_metrics_and_timeout_cannot_publish(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            args = SimpleNamespace(exe=root / "dummy", root=root, out=root / "results",
                                   threads=24, frames=20, repeat=3, timeout=1, backend="vulkan",
                                   profile="metrics", legacy=False, conditions="test")
            args.exe.touch()
            with self.assertRaises(FileNotFoundError):
                mt.run(args)
            for name in mt.RESOURCES:
                asset = root / "gamedata" / name
                asset.parent.mkdir(parents=True, exist_ok=True)
                asset.touch()
            args.out.mkdir()
            mt.write(args.out / "metrics.json", {"meta": {"mode": "metrics", "frames": 20},
                     "cpu": [dict(name=name, calls=20, samples=20) for name in ("frame", "sim/tick")]})

            def no_metrics(cmd, **kwargs):
                kwargs["stdout"].write(LOG.replace("profile: off", "profile: metrics").encode())

            with patch.object(mt, "run_measured", side_effect=no_metrics), self.assertRaises(FileNotFoundError):
                mt.run(args)
            timeout = subprocess.TimeoutExpired("dummy", 1)
            with patch.object(mt, "run_measured", side_effect=timeout), self.assertRaises(subprocess.TimeoutExpired):
                mt.run(args)
            records = [json.loads(p.read_text(encoding="utf-8")) for p in args.out.rglob("manifest.json")]
            self.assertEqual(len(records), 2)
            self.assertNotEqual(records[0]["run_id"], records[1]["run_id"])
            self.assertTrue(all(r["status"] == "invalid" and r["error"] for r in records))
            self.assertFalse(list(args.out.rglob("series.json")))


if __name__ == "__main__":
    unittest.main()
