#!/usr/bin/env python3
"""Offline tests for SDK license bundles, generator determinism, and negative MITNC/omission cases."""

from __future__ import annotations

import copy
import io
import json
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent
REPO_ROOT = ROOT.parent.parent
sys.path.insert(0, str(ROOT))

import generate_notices as gn  # noqa: E402
import verify_sdk_licenses as vs  # noqa: E402

RUN_GENERATOR = "--generator" in sys.argv
if RUN_GENERATOR:
    sys.argv.remove("--generator")

GEN_DIR = ROOT / "generated"
LOCK = json.loads((GEN_DIR / "bundles.lock.json").read_text(encoding="utf-8"))
MANIFEST = json.loads((ROOT / "manifest.json").read_text(encoding="utf-8"))
MITNC_BYTES = (REPO_ROOT / "LICENSE").read_bytes()
EXPECTED_MITNC_SHA = MANIFEST["forbidden_mitnc"]["root_license_sha256"]

DIST = "uat_experimental_draft-0.0.0.dist-info"


def sha(b: bytes) -> str:
    return gn.sha256_hex(b)


def load_bundle(bundle: str) -> dict[str, bytes]:
    d = GEN_DIR / bundle
    out = {}
    for p in sorted(d.rglob("*")):
        if p.is_file():
            out[p.relative_to(d).as_posix()] = p.read_bytes()
    return out


BUNDLES = {b: load_bundle(b) for b in ("client-only", "worker-and-client", "node-native")}


def put(entries: dict[str, tuple[bytes, int]], path: str, data: bytes, mode: int = 0o644) -> None:
    entries[path] = (data, mode)


def valid_pyproject_bytes() -> bytes:
    return (
        b'[project]\nname = "uat-experimental-draft"\nversion = "0.0.0"\n'
        b'license = "MIT OR Apache-2.0"\n'
        b'license-files = ["LICENSE-MIT", "LICENSE-APACHE", "third-party-licenses/*"]\n'
    )


def make_python_tree_entries(bundle: str = "worker-and-client", with_pyproject: bool = True, with_worker: bool = True) -> dict[str, tuple[bytes, int]]:
    bf = BUNDLES[bundle]
    e: dict[str, tuple[bytes, int]] = {}
    put(e, "LICENSE-MIT", bf["LICENSE-MIT"])
    put(e, "LICENSE-APACHE", bf["LICENSE-APACHE"])
    for k, v in bf.items():
        if k.startswith("third-party-licenses/"):
            put(e, k, v)
    put(e, "uat/libuat_ffi.so", b"\x7fELF-fake-client-so\n", 0o755)
    if with_worker:
        put(e, "uat/uat-worker", b"\x7fELF-fake-worker\n", 0o755)
    if with_pyproject:
        put(e, "pyproject.toml", valid_pyproject_bytes())
    return e


def make_wheel_entries(bundle: str = "worker-and-client", with_worker: bool = True) -> dict[str, tuple[bytes, int]]:
    bf = BUNDLES[bundle]
    e: dict[str, tuple[bytes, int]] = {}
    put(e, "uat/__init__.py", b"")
    put(e, "uat/libuat_ffi.so", b"\x7fELF-fake-client-so\n", 0o755)
    if with_worker:
        put(e, "uat/uat-worker", b"\x7fELF-fake-worker\n", 0o755)
    lf_lines = ["License-File: LICENSE-MIT", "License-File: LICENSE-APACHE"]
    put(e, f"{DIST}/licenses/LICENSE-MIT", bf["LICENSE-MIT"])
    put(e, f"{DIST}/licenses/LICENSE-APACHE", bf["LICENSE-APACHE"])
    for k, v in sorted(bf.items()):
        if k.startswith("third-party-licenses/"):
            rel = k
            put(e, f"{DIST}/licenses/{rel}", v)
            lf_lines.append(f"License-File: {rel}")
    meta = (
        "Metadata-Version: 2.5\nName: uat-experimental-draft\nVersion: 0.0.0\n"
        "License-Expression: MIT OR Apache-2.0\n" + "\n".join(lf_lines) + "\nRequires-Python: >=3.11\n\n"
    ).encode()
    put(e, f"{DIST}/METADATA", meta)
    put(e, f"{DIST}/WHEEL", b"Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: false\nTag: py3-none-manylinux_2_39_x86_64\n")
    return e


def make_sdist_entries(bundle: str = "worker-and-client") -> dict[str, tuple[bytes, int]]:
    tree = make_python_tree_entries(bundle, with_pyproject=True, with_worker=True)
    e = {k: v for k, v in tree.items()}
    lf = [f"License-File: {k}" for k in sorted(e) if k in ("LICENSE-MIT", "LICENSE-APACHE") or k.startswith("third-party-licenses/")]
    pkg_info = (
        "Metadata-Version: 2.5\nName: uat-experimental-draft\nVersion: 0.0.0\n"
        "License-Expression: MIT OR Apache-2.0\n" + "\n".join(lf) + "\n\n"
    ).encode()
    put(e, "PKG-INFO", pkg_info)
    top = "uat_experimental_draft-0.0.0/"
    return {top + k: v for k, v in e.items()}


