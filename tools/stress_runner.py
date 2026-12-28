"""Repeatable local GWE runs (111/0A). Run with --help. Never builds or installs."""
import argparse
import csv
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import statistics
import subprocess
import sys
import time
import uuid

if __package__:
    from . import mt_baseline as mt, mt_window, perf_bench
    from .mt_process import run_measured
else:
    import mt_baseline as mt
    import mt_window
    import perf_bench
    from mt_process import run_measured

require = mt.require
ROUTE = "x_bits y_bits z_bits yaw_bits pitch_bits".split()
WORK = "views spawned online alive bodies in_cone selected submitted primary scope rear color_instances draws".split()
CLOCK = "input_ms tick_end_ms submit_at_ms returned_ms".split()
COST = "tick_ms render_ms submit_ms".split()
VIEWS = [("Primary", "1920x1080", "1"), ("ScopeLens", "320x320", "1"),
         ("RearView", "320x180", "2")]
BASE = """--headless --play --sim --combat --width 1920 --height 1080 --fixed-time 1
--no-vsync --fps-cap 0 --no-audio --no-sync-shaders --shader-cache off --autosave off
--profile metrics --shadows""".split()
PRESETS = {
    "route": (256, 64, "--shadow-res 1024 --details off"),
    "s0": (30000, 9000, """--sim-distance 5000 --rpreset extreme --shadow-res 4096
           --shadow-distance 500 --view-far 5000 --details on --detail-radius 60
           --detail-density 0.99 --weather weather_default_groza --weather-fx high
           --weather-visual --weather-dynamic 1 --clouds cinematic --water high
           --cutaway-all-npcs --cutaway-recast-ms 0 --weapon wpn_ak74_n --weapon-auto 1
           --no-cull --deferred"""),
}


def route(frames):
    yield "tick,forward,strafe,run,sprint,jump,look_x"
    for i in range(frames):
        phase = i % 240
        step = 1 if phase < 120 else -1
        dx = 4 if phase < 60 or phase >= 180 else -4
        yield f"{i+1},{step},0,{int(phase < 60)},0,{int(30 <= phase < 36)},{dx}"


def trace(path, frames, warmup, views, agents, limit):
    require(0 <= warmup <= frames - 2, "empty timing window")
    series = {key: [] for key in COST + WORK + [
        "input_to_submit_ms", "input_to_tick_end_ms", "return_interval_ms", "gpu_ms"]}
    seen = set()
    pose, work = hashlib.sha256(), hashlib.sha256()
    previous = 0.
    with path.open(encoding="utf-8", newline="") as stream:
        rows = csv.DictReader(stream)
        require(rows.fieldnames == ["tick", "frame", *CLOCK, *COST,
                                    "gpu_source_frame", "gpu_ms", *WORK, *ROUTE],
                "unknown trace schema")
        count = 0
        for count, row in enumerate(rows, 1):
            where = f"tick {count}"
            require(None not in row and None not in row.values(), f"truncated row at {where}")
            frame = int(row["frame"])
            require(int(row["tick"]) == count and frame == count - 1 and count <= frames,
                    f"skipped tick or frame at {where}")
            start, end, submit, returned = (float(row[k]) for k in CLOCK)
            require(previous <= start <= end <= submit <= returned and math.isfinite(returned),
                    f"bad clock at {where}")
            values = {k: int(row[k]) for k in WORK}
            per_view = [values[k] for k in ("primary", "scope", "rear")]
            require(min(values.values()) >= 0 and values["spawned"] == agents
                    and max(values["alive"], values["online"]) <= agents
                    and values["selected"] <= min(agents, limit)
                    and values["submitted"] <= min(values["selected"], values["color_instances"])
                    and max(per_view) <= values["submitted"] <= sum(per_view) <= values["color_instances"]
                    and not any(per_view[values["views"]:])
                    and values["views"] == (1 if views == 1 else 3 - frame % 2)
                    and values["draws"] > 0, f"invalid workload at {where}")
            for name in ROUTE:
                require(0 <= int(row[name]) < 2**32 and int(row[name]) & 0x7f800000 != 0x7f800000,
                        f"bad pose at {where}")
            for keys, digest in [(ROUTE, pose), (WORK, work)]:
                digest.update((",".join(row[k] for k in keys) + "\n").encode())
            values.update({k: float(row[k]) for k in COST})
            require(all(math.isfinite(values[k]) and values[k] >= 0 for k in COST),
                    f"bad timing at {where}")
            if count > warmup:
                for k, value in values.items():
                    series[k].append(value)
                series["input_to_submit_ms"].append(submit - start)
                series["input_to_tick_end_ms"].append(end - start)
                if count > warmup + 1:
                    series["return_interval_ms"].append(returned - previous)
            previous = returned
            if row["gpu_source_frame"] or row["gpu_ms"]:
                src, duration = int(row["gpu_source_frame"]), float(row["gpu_ms"])
                require(0 <= src <= frame and src not in seen and math.isfinite(duration)
                        and duration >= 0, f"bad GPU sample at {where}")
                seen.add(src)
                if src >= warmup:
                    series["gpu_ms"].append(duration)
    require(count == frames, "partial trace")
    require(sum(series["return_interval_ms"]) > 0, "empty frame window")
    require(max(series["submitted"]) > 0, "no NPC colour draws in measurement window")
    return dict(pose_sha256=pose.hexdigest(), work_sha256=work.hexdigest(),
                fps=1000 / statistics.mean(series["return_interval_ms"]),
                window=frames - warmup, gpu_missing=frames - warmup - len(series["gpu_ms"]),
                stats={k: mt_window.distribution(v) for k, v in series.items()})


