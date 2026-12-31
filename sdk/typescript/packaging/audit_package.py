#!/usr/bin/env python3
"""Check packaged ELF loader paths and private metadata; never pins binary hashes."""

import json
from pathlib import Path
import re
import subprocess
import sys

if not __debug__:
    raise SystemExit("Package audit requires Python assertions. Disable -O and PYTHONOPTIMIZE.")

root = Path(sys.argv[1]).resolve()
pkg = json.loads((root / "package.json").read_text())
assert pkg["private"] is True
assert pkg["os"] == ["linux"] and pkg["cpu"] == ["x64"] and pkg["libc"] == ["glibc"]
assert pkg["license"] == "MIT OR Apache-2.0"
assert re.fullmatch(r"\d{4}\.\d{3,4}\.\d+", pkg["version"])
assert pkg["name"] == "@uat/node"
assert pkg["uat"]["glibcMinimum"] == "2.39"
assert not pkg.get("dependencies") and not pkg.get("scripts") and not pkg.get("bin")
assert {p.name for p in (root / "dist").iterdir()} == {
    "index.js", "index.d.ts", "uat.node", "libuat_ffi.so", "uat-worker"}

needed_allowed = {"libuat_ffi.so", "libstdc++.so.6", "libgcc_s.so.1", "libm.so.6",
                  "libc.so.6", "ld-linux-x86-64.so.2"}
max_glibc = (0, 0)
for name in ("uat.node", "libuat_ffi.so", "uat-worker"):
    path = root / "dist" / name
    header = subprocess.check_output(["readelf", "-h", path], text=True)
    assert "ELF64" in header and "Advanced Micro Devices X86-64" in header
    dynamic = subprocess.check_output(["readelf", "-d", path], text=True)
    needed = re.findall(r"\(NEEDED\).*?\[(.*?)\]", dynamic)
    assert set(needed) <= needed_allowed, (name, needed)
    assert all("/" not in value for value in needed), (name, needed)
    paths = re.findall(r"\((?:RPATH|RUNPATH)\).*?\[(.*?)\]", dynamic)
    if name == "uat.node":
        assert "libuat_ffi.so" in needed
        assert paths == ["$ORIGIN"] and "(RUNPATH)" in dynamic
        assert "NODELETE" in dynamic and "ORIGIN" in dynamic
    else:
        assert not paths, (name, paths)
    versions = subprocess.check_output(["readelf", "--version-info", path], text=True)
    glibc = set(re.findall(r"GLIBC_([0-9]+(?:\.[0-9]+)+)", versions))
    assert glibc
    maximum = max(glibc, key=lambda s: tuple(map(int, s.split("."))))
    observed = tuple(map(int, maximum.split(".")))
    assert observed <= (2, 39), (name, observed)
    max_glibc = max(max_glibc, observed)
    print(f"{name}: needed={needed}; loader-paths={paths}; max GLIBC_{maximum}")
    if name == "uat.node":
        for prefix, limit in (("GLIBCXX", (3, 4, 30)), ("CXXABI", (1, 3, 9))):
            symbols = re.findall(rf"{prefix}_([0-9]+(?:\.[0-9]+)+)", versions)
            assert symbols, (prefix, name)
            required = max(symbols, key=lambda s: tuple(map(int, s.split("."))))
            assert tuple(map(int, required.split("."))) <= limit, (prefix, required)
            print(f"{name}: max {prefix}_{required} observed (system libstdc++ required)")
    assert path.stat().st_mode & 0o111
for name in ("index.js", "index.d.ts"):
    text = (root / "dist" / name).read_text()
    assert not re.search(r"/(?:home|tmp|workspace|opt)/", text), name
for item in root.rglob("*"):
    assert not item.is_symlink(), item
print("PASS: relocatable loader paths, adjacent native files and Linux package metadata")
print("NOTE: supplied Rust binaries are reused unchanged and may retain diagnostic source-path strings")
