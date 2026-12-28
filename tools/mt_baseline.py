"""MT0 smoke series for graphical gwe --headless, factory, 10k NPCs (plan 62).

Standard library only. Each run gets a new directory. No build, window, shader
sync, save or audio. These are whole-run diagnostics including warmup.
"""

import argparse
import hashlib
import json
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
    from .mt_process import run_measured
else:
    from mt_process import run_measured

SCENE = """
--level factory --width 1920 --height 1080 --no-vsync --fps-cap 0
--play --demo-views --weapon wpn_ak74_n --viewmodel dynamics/weapons/wpn_ak74/wpn_ak74.ogf
--laser --body-rig --sim --sim-agents 10000 --sim-render 64 --combat
--shadows --details on --water high --weather weather_default_clear --weather-hour 12
--weather-visual --weather-fog --weather-dynamic 1 --weather-fx high --clouds auto
--clouds-quality high --cutaway on --cutaway-all-npcs --ui-lua ui_demo --ui-hud
--showfps full --headless --no-audio --no-sync-shaders --shader-cache off --autosave off
""".split()
RESOURCES = (
    "levels/factory/level.cform", "levels/factory/level.ai", "levels/factory/level.geom",
    "levels/factory/level", "configs/system.ltx", "meshes/dynamics/weapons/wpn_ak74/wpn_ak74.ogf",
)
WORK_FIELDS = set("rayon alive online in_combat moved plan_backlog nav_age nav_queries los shots "
                  "candidates corrections residual invalid rejected".split())