def validate_log(log, args, views):
    def one(pattern):
        found = re.findall("^" + pattern, log, re.M)
        require(len(found) == 1, f"expected one {pattern}")
        return found[0]

    result = json.loads(one(r"run-outcome: (.+)$"))
    require(result["outcome"] == "ok" and result["requested_level"] == result["actual_level"]
            == args.level and not result["fallback_reason"] and result["player"] and result["sim"]
            and result["frame_count"] == args.frames, "wrong world or incomplete run")
    adapter = one(r"adapter: (.+)$")
    require(f"| backend: {args.backend} |".lower() in adapter.lower()
            and "| type: Cpu" not in adapter
            and args.adapter.casefold() in adapter.split(" |")[0].casefold(), "wrong adapter")
    one(rf"sim build: level={re.escape(args.level)} agents={args.agents} hz=60 \| cform bytes=[1-9]\d* ")
    one(rf"sim spawn: spawned={args.agents} .*nav: level.ai bytes=[1-9]\d* ")
    one(rf"sim npcs: rendered .* of up to {args.render}\) of {args.agents} agents\b")
    one(r"sim budgets: plan=32 plan_us=0 nav=32 nav_us=0 combat=true$")
    seed = one(r"sim inputs: (.+)$")
    require(seed.startswith("spawn_seed=0x123456789abcdef1 "), "unexpected seed")
    workload = perf_bench.parse_kv_line(one(r"sim workload: (.+)$"))
    require(workload.keys() == mt.WORK_FIELDS and workload["rayon"] == mt.simulation_width(log, args.threads, views)
            and min(workload.values()) >= 0 and workload["invalid"] == workload["rejected"] == 0,
            "incomplete or invalid workload")
    actual = re.findall(r"^view +(\w+) +target +(\d+x\d+) +interval (\d+) ", log, re.M)
    require(actual == VIEWS[:views], "wrong cameras")
    for name, _, interval in actual:
        n = math.ceil(args.frames / int(interval))
        one(rf"view +{name} +rendered {n} frames\b")
    gpu = one(r"profile: metrics \| GPU timestamps: (true|false)$")
    resolution = 4096 if args.preset == "s0" else 1024
    one(rf"shadows: on \| {resolution}x{resolution} x{args.cascades} cascades, .*extra shadow passes [1-9]")
    if args.preset == "s0":
        one(r"details: [1-9]\d* models, [1-9]\d* instances .*peak [1-9]\d* instances")
    else:
        one(r"details: disabled \(--details off\)")
    require(result["lua"] == args.ui, "unexpected Lua mode")
    if args.ui:
        one(r"ui_lua: HUD overlay attached")
        one(r"ui_lua: screen .* [1-9]\d* vertices")
    wall = float(one(rf"frames: {args.frames} .* \| wall ([\d.]+) ms "))
    require(0 < wall < math.inf, "no wall time")
    settings = one(r"cvars: .*?changed from default \((.*?)\) \| archive")
    return dict(adapter=adapter, workload=workload, inputs=seed, settings=sorted(settings.split(", ")),
                gpu_timestamps=gpu == "true",
                wall_ms=wall, whole_run_fps=1000 * args.frames / wall)


def compare(first, other):
    for k in ("adapter", "inputs", "settings", "pose_sha256", "work_sha256", "workload", "gpu_timestamps"):
        require(first[k] == other[k], f"repeat changed {k}")


def table(path, runs):
    with path.open("x", encoding="utf-8", newline="") as out:
        writer = csv.writer(out)
        keys = ["views", "repeat", "fps", "whole_run_fps", "cpu_seconds", "peak_rss_bytes",
                "process_seconds", "window", "gpu_missing"]
        for row in runs:
            row["rayon_actual"] = row["workload"]["rayon"]
        keys.append("rayon_actual")
        metrics = list(runs[0]["stats"])
        percentiles = ["p50", "p95", "p99", "p100"]
        writer.writerow(keys + [f"{name}_{p}" for name in metrics for p in percentiles])
        for row in runs:
            writer.writerow([row.get(k) for k in keys] +
                            [(row["stats"][name] or {}).get(p) for name in metrics for p in percentiles])


