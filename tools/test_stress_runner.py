import csv
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest

if __package__:
    from . import stress_runner as s
else:
    import stress_runner as s


class StressTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "trace.csv"
        self.rows = []
        for i in range(5):
            # One long warm-up frame. GPU counters trail the submit by one frame.
            start = 100 + i * 5 if i else 0
            self.rows.append(dict(tick=i+1, frame=i, input_ms=start, tick_end_ms=start+1,
                                  submit_at_ms=start+2, returned_ms=start+3, tick_ms=1,
                                  render_ms=2, submit_ms=0.1, gpu_source_frame=i-1 if i else "",
                                  gpu_ms=2 if i else "", views=1, spawned=3, online=3, alive=2,
                                  bodies=3, in_cone=2, selected=2, submitted=2, primary=2,
                                  scope=0, rear=0, color_instances=4, draws=15,
                                  x_bits=i, y_bits=0, z_bits=0, yaw_bits=0, pitch_bits=0))

    def measure(self, warm=1):
        with self.path.open("w", newline="") as stream:
            writer = csv.DictWriter(stream, self.rows[0])
            writer.writeheader()
            writer.writerows(self.rows)
        return s.trace(self.path, 5, warm, 1, 3, 2)

    def test_pool_report_must_match_requested_width_and_view_reserve(self):
        row = ("cpu pools: role=headless available=24 rayon_requested=24 "
               "rayon_actual=21 uniform=true sim_owner=main budget=21 encode_reserved=3")
        self.assertEqual(s.mt.simulation_width(row, 24, 3), 21)
        self.assertEqual(s.mt.simulation_width("", 24, 3), 24)
        for log, n, views in [(row, 24, 1), (row, 22, 3), (row.replace("actual=21", "actual=24"), 24, 3),
                              (row.replace("true", "false"), 24, 3), (row + chr(10) + row, 24, 3)]:
            with self.assertRaises(ValueError):
                s.mt.simulation_width(log, n, views)

    def test_tail_and_warmup_are_not_gpu_zeroes(self):
        result = self.measure()
        self.assertEqual(result["fps"], 200)
        self.assertEqual(result["gpu_missing"], 1)
        self.assertEqual(result["stats"]["gpu_ms"]["count"], 3)
        self.assertEqual(result["stats"]["submitted"]["p50"], 2)

    def test_invalid_and_skipped_samples(self):
        for key, value in (("x_bits", 0x7f800000), ("tick_ms", "nan"), ("views", 3),
                           ("gpu_source_frame", 0), ("input_ms", 0), ("tick", 5),
                           ("submitted", 3), ("frame", 3), ("scope", 1)):
            with self.subTest(key=key):
                old = self.rows[2][key]
                self.rows[2][key] = value
                with self.assertRaises(ValueError):
                    self.measure()
                self.rows[2][key] = old
        with self.assertRaises(ValueError):
            self.measure(warm=4)
        self.rows.pop()
        with self.assertRaises(ValueError):
            self.measure()

    def test_repeat_identity_ignores_timing_but_checks_route_and_work(self):
        def read():
            return dict(adapter="GPU", inputs="seed", settings=[], workload={}, gpu_timestamps=True,
                        **self.measure())
        baseline = read()
        self.rows[1]["tick_ms"] = 2
        s.compare(baseline, read())
        for key in ("draws", "yaw_bits"):
            self.rows[1][key] += 1
            with self.assertRaises(ValueError):
                s.compare(baseline, read())
            self.rows[1][key] -= 1

    def test_rejects_adapter_or_level_substitution(self):
        args = SimpleNamespace(backend="vulkan", adapter="RTX", level="factory", frames=5)
        log = ('run-outcome: {"requested_level":"factory","actual_level":"factory",'
               '"outcome":"ok","fallback_reason":null,"player":true,"sim":true,"frame_count":5}\n'
               'adapter: other | backend: Vulkan | type: DiscreteGpu\n')
        with self.assertRaisesRegex(ValueError, "wrong adapter"):
            s.validate_log(log, args, 1)
        args.level = "labx8"
        with self.assertRaisesRegex(ValueError, "wrong world"):
            s.validate_log(log, args, 1)

    def test_route_is_repeatable_and_numbered(self):
        tape = list(s.route(300))
        self.assertEqual(tape, list(s.route(300)))
        self.assertEqual([int(row.split(",")[0]) for row in tape[1:]], list(range(1, 301)))


if __name__ == "__main__":
    unittest.main()
