#!/usr/bin/env python3
"""Stage native SDK binaries and create a deterministic archive."""

import argparse
import gzip
import hashlib
import os
import platform
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile


CPP = Path(__file__).resolve().parent
SDK = CPP.parent


def check_elf(path, allowed_types):
    with path.open("rb") as source:
        header = source.read(20)
    if (len(header) != 20 or header[:7] != b"\x7fELF\x02\x01\x01"
            or struct.unpack_from("<HH", header, 16)[0] not in allowed_types
            or struct.unpack_from("<H", header, 18)[0] != 62):
        raise ValueError(f"Expected Linux x86_64 ELF binary: {path}")


def verify(path, kind):
    subprocess.run([sys.executable, str(SDK / "licenses/verify_sdk_licenses.py"),
                    str(path), "--kind", kind, "--bundle", "worker-and-client"], check=True)


def stage(build_dir, output, version, epoch):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", version):
        raise ValueError("Version must contain only ASCII letters, numbers, dots, underscores or hyphens")
    if epoch < 0 or epoch > 0xFFFFFFFF:
        raise ValueError("Epoch must fit an unsigned 32-bit timestamp")
    host = platform.system(), platform.machine()
    if host == ("Windows", "AMD64"):
        target = "windows-x86_64-msvc"
        binaries = ["uat_ffi.dll", "uat-worker.exe", "uat_ffi.dll.lib"]
    elif host == ("Darwin", "arm64"):
        target = "macos-arm64"
        binaries = ["libuat_ffi.dylib", "uat-worker"]
    elif host == ("Linux", "x86_64"):
        target = "linux-x86_64-gnu"
        binaries = ["libuat_ffi.so", "uat-worker"]
        check_elf(build_dir / binaries[0], {3})
        check_elf(build_dir / binaries[1], {2, 3})
    else:
        raise ValueError(f"Unsupported SDK build host: {host}")
    name = f"libuat-sdk-cpp-{version}-{target}"
    output.mkdir(parents=True, exist_ok=True)
    destinations = [output / name, output / f"{name}.tar.gz", output / f"{name}.tar.gz.sha256"]
    if any(p.exists() or p.is_symlink() for p in destinations):
        raise ValueError("Output prefix, archive or checksum already exists; use a fresh output directory")
    with tempfile.TemporaryDirectory(prefix=".uat-sdk-stage-", dir=output) as temporary:
        root = Path(temporary)
        prefix = root / name
        files = {
            "include/uat.h": SDK / "uat-ffi/include/uat.h",
            "include/uat/uat.hpp": CPP / "include/uat/uat.hpp",
            **{f"lib/{binary}": build_dir / binary for binary in binaries},
            "INSTALL.md": CPP / "INSTALL.md",
        }
        notices = SDK / "licenses/generated/worker-and-client"
        for license_name in ("LICENSE-MIT", "LICENSE-APACHE"):
            files[f"licenses/{license_name}"] = notices / license_name
        for notice in sorted((notices / "third-party-licenses").iterdir()):
            if not notice.is_file() or notice.is_symlink():
                raise ValueError(f"Expected regular notice file: {notice}")
            files[f"licenses/{notice.name}"] = notice
        for relative, source in sorted(files.items()):
            destination = prefix / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, destination)
            destination.chmod(0o755 if relative.startswith("lib/") else 0o644)
        sums = "".join(f"{hashlib.sha256((prefix / rel).read_bytes()).hexdigest()}  {rel}\n"
                       for rel in sorted(files))
        (prefix / "SHA256SUMS").write_text(sums, encoding="utf-8", newline="\n")
        (prefix / "SHA256SUMS").chmod(0o644)
        for directory in [prefix, *(p for p in prefix.rglob("*") if p.is_dir())]:
            directory.chmod(0o755)
        verify(prefix, "c-prefix")
        archive = root / f"{name}.tar.gz"
        with archive.open("wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=epoch) as gz:
            with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for path in [prefix, *sorted(prefix.rglob("*"))]:
                    info = tar.gettarinfo(str(path), arcname=path.relative_to(root).as_posix())
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    info.mtime = epoch
                    if path.is_file():
                        with path.open("rb") as source:
                            tar.addfile(info, source)
                    else:
                        tar.addfile(info)
        verify(archive, "c-archive")
        checksum = root / f"{name}.tar.gz.sha256"
        checksum.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n", encoding="utf-8")
        for source, destination in zip((prefix, archive, checksum), destinations):
            source.rename(destination)
    print(f"Staged: {destinations[0]}\nArchive: {destinations[1]}\nChecksum: {destinations[2]}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", required=True, type=Path, help="Existing matching library/worker directory; never builds")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--version", required=True, help="Explicit candidate version, not an ABI stability promise")
    parser.add_argument("--epoch", type=int, default=int(os.environ.get("SOURCE_DATE_EPOCH", "0")))
    args = parser.parse_args()
    try:
        stage(args.build_dir.resolve(), args.output.resolve(), args.version, args.epoch)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Staging failed: {error}\n")


if __name__ == "__main__":
    main()
