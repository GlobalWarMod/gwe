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
            for src, dst, row in changes:
                backup = Path(tmp) / (row[0] + ".original")
                staged = Path(tmp) / (row[0] + ".new")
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
