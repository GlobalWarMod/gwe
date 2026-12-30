"""Install the campaign sample into an existing GWE game root."""
from pathlib import Path
import re
import sys

source = Path(__file__).parent / "gamedata"
target = Path(sys.argv[1]) / "gamedata"
config = target / "configs/system.ltx"
data = config.read_bytes()
section = re.search(rb"(?im)^\s*\[dialogs\][^\n]*\n(?:[^\[\n]*\n)*?([ \t]*files[ \t]*=[^;\r\n]+)", data)
if not section:
    raise SystemExit("Missing [dialogs] files in system.ltx")
files = section.group(1).rstrip()
for src in source.rglob("*.xml"):
    dst = target / src.relative_to(source)
    if dst.exists() and dst.read_bytes() != src.read_bytes():
        raise SystemExit(f"Refusing to overwrite {dst}")
    dst.parent.mkdir(parents=True, exist_ok=True)
    if not dst.exists():
        dst.write_bytes(src.read_bytes())
names = [b"dialogs_gwe_supply", b"dialogs_gwe_dynamic"]
missing = [name for name in names if not re.search(rb"(?i)\b" + name + rb"\b", files)]
if missing:
    end = section.start(1) + len(files)
    config.write_bytes(data[:end] + b", " + b", ".join(missing) + data[end:])
