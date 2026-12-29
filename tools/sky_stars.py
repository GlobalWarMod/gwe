#!/usr/bin/env python3
"""Print the sky_star_catalogue function for sky_stars.wgsl.

Pass the Yale Bright Star Catalogue J2000 JSON export bsc5-short.json
from https://brettonw.github.io/YaleBrightStarCatalog/bsc5-short.json
as a file or via stdin. Only the selected HR identifiers are used.
"""

import itertools
import json
import math
import re
import sys


HR = (
    4301, 4295, 4554, 4660, 4905, 5054, 5191,  # Big Dipper
    424, 5563, 5735, 6789, 6322, 5903, 6116,   # Little Dipper
    168, 21, 264, 403, 542,                     # Cassiopeia
    2061, 1713, 1790, 1852, 1903, 1948, 2004,  # Orion
    7924, 7417, 7796, 7528, 7949,              # Northern Cross
    7001, 7557,                                 # Vega, Altair
    2491, 2943, 1708, 1457, 1791, 2891, 2990,  # Winter sky
    5340, 3982, 4534, 1017, 936,                # Arcturus, Leo, Perseus
    8781, 8775, 39, 15, 337, 603,               # Great Square and Andromeda
)

# The largest sprite support is 6 * 0.0025 in unit-sphere chord length.
PAD = 0.01501


def angle(value):
    a, b, c = map(float, re.findall(r"\d+(?:\.\d+)?", value))
    degrees = a + b / 60 + c / 3600
    return math.radians(-degrees if value.startswith("-") else degrees)


def centre(row):
    ra, dec = 15 * angle(row["RA"]), angle(row["Dec"])
    return math.cos(ra) * math.cos(dec), math.sin(ra) * math.cos(dec), math.sin(dec)


def cells(point):
    # Mirror the shader's 9^3 grid. A star near an edge belongs to every
    # intersected cell so one lookup suffices even for its widest halo.
    ranges = []
    for v in point:
        lo, hi = (math.floor((v + offset) * 4 + 4.5) for offset in (-PAD, PAD))
        ranges.append(range(lo, hi + 1))
    for x, y, z in itertools.product(*ranges):
        yield x + 9 * y + 81 * z


def colour(row):
    # Compress apparent magnitudes for the display. Slightly tint cooler
    # and hotter stars around a neutral white point.
    flux = 1.25 * 10 ** (-0.15 * float(row["V"]))
    temp = float(row["K"])
    warm = min(1, max(0, (6500 - temp) / 3200))
    cool = min(1, max(0, (temp - 6500) / 7000))
    return tuple(flux * c for c in (1 - 0.24 * cool, 1 - 0.22 * warm - 0.1 * cool, 1 - 0.46 * warm))


def vector(values, digits):
    return "vec3<f32>(" + ", ".join(f"{v:.{digits}f}" for v in values) + ")"


def catalogue(rows):
    stars = {int(row["HR"]): row for row in rows}
    grid = {}
    for hr in HR:
        star = stars[hr]
        xyz = centre(star)
        stamp = f"sky_star_stamp(d, {vector(xyz, 7)}, {vector(colour(star), 4)}, inv_width2)"
        for key in cells(xyz):
            grid.setdefault(key, []).append(f"            rgb += {stamp}; // HR {hr}")
    yield "fn sky_star_catalogue(d: vec3<f32>, inv_width2: f32) -> vec3<f32> {"
    yield "    let cell = vec3<u32>(d * 4.0 + vec3<f32>(4.5));"
    yield "    var rgb = vec3<f32>(0.0);"
    yield "    switch (cell.x + 9u * cell.y + 81u * cell.z) {"
    for key, stamps in sorted(grid.items()):
        yield f"        case {key}u: {{"
        yield from stamps
        yield "        }"
    yield "        default: {}"
    yield "    }"
    yield "    return rgb;"
    yield "}"


if __name__ == "__main__":
    if len(sys.argv) > 1:
        with open(sys.argv[1], encoding="utf-8-sig") as src:
            data = json.load(src)
    else:
        data = json.load(sys.stdin)
    print("\n".join(catalogue(data)))
