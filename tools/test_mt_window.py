import csv
from pathlib import Path
import tempfile
import unittest

from mt_window import read_trace


class TraceTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.trace = Path(folder.name) / "trace.csv"
        self.rows = []
        for i in range(1, 7):
            self.rows.append(dict(run="r", world="factory", epoch=1, attempt=i, tick_start=i-1, tick_end=i,
                                  seq=i, published_tick=i, published_ms=i * 10 - 2, submit_frame=i,
                                  submit_ms=i * 10 - 1, gpu_source_frame=i-1 if i > 1 else "",
                                  warmup=int(i == 1), paused=0, skip="", statistics_ms=0.1,
                                  present_return_ms=i * 10, interval_ms=10 if i > 2 else "",
                                  jump_id="", arrived_ms="", applied_by_ms=""))

    def test_owner_rows_include_warmup_and_record_stops(self):
        for row in self.rows:
            row.update(owner_dropped_steps=0, owner_clipped_ms=0, owner_stop_reason="")
        self.rows[0].update(owner_dropped_steps=3, owner_clipped_ms=1.5)
        self.rows[2].update(owner_dropped_steps=1, owner_stop_reason="focus")
        self.assertEqual(self.read()["epochs"][1]["owner_rows"],
                         dict(dropped_steps=4, clipped_ms=1.5,
                              stops=[dict(attempt=3, tick=3, reason="focus")]))
        self.rows[-1]["owner_clipped_ms"] = "nan"
        with self.assertRaisesRegex(ValueError, "invalid owner"):
            self.read()

    def test_attempt_clock_covers_skips_and_rejects_mixed_profile(self):
        for i, row in enumerate(self.rows, 1):
            row.update(profile="metrics", started_ms=i*10-6, finished_ms=i*10+1, cpu_ms=2,
                       pre_acquire_ms=1, acquire_ms=0.5, encode_chain_ms=1, limiter_ms=1,
                       autosave_ms=0, queue_submit_ms=0.2, present_call_ms=0.3,
                       gpu_ms=2 if i > 1 else "")
        self.rows[2].update(skip="acquire", present_return_ms="", interval_ms="", submit_frame="",
                            submit_ms="", gpu_source_frame="", gpu_ms="")
        self.rows[3].update(gpu_source_frame=2, interval_ms=20)
        epoch = self.read()["epochs"][1]
        self.assertEqual(epoch["skipped_attempts"]["attempt_ms"]["p95"], 7)
        self.assertEqual(epoch["presented_attempts"]["outside_attempt_ms"]["p50"], 3)
        self.assertEqual(epoch["gpu_pass_sum_ms"]["count"], 3)
        self.rows[-1]["profile"] = "all"
        with self.assertRaisesRegex(ValueError, "mixed profile"):
            self.read()
        self.rows[-1].update(profile="metrics", started_ms=45)
        with self.assertRaisesRegex(ValueError, "overlapping"):
            self.read()

    def read(self, **args):
        with self.trace.open("w", newline="") as out:
            writer = csv.DictWriter(out, self.rows[0])
            writer.writeheader()
            writer.writerows(self.rows)
        return read_trace(self.trace, **args)

    def test_hitch_loss_survives_skip_and_warmup_is_excluded(self):
        for row in self.rows:
            row.update(accepted_ms=1000 / 60, clipped_ms=0, dropped_steps=0,
                       dropped_step_ms=0, remainder_ms=0)
        for i in [0, 2]:
            self.rows[i].update(accepted_ms=250, clipped_ms=250, dropped_steps=11,
                                dropped_step_ms=11 * 1000 / 60)
            for j in range(i, len(self.rows)):
                self.rows[j]["tick_start"] += 3 * int(i != j)
                self.rows[j]["tick_end"] += 3
                self.rows[j]["published_tick"] += 3
        self.rows[2].update(skip="acquire", present_return_ms="", interval_ms="", submit_frame="",
                            submit_ms="", gpu_source_frame="")
        self.rows[3].update(gpu_source_frame=2, interval_ms=20)
        epoch = self.read()["epochs"][1]
        self.assertEqual(epoch["warmup_clock"]["dropped_steps"], 11)
        self.assertEqual(epoch["warmup_clock"]["attempts"], 1)
        result = epoch["active_clock"]
        self.assertEqual((result["ticks"], result["attempts"], result["capped"]), (8, 5, 1))
        self.assertEqual(result["dropped_steps"], 11)
        self.assertAlmostEqual(result["dropped_step_ms"], 11 * 1000 / 60)
        self.assertEqual(result["clipped_ms"], 250)
        for bad in [dict(dropped_steps=9), dict(accepted_ms=0), dict(remainder_ms=1),
                    dict(clipped_ms="nan"), dict(paused=1), dict(dropped_step_ms=-1)]:
            old = self.rows[2].copy()
            self.rows[2].update(bad)
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                self.read()
            self.rows[2] = old

    def test_player_publication_has_independent_timestamps(self):
        for i, row in enumerate(self.rows, 1):
            row.update(owner="thread", player_step=i * 2, player_pose_ms=i * 10 - 1.25,
                       player_tick="", applied_attempt="")
        row = self.rows[2]
        row.update(jump_id=1, arrived_ms=28.1, applied_by_ms=28.5, player_tick=6, applied_attempt=3)
        epoch = self.read(require_input=True)["epochs"][1]
        self.assertAlmostEqual(epoch["player_hz"], 200)
        for bad in [dict(player_step=5), dict(player_pose_ms=28.2), dict(published_ms=30),
                    dict(player_pose_ms=30), dict(player_pose_ms=""), dict(player_step=9)]:
            old = row.copy()
            row.update(bad)
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                self.read()
            row.update(old)

    def test_owner_reuse_and_two_ticks_between_frames(self):
        for row in self.rows:
            row.update(owner="thread", accepted_ms=1000 / 60, clipped_ms=0, dropped_steps=0,
                       dropped_step_ms=0, remainder_ms=0)
        self.rows[2].update(tick_end=2, published_tick=2, seq=2, accepted_ms=0, published_ms=18)
        self.rows[3].update(tick_start=2, accepted_ms=2000 / 60)
        epoch = self.read()["epochs"][1]
        self.assertEqual(epoch["reused"], 1)
        self.assertEqual(epoch["publication_to_submit_ms"]["p95"], 11)
        self.rows[2].update(seq=3)
        with self.assertRaises(ValueError):
            self.read()

    def test_skip_counts_and_pause_breaks_interval(self):
        self.rows[2].update(skip="acquire", present_return_ms="", interval_ms="", submit_frame="",
                            submit_ms="", gpu_source_frame="")
        self.rows[3].update(gpu_source_frame=2, interval_ms=20)
        self.rows[4].update(paused=1)
        result = self.read()["epochs"][1]
        self.assertNotIn("active_clock", result)
        self.assertEqual(result["skipped"], 1)
        self.assertEqual(result["interval_ms"]["count"], 1)
        self.assertEqual(result["interval_ms"]["p95"], 20)
        self.assertEqual(result["ticks"], 2)

    def test_invalid_or_incomplete_series_fail(self):
        for args in [dict(expected=7), dict(require_restore=True), dict(require_input=True), dict(min_intervals=6)]:
            with self.subTest(args=args), self.assertRaises(ValueError):
                self.read(**args)
        for override in [dict(attempt=6), dict(epoch=2), dict(run=""), dict(published_tick=9),
                         dict(world="other"), dict(paused=1, statistics_ms="bad", seq=42),
                         dict(interval_ms=50), dict(submit_ms=50), dict(statistics_ms="nan")]:
            old = self.rows[3].copy()
            self.rows[3].update(override)
            with self.subTest(override=override), self.assertRaises(ValueError):
                self.read()
            self.rows[3] = old

    def test_old_gpu_after_restore_is_rejected(self):
        for row in self.rows[3:]:
            row["epoch"] = 2
        self.rows[3]["interval_ms"] = ""
        with self.assertRaisesRegex(ValueError, "GPU"):
            self.read()
        self.rows[3]["gpu_source_frame"] = ""
        self.assertEqual(len(self.read(require_restore=True)["epochs"]), 2)


if __name__ == "__main__":
    unittest.main()
