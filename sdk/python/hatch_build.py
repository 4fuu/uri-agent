"""Package an explicitly supplied, matching Linux x86_64 native pair."""

from __future__ import annotations

import os
from pathlib import Path
import platform

from hatchling.builders.hooks.plugin.interface import BuildHookInterface


class CustomBuildHook(BuildHookInterface):
    def initialize(self, version: str, build_data: dict) -> None:
        if platform.system() != "Linux" or platform.machine() != "x86_64":
            raise RuntimeError("This candidate can only be packaged on Linux x86_64")
        native = Path(os.environ.get("UAT_NATIVE_DIR", Path(self.root) / "uat")).resolve()
        for name in ("libuat_ffi.so", "uat-worker"):
            source = native / name
            if not source.is_file():
                raise RuntimeError(
                    f"Missing {source}; supply the matching prebuilt native pair "
                    "using UAT_NATIVE_DIR. This backend never runs Cargo."
                )
            with source.open("rb") as stream:
                header = stream.read(20)
            # ELF64, little endian, EM_X86_64 (not a compatibility/glibc audit).
            if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != b"\x3e\x00":
                raise RuntimeError(f"Not a Linux x86_64 ELF input: {source}")
            if source.stat().st_mode & 0o777 != 0o755:
                raise RuntimeError(f"Native input must have mode 0755: {source}")
            build_data["force_include"][str(source)] = f"uat/{name}"
        # ctypes does not use the CPython extension ABI. These ELFs are still
        # platform-specific and have NOT been audited/repaired for manylinux.
        build_data["pure_python"] = False
        build_data["tag"] = "py3-none-linux_x86_64"
