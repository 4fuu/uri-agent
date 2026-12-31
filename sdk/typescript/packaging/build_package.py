#!/usr/bin/env python3
"""Build and test the Node SDK for the current host."""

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
    if args[0] == "npm":
        args[0] = shutil.which("npm")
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
    host = platform.system(), platform.machine()
    library, worker = {
        ("Linux", "x86_64"): ("libuat_ffi.so", "uat-worker"),
        ("Darwin", "arm64"): ("libuat_ffi.dylib", "uat-worker"),
        ("Windows", "AMD64"): ("uat_ffi.dll", "uat-worker.exe"),
    }[host]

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
    for name in (library, worker):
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
        (f"native/{library}", args.native_dir / library),
        (f"native/{worker}", args.native_dir / worker),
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
    for name in (library, worker):
        shutil.copyfile(args.native_dir / name, dist / name)
        (dist / name).chmod(0o755)
    includes = [headers, source / 'node_modules/node-addon-api', args.ffi_include]
    if os.name == 'nt':
        run(['cl', '/nologo', '/std:c++17', '/EHsc', '/MD', '/O2', '/LD', '/DNAPI_VERSION=8',
             '/DNOMINMAX', *(f'/I{p}' for p in includes), 'binding.cc', '/link',
             headers.parent.parent / 'node.lib', args.native_dir / 'uat_ffi.dll.lib',
             f'/OUT:{dist / "uat.node"}'], source)
    else:
        flags = (['-bundle', '-undefined', 'dynamic_lookup', '-Wl,-rpath,@loader_path']
                 if sys.platform == 'darwin' else
                 ['-shared', '-Wl,--enable-new-dtags,-rpath,$ORIGIN', '-Wl,-z,origin',
                  '-Wl,-z,nodelete', '-Wl,-z,now'])
        run([os.environ.get('CXX', 'c++'), '-std=c++17', '-Wall', '-Wextra', '-Werror',
             '-fPIC', '-pthread', '-DNAPI_VERSION=8', *(f'-I{p}' for p in includes),
             'binding.cc', f'-L{dist}', *flags, '-luat_ffi', '-o', dist / 'uat.node'], source)
    (dist / "uat.node").chmod(0o755)

    shutil.copyfile(HERE / "package.json", package / "package.json")
    shutil.copyfile(HERE / "PACKAGE-README.md", package / "README.md")
    for line in (bundle / 'SHA256SUMS').read_text().splitlines():
        digest, name = line.split('  ', 1)
        if sha256(bundle / name) != digest:
            raise SystemExit(f'Notice mismatch: {name}')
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
