#!/usr/bin/env python3
"""Install the packed tarball offline in a fresh outside consumer and exercise it."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

if not __debug__:
    raise SystemExit("Install verification requires Python assertions. Disable -O and PYTHONOPTIMIZE.")

HERE = Path(__file__).resolve().parent
SDK = HERE.parent.parent

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--tarball", type=Path, required=True)
parser.add_argument("--output", type=Path, required=True, help="New outside consumer directory")
parser.add_argument("--source", type=Path, default=HERE.parent,
                    help="sdk/typescript source tree for unmodified test fixtures (default: %(default)s)")
parser.add_argument("--licenses", type=Path, default=SDK / "licenses")
parser.add_argument("--build-dir", type=Path,
                    help="Builder output directory containing source/node_modules/typescript")
parser.add_argument("--tsc", type=Path, help="Explicit TypeScript compiler entry point")
args = parser.parse_args()
for field in ("tarball", "output", "source", "licenses", "build_dir", "tsc"):
    value = getattr(args, field)
    if value is not None:
        setattr(args, field, value.resolve())
assert args.tarball.is_file(), args.tarball
node = shutil.which("node")
if node is None:
    raise SystemExit("node was not found on PATH")

args.output.mkdir(parents=True, exist_ok=False)
(args.output / "package.json").write_text(json.dumps({
    "name": "uat-local-packaging-consumer", "private": True, "type": "module"
}) + "\n")
home = args.output / "home"
home.mkdir()
# Deliberately empty HOME/cache, unreachable registry, no provider secrets,
# NODE_PATH, LD_LIBRARY_PATH, LD_PRELOAD or NODE_OPTIONS.
env = {"PATH": os.environ["PATH"], "HOME": str(home),
       "npm_config_cache": str(args.output / "empty-npm-cache"),
       "npm_config_registry": "http://127.0.0.1:9", "LC_ALL": "C"}
if os.name == 'nt':
    env.update({key: os.environ[key] for key in ('SystemRoot', 'TEMP', 'TMP', 'ComSpec', 'PATHEXT')})
    env['USERPROFILE'] = str(home)


def run(command):
    if command[0] == 'npm':
        command[0] = shutil.which('npm')
    print("+", " ".join(map(str, command)), flush=True)
    subprocess.run(list(map(str, command)), cwd=args.output, env=env, check=True)


run(["npm", "install", "--offline", "--ignore-scripts", "--no-audit", "--no-fund",
     "--maxsockets=1", args.tarball])
installed = args.output / "node_modules/@4fu/uat-sdk"
assert installed.is_dir() and not installed.is_symlink()
assert (args.output / "package-lock.json").is_file()
run(["npm", "ls", "--all", "--offline"])
verifier = args.licenses / "verify_sdk_licenses.py"
run([sys.executable, verifier, installed, "--kind", "npm-tree", "--bundle", "node-native"])
run([sys.executable, HERE / "audit_package.py", installed])

tests = args.output / "test"
tests.mkdir()
# Copy only the current candidate's unmodified functional fixtures, not its
# package.json: bare package imports must resolve via the real node_modules install.
for name in ("offline.mjs", "session.mjs", "database.js", "lifecycle.js"):
    source = args.source / "test" / name
    assert source.is_file(), source
    shutil.copyfile(source, tests / name)
shutil.copyfile(HERE / "loader-smoke.mjs", args.output / "loader-smoke.mjs")
shutil.copyfile(HERE / "agent-smoke.mjs", args.output / "agent-smoke.mjs")
run([node, "loader-smoke.mjs"])
run([node, "agent-smoke.mjs"])
run([node, "--expose-gc", "--test", "--test-concurrency=1", "--test-timeout=30000",
     "test/offline.mjs", "test/session.mjs"])

if args.tsc is not None:
    tsc = args.tsc
elif args.build_dir is not None:
    tsc = args.build_dir / "source/node_modules/typescript/bin/tsc"
elif (args.source / "node_modules/typescript/bin/tsc").is_file():
    tsc = args.source / "node_modules/typescript/bin/tsc"
else:
    found = shutil.which("tsc")
    tsc = Path(found) if found else None
if tsc is None or not tsc.is_file():
    raise SystemExit("TypeScript compiler not found; pass --build-dir <build output> or --tsc <path>")
shutil.copyfile(HERE / "consumer.mts", args.output / "consumer.mts")
run([node, tsc, "--noEmit", "--strict", "--target", "ES2024", "--module", "NodeNext", "consumer.mts"])
print("PASS: clean outside installation, empty npm cache, isolated environment, actual installed session/read fixtures and types")
