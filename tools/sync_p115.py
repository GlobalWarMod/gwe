"""Apply the reviewed plan 115 Lua subset to an installed GWE resource tree."""
import argparse
import csv
import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

MODULES = frozenset("""
task_objects gw_lastline_conquest gm_faction_leaders_events_after_dead sim_combat_manager
sim_factions sim_squad sim_garrison_pack sim_squad_scripted smart_terrain
ph_door xr_danger xr_conditions
""".split())


# Reviewed against GlobalWar/gamedata 75411e3c after the initial inventory.
UPDATED = {
    "gw_achievements_main": "3a83fe88a8445f7437fe3deb191419fdba04f0d8e973c589361f562ad02b1c02",
    "savegame_conditions": "406053c740f4e3d2c0fd298b87131a404440598f258555106c654058d95a2f57",
    "sound_theme": "7d5261ee29cd413133df110e3820e72b2968d846549195f601e2ecba336f42b2",
    "ssfx_001_mcm": "b2cd116bcf2fb3e13c61b47d5e0d4fe1fbe9a97bf0cb20951bcdf7d89f5255ab",
    "ssfx_interactive_grass": "ec34cee87de07dffede10c616af1782632a7c9bd228e40cdbda100ca894588eb",
    "ssfx_shadow_cascades": "d5212dbb31ac510092e4ab6c1ae935e8d0b57eb25c8dd77a1ff8caaf07932494",
    "ssfx_weapons_dof": "129778cf14c7d8e384983f93b40fd3676ef32378349be8cff1174bcda3551514",
    "ui_mm_faction_editor": "7b6363680a4af715f51abcd6fa89465e2ee19d99d7c06a01a326171ace44a03c",
    "gw_faction_editor/state_config": "8cb0e3e5442321aa61117e4e4570258d69fa15d0fc5d904ba1c25c7b1f1a424d",
}
MODULES = MODULES.union(UPDATED)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gw", type=Path, help="GlobalWar root with utils and gamedata")
    parser.add_argument("gwe", type=Path, help="installed GWE root")
    parser.add_argument("--apply", action="store_true", help="otherwise only verify")
    args = parser.parse_args()
    inventory = Path(__file__).resolve().parents[1] / "plans/115-script-inventory.csv"
    with inventory.open(encoding="utf-8-sig", newline="") as stream:
        rows = {r[0]: r for r in csv.reader(stream, delimiter=";") if r[0] in MODULES}
    changes = []
    for name in sorted(MODULES):
        row = rows[name]
        row[6] = UPDATED.get(name, row[6])
        src = args.gw / "gamedata/scripts" / (name + ".script")
        dst = args.gwe / "gamedata/scripts" / name / "main.lua"
        if digest(src) != row[6]:
            raise SystemExit(f"Unreviewed source: {src}")
        current = digest(dst)
        if current == row[6]:
            continue
        if current != row[7]:
            raise SystemExit(f"Local changes: {dst}")
        changes.append((src, dst, row))
    print(f"{len(changes)} pending of {len(MODULES)}")
    if not args.apply or not changes:
        return
    validator = args.gw / "utils/validate_lua.py"
    with tempfile.TemporaryDirectory(dir=args.gwe) as tmp:
        backups = []
        try:
            for index, (src, dst, row) in enumerate(changes):
                backup = Path(tmp) / (str(index) + ".original")
                staged = Path(tmp) / (str(index) + ".new")
                shutil.copy2(src, staged)
                shutil.copy2(dst, backup)
                if digest(staged) != row[6] or digest(backup) != row[7] or digest(dst) != row[7]:
                    raise SystemExit(f"Changed during migration: {dst}")
                staged.replace(dst)
                backups.append((dst, backup))
            subprocess.run([sys.executable, validator, *(d for d, _ in backups)], check=True)
        except BaseException:
            for dst, backup in reversed(backups):
                backup.replace(dst)
            raise


if __name__ == "__main__":
    main()