def make_npm_tree_entries(bundle: str = "node-native", files_field=None, notices_dir: str = "THIRD_PARTY_LICENSES") -> dict[str, tuple[bytes, int]]:
    bf = BUNDLES[bundle]
    e: dict[str, tuple[bytes, int]] = {}
    if files_field is None:
        files_field = ["dist", "LICENSE-MIT", "LICENSE-APACHE", notices_dir]
    pj = {
        "name": "@uat/experimental-node-draft",
        "version": "0.0.0",
        "license": "MIT OR Apache-2.0",
        "files": files_field,
    }
    put(e, "package.json", (json.dumps(pj) + "\n").encode())
    put(e, "dist/index.js", b"export {};\n")
    put(e, "dist/uat.node", b"\x7fELF-fake-node-addon\n", 0o755)
    put(e, "dist/libuat_ffi.so", b"\x7fELF-fake-client-so\n", 0o755)
    put(e, "dist/uat-worker", b"\x7fELF-fake-worker\n", 0o755)
    put(e, "LICENSE-MIT", bf["LICENSE-MIT"])
    put(e, "LICENSE-APACHE", bf["LICENSE-APACHE"])
    for k, v in bf.items():
        if k.startswith("third-party-licenses/"):
            fn = k.split("/", 1)[1]
            put(e, f"{notices_dir}/{fn}", v)
    return e


def make_c_tree_entries(bundle: str = "worker-and-client") -> dict[str, tuple[bytes, int]]:
    bf = BUNDLES[bundle]
    e: dict[str, tuple[bytes, int]] = {}
    put(e, "include/uat.h", b"/* header */\n")
    put(e, "include/uat/uat.hpp", b"// cpp header\n")
    put(e, "lib/libuat_ffi.so", b"\x7fELF-fake-client-so\n", 0o755)
    put(e, "lib/uat-worker", b"\x7fELF-fake-worker\n", 0o755)
    put(e, "licenses/LICENSE-MIT", bf["LICENSE-MIT"])
    put(e, "licenses/LICENSE-APACHE", bf["LICENSE-APACHE"])
    for k, v in bf.items():
        if k.startswith("third-party-licenses/"):
            fn = k.split("/", 1)[1]
            put(e, f"licenses/{fn}", v)
    return e


def write_zip(path: Path, entries: dict[str, tuple[bytes, int]]) -> None:
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for rel, (data, mode) in sorted(entries.items()):
            info = zipfile.ZipInfo(rel, date_time=(2024, 1, 1, 0, 0, 0))
            info.external_attr = ((0o100000 | (mode & 0o7777)) << 16)
            info.compress_type = zipfile.ZIP_DEFLATED
            zf.writestr(info, data)


def write_tar(path: Path, entries: dict[str, tuple[bytes, int]]) -> None:
    with tarfile.open(path, "w:gz") as tf:
        for rel, (data, mode) in sorted(entries.items()):
            ti = tarfile.TarInfo(rel)
            ti.size = len(data)
            ti.mode = mode & 0o7777
            ti.mtime = 0
            ti.uid = 0
            ti.gid = 0
            ti.uname = ""
            ti.gname = ""
            tf.addfile(ti, io.BytesIO(data))


def write_tree(root: Path, entries: dict[str, tuple[bytes, int]]) -> None:
    for rel, (data, mode) in entries.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)
        p.chmod(mode & 0o7777)


