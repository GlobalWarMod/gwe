"""Summarize paired GWE visual runs without pooling frame percentiles."""
import csv
import sys
from collections import defaultdict
from statistics import median


def summarize(rows):
    groups = defaultdict(dict)
    hashes = set()
    for row in rows:
        hashes.add(row["exe"])
        mode = row["tag"].rstrip("0123456789")
        if mode not in ("on", "off"):
            raise ValueError(row["tag"])
        key = row["map"], row["mode"], row["frames"], row["tag"][len(mode):]
        if mode in groups[key]:
            raise ValueError(f"duplicate {key}")
        groups[key][mode] = row
    if len(hashes) != 1:
        raise ValueError("Expected one executable")
    samples = defaultdict(list)
    for (level, scene, frames, _), pair in groups.items():
        if len(pair) != 2:
            raise ValueError(f"incomplete pair {level} {scene}")
        for mode, row in pair.items():
            samples[level, scene, frames, mode].append(row)
    for key, batch in sorted(samples.items()):
        yield (*key, len(batch), sum(int(r["overlap"]) > 0 for r in batch),
               *(round(median(float(r[c]) for r in batch), 4)
                 for c in ("fps", "cpu_p95", "lighting", "gbuf")))


if __name__ == "__main__":
    with open(sys.argv[1], encoding="utf-8-sig", newline="") as src:
        writer = csv.writer(sys.stdout, lineterminator="\n")
        writer.writerow("map,scenario,frames,mode,n,overlaps,fps,cpu_p95,lighting,gbuffer".split(","))
        writer.writerows(summarize(csv.DictReader(src)))
