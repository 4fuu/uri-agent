"""Stage an allowlisted Python candidate and verify its wheel and wrapper sdist.

Run in an environment installed from requirements-build.txt. Never builds Rust,
edits the checkout, downloads inputs, or overwrites an existing output directory.
"""

from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys

from hatch_build import target


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--native-dir", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="New output directory")
    args = parser.parse_args()
    source = Path(__file__).resolve().parent
    licenses = source.parent / "licenses"
    bundle = licenses / "generated" / "worker-and-client"
    native = args.native_dir.resolve()
    _, library, worker = target()
    for name in (library, worker):
        if not (native / name).is_file():
            parser.error(f"Missing native input: {native / name}")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    stage = output / "stage"
    (stage / "uat").mkdir(parents=True)
    for name in ("pyproject.toml", "hatch_build.py", "README.md"):
        shutil.copyfile(source / name, stage / name)
    for name in ("__init__.py", "_ffi.py", "agent.py"):
        shutil.copyfile(source / "uat" / name, stage / "uat" / name)
    for name in ("LICENSE-MIT", "LICENSE-APACHE"):
        shutil.copyfile(bundle / name, stage / name)
    shutil.copytree(bundle / "third-party-licenses", stage / "third-party-licenses")
    for name in (library, worker):
        shutil.copyfile(native / name, stage / "uat" / name)
        (stage / "uat" / name).chmod(0o755)
    # Fixed modes regardless of umask; Hatchling fixes archive timestamps and
    # member ordering. Native bytes are copied unchanged, never stripped.
    for path in sorted(stage.rglob("*")):
        if path.is_dir():
            path.chmod(0o755)
        elif path.parent != stage / "uat" or path.name.endswith(".py"):
            path.chmod(0o644)
    stage.chmod(0o755)
    env = os.environ.copy()
    env.pop("UAT_NATIVE_DIR", None)
    env["SOURCE_DATE_EPOCH"] = "1704067200"  # 2024-01-01 UTC, not wall-clock time.
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    verifier = licenses / "verify_sdk_licenses.py"

    def run(*command: str) -> None:
        subprocess.run(command, cwd=stage, env=env, check=True)

    run(sys.executable, str(verifier), str(stage), "--kind", "python-tree", "--require-pyproject")
    dist = output / "dist"
    run(sys.executable, "-m", "hatchling", "build", "-t", "sdist", "-t", "wheel", "-d", str(dist))
    artifacts = sorted(dist.iterdir())
    for artifact in artifacts:
        kind = "python-wheel" if artifact.suffix == ".whl" else "python-sdist"
        run(
            sys.executable, str(verifier), str(artifact), "--kind", kind,
            "--bundle", "worker-and-client",
        )
    (output / "SHA256SUMS").write_text(
        "".join(
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  dist/{path.name}\n"
            for path in artifacts
        ),
        encoding="utf-8",
    )
    print(f"Verified candidate artifacts: {dist}")


if __name__ == "__main__":
    main()