def run(args):
    agents, render, extra = PRESETS[args.preset]
    args.agents = agents if args.agents is None else args.agents
    args.render = render if args.render is None else args.render
    require(0 <= args.warmup <= args.frames - 2 and args.frames <= 65536, "bad window")
    require(0 < args.render <= args.agents and min(args.repeat, args.threads) > 0, "bad limits")
    require(len(set(args.views)) == len(args.views), "duplicate views")
    directory = args.out.resolve() / f"{args.level}-{uuid.uuid4().hex[:12]}"
    directory.mkdir(parents=True)
    print(directory, flush=True)
    tape = directory / "commands.csv"
    if args.tape:
        require(args.tape.stat().st_size <= args.frames * 64 + 128, "oversize tape")
        tape.write_bytes(args.tape.read_bytes())
    else:
        tape.write_text("\n".join(route(args.frames)) + "\n", encoding="ascii")
    exe, root = args.exe.resolve(), args.root.resolve()
    level = root / "gamedata" / "levels" / args.level
    files = [exe, tape, *(level / name for name in ("level", "level.geom", "level.cform", "level.ai"))]
    settings = root / "appdata" / "gwe_settings.ltx"
    if settings.is_file():
        files.append(settings)
    hashes = {str(f): mt.sha(f) for f in files}
    env = dict(os.environ, RAYON_NUM_THREADS=str(args.threads))
    env.pop("GWE_MT_TRACE", None)
    data = dict(hashes=hashes, host=platform.platform(), cpu=platform.processor(), warmup=args.warmup,
                env={k: v for k, v in env.items() if k.startswith("GWE_MT_")
                     or k == "RAYON_NUM_THREADS"}, runs=[], accepted=False)
    summary = directory / "summary.json"
    try:
        for views in args.views:
            group = []
            for n in range(args.repeat):
                path = directory / f"v{views}-{n+1}"
                path.mkdir()
                metrics, rows = path / "metrics.json", path / "trace.csv"
                cmd = [str(exe), *BASE, *extra.split(), "--level", args.level, "--root", root.as_posix(),
                       "--shadow-cascades", str(args.cascades),
                       "--backend", args.backend, "--frames", str(args.frames), "--sim-agents",
                       str(args.agents), "--sim-render", str(args.render), "--stress-cameras",
                       str(views), "--stress-tape", str(tape), "--stress-trace", str(rows),
                       "--metrics-out", str(metrics)]
                if args.ui:
                    cmd.extend(["--ui-lua", "ui_demo", "--ui-hud"])
                info = dict(views=views, repeat=n+1, cmd=cmd)
                data["runs"].append(info)
                log = path / "run.log"
                start = time.monotonic()
                with log.open("wb") as stream:
                    info.update(run_measured(cmd, timeout=args.timeout, env=env, stdout=stream,
                                             stderr=subprocess.STDOUT))
                info["process_seconds"] = time.monotonic() - start
                mt.check_metrics(metrics, args.frames)
                info.update(validate_log(log.read_text(encoding="utf-8", errors="replace"), args, views))
                info.update(trace(rows, args.frames, args.warmup, views, args.agents, args.render))
                if info["gpu_timestamps"] and info["window"] > 16:
                    require(info["stats"]["gpu_ms"] is not None, "GPU timestamps enabled but no samples")
                if group:
                    compare(group[0], info)
                first = data["runs"][0]
                require(info["adapter"] == first["adapter"] and info["pose_sha256"] == first["pose_sha256"],
                        "adapter or player route differs between views")
                group.append(info)
                print(f"{views} view(s) #{n+1}: {info['fps']:.1f} fps, "
                      f"tick p95 {info['stats']['tick_ms']['p95']:.3f} ms", flush=True)
            data.setdefault("median_fps", {})[views] = statistics.median(r["fps"] for r in group)
        require(all(mt.sha(f) == hashes[str(f)] for f in files), "executable or input changed")
        table(directory / "summary.csv", data["runs"])
        data["accepted"] = True
    except Exception as exc:
        data["error"] = str(exc)
        raise
    finally:
        summary.write_text(json.dumps(data, indent=2, allow_nan=False) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("exe", "root", "out"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--level", choices=["factory", "labx8"], default="factory")
    parser.add_argument("--preset", choices=PRESETS, default="route")
    parser.add_argument("--adapter", default="", help="required substring of actual adapter name")
    parser.add_argument("--backend", choices=["vulkan", "dx12", "metal"], default="vulkan")
    parser.add_argument("--tape", type=Path, help="replay an exact commands.csv")
    parser.add_argument("--views", type=int, nargs="+", choices=(1, 3), default=[1, 3])
    parser.add_argument("--cascades", type=int, choices=range(1, 5), default=4)
    parser.add_argument("--ui", action="store_true", help="run ui_demo with HUD during simulation")
    for key, default in dict(frames=300, warmup=60, threads=4, repeat=2, timeout=300,
                             agents=None, render=None).items():
        parser.add_argument("--" + key, type=int, default=default)
    try:
        run(parser.parse_args())
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        print(f"stress: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
