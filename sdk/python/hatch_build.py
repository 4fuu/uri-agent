"""Package a matching native library and worker for the build host."""

from __future__ import annotations

import os
from pathlib import Path
import platform

from hatchling.builders.hooks.plugin.interface import BuildHookInterface

TARGETS = {
    ("Linux", "x86_64"): ("linux_x86_64", "libuat_ffi.so", "uat-worker"),
    ("Darwin", "arm64"): ("macosx_14_0_arm64", "libuat_ffi.dylib", "uat-worker"),
    ("Windows", "AMD64"): ("win_amd64", "uat_ffi.dll", "uat-worker.exe"),
}

def target():
    host = platform.system(), platform.machine()
    if host not in TARGETS:
        raise RuntimeError(f"Unsupported SDK build host: {host}")
    return TARGETS[host]


class CustomBuildHook(BuildHookInterface):
    def initialize(self, version: str, build_data: dict) -> None:
        tag, library, worker = target()
        native = Path(os.environ.get("UAT_NATIVE_DIR", Path(self.root) / "uat")).resolve()
        for name in (library, worker):
            source = native / name
            if not source.is_file():
                raise RuntimeError(
                    f"Missing {source}; supply the matching prebuilt native pair "
                    "using UAT_NATIVE_DIR. This backend never runs Cargo."
                )
            with source.open("rb") as stream:
                header = stream.read(64)
                if tag == "win_amd64":
                    stream.seek(int.from_bytes(header[60:64], "little"))
                    valid = header[:2] == b"MZ" and stream.read(6) == b"PE\0\0\x64\x86"
                elif tag.startswith("macosx"):
                    valid = header[:8] == b"\xcf\xfa\xed\xfe\x0c\0\0\x01"
                else:
                    valid = header[:6] == b"\x7fELF\x02\x01" and header[18:20] == b"\x3e\x00"
            if not valid:
                raise RuntimeError(f"Wrong binary for {tag}: {source}")
            if os.name != "nt" and source.stat().st_mode & 0o777 != 0o755:
                raise RuntimeError(f"Native input must have mode 0755: {source}")
            build_data["force_include"][str(source)] = f"uat/{name}"
        build_data["pure_python"] = False
        build_data["tag"] = f"py3-none-{tag}"
