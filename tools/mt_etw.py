"""MT53. Probe CSwitch access or decode a kernel ETL for sampled GWE threads.

python tools/mt_etw.py --probe
python tools/mt_etw.py states.csv recording.etl > delays.csv

The probe starts its own uniquely named, memory-only system logger and
immediately stops it. It never uses or stops the global NT Kernel Logger.
For decoding, use a CSwitch + Dispatcher recording and states.csv from
mt_scheduler.Sampler for the SAME run. Only intervals entirely inside a
sampled worker's lifetime are exported. No stack capture is required.
"""
import csv
import ctypes as ct
import struct
import sys
import uuid


def probe():
    """EVENT_TRACE_PROPERTIES and WNODE_HEADER from evntrace.h, x64 only."""
    api = ct.WinDLL("advapi32")
    key = uuid.uuid4()
    name = "GWE-MT-" + key.hex
    props = ct.create_string_buffer(120 + 2048)
    struct.pack_into("<I", props, 0, len(props))
    struct.pack_into("<16sII", props, 24, key.bytes_le, 1, 0x20000)  # QPC, traced GUID
    struct.pack_into("<IIIIIII", props, 48, 64, 64, 64, 0, 0x02000400, 0, 0x810)
    struct.pack_into("<I", props, 116, 120)  # LoggerNameOffset
    handle = ct.c_uint64()
    api.StartTraceW.argtypes = [ct.POINTER(ct.c_uint64), ct.c_wchar_p, ct.c_void_p]
    api.ControlTraceW.argtypes = [ct.c_uint64, ct.c_wchar_p, ct.c_void_p, ct.c_ulong]
    error = api.StartTraceW(ct.byref(handle), name, props)
    if error:
        raise ct.WinError(error)
    error = api.ControlTraceW(handle, None, props, 1)  # EVENT_TRACE_CONTROL_STOP
    if error:
        raise ct.WinError(error)
    print("CSwitch + ReadyThread probe succeeded")


class Delays:
    """Track only complete ready intervals, split worker lifetimes at sample gaps."""

    def __init__(self, samples):
        self.ranges = {}
        for row in csv.DictReader(samples):
            name = row["name"]
            if name != "gwe-sim-owner" and not name.startswith("gwe-rayon-"):
                continue
            spans = self.ranges.setdefault(int(row["tid"]), [])
            start, end = int(row["start_ns"]), int(row["end_ns"])
            # Bound both ends conservatively. Do not join across owner restarts.
            if spans and spans[-1][0] == name and start - spans[-1][2] <= 100_000_000:
                spans[-1][2] = start
            else:
                spans.append([name, end, start])
        if not self.ranges:
            raise ValueError("no named GWE workers in samples")
        self.pending = {}
        self.rows = []
        self.switches = 0

    def event(self, ns, opcode, data):
        if opcode == 50:  # ReadyThread, TThreadId
            tid, = struct.unpack_from("<I", data)
            if tid in self.ranges:
                self.pending.setdefault(tid, (ns, "wake", None))
            return
        new, old, reason, state = struct.unpack_from("<II4xBxB", data)
        if old in self.ranges:
            self.pending.pop(old, None)
            if state == 1:  # Ready, possibly yield or end of quantum
                self.pending[old] = (ns, "preempted" if reason == 32 else "ready", reason)
        if new not in self.ranges:
            return
        entry = self.pending.pop(new, None)
        for name, first, last in self.ranges[new]:
            if first <= ns <= last:
                self.switches += 1
                if entry and first <= entry[0] <= ns:
                    start, cause, reason = entry
                    self.rows.append((start, ns, new, name, cause, reason, ns - start))
                break

    def export(self, output):
        if not self.switches:
            raise ValueError("no matching CSwitch events within sampled lifetimes")
        writer = csv.writer(output, lineterminator="\n")
        writer.writerow(("ready_ns", "running_ns", "tid", "name", "cause", "reason", "delay_ns"))
        writer.writerows(self.rows)


THREAD = uuid.UUID("3d6fa8d1-fe05-11d0-9dda-00c04fd7ba7c").bytes_le


def decode(record, delays):
    # EVENT_RECORD, Windows SDK evntcons.h, x64. ProcessTrace supplies
    # converted UTC FILETIME when PROCESS_TRACE_MODE_RAW_TIMESTAMP is off.
    if record[45] not in (36, 50) or record[24:40] != THREAD:
        return
    if record[42] != 2:
        raise ValueError("unsupported Thread event version")
    stamp, = struct.unpack_from("<q", record, 16)
    size, pointer = struct.unpack_from("<H8xQ", record, 86)
    if not pointer or size < (15 if record[45] == 36 else 4):
        raise ValueError("truncated scheduler event")
    delays.event((stamp - 116444736000000000) * 100, record[45], ct.string_at(pointer, size))


def replay(path, delays):
    api = ct.WinDLL("advapi32", use_last_error=True)
    errors = []

    @ct.WINFUNCTYPE(None, ct.c_void_p)
    def receive(address):
        if not errors:
            try:
                decode(ct.string_at(address, 104), delays)
            except Exception as exc:
                errors.append(exc)  # ctypes callbacks cannot propagate exceptions

    # EVENT_TRACE_LOGFILEW (evntrace.h, x64). Keep both pointers live until CloseTrace.
    name = ct.create_unicode_buffer(path)
    logfile = ct.create_string_buffer(448)
    struct.pack_into("<Q20xI", logfile, 0, ct.addressof(name), 0x10000000)  # EVENT_RECORD
    struct.pack_into("<Q", logfile, 424, ct.cast(receive, ct.c_void_p).value)
    api.OpenTraceW.argtypes = [ct.c_void_p]
    api.OpenTraceW.restype = ct.c_uint64
    api.ProcessTrace.argtypes = [ct.POINTER(ct.c_uint64), ct.c_ulong, ct.c_void_p, ct.c_void_p]
    api.CloseTrace.argtypes = [ct.c_uint64]
    handle = ct.c_uint64(api.OpenTraceW(logfile))
    if handle.value == 2**64 - 1:
        raise ct.WinError(ct.get_last_error())
    try:
        error = api.ProcessTrace(ct.byref(handle), 1, None, None)
        if error:
            raise ct.WinError(error)
        if errors:
            raise errors[0]
        if any(struct.unpack_from("<I", logfile, offset)[0] for offset in (168, 396)):
            raise ValueError("lost ETW events or buffers, refusing incomplete intervals")
    finally:
        api.CloseTrace(handle)


if __name__ == "__main__":
    if sys.platform != "win32" or ct.sizeof(ct.c_void_p) != 8:
        sys.exit("requires 64-bit Windows Python")
    try:
        if sys.argv[1:] == ["--probe"]:
            probe()
        elif len(sys.argv) == 3:
            with open(sys.argv[1], newline="", encoding="utf-8-sig") as src:
                result = Delays(src)
            replay(sys.argv[2], result)
            result.export(sys.stdout)
        else:
            sys.exit(__doc__)
    except (ValueError, OSError) as exc:
        sys.exit(str(exc))
