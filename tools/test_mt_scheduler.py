"""Validate the Windows x64 process record parser without querying the OS."""

import csv
import io
import struct
import unittest

from mt_scheduler import capsules, correlate, dispatch, joins, overlap, threads


def process(pid, states):
    data = bytearray(256 + 80 * len(states))
    struct.pack_into("<I", data, 4, len(states))
    struct.pack_into("<Q", data, 80, pid)
    for i, state in enumerate(states):
        struct.pack_into("<QQ12xI", data, 296 + 80 * i, pid, 40 + i, state)
    return data


class SchedulerTests(unittest.TestCase):
    def test_overlap_requires_both_workers_in_one_enclosed_snapshot(self):
        samples = io.StringIO("""start_ns,end_ns,name,state
1,3,gwe-rayon-1,1
1,3,gwe-rayon-2,1
3,4,gwe-rayon-1,1
4,5,gwe-rayon-2,1
5,6,gwe-rayon-1,1
5,6,gwe-rayon-2,1
6,7,gwe-rayon-1,2
6,7,gwe-rayon-2,1
""")
        out = io.StringIO()
        overlap(samples, ["sim overlap: tick=2 owner=1 worker=2 begin=2 end=7"], out)
        self.assertEqual(out.getvalue().splitlines()[1], "2,gwe-rayon-1,gwe-rayon-2,2,1,2,1")

    def test_selects_only_gwe_pid(self):
        other = process(123, [5])
        struct.pack_into("<I", other, 0, len(other))
        data = other + process(234, [1, 2, 5])
        self.assertEqual(list(threads(data, 234)), [(40, 1), (41, 2), (42, 5)])
        self.assertEqual(list(threads(data, 42)), [])

    def test_only_complete_observations_of_the_named_worker(self):
        samples = io.StringIO(
            "start_ns,end_ns,tid,name,state\n"
            "99,110,1,gwe-rayon-1,2\n"
            "100,120,1,gwe-rayon-1,1\n"
            "105,130,2,gwe-rayon-2,2\n"
            "110,130,3,gwe-sim-owner,5\n"
            "125,150,1,gwe-rayon-1,3\n"
            "180,201,1,gwe-rayon-1,2\n"
        )
        log = ["sim slow: tick=7 sim_ms=0.0001 coordinator=gwe-rayon-1 end_unix_ns=200"]
        result = io.StringIO()
        correlate(samples, log, result)
        self.assertEqual(result.getvalue().splitlines()[-1], "7,0.0001,gwe-rayon-1,0,1,0,1,0,1")

    def test_dispatch_preserves_counts_and_distinguishes_preemption(self):
        result = io.StringIO()
        dispatch(["sim slow: tick=7", "sim dispatch: tick=7 sim_ns=1 switches=12 "
                  "reasons=0x340000000 cycles=10"], result)
        self.assertEqual(result.getvalue().splitlines()[-1], "7,1,12,10,0x340000000,1,0,1,1,0,0")
        with self.assertRaises(ValueError):
            dispatch([], io.StringIO())

    def test_joins_preserve_missing_batches_and_zero(self):
        result = io.StringIO()
        joins(["sim dispatch: tick=3", "sim joins: tick=4 sim_ns=12 enter_ns=1 "
               "return_ns=0 grid_ns=3 world_ns=0"], result)
        self.assertEqual(result.getvalue().splitlines()[-1], "4,12,1,0,,,3,,0")
        with self.assertRaises(ValueError):
            joins([], io.StringIO())

    def test_capsule_switches_and_partial_coverage(self):
        line = ("capsule dispatch: step=5 blocks=4 covered=3 switches=3 flagged=2 "
                "affected=1 max_ns=43 tid=4 worker=Some(0) clean_ns=24 last_ns=75 "
                "last_tid=0 last_flagged=0 last_max_ns=0 reasons=3221225472 "
                "preempted=0 quantum=1 interrupted=2 last_reasons=0")
        out = io.StringIO()
        capsules(["sim dispatch: tick=5", line], out)
        row, = csv.DictReader(io.StringIO(out.getvalue()))
        self.assertEqual((row["switches"], row["flagged"], row["preempted"]), ("3", "2", "0"))
        self.assertEqual((row["worker"], row["last_tid"]), ("0", "0"))
        for bad in ["", line.replace("covered=3", "covered=5"), "capsule dispatch: step=5"]:
            with self.assertRaises(ValueError):
                capsules([bad], io.StringIO())

    def test_malformed_record(self):
        valid = process(12, [1])
        for truncated in (valid[:255], valid[:-1]):
            with self.assertRaises(ValueError):
                list(threads(truncated, 12))
        struct.pack_into("<Q", valid, 296, 11)
        with self.assertRaises(ValueError):
            list(threads(valid, 12))


if __name__ == "__main__":
    unittest.main()