def sha(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def identity(exe, root):
    settings = root / "appdata/gwe_settings.ltx"
    return {"exe_sha256": sha(exe),
            "settings_sha256": sha(settings) if settings.exists() else None,
            "resources": {name: sha(root / "gamedata" / name) for name in RESOURCES}}


def require(ok, what):
    if not ok:
        raise ValueError(what)


def simulation_width(log, requested, views):
    """Check the application's CPU split, keeping legacy logs strict."""
    rows = re.findall(r"^cpu pools: role=.*$", log, re.M)
    if not rows:
        return requested
    require(len(rows) == 1, "ambiguous CPU pool report")
    match = re.fullmatch(
        r"cpu pools: role=headless available=(\d+) rayon_requested=(\d+) "
        r"rayon_actual=(\d+) uniform=true sim_owner=main budget=(\d+) encode_reserved=(\d+)",
        rows[0])
    require(match is not None, "invalid CPU pool report")
    available, asked, actual, budget, reserved = map(int, match.groups())
    encode = min(views, max(0, available - 1))
    if encode < 2:
        encode = 0
    require(asked == requested and reserved == encode
            and actual == budget == min(requested, max(1, available - encode)),
            "wrong CPU split")
    return actual


def parse_log(log, backend, frames, profile, threads, legacy=False):
    """Reject silent fallback, incomplete windows and unverified workloads."""
    def one(pattern):
        lines = list(re.finditer("^" + pattern, log, re.M))
        require(len(lines) == 1, f"expected one match for {pattern}, got {len(lines)}")
        return lines[0]

    adapter = one(r"adapter: (.+?) \| backend: (\w+) \| .*driver: (.+)$")
    require(adapter[2].lower() == backend, "wrong backend")
    require("rendering the procedural test scene" not in log, "procedural scene fallback")
    cvars = dict(item.split("=", 1) for item in one(
        r"cvars: .*?changed from default \((.*?)\) \| archive")[1].split(", "))
    for name, value in {"g_sim": "1", "g_sim_agents": "10000", "g_sim_combat": "1",
                        "g_play": "1", "r_resolution": "1920x1080", "r_vsync": "0",
                        "r_showfps": "3", "ui_lua": "ui_demo", "ui_hud": "1",
                        "cutaway_all_npcs": "1", "r_backend": backend}.items():
        require(cvars.get(name) == value, f"unconfirmed cvar {name}={value}")
    one(r"sim build: level=factory agents=10000 hz=60 \| cform bytes=[1-9]\d* ")
    one(r"sim spawn: spawned=10000 .*nav: level.ai bytes=[1-9]\d* ")
    one(r"sim npcs: rendered 64\.0 avg \(last frame 64 of up to 64\) of 10000 agents\b")
    visible = int(one(r"sim npcs in view: (\d+) of 64 rendered actors")[1])
    one(r"water: on \| mode: high\b")
    one(r"shadows: on \| .*extra shadow passes [1-9]")
    one(r"ui_lua: HUD overlay attached\b")
    one(r"weather runtime: .*dynamic on\b")
    one(rf"profile: {profile} \| GPU timestamps: ")
    frame = one(r"frames: (\d+) \| .* \| wall ([\d.]+) ms ")
    sim = one(r"sim: level=factory \| 10000 agents online \(10000 spawned\) \| (\d+) ticks @ 60 Hz "
              r"\| tick avg ([\d.]+) ms p95 ([\d.]+) ms p99 ([\d.]+) ms max ([\d.]+) ms "
              r"\(window (\d+) of \d+ samples\)")
    require(int(frame[1]) == int(sim[1]) == int(sim[6]) == frames, "partial frame/tick window")
    agents = one(r"sim agents: moving\(last tick\) (\d+) .*resnapped (\d+) \| arrivals (\d+) "
                 r"reached-goal (\d+) stuck (\d+) ")
    contact = one(r"sim tick detail .* contacts ([\d.]+) \(collect [\d.]+ resolve ([\d.]+) ")
    timings = dict(zip(("tick_avg", "tick_p95", "tick_p99", "tick_max"), map(float, sim.groups()[1:5])))
    timings.update(contacts=float(contact[1]), resolve=float(contact[2]), wall_per_frame=float(frame[2]) / frames)
    require(min(timings.values()) > 0, "missing timings")
    work = dict(zip(("moving_last", "resnapped", "arrivals", "reached_goal", "stuck"), map(int, agents.groups())))
    config = None
    if not legacy or "sim inputs:" in log:
        settings = one(r"sim inputs: spawn_seed=(0x[0-9a-f]{16}) los=(\d+) acquire=(\d+) "
                       r"fire_reserve=(\d+) stale=(\d+) fire_detail=(\d+)$")
        seed, *limits = [int(x, 0) for x in settings.groups()]
        require(seed == 0x123456789ABCDEF1 and limits == [64, 32, 32, 512, 256],
                "unexpected spawn seed or combat quotas")
        config = dict(zip(("los", "acquire", "fire_reserve", "stale", "fire_detail"), limits),
                      spawn_seed=settings[1])
    views = re.findall(r"^view +(\w+) +target +(\d+x\d+) +interval (\d+) ", log, re.M)
    if not legacy:
        require(views == [("Primary", "1920x1080", "1"), ("ScopeLens", "320x320", "1"),
                          ("RearView", "320x180", "2")], "unexpected camera setup")
    if not legacy or "sim workload:" in log or "sim budgets:" in log:
        one(r"sim budgets: plan=32 plan_us=0 nav=32 nav_us=0 combat=true$")
        fields = one(r"sim workload: (.+)$")[1].split()
        counters = {k: int(v) for k, v in (pair.split("=") for pair in fields)}
        require(len(fields) == len(WORK_FIELDS) and counters.keys() == WORK_FIELDS, "bad workload fields")
        require(min(counters.values()) >= 0, "negative workload counter")
        require(counters["rayon"] == simulation_width(log, threads, len(views)), "wrong pool width")
        require(counters["invalid"] == counters["rejected"] == 0, "invalid/refused contacts")
        for key in ("alive", "online", "nav_queries", "los", "candidates"):
            require(counters[key] > 0, f"no {key}")
        work.update(counters)
    return {"adapter": adapter[0], "changed_cvars": cvars, "visible_last": visible,
            "level": "factory", "spawned": 10000, "rendered_last": 64, "hz": 60,
            "ticks": int(sim[1]), "frames": int(frame[1]), "profile": profile,
            "budgets": {"plan": 32, "plan_us": 0, "nav": 32, "nav_us": 0} if "rayon" in work else None,
            "sim_inputs": config, "views": views,
            "work": work, "timings_ms": timings, "extended": "rayon" in work and config is not None}


def check_metrics(path, frames):
    data = json.loads(path.read_text(encoding="utf-8"))
    require(data["meta"]["mode"] == "metrics" and data["meta"]["frames"] == frames, "wrong metrics metadata")
    for name in ("frame", "sim/tick"):
        zones = [z for z in data["cpu"] if z["name"] == name]
        require(len(zones) == 1 and zones[0]["calls"] == zones[0]["samples"] == frames,
                f"incomplete metrics for {name}")


def summarize(rows):
    require(len(rows) >= 3, "need three completed runs")
    for key in rows[0]:
        if key != "timings_ms":
            require(all(row[key] == rows[0][key] for row in rows), f"non-repeatable {key}, inspect logs")
    result = {}
    for key in rows[0]["timings_ms"]:
        values = [row["timings_ms"][key] for row in rows]
        result[key] = {"min": min(values), "median": statistics.median(values), "max": max(values)}
    return result


def write(path, data):
    pending = path.with_suffix(".tmp")
    pending.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    pending.replace(path)


def run_order(repeat, paired):
    for i in range(1, repeat + 1):
        order = ("serial", "auto") if paired else ("current",)
        for variant in (order if i % 2 else reversed(order)):
            yield i, variant


def variant_env(base, variant):
    if variant == "current":
        return base.copy()
    # Only the compared phases change. Other existing worker paths stay enabled.
    require(variant in ("auto", "serial"), "unknown variant")
    return dict(base, GWE_MT_CONTACTS=variant, GWE_MT_PROJECTION=variant,
                GWE_MT_BODY_WRITES="all" if variant == "serial" else "changed",
                GWE_MT_COMBAT_MOVES="serial")


def paired_summary(pairs):
    require(len(pairs) >= 3 and all(set(pair) == {"serial", "auto"} for pair in pairs),
            "need at least three complete pairs")
    # Check work and scene identity across both variants as well as across runs.
    summarize([row for pair in pairs for row in pair.values()])
    variants = {name: summarize([pair[name] for pair in pairs]) for name in ("serial", "auto")}
    deltas = {}
    for key in variants["serial"]:
        savings = [p["serial"]["timings_ms"][key] - p["auto"]["timings_ms"][key] for p in pairs]
        deltas[key] = {"median_saved_ms": statistics.median(savings),
                       "auto_faster_pairs": sum(value > 0 for value in savings),
                       "saved_ms": savings}
    return {"pairs": len(pairs), "runs": 2 * len(pairs), "whole_run_ms": variants,
            "paired": deltas, "extended": True, "warmup_included": True}


def process_summary(costs):
    """Report only counters available for every sample of both variants."""
    counters = ("cpu_seconds", "peak_rss_bytes")
    return {
        variant: {
            key: statistics.median(sample[key] for sample in samples)
            for key in counters
            if all(key in sample for group in costs.values() for sample in group)
        }
        for variant, samples in costs.items()
    }


def run(args):
    require(1 <= args.frames <= 4096 and args.repeat >= 3 and args.threads > 0 and args.timeout > 0,
            "bad series dimensions")
    paired = getattr(args, "paired", False)
    require(not paired or not args.legacy, "paired comparison needs MT0 workload counters")
    exe, root = args.exe.resolve(), args.root.resolve()
    inputs = identity(exe, root)
    prefix = f"{inputs['exe_sha256'][:12]}-headless-factory-10000-64-t{args.threads}-{args.backend}-{args.profile}"
    dest = args.out.resolve() / f"{prefix}-{uuid.uuid4().hex[:8]}"
    dest.mkdir(parents=True, exist_ok=False)
    print(dest, flush=True)
    base = dict(os.environ, RAYON_NUM_THREADS=str(args.threads))
    rows = []
    pairs = [{} for _ in range(args.repeat)] if paired else []
    costs = {}
    for i, variant in run_order(args.repeat, paired):
        env = variant_env(base, variant)
        folder = dest / (f"pair-{i:02}-{variant}" if paired else f"run-{i:02}")
        folder.mkdir()
        log, metrics = folder / "stdout.log", folder / "metrics.json"
        cmd = [str(exe), "--root", root.as_posix(), *SCENE, "--backend", args.backend,
               "--frames", str(args.frames), "--profile", args.profile]
        if args.legacy:
            cmd.remove("--demo-views")
        if args.profile == "metrics":
            cmd += ["--metrics-out", str(metrics)]
        manifest = {**inputs, "run_id": f"{dest.name}/{folder.name}", "role": "graphical-headless",
                    "argv": cmd, "threads_requested": args.threads, "variant_requested": variant,
                    "pair": i if paired else None,
                    "contact_search": env.get("GWE_MT_CONTACTS", "auto"),
                    "contact_projection": env.get("GWE_MT_PROJECTION", "auto"),
                    "combat_moves": env.get("GWE_MT_COMBAT_MOVES", "serial"),
                    "body_writes": env.get("GWE_MT_BODY_WRITES", "changed"),
                    "host": platform.platform(), "cpu": platform.processor(), "logical": os.cpu_count(),
                    "conditions": args.conditions, "start_unix": time.time(), "status": "incomplete"}
        write(folder / "manifest.json", manifest)
        try:
            with log.open("xb") as stream:
                manifest["process"] = run_measured(
                    cmd, env=env, stdout=stream, stderr=subprocess.STDOUT, cwd=folder,
                    timeout=args.timeout, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            costs.setdefault(variant, []).append(manifest["process"])
            require(identity(exe, root) == inputs, "inputs changed during series")
            row = parse_log(log.read_text(encoding="utf-8", errors="replace"), args.backend, args.frames,
                            args.profile, args.threads, args.legacy)
            if args.profile == "metrics":
                check_metrics(metrics, args.frames)
                manifest["metrics_sha256"] = sha(metrics)
        except (ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as error:
            manifest.update(status="invalid", error=str(error))
            write(folder / "manifest.json", manifest)
            raise
        manifest.update(status="complete", observed=row, log_sha256=sha(log))
        write(folder / "manifest.json", manifest)
        if paired:
            pairs[i - 1][variant] = row
        else:
            rows.append(row)
        print(i, variant, row["timings_ms"], row["work"], flush=True)
    if paired:
        summary = paired_summary(pairs)
        summary["process_medians"] = process_summary(costs)
        write(dest / "series.json", summary)
        print(json.dumps(summary, indent=2))
        return
    summary = summarize(rows)
    write(dest / "series.json", {"whole_run_ms": summary, "runs": len(rows),
                                 "process_medians": process_summary(costs),
                                "extended": rows[0]["extended"], "warmup_included": True})
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("exe", "root", "out"):
        parser.add_argument("--" + arg, required=True, type=Path)
    parser.add_argument("--paired", action="store_true",
                        help="Alternate serial contacts + full body writes and automatic contacts + changed writes. "
                             "--repeat counts pairs. Requires a build with MT3.3 and MT4.2.")
    parser.add_argument("--threads", type=int, default=24)
    parser.add_argument("--frames", type=int, default=1085)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--backend", choices=("vulkan", "dx12"), default="vulkan")
    parser.add_argument("--profile", choices=("off", "metrics"), default="off")
    parser.add_argument("--conditions", help="Build flags, power plan and background activity")
    parser.add_argument("--legacy", action="store_true", help="Allow pre-MT0 logs without budgets and workload")
    try:
        run(parser.parse_args())
    except (ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as error:
        sys.exit(f"MT0 incomplete: {error}")
