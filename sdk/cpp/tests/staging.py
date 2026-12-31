"""Packaging checks using ELF-header fixtures, not runnable SDK binaries."""

import importlib.util
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest


CPP = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("stage", CPP / "stage.py")
stage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stage)


class StagingTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.build = self.root / "build"
        self.build.mkdir()
        header = b"\x7fELF\x02\x01\x01" + bytes(9) + struct.pack("<HH", 3, 62)
        for name in ("libuat_ffi.so", "uat-worker"):
            (self.build / name).write_bytes(header)
        self.output = self.root / "output"

    def test_invalid_versions_and_epoch_do_not_create_output(self):
        for version in ("../escape", "", "x/y", "bad version"):
            with self.assertRaises(ValueError):
                stage.stage(self.build, self.output, version, 0)
        for epoch in (-1, 0x100000000):
            with self.assertRaises(ValueError):
                stage.stage(self.build, self.output, "test", epoch)
        self.assertFalse(self.output.exists())

    def test_missing_worker_and_wrong_architecture(self):
        (self.build / "uat-worker").unlink()
        with self.assertRaises(FileNotFoundError):
            stage.stage(self.build, self.output, "test", 0)
        (self.build / "uat-worker").write_bytes(b"not ELF")
        with self.assertRaises(ValueError):
            stage.stage(self.build, self.output, "test", 0)
        header = bytearray((self.build / "libuat_ffi.so").read_bytes())
        header[18:20] = struct.pack("<H", 183)  # AArch64
        (self.build / "libuat_ffi.so").write_bytes(header)
        with self.assertRaises(ValueError):
            stage.stage(self.build, self.output, "test", 0)
        self.assertFalse(self.output.exists())

    def test_license_verifier_and_overwrite_protection(self):
        stage.stage(self.build, self.output, "test", 0)
        prefix = self.output / "libuat-sdk-cpp-test-linux-x86_64-gnu"
        self.assertEqual((prefix / "lib/uat-worker").stat().st_mode & 0o777, 0o755)
        with self.assertRaises(ValueError):
            stage.stage(self.build, self.output, "test", 0)
        (prefix / "licenses/LICENSE-MIT").unlink()
        result = subprocess.run([sys.executable, str(CPP.parent / "licenses/verify_sdk_licenses.py"),
                                 str(prefix), "--kind", "c-prefix"], capture_output=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"Missing required notice", result.stderr)

    def test_forbidden_cli_license_in_binary_fails_closed(self):
        with (self.build / "uat-worker").open("ab") as worker:
            worker.write((CPP.parents[1] / "LICENSE").read_bytes())
        with self.assertRaises(subprocess.CalledProcessError):
            stage.stage(self.build, self.output, "test", 0)
        self.assertEqual(list(self.output.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
