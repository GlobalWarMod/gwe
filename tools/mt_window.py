"""Validate and summarize a GWE_MT_TRACE CSV without mixing paused windows or worlds."""

import argparse
import csv
import json
import math
from pathlib import Path
import sys


def require(ok, message):
    if not ok:
        raise ValueError(message)


def distribution(values):
    if not values:
        return None
    samples = sorted(values)
    return dict(count=len(values), **{f"p{p}": samples[math.ceil(p * len(samples) / 100) - 1]
                                      for p in (50, 95, 99, 100)})


CLOCK_FIELDS = ("accepted_ms", "clipped_ms", "dropped_steps", "dropped_step_ms", "remainder_ms")


def account_clock(row, prev, group, steps, paused, warm, where):
    # Old captures carry no clock. Never turn missing measurements into zeros.
    if not any(key in row for key in CLOCK_FIELDS):
        return
    require(all(key in row for key in CLOCK_FIELDS), f"partial clock headers at {where}")
    if not any(row[key] for key in CLOCK_FIELDS):
        require(not row["seq"] and steps == 0, f"missing schedule at {where}")
        return
    accepted, clipped, dropped_time, remainder = (float(row[key]) for key in CLOCK_FIELDS
                                                  if key != "dropped_steps")
    dropped = int(row["dropped_steps"])
    step = 1000 / 60
    # A threaded presentation can observe part of a catch-up batch, several
    # batches, or a previously published pose. Check the clock balance over
    # exactly the ticks consumed, retaining strict batch rules for window A.
    async_clock = row.get("owner") in ("thread", "drain")
    require(all(math.isfinite(x) and x >= 0 for x in (accepted, clipped, dropped_time, remainder))
            and remainder < step and dropped >= 0 and (async_clock or (accepted <= 250 and steps <= 4)),
            f"invalid clock at {where}")
    require(math.isclose(dropped_time, dropped * step, abs_tol=1e-6)
            and (async_clock or ((not dropped or steps == 4) and (not clipped or accepted == 250))),
            f"inconsistent loss at {where}")
    if row.get("owner") == "thread":
        require(not paused and (steps or dropped == accepted == clipped == 0), f"owner clock at {where}")
    require(not paused or row.get("owner") == "drain" or steps == dropped == accepted == clipped == 0,
            f"paused clock at {where}")
    if prev and prev["remainder_ms"]:
        require(math.isclose(float(prev["remainder_ms"]) + accepted,
                             steps * step + dropped_time + remainder, abs_tol=1e-5),
                f"clock drift at {where}")
    if paused:
        return
    # F9 starts a new epoch. Preserve the cost of the first frame after
    # restoring the world even when it falls inside the new warmup window.
    clock = group.setdefault("warmup_clock" if warm else "active_clock", dict(
        attempts=0, ticks=0, capped=0, dropped_steps=0, dropped_step_ms=0.,
        clipped_ms=0., accepted_ms=0.))
    clock["attempts"] += 1
    clock["ticks"] += steps
    clock["capped"] += int(dropped > 0)
    clock["dropped_steps"] += dropped
    clock["dropped_step_ms"] += dropped_time
    clock["clipped_ms"] += clipped
    clock["accepted_ms"] += accepted


def account_phases(row, prev, group, where):
    """Keep nested render counters separate from elapsed attempt and event-loop time."""
    if "finished_ms" not in row:
        return  # Historical MT0 traces.
    start = float(row["started_ms"])
    finish = float(row["finished_ms"])
    require(0 <= start <= finish < math.inf, f"invalid attempt duration at {where}")
    if row["present_return_ms"]:
        require(start <= float(row["present_return_ms"]) <= finish, f"renderer return at {where}")
    fields = ("pre_acquire_ms", "autosave_ms", "acquire_ms", "encode_chain_ms",
              "queue_submit_ms", "present_call_ms", "limiter_ms", "cpu_ms")
    values = {key: float(row[key]) for key in fields}
    require(all(0 <= value < math.inf for value in values.values()), f"invalid phases at {where}")
    if row["gpu_ms"]:
        require(row["gpu_source_frame"] and 0 <= float(row["gpu_ms"]) < math.inf,
                f"unattributed GPU time at {where}")
    if row["paused"] == "1" or row["warmup"] == "1":
        return
    values["attempt_ms"] = finish - start
    bucket = "skipped_attempts" if row["skip"] else "presented_attempts"
    samples = group.setdefault(bucket, {})
    if prev and prev["paused"] == prev["warmup"] == "0":
        gap = start - float(prev["finished_ms"])
        require(gap >= -0.000002, f"overlapping attempts at {where}")
        values["outside_attempt_ms"] = max(0, gap)
    if row["gpu_ms"] and row["gpu_source_frame"] in group.get("measured_frames", set()):
        group.setdefault("gpu_samples", []).append(float(row["gpu_ms"]))
    for key, value in values.items():
        samples.setdefault(key, []).append(value)


