"""Summarize repeated single-hop headless runs. Pass quoted log globs or paths."""
import argparse
import glob
import json
import re
import statistics
from collections import defaultdict
from pathlib import Path


def sample(path):
    text = path.read_text(encoding="utf-8", errors="replace")

    def one(pattern):
        hits = re.findall(pattern, text, re.MULTILINE)
        if len(hits) != 1:
            raise ValueError(f"{path}: expected one {pattern}, found {len(hits)}")
        return hits[0]

    run = json.loads(one(r"^run-outcome: (.+)$"))
    src, dst, install, total = one(
        r"travel committed (\S+) -> (\S+) epoch=\d+ install_ms=([\d.]+) total_ms=([\d.]+)"
    )
    if (run["outcome"] != "ok" or run["fallback_reason"] or not run["sim"]
            or (run["requested_level"], run["actual_level"]) != (src, dst)):
        raise ValueError(f"{path}: unsuccessful or unexpected route")
    count = int(one(r"^cvars: .*?\bg_sim_agents=(\d+)"))
    second = one(r"travel second frame submitted_ms=([\d.]+)")
    median, p95, peak = one(
        r"travel window frames=30 median_ms=([\d.]+) p95_ms=([\d.]+) max_ms=([\d.]+)"
    )
    ticks, hz, avg, tail, worst = one(
        rf"^sim: level={re.escape(dst)} .*? (\d+) ticks @ (\d+) Hz .*?"
        r"tick avg ([\d.]+) ms .*?p99 ([\d.]+) ms max ([\d.]+)"
    )
    if int(ticks) < 100:
        raise ValueError(f"{path}: too few destination ticks for p99")
    mode = re.search(r"^cvars: .*?\bworld_preload_neighbors=(\d+)", text, re.MULTILINE)
    preload = mode[1] if mode else "default"
    latency = re.findall(
        r"travel route selection_to_submit_ms=([\d.]+) preselection_ms=([\d.]+) eligible_to_submit_ms=([\d.]+)",
        text,
    )
    if len(latency) > 1:
        raise ValueError(f"{path}: multiple route timers")
    timings = latency[0] if latency else ("nan",) * 3
    key = src, dst, count, run["frame_count"], hz, preload, bool(latency)
    return key, tuple(map(float, (*timings, total, install, second, median, p95, peak, avg, tail, worst)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("logs", nargs="+")
    groups = defaultdict(list)
    for pattern in parser.parse_args().logs:
        paths = glob.glob(pattern)
        if not paths:
            parser.error(f"no logs matched {pattern}")
        for path in paths:
            key, row = sample(Path(path))
            groups[key].append(row)

    print("Medians in ms. Last column is the worst tick across all runs.")
    print("route agents frames Hz preload runs select_submit preselect eligible_submit total install second median30 p95_30 max30 avg_tick p99_tick max_tick worst")
    for (src, dst, count, frames, hz, preload, _), rows in sorted(groups.items()):
        columns = list(zip(*rows))
        print(f"{src}->{dst}", count, frames, hz, preload, len(rows),
              *(f"{statistics.median(c):.3f}" for c in columns), max(columns[-1]))


if __name__ == "__main__":
    main()