class OfflineBundleTests(unittest.TestCase):
    def assertOk(self, entries, kind, bundle="auto", **kw):
        res = vs.verify_entries(
            entries, kind, bundle, MANIFEST, LOCK, None, False, kw.get("require_pyproject", False), True,
            kw.get("allow_client_only_inspection", False),
        )
        if not res["ok"]:
            self.fail(f"Expected PASS ({kind}, {bundle}) but failed: {res['errors'][:8]}")
        return res

    def assertFail(self, entries, kind, bundle="auto", expect_substr=None, merged=False):
        res = vs.verify_entries(
            entries, kind, bundle, MANIFEST, LOCK, None, merged, False, not merged
        )
        if res["ok"]:
            self.fail(f"Expected FAIL ({kind}, bundle={bundle}) but check PASSED unexpectedly")
        if expect_substr is not None:
            joined = "\n".join(res["errors"])
            if expect_substr.lower() not in joined.lower():
                self.fail(f"Expected error containing {expect_substr!r}, got:\n{joined[:1500]}")
        return res

    def test_01_checked_in_outputs_match_lock_and_sha256sums(self):
        manifest_bytes = (ROOT / "manifest.json").read_bytes()
        self.assertEqual(sha(manifest_bytes), LOCK["manifest_sha256"])
        self.assertEqual(sha(MITNC_BYTES), EXPECTED_MITNC_SHA)
        for bname in ("client-only", "worker-and-client", "node-native"):
            bdir = GEN_DIR / bname
            expected_files = set(LOCK["bundles"][bname]["files"].keys())
            actual_files = {p.relative_to(bdir).as_posix() for p in bdir.rglob("*") if p.is_file()}
            self.assertEqual(actual_files, expected_files, f"file set mismatch in {bname}")
            for rel, meta in LOCK["bundles"][bname]["files"].items():
                data = (bdir / rel).read_bytes()
                self.assertEqual(len(data), meta["size"])
                self.assertEqual(sha(data), meta["sha256"])
            # Verify GNU sha256sum -c works on SHA256SUMS
            if shutil.which("sha256sum"):
                cp = subprocess.run(["sha256sum", "-c", "SHA256SUMS"], cwd=bdir, capture_output=True, text=True)
                self.assertEqual(cp.returncode, 0, cp.stdout + cp.stderr)

    def test_02_verifier_rejects_stale_lock_manifest_binding(self):
        with tempfile.TemporaryDirectory() as td:
            bad_lock = Path(td) / "bundles.lock.json"
            bad = copy.deepcopy(LOCK)
            bad["manifest_sha256"] = "0" * 64
            bad_lock.write_text(json.dumps(bad))
            src_dir = Path(td) / "pkg"
            write_tree(src_dir, make_npm_tree_entries())
            cp = subprocess.run(
                [sys.executable, str(ROOT / "verify_sdk_licenses.py"), str(src_dir), "--kind", "npm-tree", "--lock", str(bad_lock)],
                capture_output=True, text=True,
            )
            self.assertEqual(cp.returncode, 2, cp.stdout + cp.stderr)
            self.assertIn("manifest_sha256", cp.stderr)

            # Lock with valid manifest binding but tampered expected file hash -> verification fails
            bad2 = copy.deepcopy(LOCK)
            some_rel = next(k for k in bad2["bundles"]["node-native"]["files"] if k.startswith("third-party-licenses/") and k.endswith(".txt") and "INDEX" not in k)
            bad2["bundles"]["node-native"]["files"][some_rel]["sha256"] = "1" * 64
            bad_lock.write_text(json.dumps(bad2))
            cp2 = subprocess.run(
                [sys.executable, str(ROOT / "verify_sdk_licenses.py"), str(src_dir), "--kind", "npm-tree", "--lock", str(bad_lock)],
                capture_output=True, text=True,
            )
            self.assertEqual(cp2.returncode, 1, cp2.stdout + cp2.stderr)

    def test_03_all_positive_layouts_pass(self):
        with tempfile.TemporaryDirectory() as td:
            t = Path(td)
            # Python staging dir
            pdir = t / "pytree"
            write_tree(pdir, make_python_tree_entries())
            self.assertOk(vs.load_dir(pdir), "python-tree", "worker-and-client")
            self.assertOk(vs.load_dir(pdir), "python-tree", "auto", require_pyproject=True)
            cp = subprocess.run([sys.executable, str(ROOT / "verify_sdk_licenses.py"), str(pdir), "--kind", "python-tree", "--require-pyproject"], capture_output=True, text=True)
            self.assertEqual(cp.returncode, 0, cp.stdout + cp.stderr)

            # Client-only license-subset inspection passes ONLY with explicit inspection flag
            cdir = t / "client-only-tree"
            write_tree(cdir, make_python_tree_entries("client-only", with_worker=False))
            self.assertOk(vs.load_dir(cdir), "python-tree", "client-only", allow_client_only_inspection=True)
            # Without inspection flag it fails closed
            self.assertFail(vs.load_dir(cdir), "python-tree", "client-only", expect_substr="inspection-only")

            # Wheel archive and auto-infer
            whl = t / "u.whl"
            write_zip(whl, make_wheel_entries())
            self.assertTrue(vs.verify_path(whl)["ok"])

            # sdist archive
            sdist = t / "s.tar.gz"
            write_tar(sdist, make_sdist_entries())
            self.assertTrue(vs.verify_path(sdist, kind="python-sdist")["ok"])

            # npm tree and npm tgz
            ndir = t / "npmtree"
            write_tree(ndir, make_npm_tree_entries())
            self.assertOk(vs.load_dir(ndir), "npm-tree")
            tgz = t / "n.tgz"
            write_tar(tgz, {"package/" + k: v for k, v in make_npm_tree_entries().items()})
            self.assertTrue(vs.verify_path(tgz)["ok"])

            # C prefix and wrapped tar.gz
            cdir2 = t / "cprefix"
            write_tree(cdir2, make_c_tree_entries())
            self.assertOk(vs.load_dir(cdir2), "c-prefix")
            ctar = t / "c.tar.gz"
            write_tar(ctar, {"uat-sdk-0.0.0/" + k: v for k, v in make_c_tree_entries().items()})
            self.assertTrue(vs.verify_path(ctar, kind="c-archive")["ok"])

            win = make_c_tree_entries()
            win["bin/uat_ffi.dll"] = win.pop("lib/libuat_ffi.so")
            win["bin/uat-worker.exe"] = (win.pop("lib/uat-worker")[0], 0o644)
            archive = t / "windows.zip"
            write_zip(archive, win)
            self.assertTrue(vs.verify_path(archive)["ok"])

    def test_04_omitting_each_unique_notice_content_fails(self):
        # Strong sweep: for EVERY distinct required license/notice content hash, remove every file carrying
        # that hash AND remove their License-File lines so metadata remains self-consistent. Must fail.
        base = make_wheel_entries("worker-and-client")
        lic_prefix = f"{DIST}/licenses/"
        by_sha: dict[str, list[str]] = {}
        for k, (data, _) in base.items():
            if k.startswith(lic_prefix):
                by_sha.setdefault(sha(data), []).append(k)
        self.assertGreater(len(by_sha), 130)
        for s, paths in sorted(by_sha.items()):
            with self.subTest(omitted_sha=s[:12], count=len(paths)):
                e = dict(base)
                removed_lfs = {p[len(lic_prefix):] for p in paths}
                for p in paths:
                    del e[p]
                meta_lines = [
                    l for l in e[f"{DIST}/METADATA"][0].decode().splitlines()
                    if l not in {f"License-File: {r}" for r in removed_lfs}
                ]
                put(e, f"{DIST}/METADATA", ("\n".join(meta_lines) + "\n\n").encode())
                res = vs.verify_entries(e, "python-wheel", "auto", MANIFEST, LOCK, None, False, False, True)
                self.assertFalse(res["ok"], f"Omission of content sha {s} ({paths}) was not detected!")

        # Strict python-tree filename check also catches removing just one of two duplicate-content files
        e = make_python_tree_entries("worker-and-client")
        dup_name = next(k for k in e if "option-ext-0.2.0__LICENSE.txt" in k)
        del e[dup_name]
        res = vs.verify_entries(e, "python-tree", "auto", MANIFEST, LOCK, None, False, False, True)
        self.assertFalse(res["ok"])

    def test_04b_no_npm_default_ignored_orig_filenames(self):
        for bname in ("worker-and-client", "node-native"):
            for fn in LOCK["bundles"][bname]["third_party_filenames"]:
                self.assertFalse(fn.endswith(".orig"), f"npm-packlist would drop .orig file: {fn}")
                self.assertFalse(fn.endswith((".patch", ".swp")), f"Risky non-txt source suffix for npm: {fn}")

    def test_05_node_addon_api_omission_fails_auto_and_wrong_profile(self):
        e = make_npm_tree_entries("node-native")
        na_path = next(k for k in e if k.startswith("THIRD_PARTY_LICENSES/node-addon-api-MIT-"))
        del e[na_path]
        # auto bundle selects node-native because uat.node present -> fails
        self.assertFail(e, "npm-tree", "auto", expect_substr="node-addon-api")
        # Explicit wrong worker-and-client bundle on node package -> fails profile guard
        e2 = make_npm_tree_entries("node-native")
        self.assertFail(e2, "npm-tree", "worker-and-client", expect_substr="node-native")

    def test_06_mitnc_negative_cases(self):
        # 1. bare LICENSE in wheel .dist-info/licenses
        e = make_wheel_entries()
        put(e, f"{DIST}/licenses/LICENSE", MITNC_BYTES)
        self.assertFail(e, "python-wheel", expect_substr="MITNC")

        # 2. renamed MITNC root LICENSE file with valid License-File metadata bijection -> content scan catches
        e = make_wheel_entries()
        put(e, f"{DIST}/licenses/THIRD_PARTY-LICENSE-MIT.txt", MITNC_BYTES)
        old_meta = e[f"{DIST}/METADATA"][0].decode()
        put(e, f"{DIST}/METADATA", old_meta.replace("\n\n", "\nLicense-File: THIRD_PARTY-LICENSE-MIT.txt\n\n").encode())
        self.assertFail(e, "python-wheel", expect_substr="MITNC")

        # 3. MITNC in npm tarball root and renamed under notices
        e = make_npm_tree_entries()
        put(e, "LICENSE", MITNC_BYTES)
        res = vs.verify_entries({"package/" + k: v for k, v in e.items()}, "npm-tarball", "auto", MANIFEST, LOCK, None, False, False, True)
        self.assertFalse(res["ok"])

        e = make_npm_tree_entries()
        put(e, "THIRD_PARTY_LICENSES/MIT-COPY-NOTICE.txt", MITNC_BYTES)
        res = vs.verify_entries({"package/" + k: v for k, v in e.items()}, "npm-tarball", "auto", MANIFEST, LOCK, None, False, False, True)
        self.assertFalse(res["ok"])
        self.assertIn("MITNC", "\n".join(res["errors"]))

        # 4. MITNC in C archive licenses
        ce = make_c_tree_entries()
        put(ce, "licenses/LICENSE", MITNC_BYTES)
        c_archive = {"sdk/" + k: v for k, v in ce.items()}
        res = vs.verify_entries(c_archive, "c-archive", "auto", MANIFEST, LOCK, None, False, False, True)
        self.assertFalse(res["ok"])

        # 5. MITNC marker inside binary file (uat-worker)
        e = make_wheel_entries()
        put(e, "uat/uat-worker", b"\x7fELF binary\nMIT + NO CLAUDE License\n", 0o755)
        self.assertFail(e, "python-wheel", expect_substr="MITNC")

        # 6. package.json license string MITNC
        e = make_npm_tree_entries()
        pj = json.loads(e["package.json"][0].decode())
        pj["license"] = "LicenseRef-MITNC-1.0"
        put(e, "package.json", json.dumps(pj).encode())
        self.assertFail(e, "npm-tree", expect_substr="MITNC")

        # 7. wheel License-Expression MITNC
        e = make_wheel_entries()
        put(e, f"{DIST}/METADATA", e[f"{DIST}/METADATA"][0].replace(b"MIT OR Apache-2.0", b"LicenseRef-MITNC-1.0"))
        self.assertFail(e, "python-wheel", expect_substr="MITNC")

        # 8. bare LICENSE with non-MITNC MIT content still rejected by bare-name rule
        e = make_npm_tree_entries()
        put(e, "LICENSE", e["LICENSE-MIT"][0])
        self.assertFail(e, "npm-tree", expect_substr="Bare LICENSE")

    def test_07_native_layout_and_worker_omission_negatives(self):
        # Missing uat-worker beside libuat_ffi.so in wheel
        self.assertFail(make_wheel_entries(with_worker=False), "python-wheel", expect_substr="uat-worker missing")

        # Worker placed in wrong directory (uat/bin instead of uat/)
        e = make_wheel_entries()
        put(e, "uat/bin/uat-worker", e["uat/uat-worker"][0], 0o755)
        del e["uat/uat-worker"]
        self.assertFail(e, "python-wheel", expect_substr="uat-worker missing beside libuat_ffi.so")

        # Worker without executable bit
        e = make_wheel_entries()
        put(e, "uat/uat-worker", e["uat/uat-worker"][0], 0o644)
        self.assertFail(e, "python-wheel", expect_substr="not executable")

        # uat.node without libuat_ffi.so beside it
        e = make_npm_tree_entries()
        del e["dist/libuat_ffi.so"]
        self.assertFail(e, "npm-tree", expect_substr="Native library missing beside uat.node")

        # uat-worker exposed as public npm bin
        e = make_npm_tree_entries()
        pj = json.loads(e["package.json"][0].decode())
        pj["bin"] = {"uat-worker": "dist/uat-worker"}
        put(e, "package.json", json.dumps(pj).encode())
        self.assertFail(e, "npm-tree", expect_substr="bin field references uat-worker")

        # client-only explicitly chosen on package shipping worker -> rejected even with inspection flag
        e_ins = make_python_tree_entries("client-only", with_worker=True)
        res_ins = vs.verify_entries(e_ins, "python-tree", "client-only", MANIFEST, LOCK, None, False, False, True, True)
        self.assertFalse(res_ins["ok"])

        # client-only without inspection flag rejected
        self.assertFail(make_python_tree_entries("client-only", with_worker=False), "python-tree", bundle="client-only", expect_substr="inspection-only")

        # auto bundle on client-only package with no worker -> rejects because worker hashes absent
        self.assertFail(make_python_tree_entries("client-only", with_worker=False), "python-tree", bundle="auto")

    def test_07b_platform_pairs_are_local_to_each_addon(self):
        e = make_npm_tree_entries()
        for platform, lib, worker, mode in (
            ("darwin-arm64", "libuat_ffi.dylib", "uat-worker", 0o755),
            ("win32-x64", "uat_ffi.dll", "uat-worker.exe", 0o644),
        ):
            d = f"dist/{platform}"
            put(e, f"{d}/uat.node", b"addon")
            put(e, f"{d}/{lib}", b"client")
            self.assertFail(e, "npm-tree", expect_substr=f"{worker} missing beside {lib}")
            put(e, f"{d}/{worker}", b"worker", mode)
            self.assertOk(e, "npm-tree")
            broken = e.copy()
            del broken[f"{d}/{lib}"]
            self.assertFail(broken, "npm-tree", expect_substr=f"missing beside uat.node at {d}")
            del broken[f"{d}/uat.node"]
            self.assertFail(broken, "npm-tree", expect_substr="no matching client")

        put(e, "dist/darwin-arm64/uat-worker", b"worker", 0o644)
        self.assertFail(e, "npm-tree", expect_substr="not executable")
        with patch.object(vs.os, "name", "nt"):
            tree = vs.verify_entries(e, "npm-tree", "auto", MANIFEST, LOCK, ROOT, False, False, True)
            self.assertTrue(tree["ok"], tree["errors"])
            archive = {"package/" + k: v for k, v in e.items()}
            self.assertFail(archive, "npm-tarball", expect_substr="not executable")

    def test_08_python_metadata_and_pyproject_negatives(self):
        # Missing one License-File line while file remains in wheel
        e = make_wheel_entries()
        meta = e[f"{DIST}/METADATA"][0].decode().splitlines()
        drop_line = next(l for l in meta if l.startswith("License-File: third-party-licenses/"))
        meta = [l for l in meta if l != drop_line]
        put(e, f"{DIST}/METADATA", ("\n".join(meta) + "\n\n").encode())
        self.assertFail(e, "python-wheel", expect_substr="lack License-File")

        # License-File entry pointing to nonexistent file
        e = make_wheel_entries()
        put(e, f"{DIST}/METADATA", e[f"{DIST}/METADATA"][0].replace(b"License-File: LICENSE-MIT\n", b"License-File: LICENSE-MIT\nLicense-File: missing-does-not-exist.txt\n"))
        self.assertFail(e, "python-wheel", expect_substr="does not exist")

        # License-File with .. traversal
        e = make_wheel_entries()
        put(e, f"{DIST}/METADATA", e[f"{DIST}/METADATA"][0].replace(b"License-File: LICENSE-MIT\n", b"License-File: ../LICENSE-MIT\n"))
        self.assertFail(e, "python-wheel", expect_substr="invalid License-File path")

        # Metadata-Version too old for PEP 639
        e = make_wheel_entries()
        put(e, f"{DIST}/METADATA", e[f"{DIST}/METADATA"][0].replace(b"Metadata-Version: 2.5", b"Metadata-Version: 2.1"))
        self.assertFail(e, "python-wheel", expect_substr="Metadata-Version")

        # pyproject.toml negatives
        e = make_python_tree_entries()
        put(e, "pyproject.toml", valid_pyproject_bytes().replace(b'license-files = ["LICENSE-MIT", "LICENSE-APACHE", "third-party-licenses/*"]\n', b""))
        self.assertFail(e, "python-tree", expect_substr="license-files")

        e = make_python_tree_entries()
        put(e, "pyproject.toml", valid_pyproject_bytes().replace(b'"LICENSE-MIT", "LICENSE-APACHE"', b'"LICENSE*"'))
        self.assertFail(e, "python-tree", expect_substr="wildcard")

        e = make_python_tree_entries()
        put(e, "pyproject.toml", valid_pyproject_bytes().replace(b"third-party-licenses/*", b"third-party-licenses/**/*"))
        self.assertFail(e, "python-tree", expect_substr="fail to select")

        e = make_python_tree_entries()
        put(e, "pyproject.toml", valid_pyproject_bytes().replace(b'license = "MIT OR Apache-2.0"', b'license = "MIT"'))
        self.assertFail(e, "python-tree", expect_substr="project.license")

        # --require-pyproject with no pyproject.toml
        e = make_python_tree_entries(with_pyproject=False)
        res = vs.verify_entries(e, "python-tree", "auto", MANIFEST, LOCK, None, False, True, True)
        self.assertFalse(res["ok"])

    def test_09_npm_files_allowlist_negatives(self):
        # npm-tree (pre-pack): files ["dist"] omits LICENSE-MIT from pack despite LICENSE-MIT on disk
        e = make_npm_tree_entries(files_field=["dist"])
        self.assertFail(e, "npm-tree", expect_substr="files allowlist")

        # files lists THIRD_PARTY_LICENSES but omits LICENSE-MIT/LICENSE-APACHE
        e = make_npm_tree_entries(files_field=["dist", "THIRD_PARTY_LICENSES"])
        self.assertFail(e, "npm-tree", expect_substr="files allowlist")

        # Positive pre-pack files allowlist verified via verify_entries npm-tree (non-archive flag simulation)
        good = make_npm_tree_entries(files_field=["dist", "LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_LICENSES"])
        # verify_entries marks npm-tree as non-archive -> simulates files list
        res = vs.verify_entries(good, "npm-tree", "auto", MANIFEST, LOCK, None, False, False, True)
        self.assertTrue(res["ok"], res["errors"])

    def test_10_merged_notices_mode(self):
        bf = BUNDLES["worker-and-client"]
        merged = b"\n\n".join(v for k, v in sorted(bf.items()) if k.startswith("third-party-licenses/"))
        e = {
            "LICENSE-MIT": (bf["LICENSE-MIT"], 0o644),
            "LICENSE-APACHE": (bf["LICENSE-APACHE"], 0o644),
            "THIRD_PARTY_LICENSES.txt": (merged, 0o644),
            "lib/libuat_ffi.so": (b"\x7fELF\n", 0o755),
            "lib/uat-worker": (b"\x7fELF worker\n", 0o755),
        }
        res = vs.verify_entries(e, "c-prefix", "auto", MANIFEST, LOCK, None, True, False, False)
        self.assertTrue(res["ok"], res["errors"])

        # Negative merged: strip option-ext source marker lines
        broken = merged.replace(b"pub trait OptionExt<T>", b"REMOVED_TRAIT").replace(b"impl<T> OptionExt<T> for Option<T>", b"REMOVED_IMPL")
        e2 = dict(e)
        e2["THIRD_PARTY_LICENSES.txt"] = (broken, 0o644)
        res2 = vs.verify_entries(e2, "c-prefix", "auto", MANIFEST, LOCK, None, True, False, False)
        self.assertFalse(res2["ok"])

        # Negative merged: omit jitterentropy copyright line
        broken2 = merged.replace(b"Copyright (C) 2021 - 2025, Joshua E. Hill <josh@keypair.us>", b"")
        e3 = dict(e)
        e3["THIRD_PARTY_LICENSES.txt"] = (broken2, 0o644)
        res3 = vs.verify_entries(e3, "c-prefix", "auto", MANIFEST, LOCK, None, True, False, False)
        self.assertFalse(res3["ok"])

        # Negative merged: omit new MCP/code-exec attribution markers enforced via required_markers
        for marker in (b"Copyright (c) 2019 Jason Williams", b"Copyright 2018 Ulf Adams", b"Copyright (c) 2024-2025 Model Context Protocol"):
            stripped = merged.replace(marker, b"")
            self.assertNotEqual(stripped, merged)
            em = dict(e)
            em["THIRD_PARTY_LICENSES.txt"] = (stripped, 0o644)
            resm = vs.verify_entries(em, "c-prefix", "auto", MANIFEST, LOCK, None, True, False, False)
            self.assertFalse(resm["ok"], f"merged removal of {marker!r} was not rejected")

    def test_11_mcp_code_exec_baseline_sources_and_selections(self):
        base = MANIFEST["baseline"]
        self.assertEqual(sha((REPO_ROOT / "sdk/uat-ffi/Cargo.lock").read_bytes()), base["seeded_lockfile_sha256"])
        self.assertEqual(sha((REPO_ROOT / "sdk/uat-ffi/Cargo.toml").read_bytes()), base["sdk_uat_ffi_cargo_toml_sha256"])
        expected_targets = {
            "x86_64-unknown-linux-gnu": (286, "356ecaec28e60f6f0388db08417b5eb617236124c75ce6f49fb68303fe00ae11"),
            "aarch64-apple-darwin": (289, "684e6da0b68b7ad0cb79cc1e0d49658e0a7c9dce9740ae4daea0e48472b8679e"),
            "x86_64-pc-windows-msvc": (286, "fab2724e141a9b37bcac2d49114079bcbf2c76b261a91502d4a2c7ab92488624"),
        }
        self.assertEqual(len(MANIFEST["crates"]), 299)
        self.assertEqual(base["target_candidate_count"], 299)
        self.assertEqual(base["target_candidate_set_sha256"], "f429f925b553c03407068731a8c197902d863e950d2b5df776a608c22d552ea1")
        for t, (count, digest) in expected_targets.items():
            rec = base["targets"][t]
            self.assertEqual((rec["count"], rec["sha256"]), (count, digest))
            tset = set(MANIFEST["crates"]) - set(rec["excluded_from_union"])
            self.assertEqual(len(tset), count)
            self.assertEqual(sha(("\n".join(sorted(tset)) + "\n").encode()), digest)
        for bname in ("worker-and-client", "node-native"):
            self.assertEqual(set(MANIFEST["bundles"][bname]["crates"]), set(MANIFEST["crates"]))

        def doc_blobs(ck):
            out = []
            for did in MANIFEST["crates"][ck]["documents"]:
                fn = MANIFEST["documents"][did]["output_name"]
                out.append(BUNDLES["worker-and-client"][f"third-party-licenses/{fn}"])
            return out

        boa = ["boa_ast@0.22.0", "boa_engine@0.22.0", "boa_gc@0.22.0", "boa_interner@0.22.0",
               "boa_parser@0.22.0", "boa_string@0.22.0", "small_btree@0.1.0", "tag_ptr@0.1.0"]
        boa_dids = {d for ck in boa for d in MANIFEST["crates"][ck]["documents"]}
        self.assertEqual(len(boa_dids), 1)
        for ck in boa:
            self.assertEqual(MANIFEST["crates"][ck]["chosen_leaves"], ["MIT"])
            self.assertEqual([b for b in doc_blobs(ck)][0], doc_blobs(boa[0])[0])
        boa_doc = MANIFEST["documents"][next(iter(boa_dids))]
        self.assertEqual(boa_doc["sha256"], "60d7cf4b66cef6bab24701e25f87829c4ce01fb734def53c41e5ed79ab434cb3")
        for skey, commit in (("url:boa-LICENSE-MIT", "337a3668a0dc86dd401ea20906e782249a64a228"),
                             ("url:boa-utils-LICENSE-MIT", "ad8739f5e0b51d20faf7a2cce98afa5c40121438")):
            s = MANIFEST["sources"][skey]
            self.assertEqual(s["sha256"], boa_doc["sha256"])
            self.assertIn(commit, s["url"])

        oauth_docs = doc_blobs("oauth2@5.1.0")
        self.assertEqual([sha(b) for b in oauth_docs], ["378f5840b258e2779c39418f3f2d7b2ba96f1c7917dd6be0713f88305dbda397"])
        oauth_did = MANIFEST["crates"]["oauth2@5.1.0"]["documents"][0]
        prov_sources = {p["source"] for p in MANIFEST["documents"][oauth_did]["provenance"]}
        self.assertIn("url:oauth2-LICENSE-MIT", prov_sources)
        self.assertIn("d46526774e61db79fcec231b7cce75cef194cd79", MANIFEST["sources"]["url:oauth2-LICENSE-MIT"]["url"])

        for ck in ("futures-lite@2.7.0", "parking@2.2.1"):
            members = [MANIFEST["documents"][d].get("member") or "" for d in MANIFEST["crates"][ck]["documents"]]
            self.assertTrue(any(m.endswith("LICENSE-THIRD-PARTY") for m in members), (ck, members))

        un_c = MANIFEST["crates"]["unicode-normalization@0.1.26"]
        self.assertEqual(un_c["chosen_leaves"], ["MIT", "Unicode-3.0"])
        un_shas = {sha(b) for b in doc_blobs("unicode-normalization@0.1.26")}
        self.assertIn("f7db81051789", {s[:12] for s in un_shas})
        self.assertIn("7b63ecd5f190", {s[:12] for s in un_shas})

        self.assertEqual(MANIFEST["crates"]["ryu-js@1.0.4"]["chosen_leaves"], ["Apache-2.0"])
        self.assertIn(b"Copyright 2018 Ulf Adams", b"\n".join(doc_blobs("ryu-js@1.0.4")))
        self.assertIn(b"Copyright 2020 Amari Robinson", b"\n".join(doc_blobs("intrusive-collections@0.10.3")))

        rmcp_c = MANIFEST["crates"]["rmcp@3.12.0"]
        self.assertTrue(rmcp_c["needs_counsel"])
        self.assertIn("LR-09", {i["id"] for i in MANIFEST["legal_review_items"]})
        rmcp_text = b"\n".join(doc_blobs("rmcp@3.12.0"))
        for marker in (b"Apache License", b"MIT License", b"Copyright (c) 2024-2025 Model Context Protocol", b"CC-BY-4.0"):
            self.assertIn(marker, rmcp_text)