def read_trace(path, expected=None, min_intervals=1, require_restore=False, require_input=False):
    with path.open(encoding="utf-8", newline="") as stream:
        rows = list(csv.DictReader(stream))
    require(min_intervals > 0, "need a positive interval count")
    require(rows and (expected is None or len(rows) == expected), "partial or empty trace")
    frames, epochs = {}, {}
    actions = set()
    prev = None
    first = rows[0]
    for index, row in enumerate(rows, 1):
        where = f"attempt {index}"
        require(None not in row and None not in row.values(), f"bad CSV width at {where}")
        require(row["run"] == first["run"] and row["world"] == first["world"], f"mixed runs at {where}")
        require(int(row["attempt"]) == index, f"dropped or reordered rows at {where}")
        e = int(row["epoch"])
        if prev is None or e != int(prev["epoch"]):
            require(e not in epochs and (not epochs or e > max(epochs)), f"stale epoch at {where}")
            epochs[e] = dict(interval=[], statistics=[], jump_to_submit=[], ticks=0, paused=0,
                             skipped=0, frames=0, gpu=0, warmup=0)
            prev = last_present = last_seq = None
            active = False
            pending_ticks = 0
        group = epochs[e]
        owner_fields = ("owner_stop_reason", "owner_dropped_steps", "owner_clipped_ms")
        if any(k in row for k in owner_fields):
            require(all(k in row for k in owner_fields), f"partial owner accounting at {where}")
            lost = int(row["owner_dropped_steps"])
            clipped = float(row["owner_clipped_ms"])
            require(lost >= 0 and math.isfinite(clipped) and clipped >= 0,
                    f"invalid owner accounting at {where}")
            # Include paused drains and warmup. The last join can occur outside the CSV.
            totals = group.setdefault("owner_rows", dict(dropped_steps=0, clipped_ms=0., stops=[]))
            totals["dropped_steps"] += lost
            totals["clipped_ms"] += clipped
            if row["owner_stop_reason"]:
                totals["stops"].append(dict(attempt=index, tick=int(row["tick_end"]),
                                            reason=row["owner_stop_reason"]))
        if "finished_ms" in row:
            require(row["profile"] == first["profile"] and row["profile"] in ("metrics", "all"),
                    f"mixed profile at {where}")
            if row["submit_frame"] and row["paused"] == row["warmup"] == "0":
                group.setdefault("measured_frames", set()).add(row["submit_frame"])
            account_phases(row, prev, group, where)
        owner = row.get("owner", "")
        require(owner in ("", "thread", "drain"), f"unknown owner at {where}")
        start, end = int(row["tick_start"]), int(row["tick_end"])
        require(start <= end and (not prev or start == int(prev["tick_end"])), f"tick gap at {where}")
        if row["seq"]:
            seq = int(row["seq"])
            if owner == "thread":
                require(last_seq is None or seq == last_seq + end - start, f"owner sequence at {where}")
                if row["warmup"] == "0" and row["submit_ms"]:
                    group.setdefault("view_age", []).append(float(row["submit_ms"]) - float(row["published_ms"]))
                    group["reused"] = group.get("reused", 0) + int(seq == last_seq)
            elif owner == "drain":
                require(last_seq is None or 1 <= seq - last_seq <= 1 + end - start,
                        f"owner drain at {where}")
            else:
                require(last_seq is None or seq == last_seq + 1, f"publication gap at {where}")
            require(row["published_ms"] and int(row["published_tick"]) == end, f"publication at {where}")
            last_seq = seq
        # Movement and NPC poses reach submit independently. Legacy traces
        # only have a single publication, which must follow the jump.
        pose = row.get("player_pose_ms")
        require(bool(pose) == bool(row.get("player_step")), f"incomplete player pose at {where}")
        if pose:
            step = int(row["player_step"])
            require(owner == "thread" and step >= 0 and
                    (not row["jump_id"] or step >= int(row["player_tick"])),
                    f"player step at {where}")
            if row["submit_ms"] and row["warmup"] == "0":
                group.setdefault("player_age", []).append(float(row["submit_ms"]) - float(pose))
            if prev and prev.get("player_pose_ms"):
                delta = step - int(prev["player_step"])
                span = float(pose) - float(prev["player_pose_ms"])
                require((delta == 0 and span == 0) or (delta > 0 and span > 0),
                        f"player progress at {where}")
                if not int(row["warmup"]) and not int(prev["warmup"]):
                    group["player_steps"] = group.get("player_steps", 0) + delta
                    group["player_span_ms"] = group.get("player_span_ms", 0.) + span
        for chain in (("published_ms",), ("arrived_ms", "applied_by_ms",
                                         "player_pose_ms" if pose else "published_ms")):
            times = [float(row[key]) for key in chain + ("submit_ms", "present_return_ms") if row[key]]
            require(all(math.isfinite(x) and x >= 0 for x in times) and times == sorted(times),
                    f"timestamp order at {where}")
        if row["submit_frame"]:
            require(row["submit_ms"] and row["seq"], f"missing submit time at {where}")
            frames[row["submit_frame"]] = e
        if row["gpu_source_frame"]:
            require(frames.get(row["gpu_source_frame"]) == e, f"stale GPU sample at {where}")
            group["gpu"] += 1
        if row["jump_id"]:
            key = row["jump_id"]
            applied = int(row["applied_attempt"])
            require(key not in actions and 1 <= applied <= index and int(rows[applied - 1]["epoch"]) == e
                    and int(row["player_tick"]) > 0 and row["submit_frame"] and row["applied_by_ms"],
                    f"invalid action at {where}")
            actions.add(key)
            group["jump_to_submit"].append(float(row["submit_ms"]) - float(row["arrived_ms"]))
        paused, warm = int(row["paused"]), int(row["warmup"])
        require(paused in (0, 1) and warm in (0, 1), f"invalid flags at {where}")
        account_clock(row, prev, group, end - start, paused, warm, where)
        group["paused"] += paused
        group["warmup"] += warm
        group["frames"] += 1
        # A pause breaks the interval. An acquire skip does not: include its
        # work in the next successful interval and never discard slow frames.
        if paused or warm:
            active = False
        elif active:
            pending_ticks += end - start
        if row["present_return_ms"]:
            require(row["submit_frame"] and not row["skip"], f"present without submit at {where}")
            now = float(row["present_return_ms"])
            if row["interval_ms"]:
                require(last_present is not None and math.isclose(float(row["interval_ms"]), now - last_present),
                        f"interval at {where}")
            if not paused and not warm:
                cost = float(row["statistics_ms"])
                require(math.isfinite(cost) and cost >= 0, f"invalid statistics time at {where}")
                group["statistics"].append(cost)
                if active:
                    require(row["interval_ms"] and float(row["interval_ms"]) > 0, f"interval missing at {where}")
                    group["interval"].append(float(row["interval_ms"]))
                    group["ticks"] += pending_ticks
                active = True
                pending_ticks = 0
            last_present = now
        else:
            require(row["skip"] and not row["interval_ms"], f"skip at {where}")
            group["skipped"] += 1
        prev = row
    require(not require_restore or len(epochs) > 1, "no world restore")
    require(not require_input or actions, "no tracked player action")
    for e, group in epochs.items():
        for bucket in ("skipped_attempts", "presented_attempts"):
            if bucket in group:
                group[bucket] = {k: distribution(v) for k, v in group[bucket].items()}
        if "measured_frames" in group:
            group["gpu_expected"] = len(group.pop("measured_frames"))
            group["gpu_pass_sum_ms"] = distribution(group.pop("gpu_samples", []))
        require(len(group["interval"]) >= min_intervals and group["ticks"] > 0,
                f"epoch {e}: insufficient active simulation")
        group["sim_real_60hz"] = group["ticks"] * 1000 / (60 * sum(group["interval"]))
        if "player_age" in group:
            group["player_to_submit_ms"] = distribution(group.pop("player_age"))
            if group.get("player_span_ms", 0) > 0:
                group["player_hz"] = group["player_steps"] * 1000 / group["player_span_ms"]
        if "view_age" in group:
            group["publication_to_submit_ms"] = distribution(group.pop("view_age"))
        for key in ("interval", "statistics", "jump_to_submit"):
            group[key + "_ms"] = distribution(group.pop(key))
    return dict(run=first["run"], world=first["world"], epochs=epochs)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path)
    parser.add_argument("--expected", type=int)
    parser.add_argument("--min-intervals", type=int, default=1)
    parser.add_argument("--require-restore", action="store_true")
    parser.add_argument("--require-input", action="store_true")
    try:
        print(json.dumps(read_trace(**vars(parser.parse_args())), indent=2))
    except (ValueError, KeyError, TypeError, OSError, csv.Error) as error:
        sys.exit(f"MT0 invalid window: {error}")
