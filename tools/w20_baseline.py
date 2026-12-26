#!/usr/bin/env python3
"""Wave 20C reference runner for GWE render screenshots + metrics.

Runs a deterministic set of `gwe` scenarios (release build), saves the
screenshots + `--metrics-out` JSON + logs into one directory, collects the
numbers printed by `gwe` (pixel stats, frame timings, GPU pass table, G-buffer
memory, sim ticks), computes per-scenario `frame-metrics` JSON (see
`crates/gwe-tools/src/bin/frame_metrics.rs`) and pairwise diffs between the
scenarios that form an A/B pair, and writes `baseline.json` + `summary.md`.

Suites:
  * `baseline` (default): reference screenshots, 120 frames, 1280x720,
    `--fixed-time 1.0` so animation clocks are frozen and reruns are
    pixel-reproducible (camera orbit / player, weather, shadows, water, rain,
    `--rpreset high`, deferred vs forward, labx8).
  * `final`: wave 20 final performance set, 240 frames, `--no-vsync
    --profile metrics`, includes the sim (1000 / 10k agents) and the headless
    sim regression runs.

Usage (from the `gwe` repository root):
  python tools/w20_baseline.py --suite baseline \
      --exe D:\\Games\\gwe-targets\\agent-20c\\release\\gwe.exe \
      --root D:\\Games\\GlobalWarRust \
      --out-dir C:\\Users\\ruut\\.pi-desktop\\scratch\\2c105f17-c181-4e7e-a7d3-9847eb0728ef\\w20c_baseline

  python tools/w20_baseline.py --suite final ... --out-dir ...\\w20c_final

`--metrics-bin` defaults to `frame-metrics.exe` next to `--exe` (or
`frame-metrics` in PATH). `--only name1,name2` runs a subset. No third-party
Python modules are needed (standard library only).
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time

DEFAULT_WIDTH = 1280
DEFAULT_HEIGHT = 720

# Scenario definitions: name -> (gwe flags, pair key or None).
# A pair is (other_name, label) used to compute the diff <name> vs <other>.
BASELINE_SCENARIOS = [
    ("factory_day_clear", ["--level", "factory", "--play", "--weather", "weather_default_clear"], None),
    ("factory_day_clear_shadows", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_clear"],
     ("factory_day_clear", "shadows on vs off")),
    ("factory_day_clear_deferred", ["--level", "factory", "--play", "--shadows", "--deferred", "--weather", "weather_default_clear"],
     ("factory_day_clear_shadows", "deferred vs forward")),
    ("factory_day_nosky", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_clear", "--no-sky"],
     ("factory_day_clear_shadows", "--no-sky vs clear")),
    ("factory_day_nowater", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_clear", "--no-water"],
     ("factory_day_clear_shadows", "--no-water vs clear")),
    ("factory_day_noclouds", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_clear", "--no-clouds"],
     ("factory_day_clear_shadows", "--no-clouds vs clear")),
    ("factory_day_rain", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_rain"], None),
    ("factory_day_rain_norain", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_rain", "--no-rain"],
     ("factory_day_rain", "--no-rain vs rain")),
    ("factory_day_groza", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_groza"], None),
    ("factory_day_default_weather", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default"],
     ("factory_day_clear_shadows", "weather_default vs weather_default_clear")),
    ("factory_day_rpreset_high", ["--level", "factory", "--play", "--shadows", "--rpreset", "high"],
     ("factory_day_clear_shadows", "--rpreset high vs clear")),
    ("factory_day_clear_rpreset_high", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_clear", "--rpreset", "high"],
     ("factory_day_clear_shadows", "weather clear + --rpreset high vs clear")),
    ("factory_day_clear_rpreset_default", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_clear", "--rpreset", "default"],
     ("factory_day_clear_shadows", "weather clear + --rpreset default vs clear")),
    ("factory_day_clear_rpreset_low", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_clear", "--rpreset", "low"],
     ("factory_day_clear_shadows", "weather clear + --rpreset low vs clear")),
    ("factory_day_clear_rpreset_extreme", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_clear", "--rpreset", "extreme"],
     ("factory_day_clear_shadows", "weather clear + --rpreset extreme vs clear")),
    ("labx8_clear", ["--level", "labx8", "--play", "--shadows", "--weather", "weather_default_clear"], None),
    ("labx8_clear_deferred", ["--level", "labx8", "--play", "--shadows", "--deferred", "--weather", "weather_default_clear"],
     ("labx8_clear", "labx8 deferred vs forward")),
    ("labx8_clear_rpreset_high", ["--level", "labx8", "--play", "--shadows", "--rpreset", "high"],
     ("labx8_clear", "labx8 --rpreset high vs clear")),
]

FINAL_SCENARIOS = [
    ("fwd_factory_play", ["--level", "factory", "--play"], None),
    ("def_factory_play", ["--level", "factory", "--play", "--deferred"], ("fwd_factory_play", "deferred vs forward")),
    ("fwd_factory_play_shadows", ["--level", "factory", "--play", "--shadows"], None),
    ("def_factory_play_shadows", ["--level", "factory", "--play", "--shadows", "--deferred"],
     ("fwd_factory_play_shadows", "deferred vs forward")),
    ("fwd_factory_rain", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_rain"], None),
    ("def_factory_rain", ["--level", "factory", "--play", "--shadows", "--deferred", "--weather", "weather_default_rain"],
     ("fwd_factory_rain", "deferred vs forward")),
    ("fwd_factory_groza", ["--level", "factory", "--play", "--shadows", "--weather", "weather_default_groza"], None),
    ("def_factory_groza", ["--level", "factory", "--play", "--shadows", "--deferred", "--weather", "weather_default_groza"],
     ("fwd_factory_groza", "deferred vs forward")),
    ("fwd_labx8_shadows", ["--level", "labx8", "--play", "--shadows"], None),
    ("def_labx8_shadows", ["--level", "labx8", "--play", "--shadows", "--deferred"],
     ("fwd_labx8_shadows", "deferred vs forward")),
    ("fwd_factory_rpreset_high", ["--level", "factory", "--play", "--rpreset", "high"], None),
    ("fwd_factory_rpreset_default", ["--level", "factory", "--play", "--rpreset", "default"], None),
    ("fwd_factory_rpreset_low", ["--level", "factory", "--play", "--rpreset", "low"], None),
    ("fwd_factory_rpreset_extreme", ["--level", "factory", "--play", "--rpreset", "extreme"], None),
    ("fwd_sim1000", ["--level", "factory", "--play", "--sim", "--sim-agents", "1000", "--sim-render", "64", "--combat"], None),
    ("def_sim1000", ["--level", "factory", "--play", "--sim", "--sim-agents", "1000", "--sim-render", "64", "--combat", "--deferred"],
     ("fwd_sim1000", "deferred vs forward")),
    ("fwd_sim10000_far900", ["--level", "factory", "--sim", "--sim-agents", "10000", "--sim-render", "64", "--combat", "--view-far", "900"], None),
    ("headless_sim1000", ["--headless", "--level", "factory", "--sim", "--sim-agents", "1000", "--sim-render", "64", "--combat"], None),
    ("headless_sim10000", ["--headless", "--level", "factory", "--sim", "--sim-agents", "10000", "--sim-render", "64", "--combat"], None),
]

RE_PIXELS = re.compile(
    r"pixels: min=\[(\d+), (\d+), (\d+)\] max=\[(\d+), (\d+), (\d+)\] "
    r"mean=\(([\d.]+),([\d.]+),([\d.]+)\) unique_colors=(\d+) non_clear=([\d.]+)%"
)
RE_FRAMES = re.compile(
    r"frames: (\d+) \| avg frame CPU ([\d.]+) ms \| avg encode CPU \(max view chain\) ([\d.]+) ms "
    r"\| avg submit ([\d.]+) ms \| avg draw calls ([\d.]+) \| wall ([\d.]+) ms \(([\d.]+) FPS\)"
)
RE_GPU_PASS = re.compile(
    r"gpu pass (\w+)\s+/ (\w+)\s+(\d+) samples \| avg ([\d.]+) ms \| p95 ([\d.]+) ms \| max ([\d.]+) ms"
)
# Plan 53 §2 M2: deferred GPU mark accounting line — measured pass sum per
# harvested frame (a view with a frame interval such as RearView every 2nd
# frame is already accounted) plus coverage counters.
RE_GPU_MARKS = re.compile(
    r"gpu marks: frames expected (\d+) \| harvested (\d+) \(([\d.]+)%\) \| empty (\d+) "
    r"\| late (\d+) \| lost (\d+) \| slots measured (\d+) / missing (\d+) \(([\d.]+)%\) "
    r"\| measured passes sum avg ([\d.]+) ms/frame over (\d+) harvested frames \| lag (\d+)"
)
RE_DEFERRED_MEM = re.compile(r"deferred: (on|off) \| G-buffer ([\d.]+) MB")
RE_SIM_TICK = re.compile(
    r"sim: level=(\S+) \| (\d+) agents online \((\d+) spawned\) \| (\d+) ticks @ \d+ Hz "
    r"\| tick avg ([\d.]+) ms p95 ([\d.]+) ms max ([\d.]+) ms"
)
RE_SIM_AGENTS = re.compile(r"sim agents: .*grounded ([\d.]+)%")
RE_SHADOWS = re.compile(
    r"shadows: (on|off) \| (\d+)x(\d+) x(\d+) cascades, distance ([\d.]+) m, pcf (\d+)x(\d+), strength ([\d.]+) "
    r"\| extra shadow passes (\d+) / draw calls (\d+) / triangles (\d+) per frame"
)
RE_WORLD_UPLOAD = re.compile(r"world upload: (.+)$")
RE_SCREENSHOT = re.compile(r"^screenshot: (.+) \((\d+)x(\d+), (\d+) bytes\)", re.MULTILINE)


def parse_output(text):
    """Extracts the numeric sections printed by `gwe` from its stdout."""
    out = {}
    m = RE_PIXELS.search(text)
    if m:
        out["pixels"] = {
            "min": [int(m.group(1)), int(m.group(2)), int(m.group(3))],
            "max": [int(m.group(4)), int(m.group(5)), int(m.group(6))],
            "mean": [float(m.group(7)), float(m.group(8)), float(m.group(9))],
            "unique_colors": int(m.group(10)),
            "non_clear_pct": float(m.group(11)),
        }
    m = RE_FRAMES.search(text)
    if m:
        out["frames"] = {
            "frames": int(m.group(1)),
            "avg_frame_cpu_ms": float(m.group(2)),
            "avg_encode_cpu_ms": float(m.group(3)),
            "avg_submit_ms": float(m.group(4)),
            "avg_draw_calls": float(m.group(5)),
            "wall_ms": float(m.group(6)),
            "fps": float(m.group(7)),
        }
    passes = []
    for m in RE_GPU_PASS.finditer(text):
        passes.append({
            "view": m.group(1),
            "pass": m.group(2),
            "samples": int(m.group(3)),
            "avg_ms": float(m.group(4)),
            "p95_ms": float(m.group(5)),
            "max_ms": float(m.group(6)),
        })
    # Deferred GPU marks coverage (plan 53 §2 M2): per-frame sum of measured
    # passes and how many frames/slots actually produced marks. Logs from
    # builds without this line keep the legacy naive sums (no key).
    m = RE_GPU_MARKS.search(text)
    harvested = 0
    if m:
        harvested = int(m.group(2))
        out["gpu_marks"] = {
            "frames_expected": int(m.group(1)),
            "frames_harvested": harvested,
            "frame_coverage_pct": float(m.group(3)),
            "harvests_empty": int(m.group(4)),
            "frames_late": int(m.group(5)),
            "frames_lost": int(m.group(6)),
            "slots_measured": int(m.group(7)),
            "slots_missing": int(m.group(8)),
            "slot_coverage_pct": float(m.group(9)),
            "measured_sum_avg_ms_per_frame": float(m.group(10)),
            "lag": int(m.group(12)),
        }
    if passes:
        out["gpu_passes"] = passes
        naive = round(sum(p["avg_ms"] for p in passes), 4)
        naive_primary = round(sum(p["avg_ms"] for p in passes if p["view"] == "Primary"), 4)
        out["sum_gpu_ms_naive"] = naive
        out["sum_gpu_primary_ms_naive"] = naive_primary
        if harvested > 0:
            # Frequency-aware per-frame sum: a view rendered every 2nd frame
            # (RearView) contributes avg * count / harvested frames, not its
            # full average on every frame.
            out["sum_gpu_ms"] = round(
                sum(p["avg_ms"] * p["samples"] for p in passes) / harvested, 4)
            out["sum_gpu_primary_ms"] = round(
                sum(p["avg_ms"] * p["samples"] for p in passes
                    if p["view"] == "Primary") / harvested, 4)
        else:
            # Legacy logs without the gpu marks line: keep the old sums.
            out["sum_gpu_ms"] = naive
            out["sum_gpu_primary_ms"] = naive_primary
    m = RE_DEFERRED_MEM.search(text)
    if m:
        out["deferred"] = m.group(1) == "on"
        out["gbuffer_mb"] = float(m.group(2))
    m = RE_SIM_TICK.search(text)
    if m:
        out["sim"] = {
            "level": m.group(1),
            "agents": int(m.group(2)),
            "spawned": int(m.group(3)),
            "ticks": int(m.group(4)),
            "tick_avg_ms": float(m.group(5)),
            "tick_p95_ms": float(m.group(6)),
            "tick_max_ms": float(m.group(7)),
        }
    m = RE_SIM_AGENTS.search(text)
    if m:
        out.setdefault("sim", {})["grounded_pct"] = float(m.group(1))
    m = RE_SHADOWS.search(text)
    if m:
        out["shadows"] = {
            "enabled": m.group(1) == "on",
            "resolution": int(m.group(2)),
            "cascades": int(m.group(4)),
            "distance_m": float(m.group(5)),
            "pcf": int(m.group(6)),
            "strength": float(m.group(8)),
            "extra_passes": int(m.group(9)),
            "draw_calls": int(m.group(10)),
            "triangles": int(m.group(11)),
        }
    m = RE_WORLD_UPLOAD.search(text)
    if m:
        out["world_upload"] = m.group(1).strip()
    m = RE_SCREENSHOT.search(text)
    if m:
        out["screenshot"] = {"path": m.group(1), "width": int(m.group(2)),
                             "height": int(m.group(3)), "bytes": int(m.group(4))}
    return out


def run_one(exe, args, log_path, timeout):
    t0 = time.time()
    with open(log_path, "wb") as log:
        proc = subprocess.run([exe] + args, stdout=log, stderr=subprocess.STDOUT,
                              timeout=timeout)
    text = open(log_path, "rb").read().decode("utf-8", errors="replace")
    return proc.returncode, text, time.time() - t0


def run_frame_metrics(metrics_bin, img_a, img_b=None):
    '''Runs frame-metrics on an image (or a pair) and returns the parsed JSON.'''
    cmd = [metrics_bin, "--json", img_a]
    if img_b:
        cmd.append(img_b)
    proc = subprocess.run(cmd, capture_output=True, timeout=120)
    if proc.returncode != 0:
        return {"error": proc.stderr.decode("utf-8", errors="replace").strip()}
    try:
        return json.loads(proc.stdout.decode("utf-8", errors="replace"))
    except json.JSONDecodeError as exc:
        return {"error": f"frame-metrics JSON parse failed: {exc}"}


def main():
    parser = argparse.ArgumentParser(description="GWE wave 20C reference runner")
    parser.add_argument("--suite", choices=["baseline", "final"], default="baseline")
    parser.add_argument("--exe", required=True, help="path to gwe.exe")
    parser.add_argument("--root", default=r"D:\Games\GlobalWarRust", help="asset root")
    parser.add_argument("--out-dir", required=True, help="output directory")
    parser.add_argument("--metrics-bin", default=None,
                        help="frame-metrics executable (default: next to --exe or in PATH)")
    parser.add_argument("--frames", type=int, default=None,
                        help="frames per scenario (default: 120 baseline, 240 final)")
    parser.add_argument("--width", type=int, default=DEFAULT_WIDTH)
    parser.add_argument("--height", type=int, default=DEFAULT_HEIGHT)
    parser.add_argument("--only", default=None, help="comma separated scenario names")
    parser.add_argument("--timeout", type=int, default=900, help="per-run timeout, seconds")
    parser.add_argument("--no-fixed-time", action="store_true",
                        help="do not pass --fixed-time 1.0 (baseline suite)")
    args = parser.parse_args()

    exe = os.path.abspath(args.exe)
    out_dir = os.path.abspath(args.out_dir)
    os.makedirs(out_dir, exist_ok=True)
    metrics_bin = args.metrics_bin
    if not metrics_bin:
        cand = os.path.join(os.path.dirname(exe), "frame-metrics.exe")
        if os.path.isfile(cand):
            metrics_bin = cand
        else:
            metrics_bin = shutil.which("frame-metrics") or shutil.which("frame-metrics.exe")
    if not metrics_bin or not os.path.isfile(metrics_bin):
        print("error: frame-metrics executable not found (pass --metrics-bin)", file=sys.stderr)
        return 2

    scenarios = BASELINE_SCENARIOS if args.suite == "baseline" else FINAL_SCENARIOS
    if args.only:
        wanted = {s.strip() for s in args.only.split(",") if s.strip()}
        scenarios = [s for s in scenarios if s[0] in wanted]
    frames = args.frames if args.frames is not None else (120 if args.suite == "baseline" else 240)

    result = {
        "suite": args.suite,
        "exe": exe,
        "root": args.root,
        "frames": frames,
        "width": args.width,
        "height": args.height,
        "generated": time.strftime("%Y-%m-%d %H:%M:%S"),
        "scenarios": {},
        "diffs": {},
    }
    base_flags = ["--root", args.root, "--width", str(args.width), "--height", str(args.height),
                  "--frames", str(frames), "--no-vsync", "--no-audio"]
    if args.suite == "baseline":
        # Headless stepping is deterministic (fixed 1/60 s player/sim step) and
        # the frozen animation clock makes the screenshots reproducible.
        base_flags += ["--headless"]
        if not args.no_fixed_time:
            base_flags += ["--fixed-time", "1.0"]
    else:
        base_flags += ["--profile", "metrics"]

    shot_paths = {}
    for name, flags, _pair in scenarios:
        shot = os.path.join(out_dir, f"{name}.png")
        metric_json = os.path.join(out_dir, f"{name}_metrics.json")
        log_path = os.path.join(out_dir, f"{name}.log")
        cmd = [exe] + base_flags + flags + ["--screenshot", shot, "--metrics-out", metric_json]
        print(f"[{name}] {' '.join(flags)}")
        rc, text, elapsed = run_one(exe, cmd[1:], log_path, args.timeout)
        parsed = parse_output(text)
        entry = {
            "flags": flags,
            "exit": rc,
            "elapsed_s": round(elapsed, 2),
            "screenshot": shot if os.path.isfile(shot) else None,
            "metrics_json": metric_json if os.path.isfile(metric_json) else None,
            "log": log_path,
        }
        entry.update(parsed)
        if os.path.isfile(shot):
            shot_paths[name] = shot
            entry["image"] = run_frame_metrics(metrics_bin, shot)
        result["scenarios"][name] = entry
        status = "ok" if rc == 0 else f"exit {rc}"
        fps = parsed.get("frames", {}).get("fps")
        print(f"  {status} | {elapsed:.1f} s | fps {fps}")

    # Pairwise diffs defined by the scenario table (only when both PNGs exist).
    for name, _flags, pair in scenarios:
        if not pair:
            continue
        other, label = pair
        if name in shot_paths and other in shot_paths:
            key = f"{name}_vs_{other}"
            result["diffs"][key] = {
                "label": label,
                "a": other,
                "b": name,
            }
            result["diffs"][key].update(run_frame_metrics(metrics_bin, shot_paths[other], shot_paths[name]))
            print(f"[diff] {key}: {label}")

    json_path = os.path.join(out_dir, "baseline.json")
    with open(json_path, "w", encoding="utf-8") as f:
        json.dump(result, f, ensure_ascii=False, indent=2)

    # Human-readable summary table.
    lines = [f"# GWE wave 20C {args.suite} run", "",
             f"- exe: `{exe}`", f"- root: `{args.root}`",
             f"- {args.width}x{args.height}, {frames} frames", "",
             "| scenario | exit | FPS | CPU ms | DC | ΣGPU ms (Primary) | G-buffer MB | mean RGB | non_clear % | unique |",
             "|---|---|---|---|---|---|---|---|---|---|"]
    for name, _flags, _pair in scenarios:
        e = result["scenarios"].get(name)
        if not e:
            continue
        fr = e.get("frames", {})
        px = e.get("pixels", {})
        mean = px.get("mean", ["", "", ""])
        lines.append("| {} | {} | {} | {} | {} | {} | {} | ({}, {}, {}) | {} | {} |".format(
            name, e.get("exit"), fr.get("fps", "—"), fr.get("avg_frame_cpu_ms", "—"),
            fr.get("avg_draw_calls", "—"),
            e.get("sum_gpu_primary_ms", e.get("sum_gpu_ms", "—")),
            e.get("gbuffer_mb", "0" if e.get("deferred") is False else "—"),
            mean[0], mean[1], mean[2], px.get("non_clear_pct", "—"),
            px.get("unique_colors", "—")))
    if result["diffs"]:
        lines += ["", "| diff | label | mean abs | luma | PSNR dB | >2 % | >4 % | >8 % | >16 % |",
                  "|---|---|---|---|---|---|---|---|---|"]
        for key, d in result["diffs"].items():
            if "error" in d:
                lines.append(f"| {key} | {d.get('label', '')} | error: {d['error']} | | | | | | |")
                continue
            diff = d.get("diff") or {}
            psnr = diff.get("psnr_db")
            lines.append("| {} | {} | {:.4f} | {:.4f} | {} | {:.3f} | {:.3f} | {:.3f} | {:.3f} |".format(
                key, d.get("label", ""), diff.get("mean_abs_diff", 0.0),
                diff.get("mean_abs_diff_luma", 0.0),
                "inf" if psnr is None else f"{psnr:.2f}",
                diff.get("gt2_pct", 0.0), diff.get("gt4_pct", 0.0),
                diff.get("gt8_pct", 0.0), diff.get("gt16_pct", 0.0)))
    md_path = os.path.join(out_dir, "summary.md")
    with open(md_path, "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    print(f"wrote {json_path} and {md_path}")
    failed = [n for n, _f, _p in scenarios if result["scenarios"].get(n, {}).get("exit") != 0]
    if failed:
        print("failed scenarios: " + ", ".join(failed), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
