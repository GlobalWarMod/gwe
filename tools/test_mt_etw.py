import ctypes as ct
import io
import struct
import unittest

import mt_etw


class SchedulerEvents(unittest.TestCase):
    def setUp(self):
        self.delays = mt_etw.Delays(io.StringIO(
            "start_ns,end_ns,tid,name,state\n"
            "100,200,7,gwe-rayon-1,2\n"
            "300,400,8,gwe-sim-owner,5\n"
            "10000,11000,7,gwe-rayon-1,1\n"
            "11000,12000,8,gwe-sim-owner,2\n"
            "22000,23000,7,gwe-sim-owner,2\n"
            "34000,35000,7,gwe-sim-owner,1\n"
        ))

    def emit(self, ns, data, opcode=36, version=2):
        payload = ct.create_string_buffer(data)
        record = bytearray(104)
        struct.pack_into("<q16s", record, 16, ns // 100 + 116444736000000000, mt_etw.THREAD)
        record[42], record[45] = version, opcode
        struct.pack_into("<H8xQ", record, 86, len(data), ct.addressof(payload))
        mt_etw.decode(record, self.delays)

    def switch(self, ns, new, old, reason=0, state=5):
        self.emit(ns, struct.pack("<II4xBxB9x", new, old, reason, state))

    def test_preemption_wake_and_other_ready_time(self):
        self.switch(500, 33, 7, 32, 1)
        self.switch(600, 55, 8)
        self.emit(800, struct.pack("<I", 8), 50)
        self.switch(1500, 7, 55)
        self.switch(1800, 8, 7, 30, 1)
        self.switch(2300, 7, 8)
        self.assertEqual(self.delays.rows, [
            (500, 1500, 7, "gwe-rayon-1", "preempted", 32, 1000),
            (800, 1800, 8, "gwe-sim-owner", "wake", None, 1000),
            (1800, 2300, 7, "gwe-rayon-1", "ready", 30, 500),
        ])
        result = io.StringIO()
        self.delays.export(result)
        self.assertEqual(len(result.getvalue().splitlines()), 4)

    def test_no_intervals_across_reuse_sleep_or_capture_boundaries(self):
        self.switch(100, 8, 7, 32, 1)
        self.switch(500, 7, 8)
        self.switch(700, 8, 7, 32, 1)
        self.switch(25000, 7, 8)
        self.switch(25500, 8, 7, 32, 1)
        self.switch(26000, 8, 7)
        self.switch(28000, 7, 8)
        self.assertFalse(self.delays.rows)

    def test_unsupported_or_missing_data_is_not_zero_delay(self):
        with self.assertRaises(ValueError):
            self.emit(500, b"x")
        with self.assertRaises(ValueError):
            self.emit(500, bytes(24), version=1)
        with self.assertRaises(ValueError):
            self.delays.export(io.StringIO())
