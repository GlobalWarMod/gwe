"""Sample GWE thread states from a separate process on 64-bit Windows.

python tools/mt_scheduler.py samples.csv path/to/gwe.exe [arguments...]
python tools/mt_scheduler.py --summary samples.csv run.log
python tools/mt_scheduler.py --overlap samples.csv run.log
python tools/mt_scheduler.py --dispatch run.log
python tools/mt_scheduler.py --joins run.log
python tools/mt_scheduler.py --capsules run.log
The last three commands read built-in counters without an external sampler.
For --capsules set GWE_MT_WORKER_DISPATCH=1 with --profile metrics on Windows.
A flagged interval covers up to eight capsules including the profiling reads.
It includes computation and any scheduler delay. Step is the Rapier step
before the batch. Zero last_tid means the last job had no measurement.
Set GWE_MT_PHASE_TICKS=60 and use --profile metrics to correlate the slow
tick log. Ready means runnable at the sampling instant. A sample is not a
context switch event or a measurement of how long a thread was preempted.
"""

from collections import Counter
import csv
import ctypes as ct
import struct
import subprocess
import sys
import time


def threads(data, pid):
    """Walk winternl.h SYSTEM_PROCESS_INFORMATION and its thread array (x64)."""
    pos = 0
    while pos + 256 <= len(data):
        step, count = struct.unpack_from("<II", data, pos)
        end = pos + step if step else len(data)
        if end > len(data) or end < pos + 256 + 80 * count:
            raise ValueError("unexpected Windows process information layout")
        if struct.unpack_from("<Q", data, pos + 80)[0] == pid:
            for i in range(count):
                # Validate ClientId before trusting the SYSTEM_THREAD_INFORMATION
                # offsets. Do not retain names or data from other processes.
                owner, tid, state = struct.unpack_from("<QQ12xI", data, pos + 256 + 80 * i + 40)
                if owner != pid:
                    raise ValueError("unexpected Windows thread information layout")
                yield tid, state
            return
        if not step:
            return
        pos = end
    raise ValueError("truncated Windows process information")


class Sampler:
    def __init__(self):
        if sys.platform != "win32" or ct.sizeof(ct.c_void_p) != 8:
            raise RuntimeError("requires a 64-bit Python interpreter on Windows")
        self.query = ct.WinDLL("ntdll").NtQuerySystemInformation
        self.query.argtypes = [ct.c_ulong, ct.c_void_p, ct.c_ulong, ct.POINTER(ct.c_ulong)]
        self.query.restype = ct.c_uint32
        k = self.kernel = ct.WinDLL("kernel32")
        k.OpenThread.argtypes = [ct.c_ulong, ct.c_int, ct.c_ulong]
        k.OpenThread.restype = ct.c_void_p
        k.GetThreadDescription.argtypes = [ct.c_void_p, ct.POINTER(ct.c_wchar_p)]
        k.LocalFree.argtypes = [ct.c_void_p]
        k.LocalFree.restype = ct.c_void_p
        k.CloseHandle.argtypes = [ct.c_void_p]
        self.data = bytearray(2 << 20)
        self.names = {}

    def name(self, tid):
        k = self.kernel
        handle = k.OpenThread(0x0800, False, tid)  # THREAD_QUERY_LIMITED_INFORMATION
        if not handle:
            return ""
        try:
            label = ct.c_wchar_p()
            if k.GetThreadDescription(handle, ct.byref(label)) < 0:
                return ""
            try:
                return label.value or ""
            finally:
                k.LocalFree(label)
        finally:
            k.CloseHandle(handle)

    def sample(self, pid, writer):
        size = ct.c_ulong()
        while True:
            start = time.time_ns()
            code = self.query(5, ct.byref(ct.c_char.from_buffer(self.data)),
                              len(self.data), ct.byref(size))
            stop = time.time_ns()
            if code == 0:
                break
            if code != 0xc0000004 or len(self.data) >= 64 << 20:
                raise OSError(f"SystemProcessInformation returned {code:#x}")
            self.data = bytearray(2 * len(self.data))

        current = {}
        for tid, state in threads(memoryview(self.data)[:size.value], pid):
            cached = self.names.get(tid)
            # A new worker may still be starting. Retry blank descriptions
            # and periodically refresh to guard against thread ID reuse.
            if not cached or start >= cached[1]:
                label = self.name(tid)
                cached = (label, start + (1_000_000_000 if label else 100_000_000))
            current[tid] = cached
            label = cached[0]
            if label == "gwe-sim-owner" or label.startswith("gwe-rayon-"):
                writer.writerow((start, stop, tid, label, state))
        self.names = current

    def capture(self, process, output):
        writer = csv.writer(output)
        writer.writerow(("start_ns", "end_ns", "tid", "name", "state"))
        while process.poll() is None:
            self.sample(process.pid, writer)
            time.sleep(0.005)


