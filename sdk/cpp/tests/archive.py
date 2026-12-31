"""Stage twice, compare archives, relocate, and exercise installed C/C++ consumers.

Uses existing binaries only; never runs Cargo. Requires cc, c++, readelf and sha256sum.
"""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile


CPP = Path(__file__).resolve().parents[1]


def run(*args, **kwargs):
    return subprocess.run(*args, check=True, **kwargs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="uat-cpp-archive-") as temporary:
        root = Path(temporary)
        for destination in ("first", "second"):
            run([sys.executable, str(CPP / "stage.py"), "--build-dir", str(args.build_dir.resolve()),
                 "--output", str(root / destination), "--version", "0.0.0-test", "--epoch", "1234567890"])
        first = next((root / "first").glob("*.tar.gz"))
        second = next((root / "second").glob("*.tar.gz"))
        assert first.read_bytes() == second.read_bytes(), "Archive is not reproducible"
        print("PASS: identical archive bytes from two staging runs", flush=True)
        run(["sha256sum", "-c", first.name + ".sha256"], cwd=first.parent)
        original = root / "unpacked"
        original.mkdir()
        with tarfile.open(first, "r:gz") as archive:
            members = archive.getmembers()
            assert all(m.mtime == 1234567890 and m.uid == m.gid == 0 for m in members)
            assert all(m.isfile() or m.isdir() for m in members)
            archive.extractall(original, filter="data")
        prefix = next(original.iterdir())
        run(["sha256sum", "-c", "SHA256SUMS"], cwd=prefix, stdout=subprocess.DEVNULL)
        (prefix / "bin").mkdir()
        for language, compiler, standard, source in (
            ("c", os.environ.get("CC", "cc"), "c11", CPP.parent / "uat-ffi/tests/consumer.c"),
            ("cpp", os.environ.get("CXX", "c++"), "c++17", CPP / "tests/consumer.cpp"),
        ):
            run([compiler, f"-std={standard}", "-pthread", "-Wall", "-Wextra", "-Werror",
                 "-I", str(prefix / "include"), str(source), f"-L{prefix / 'lib'}",
                 "-Wl,-rpath,$ORIGIN/../lib", "-luat_ffi", "-o", str(prefix / "bin" / language)])
        moved = root / "relocated prefix with spaces"
        prefix.rename(moved)
        shutil.rmtree(root / "first")
        shutil.rmtree(root / "second")
        for language in ("c", "cpp"):
            home, cwd, data = (root / f"{language}-{part}" for part in ("home", "cwd", "data"))
            home.mkdir()
            cwd.mkdir()
            env = {"HOME": str(home)}  # no PATH, provider keys, config or loader overrides
            arguments = [str(moved / "bin" / language), "http://127.0.0.1:1/v1", str(cwd), str(data), "early"]
            if language == "cpp":
                probes = [root / "probe-cwd", root / "probe-data", root / "data2"]
                for probe in probes:
                    probe.mkdir()
                arguments.extend(str(probe) for probe in probes)
            result = run(arguments, env=env, input=b"q", stdout=subprocess.PIPE, timeout=20)
            assert result.stdout == b"closed\n"
            assert (data / "sessions.key").is_file()
            print(f"PASS: relocated {language} executable with $ORIGIN rpath and no LD_LIBRARY_PATH", flush=True)
        env = dict(os.environ, UAT_FFI_LIB_DIR=str(moved / "lib"),
                   UAT_CPP_INCLUDE_DIR=str(moved / "include"), UAT_FFI_INCLUDE_DIR=str(moved / "include"))
        env.pop("LD_LIBRARY_PATH", None)
        env.pop("LD_PRELOAD", None)
        run([sys.executable, str(CPP / "tests/offline.py")], env=env, timeout=180)
        for binary in ("libuat_ffi.so", "uat-worker"):
            print(f"Dynamic dependencies for {binary}:", flush=True)
            run(["readelf", "-d", str(moved / "lib" / binary)], stdout=sys.stdout)
        print("PASS: relocated archive headers/library/worker passed the full C++ offline fixture", flush=True)


if __name__ == "__main__":
    main()