@unittest.skipUnless(RUN_GENERATOR, "pass --generator to run pinned source fetch/cache generation tests")
class GeneratorSourceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = Path(tempfile.mkdtemp(prefix="uat-lic-gen-tests-"))
        cls.cache = cls.tmp / "cache"

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.tmp, ignore_errors=True)

    def test_01_fresh_online_fetch_generates_byte_identical_bundles(self):
        out1 = self.tmp / "out-online"
        cp = subprocess.run(
            [sys.executable, str(ROOT / "generate_notices.py"), "--cache", str(self.cache), "--out", str(out1)],
            capture_output=True, text=True, timeout=600,
        )
        self.assertEqual(cp.returncode, 0, cp.stdout + cp.stderr)
        checked = GEN_DIR
        exp_files = {p.relative_to(checked).as_posix(): p for p in checked.rglob("*") if p.is_file()}
        act_files = {p.relative_to(out1).as_posix(): p for p in out1.rglob("*") if p.is_file()}
        self.assertEqual(set(exp_files), set(act_files))
        for rel in exp_files:
            self.assertEqual(exp_files[rel].read_bytes(), act_files[rel].read_bytes(), f"mismatch for {rel}")

        # Also verify offline --check against freshly fetched cache
        cp2 = subprocess.run(
            [sys.executable, str(ROOT / "generate_notices.py"), "--offline", "--cache", str(self.cache), "--out", str(out1), "--check"],
            capture_output=True, text=True,
        )
        self.assertEqual(cp2.returncode, 0, cp2.stdout + cp2.stderr)

    def test_02_offline_empty_cache_and_tampered_cache_fail_closed(self):
        empty_cache = self.tmp / "empty-cache"
        cp = subprocess.run(
            [sys.executable, str(ROOT / "generate_notices.py"), "--offline", "--cache", str(empty_cache), "--out", str(self.tmp / "never")],
            capture_output=True, text=True,
        )
        self.assertEqual(cp.returncode, 1)
        self.assertIn("Offline mode", cp.stderr)

        # Tamper one cached file (pick a small cached file to keep test fast)
        files = sorted(self.cache.iterdir(), key=lambda p: p.stat().st_size)
        self.assertGreater(len(files), 100)
        victim = files[5]
        tcache = self.tmp / "tampered-cache"
        tcache.mkdir(exist_ok=True)
        # Populate tcache with symlinks/hardlinks for all files except victim, then corrupt victim copy
        for p in self.cache.iterdir():
            dst = tcache / p.name
            if p == victim:
                b = bytearray(p.read_bytes())
                b[0] ^= 0xFF
                dst.write_bytes(bytes(b))
            else:
                try:
                    dst.hardlink_to(p)
                except OSError:
                    shutil.copy2(p, dst)
        cp2 = subprocess.run(
            [sys.executable, str(ROOT / "generate_notices.py"), "--offline", "--cache", str(tcache), "--out", str(self.tmp / "bad-out")],
            capture_output=True, text=True,
        )
        self.assertEqual(cp2.returncode, 1)
        self.assertIn("SHA-256", cp2.stderr + cp2.stdout)

    def test_03_fake_toolchain_sysroot_rejected(self):
        fake_sysroot = self.tmp / "fake-sysroot"
        p = fake_sysroot / "share/doc/rust/licenses"
        p.mkdir(parents=True, exist_ok=True)
        (fake_sysroot / "share/doc/rust").mkdir(parents=True, exist_ok=True)
        # Copy the other two real toolchain files from verified cache so resolution reaches Unicode-3.0 checksum check.
        for t in MANIFEST["toolchain_pins"]:
            dst = fake_sysroot / "share/doc/rust" / t["relpath"]
            dst.parent.mkdir(parents=True, exist_ok=True)
            if t["relpath"] != "licenses/Unicode-3.0.txt":
                dst.write_bytes((self.cache / t["sha256"]).read_bytes())
        (p / "Unicode-3.0.txt").write_text("FAKE UNICODE LICENSE TEXT\n")
        # Fresh cache containing only non-toolchain files from warm cache (exclude toolchain files by hash)
        tc_shas = {t["sha256"] for t in MANIFEST["toolchain_pins"]}
        tcache2 = self.tmp / "cache-no-toolchain"
        tcache2.mkdir(exist_ok=True)
        for f in self.cache.iterdir():
            if f.name not in tc_shas:
                try:
                    (tcache2 / f.name).hardlink_to(f)
                except OSError:
                    shutil.copy2(f, tcache2 / f.name)
        cp = subprocess.run(
            [sys.executable, str(ROOT / "generate_notices.py"), "--offline", "--cache", str(tcache2), "--sysroot", str(fake_sysroot), "--out", str(self.tmp / "bad-tc-out")],
            capture_output=True, text=True,
        )
        self.assertEqual(cp.returncode, 1)
        self.assertIn("Toolchain file checksum mismatch", cp.stderr)

    def test_04_crossbeam_policy_toggle_actually_emits_and_checks(self):
        m = copy.deepcopy(MANIFEST)
        m["baseline"]["policy"]["crossbeam_include_third_party_file"] = True
        mpath = self.tmp / "manifest-cb.json"
        mbytes = gn.canonical_json_bytes(m)
        mpath.write_bytes(mbytes)
        out_dir = self.tmp / "cb-out"
        cp = subprocess.run(
            [sys.executable, str(ROOT / "generate_notices.py"), "--manifest", str(mpath), "--offline", "--cache", str(self.cache), "--out", str(out_dir)],
            capture_output=True, text=True,
        )
        self.assertEqual(cp.returncode, 0, cp.stdout + cp.stderr)
        tp_files = [p.name for p in (out_dir / "worker-and-client/third-party-licenses").iterdir()]
        self.assertTrue(any(n.startswith("CROSSBEAM-THIRD-PARTY-") for n in tp_files), tp_files)
        client_tp = [p.name for p in (out_dir / "client-only/third-party-licenses").iterdir()]
        self.assertFalse(any(n.startswith("CROSSBEAM-THIRD-PARTY-") for n in client_tp))
        cp2 = subprocess.run(
            [sys.executable, str(ROOT / "generate_notices.py"), "--manifest", str(mpath), "--offline", "--cache", str(self.cache), "--out", str(out_dir), "--check"],
            capture_output=True, text=True,
        )
        self.assertEqual(cp2.returncode, 0, cp2.stdout + cp2.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
