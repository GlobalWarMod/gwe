"""Install the campaign sample into an existing GWE game root."""
from pathlib import Path
import hashlib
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
previous = {'configs/gameplay/dialogs_gwe_dynamic.xml': ('66d12ae33415574eda9e5530038704f5299d290e9dbe03bd2fd2feddd0000f16', '1811ffadb933665bd10768e95f42cea7ea1b4181e63e6687251cbe0bb5d28c0d'), 'configs/text/eng/st_gwe_dynamic.xml': ('93cc7d318f99a834e02c55254892b777693f8178d93f32de4be6613d13d53e97', '4d19afe83ac5ad8927fa6e314a35d26c4078a674ec6486717d5be269a994274a'), 'configs/text/rus/st_gwe_dynamic.xml': ('f2fae953fb33f882ef69a31c9444d13e49c9c85a0d19af7cfa726c8fd9b9cf18', 'a960cca5b1d16ca86f94b8501efa7a626726b4b4967818311085b50b87b96b48')}
updates = []
for src in source.rglob("*.xml"):
    dst = target / src.relative_to(source)
    if dst.exists() and dst.read_bytes() != src.read_bytes():
        digest = hashlib.sha256(dst.read_bytes().replace(b"\r\n", b"\n")).hexdigest()
        source_digest = hashlib.sha256(src.read_bytes().replace(b"\r\n", b"\n")).hexdigest()
        if digest != source_digest and digest not in previous.get(src.relative_to(source).as_posix(), ()):
            raise SystemExit(f"Refusing to overwrite {dst}")
    updates.append((src, dst))
for src, dst in updates:
    dst.parent.mkdir(parents=True, exist_ok=True)
    if not dst.exists() or dst.read_bytes() != src.read_bytes():
        dst.write_bytes(src.read_bytes())
names = [b"dialogs_gwe_supply", b"dialogs_gwe_dynamic"]
missing = [name for name in names if not re.search(rb"(?i)\b" + name + rb"\b", files)]
if missing:
    end = section.start(1) + len(files)
    config.write_bytes(data[:end] + b", " + b", ".join(missing) + data[end:])
