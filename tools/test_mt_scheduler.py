"""Validate the Windows x64 process record parser without querying the OS."""

import struct
import unittest

from mt_scheduler import threads


def process(pid, states):
    data = bytearray(256 + 80 * len(states))
    struct.pack_into("<I", data, 4, len(states))
    struct.pack_into("<Q", data, 80, pid)
    for i, state in enumerate(states):
        struct.pack_into("<QQ12xI", data, 296 + 80 * i, pid, 40 + i, state)
    return data


class SchedulerTests(unittest.TestCase):
    def test_selects_only_gwe_pid(self):
        other = process(123, [5])
        struct.pack_into("<I", other, 0, len(other))
        data = other + process(234, [1, 2, 5])
        self.assertEqual(list(threads(data, 234)), [(40, 1), (41, 2), (42, 5)])
        self.assertEqual(list(threads(data, 42)), [])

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
