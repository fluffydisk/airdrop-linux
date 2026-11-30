import json
from pathlib import Path
import shutil
import sys

destination = Path(sys.argv[1])
prefixes = ("license", "licence", "copying", "notice", "copyright", "unlicense")
for crate in json.load(sys.stdin)["packages"]:
    if not crate["source"]:
        continue
    source = Path(crate["manifest_path"]).parent
    output = destination / f"{crate['name']}-{crate['version']}"
    files = [
        file for file in source.iterdir()
        if file.is_file() and file.name.lower().startswith(prefixes)
    ]
    if crate.get("license_file"):
        files.append(source / crate["license_file"])
    if crate["name"] == "epaint_default_fonts":
        files.extend((source / "fonts").glob("*.txt"))
    if not files:
        continue
    output.mkdir(parents=True, exist_ok=True)
    for file in files:
        shutil.copyfile(file, output / file.name)