def overlap(samples, log, output):
    """Count complete OS snapshots inside both branches of a world step."""
    from bisect import bisect_left
    snapshots = {}
    for r in csv.DictReader(samples):
        key = int(r["start_ns"]), int(r["end_ns"])
        snapshots.setdefault(key, {})[r["name"]] = int(r["state"])
    keys = sorted(snapshots)
    writer = csv.writer(output, lineterminator="\n")
    writer.writerow(("tick", "owner", "worker", "samples", "owner_ready", "worker_ready", "both_ready"))
    for line in log:
        if not line.startswith("sim overlap: "):
            continue
        r = dict(item.split("=", 1) for item in line.split() if "=" in item)
        owner, worker = ("gwe-rayon-" + r[k] for k in ("owner", "worker"))
        end = int(r["end"])
        counts = [0, 0, 0, 0]
        for i in range(bisect_left(keys, (int(r["begin"]),)), len(keys)):
            key = keys[i]
            if key[0] >= end:
                break
            states = snapshots[key]
            if key[1] > end or owner not in states or worker not in states:
                continue
            a, b = states[owner] == 1, states[worker] == 1
            counts[0] += 1
            counts[1] += a
            counts[2] += b
            counts[3] += a and b
        writer.writerow((r["tick"], owner, worker, *counts))


def correlate(samples, log, output):
    """Report only observations fully enclosed by each slow tick."""
    observations = {}
    for row in csv.DictReader(samples):
        observations.setdefault(row["name"], []).append(
            (int(row["start_ns"]), int(row["end_ns"]), int(row["state"]))
        )
    writer = csv.writer(output, lineterminator="\n")
    writer.writerow(("tick", "sim_ms", "coordinator", "running", "ready", "waiting", "other",
                     "owner_ready", "owner_waiting"))
    for line in log:
        if not line.startswith("sim slow: "):
            continue
        fields = dict(item.split("=", 1) for item in line.split() if "=" in item)
        name = fields.get("coordinator")
        if not name or not fields.get("end_unix_ns"):
            continue
        end = int(fields["end_unix_ns"])
        start = end - round(float(fields["sim_ms"]) * 1e6)

        def states(label):
            return Counter(state for a, b, state in observations.get(label, ())
                           if start <= a <= b <= end)

        # Windows KTHREAD_STATE. Preserve standby, deferred-ready and other
        # states separately from Ready rather than inferring a wait cause.
        worker = states(name)
        owner = states("gwe-sim-owner")
        other = sum(worker.values()) - worker[1] - worker[2] - worker[5]
        writer.writerow((fields["tick"], fields["sim_ms"], name, worker[2], worker[1],
                         worker[5], other, owner[1], owner[5]))


