#!/usr/bin/env python3
"""Build and npm-pack a private Linux x86_64 Node candidate from current SDK sources."""

import argparse
import hashlib
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent
SDK = HERE.parent.parent
BUILD_INPUTS = ("index.ts", "binding.cc", "tsconfig.json", "package.json", "package-lock.json")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(args, cwd, **kwargs):
    print("+", " ".join(map(str, args)), flush=True)
    return subprocess.run(list(map(str, args)), cwd=cwd, check=True, **kwargs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=HERE.parent,
                        help="sdk/typescript source tree (default: %(default)s)")
    parser.add_argument("--native-dir", type=Path, required=True,
                        help="Existing matching libuat_ffi.so and uat-worker directory")
    parser.add_argument("--ffi-include", type=Path, default=SDK / "uat-ffi" / "include",
                        help="Directory containing uat.h (default: %(default)s)")
    parser.add_argument("--licenses", type=Path, default=SDK / "licenses",
                        help="sdk/licenses directory (default: %(default)s)")
    parser.add_argument("--output", type=Path, required=True, help="New, nonexistent output directory")
    parser.add_argument("--node-include", type=Path,
                        help="Node headers directory; defaults to headers beside the node executable")
    args = parser.parse_args()
    for field in ("source", "native_dir", "ffi_include", "licenses", "output", "node_include"):
        value = getattr(args, field)
        if value is not None:
            setattr(args, field, value.resolve())
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise SystemExit("This candidate is Linux x86_64 only")

    node = shutil.which("node")
    if node is None:
        raise SystemExit("node was not found on PATH")
    version = subprocess.check_output([node, "--version"], text=True).strip()
    match = re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)", version)
    if match is None:
        raise SystemExit(f"Unexpected Node version: {version}")
    node_version = tuple(map(int, match.groups()))
    if node_version[0] != 26 or node_version < (26, 15, 1):
        raise SystemExit("Build baseline requires Node >=26.15.1 <27 and matching headers")
    headers = (args.node_include or Path(node).resolve().parent.parent / "include/node").resolve()
    version_header = headers / "node_version.h"
    if not version_header.is_file():
        raise SystemExit(f"Node headers not found: {headers}")
    header_text = version_header.read_text()
    for key, expected in zip(("MAJOR", "MINOR", "PATCH"), node_version):
        if not re.search(rf"^#define NODE_{key}_VERSION\s+{expected}\s*$", header_text, re.M):
            raise SystemExit("Node headers do not match the running Node executable")

    for name in BUILD_INPUTS:
        if not (args.source / name).is_file():
            raise SystemExit(f"Missing SDK source input: {args.source / name}")
    if not (args.ffi_include / "uat.h").is_file():
        raise SystemExit(f"Missing FFI header: {args.ffi_include / 'uat.h'}")
    for name in ("libuat_ffi.so", "uat-worker"):
        if not (args.native_dir / name).is_file():
            raise SystemExit(f"Missing native input: {args.native_dir / name}")
    verifier = args.licenses / "verify_sdk_licenses.py"
    bundle = args.licenses / "generated/node-native"
    for path in (verifier, args.licenses / "manifest.json",
                 args.licenses / "generated/bundles.lock.json", bundle / "SHA256SUMS"):
        if not path.is_file():
            raise SystemExit(f"Missing license input: {path}")

    args.output.mkdir(parents=True, exist_ok=False)
    provenance = args.output / "provenance"
    provenance.mkdir()
    pin_lines = []
    for name in BUILD_INPUTS:
        pin_lines.append(f"{sha256(args.source / name)}  sdk/typescript/{name}\n")
    for label, path in (
        ("sdk/uat-ffi/include/uat.h", args.ffi_include / "uat.h"),
        ("native/libuat_ffi.so", args.native_dir / "libuat_ffi.so"),
        ("native/uat-worker", args.native_dir / "uat-worker"),
        ("sdk/licenses/manifest.json", args.licenses / "manifest.json"),
        ("sdk/licenses/generated/bundles.lock.json", args.licenses / "generated/bundles.lock.json"),
        ("sdk/licenses/verify_sdk_licenses.py", verifier),
    ):
        pin_lines.append(f"{sha256(path)}  {label}\n")
    (provenance / "input-SHA256SUMS").write_text("".join(pin_lines), encoding="utf-8")

    source = args.output / "source"
    source.mkdir()
    for name in BUILD_INPUTS:
        shutil.copyfile(args.source / name, source / name)
    run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund", "--maxsockets=1"], source)
    run([node, "node_modules/typescript/bin/tsc"], source)

    package = args.output / "package"
    dist = package / "dist"
    dist.mkdir(parents=True)
    for name in ("index.js", "index.d.ts"):
        shutil.copyfile(source / "dist" / name, dist / name)
    for name in ("libuat_ffi.so", "uat-worker"):
        shutil.copyfile(args.native_dir / name, dist / name)
        (dist / name).chmod(0o755)
    # Link against the staged sibling only; never embed an absolute library path.
    run([os.environ.get("CXX", "c++"), "-std=c++17", "-Wall", "-Wextra", "-Werror",
         "-shared", "-fPIC", "-pthread", "-DNAPI_VERSION=8",
         f"-I{headers}", f"-I{source / 'node_modules/node-addon-api'}",
         f"-I{args.ffi_include}", "binding.cc", f"-L{dist}",
         "-Wl,--enable-new-dtags,-rpath,$ORIGIN", "-Wl,-z,origin", "-Wl,-z,nodelete",
         "-Wl,-z,now", "-luat_ffi", "-o", dist / "uat.node"], source)
    (dist / "uat.node").chmod(0o755)

    shutil.copyfile(HERE / "package.json", package / "package.json")
    shutil.copyfile(HERE / "PACKAGE-README.md", package / "README.md")
    run(["sha256sum", "--check", "SHA256SUMS"], bundle)
    for name in ("LICENSE-MIT", "LICENSE-APACHE"):
        shutil.copyfile(bundle / name, package / name)
    shutil.copytree(bundle / "third-party-licenses", package / "THIRD_PARTY_LICENSES")
    for path in sorted(package.rglob("*")):
        if path.is_dir():
            path.chmod(0o755)
        elif path != dist / "uat.node" and path.parent != dist:
            path.chmod(0o644)
    package.chmod(0o755)

    run([sys.executable, verifier, package, "--kind", "npm-tree", "--bundle", "node-native"], args.output)
    run([sys.executable, HERE / "audit_package.py", package], args.output)
    artifacts = args.output / "artifacts"
    artifacts.mkdir()
    run(["npm", "pack", "--offline", "--ignore-scripts", "--json",
         "--pack-destination", artifacts], package)
    tarballs = list(artifacts.glob("*.tgz"))
    if len(tarballs) != 1:
        raise SystemExit("Expected exactly one npm tarball")
    run([sys.executable, verifier, tarballs[0], "--kind", "npm-tarball", "--bundle", "node-native"], args.output)
    print("LOCAL-ONLY PACKAGE:", tarballs[0], flush=True)


if __name__ == "__main__":
    main()
