"""Per-launch CPU and peak resident memory, including load and exit (MT8)."""

import os
import subprocess
import sys
import time


def _windows(process, timeout):
    import ctypes as ct
    from ctypes import wintypes as wt

    class Counters(ct.Structure):
        _fields_ = [("size", wt.DWORD), ("faults", wt.DWORD),
                    ("peak", ct.c_size_t), ("other", ct.c_size_t * 8)]

    kernel = ct.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
    kernel.OpenProcess.restype = wt.HANDLE
    kernel.CloseHandle.argtypes = [wt.HANDLE]
    kernel.GetProcessTimes.argtypes = [wt.HANDLE] + [ct.POINTER(wt.FILETIME)] * 4
    kernel.K32GetProcessMemoryInfo.argtypes = [wt.HANDLE, ct.POINTER(Counters), wt.DWORD]
    # Keep an independent handle until both counters have been collected.
    handle = kernel.OpenProcess(0x0400 | 0x0010, False, process.pid)  # QUERY_INFORMATION, VM_READ
    try:
        process.wait(timeout)
        if not handle:
            return {}
        result = {}
        created, ended, system, user = (wt.FILETIME() for _ in range(4))
        if kernel.GetProcessTimes(handle, created, ended, system, user):
            result["cpu_seconds"] = sum(
                (t.dwHighDateTime << 32) + t.dwLowDateTime for t in (system, user)
            ) / 10_000_000
        counters = Counters(size=ct.sizeof(Counters))
        if kernel.K32GetProcessMemoryInfo(handle, counters, counters.size) and counters.peak:
            result["peak_rss_bytes"] = int(counters.peak)
        return result
    finally:
        if handle:
            kernel.CloseHandle(handle)


def _posix(process, timeout):
    # A cumulative RUSAGE_CHILDREN maximum would attribute earlier peaks to
    # later runs. Reap only this PID and pass its status back to Popen.
    deadline = time.monotonic() + timeout
    while True:
        pid, status, usage = os.wait4(process.pid, os.WNOHANG)
        if pid:
            process.returncode = os.waitstatus_to_exitcode(status)
            return {"cpu_seconds": usage.ru_utime + usage.ru_stime,
                    "peak_rss_bytes": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)}
        left = deadline - time.monotonic()
        if left <= 0:
            raise subprocess.TimeoutExpired(process.args, timeout)
        time.sleep(min(left, 0.02))


def run_measured(cmd, *, timeout, **kwargs):
    with subprocess.Popen(cmd, **kwargs) as process:
        try:
            if os.name == "nt":
                result = _windows(process, timeout)
            elif hasattr(os, "wait4") and sys.platform in ("darwin", "linux"):
                result = _posix(process, timeout)
            else:
                process.wait(timeout)
                result = {}
        except BaseException:
            process.kill()
            process.wait()
            raise
        if process.returncode:
            raise subprocess.CalledProcessError(process.returncode, cmd)
        return result