def dispatch(log, output):
    """Expand Windows KWAIT_REASON flags. Counts are for the whole interval."""
    reasons = {"quantum_end": 30, "dispatch_interrupt": 31, "preempted": 32,
               "yielded": 33, "alert_by_thread_id": 37, "deferred_preempt": 38}
    writer = csv.writer(output, lineterminator="\n")
    writer.writerow(("tick", "sim_ns", "switches", "cycles", "reasons", *reasons))
    found = False
    for line in log:
        if not line.startswith("sim dispatch: "):
            continue
        row = dict(item.split("=", 1) for item in line.split() if "=" in item)
        flags = int(row["reasons"], 0)
        writer.writerow((row["tick"], row["sim_ns"], row["switches"], row["cycles"],
                         hex(flags), *((flags >> bit) & 1 for bit in reasons.values())))
        found = True
    if not found:
        raise ValueError("no dispatch data: use Windows, --profile metrics and GWE_MT_PHASE_TICKS=60")


def capsules(log, output):
    """Keep actual switches separate from intervals with each observed reason."""
    columns = ("step", "blocks", "covered", "switches", "flagged", "affected",
               "max_ns", "tid", "worker", "clean_ns", "last_ns", "last_tid",
               "last_flagged", "last_max_ns", "reasons", "preempted", "quantum",
               "interrupted", "last_reasons")
    writer = csv.DictWriter(output, fieldnames=columns, lineterminator="\n")
    writer.writeheader()
    found = False
    for line in log:
        if not line.startswith("capsule dispatch: "):
            continue
        fields = dict(item.split("=", 1) for item in line.split() if "=" in item)
        if not fields.keys() >= set(columns):
            raise ValueError("incomplete capsule dispatch data")
        worker = fields["worker"]
        row = {k: int(fields[k]) for k in columns if k != "worker"}
        if worker != "None":
            row["worker"] = int(worker.removeprefix("Some(").removesuffix(")"))
        if not (0 <= row["affected"] <= row["covered"] <= row["blocks"]
                and row["affected"] <= row["flagged"] <= row["switches"]):
            raise ValueError("inconsistent capsule dispatch counts")
        writer.writerow(row)
        found = True
    if not found:
        raise ValueError("no capsule dispatch data: use Windows, --profile metrics and GWE_MT_WORKER_DISPATCH=1")


def joins(log, output):
    """Emit measured post-job gaps only. Empty columns denote absent batches."""
    columns = ("tick", "sim_ns", "enter_ns", "return_ns", "fire_ns", "steer_ns",
               "grid_ns", "solve_ns", "world_ns")
    writer = csv.DictWriter(output, fieldnames=columns, lineterminator="\n")
    writer.writeheader()
    found = False
    for line in log:
        if not line.startswith("sim joins: "):
            continue
        row = dict(item.split("=", 1) for item in line.split() if "=" in item)
        writer.writerow({k: int(row[k]) for k in columns if k in row})
        found = True
    if not found:
        raise ValueError("no joins: use --profile metrics and GWE_MT_PHASE_TICKS=60")


if __name__ == "__main__":
    parsers = {"--dispatch": dispatch, "--joins": joins, "--capsules": capsules}
    if len(sys.argv) == 3 and sys.argv[1] in parsers:
        with open(sys.argv[2], encoding="utf-8", errors="replace") as log:
            parsers[sys.argv[1]](log, sys.stdout)
        sys.exit(0)
    if len(sys.argv) == 4 and sys.argv[1] in ("--summary", "--overlap"):
        with open(sys.argv[2], encoding="utf-8", newline="") as samples:
            with open(sys.argv[3], encoding="utf-8", errors="replace") as log:
                report = overlap if sys.argv[1] == "--overlap" else correlate
                report(samples, log, sys.stdout)
        sys.exit(0)
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    sampler = Sampler()
    with open(sys.argv[1], "x", newline="", encoding="utf-8") as out:
        with subprocess.Popen(sys.argv[2:]) as child:
            sampler.capture(child, out)
            sys.exit(child.wait())
