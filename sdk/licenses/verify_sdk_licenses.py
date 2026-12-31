#!/usr/bin/env python3
"""Verify staged SDK directories and wheel/npm/C archives for license completeness and MITNC exclusion."""

from __future__ import annotations

import argparse
import email.parser
import email.policy
import fnmatch
import glob as globmod
import hashlib
import json
import os
import posixpath
import sys
import tarfile
import tomllib
import zipfile
from pathlib import Path, PurePosixPath
from typing import Any

ROOT = Path(__file__).resolve().parent
MAX_NOTICE_FILE_BYTES = 8 * 1024 * 1024
BUNDLE_CHOICES = ("auto", "client-only", "worker-and-client", "node-native")
KIND_CHOICES = (
    "auto",
    "python-tree",
    "python-wheel",
    "python-sdist",
    "npm-tree",
    "npm-tarball",
    "c-prefix",
    "c-archive",
    "generic-dir",
)


class VerifyLoadError(RuntimeError):
    pass


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _clean_rel(name: str) -> str:
    n = posixpath.normpath(name.replace("\\", "/"))
    while n.startswith("./"):
        n = n[2:]
    if n.startswith("/") or n == ".." or n.startswith("../") or "/../" in f"/{n}/":
        raise VerifyLoadError(f"Unsafe archive path (absolute or parent traversal): {name}")
    return n


def load_dir(path: Path) -> dict[str, tuple[bytes, int]]:
    if not path.is_dir():
        raise VerifyLoadError(f"Directory does not exist: {path}")
    out: dict[str, tuple[bytes, int]] = {}
    for p in sorted(path.rglob("*")):
        if p.is_file():
            rel = _clean_rel(str(p.relative_to(path)))
            st = p.stat()
            out[rel] = (p.read_bytes(), st.st_mode & 0o7777)
    return out


def load_zip(path: Path) -> dict[str, tuple[bytes, int]]:
    out: dict[str, tuple[bytes, int]] = {}
    try:
        with zipfile.ZipFile(path) as zf:
            for info in zf.infolist():
                if info.is_dir():
                    continue
                rel = _clean_rel(info.filename)
                mode = (info.external_attr >> 16) & 0o7777
                if mode == 0:
                    mode = 0o644
                out[rel] = (zf.read(info), mode)
    except zipfile.BadZipFile as e:
        raise VerifyLoadError(f"Invalid zip/wheel file {path}: {e}") from e
    return out


def load_tar(path: Path) -> dict[str, tuple[bytes, int]]:
    out: dict[str, tuple[bytes, int]] = {}
    try:
        with tarfile.open(path, mode="r:gz") as tf:
            for m in tf.getmembers():
                if m.isdir():
                    continue
                rel = _clean_rel(m.name)
                if not m.isfile():
                    continue
                f = tf.extractfile(m)
                if f is not None:
                    out[rel] = (f.read(), m.mode & 0o7777)
    except tarfile.TarError as e:
        raise VerifyLoadError(f"Invalid tar.gz/tgz file {path}: {e}") from e
    return out


def strip_single_root(entries: dict[str, tuple[bytes, int]], marker_files: tuple[str, ...]) -> dict[str, tuple[bytes, int]]:
    roots = {k.split("/", 1)[0] for k in entries if "/" in k}
    has_top_files = any("/" not in k for k in entries)
    if len(roots) == 1 and not has_top_files:
        r = next(iter(roots))
        stripped = {k[len(r) + 1:]: v for k, v in entries.items() if k.startswith(r + "/")}
        if any(m in stripped for m in marker_files) or any(k.startswith(("lib/", "licenses/", "include/")) for k in stripped):
            return stripped
    return entries


def infer_kind(path: Path, is_dir: bool, entries: dict[str, tuple[bytes, int]]) -> str:
    if is_dir:
        if "pyproject.toml" in entries:
            return "python-tree"
        if "package.json" in entries:
            return "npm-tree"
        if any(k.endswith(".dist-info/METADATA") and k.count("/") == 1 for k in entries):
            return "python-wheel"
        return "generic-dir"
    name = path.name
    if name.endswith(".whl"):
        return "python-wheel"
    if name.endswith(".tgz") or name.endswith(".tar.gz"):
        if "package/package.json" in entries or any(k.startswith("package/") for k in entries) and "package.json" not in entries:
            return "npm-tarball"
        if any(k.endswith(".dist-info/METADATA") for k in entries):
            return "python-wheel"
        if any(k.count("/") == 1 and k.endswith("/pyproject.toml") for k in entries):
            return "python-sdist"
        return "c-archive"
    return "generic-dir"


def parse_email_headers(data: bytes) -> email.message.Message:
    return email.parser.BytesParser(policy=email.policy.compat32).parsebytes(data)


def metadata_license_check(data: bytes, expected_license: str, origin: str) -> tuple[list[str], list[str]]:
    errs: list[str] = []
    msg = parse_email_headers(data)
    mver = msg.get("Metadata-Version")
    if not mver:
        errs.append(f"{origin}: missing Metadata-Version header")
    else:
        try:
            parts = tuple(int(x) for x in str(mver).split(".")[:2])
            if parts < (2, 4):
                errs.append(f"{origin}: Metadata-Version {mver} < 2.4 does not support PEP 639 License-Expression/License-File")
        except ValueError:
            errs.append(f"{origin}: unparseable Metadata-Version {mver!r}")
    le = msg.get_all("License-Expression", [])
    if le != [expected_license]:
        errs.append(f"{origin}: License-Expression must be exactly {expected_license!r}, got {le!r}")
    legacy = msg.get_all("License", [])
    if legacy:
        errs.append(f"{origin}: deprecated 'License' field present alongside PEP 639 metadata ({legacy!r})")
    lfiles = msg.get_all("License-File", [])
    for lf in lfiles:
        if lf.startswith("/") or "\\" in lf or ".." in PurePosixPath(lf).parts:
            errs.append(f"{origin}: invalid License-File path {lf!r}")
    if not lfiles:
        errs.append(f"{origin}: no License-File entries present")
    return errs, lfiles


def check_pyproject(py_raw: bytes, root: Path, entries: dict[str, tuple[bytes, int]], expected_license: str, tp_filenames: list[str]) -> list[str]:
    errs: list[str] = []
    try:
        py = tomllib.loads(py_raw.decode("utf-8"))
    except Exception as e:
        return [f"pyproject.toml parse error: {e}"]
    proj = py.get("project", {})
    if proj.get("license") != expected_license:
        errs.append(f"pyproject.toml project.license must be {expected_license!r} string, got {proj.get('license')!r}")
    lf = proj.get("license-files")
    if lf is None:
        errs.append("pyproject.toml missing project.license-files (hatchling default LICEN[CS]E* glob would also match bare MITNC LICENSE)")
        return errs
    if isinstance(lf, dict):
        patterns = lf.get("globs", lf.get("paths"))
    else:
        patterns = lf
    if not isinstance(patterns, list) or not all(isinstance(x, str) for x in patterns):
        errs.append(f"pyproject.toml license-files must be a list of glob strings, got {lf!r}")
        return errs
    if "LICENSE-MIT" not in patterns or "LICENSE-APACHE" not in patterns:
        errs.append("pyproject.toml license-files must list LICENSE-MIT and LICENSE-APACHE explicitly")
    for pat in patterns:
        norm = pat.replace("\\", "/")
        if norm.startswith("/") or ".." in norm.split("/"):
            errs.append(f"license-files pattern not relative/safe (PEP 639 forbids ..): {pat!r}")
            continue
        if ("*" in pat or "?" in pat or "[" in pat) and not pat.startswith("third-party-licenses/"):
            errs.append(f"license-files pattern {pat!r} uses wildcard outside third-party-licenses/ (can match bare MITNC LICENSE)")
    matched: set[str] = set()
    for pat in patterns:
        full_pat = os.path.normpath(os.path.join(str(root), pat))
        for m in globmod.glob(full_pat):
            if os.path.isfile(m):
                try:
                    matched.add(Path(m).relative_to(root).as_posix())
                except ValueError:
                    pass
    expected_set = {"LICENSE-MIT", "LICENSE-APACHE"} | {f"third-party-licenses/{fn}" for fn in tp_filenames}
    missing_in_glob = sorted(expected_set - matched)
    if missing_in_glob:
        errs.append(
            f"pyproject.toml license-files globs fail to select {len(missing_in_glob)} expected files "
            f"(note hatchling uses non-recursive glob): first {missing_in_glob[:5]}"
        )
    bare_matched = sorted(m for m in matched if posixpath.basename(m) in ("LICENSE", "LICENCE", "LICENSE.md"))
    if bare_matched:
        errs.append(f"pyproject.toml license-files globs select bare LICENSE filenames: {bare_matched}")
    return errs


def simulate_npm_files(pkg_files: Any, entries: dict[str, tuple[bytes, int]]) -> set[str]:
    included: set[str] = {"package.json"}
    if not isinstance(pkg_files, list):
        return included
    for f in pkg_files:
        if not isinstance(f, str):
            continue
        pat = f.strip().strip("/")
        if not pat or pat == ".":
            included.update(entries.keys())
            continue
        for rel in entries:
            if rel == pat or rel.startswith(pat + "/"):
                included.add(rel)
            elif fnmatch.fnmatch(rel, pat) or fnmatch.fnmatch(rel, pat + "/*") or fnmatch.fnmatch(rel, pat + "/**/*"):
                included.add(rel)
    return included


def verify_entries(
    entries: dict[str, tuple[bytes, int]],
    kind: str,
    bundle_arg: str,
    manifest: dict[str, Any],
    lock: dict[str, Any],
    root_on_disk: Path | None,
    allow_merged_notices: bool,
    require_pyproject: bool,
    strict_lock_files: bool,
    allow_client_only_inspection: bool = False,
) -> dict[str, Any]:
    errors: list[str] = []
    exp_license = manifest["forbidden_mitnc"]["expected_package_license"]
    mitnc_cfg = manifest["forbidden_mitnc"]
    forbidden_markers = [m.encode("utf-8") for m in mitnc_cfg["byte_markers"]]
    forbidden_root_sha = mitnc_cfg["root_license_sha256"]
    bare_names = set(mitnc_cfg["bare_license_names"])

    # Normalize archive prefixes for uniform logic.
    orig_count = len(entries)
    if kind == "npm-tarball":
        outside = [k for k in entries if not k.startswith("package/")]
        if outside:
            errors.append(f"npm tarball has {len(outside)} entries outside package/ prefix (first: {outside[:3]})")
        entries = {k[len("package/"):]: v for k, v in entries.items() if k.startswith("package/")}
        kind = "npm-tree"
        is_archive = True
    elif kind == "python-sdist":
        roots = {k.split("/", 1)[0] for k in entries if "/" in k}
        if len(roots) != 1 or any("/" not in k for k in entries):
            errors.append("sdist entries do not share a single top-level directory")
            roots = {""}
        top = next(iter(roots)) if roots != {""} else ""
        entries = {k[len(top) + 1:]: v for k, v in entries.items() if top and k.startswith(top + "/")}
        kind = "python-sdist-root"
        is_archive = True
    elif kind == "c-archive":
        entries = strip_single_root(entries, ("LICENSE-MIT",))
        kind = "c-prefix"
        is_archive = True
    else:
        is_archive = kind in ("python-wheel",)

    # Global MITNC scan (works on all entries, including binaries).
    hash_to_paths: dict[str, list[str]] = {}
    sha_cache: dict[str, str] = {}
    for rel, (data, mode) in entries.items():
        try:
            _clean_rel(rel)
        except VerifyLoadError as e:
            errors.append(str(e))
            continue
        for m in forbidden_markers:
            if m in data:
                errors.append(f"MITNC marker {m.decode()!r} found inside package entry {rel}")
        h = sha256_hex(data)
        sha_cache[rel] = h
        if h == forbidden_root_sha:
            errors.append(f"Exact MITNC root LICENSE (sha256 {forbidden_root_sha}) found at {rel}")
        if len(data) <= MAX_NOTICE_FILE_BYTES:
            hash_to_paths.setdefault(h, []).append(rel)
    for rel in entries:
        base = posixpath.basename(rel)
        if rel in bare_names:
            errors.append(f"Bare {rel} file at package root (never ship root MITNC LICENSE under bare name; use LICENSE-MIT/LICENSE-APACHE)")
        if base in bare_names and ".dist-info/licenses/" in rel and rel.count("/") >= 2 and posixpath.dirname(rel).endswith(".dist-info/licenses"):
            errors.append(f"Bare license filename directly inside .dist-info/licenses/: {rel} (only LICENSE-MIT/LICENSE-APACHE allowed)")

    # Native co-location and executable checks.
    all_paths = entries.keys()
    # Windows loses Unix execute bits on extraction. Tar headers retain them.
    windows_npm_tree = os.name == "nt" and kind == "npm-tree" and not is_archive and root_on_disk is not None
    native_pairs = {
        "libuat_ffi.so": "uat-worker",
        "libuat_ffi.dylib": "uat-worker",
        "uat_ffi.dll": "uat-worker.exe",
    }
    has_node = False
    has_worker = False
    has_client = False
    for p in sorted(all_paths):
        d, bn = posixpath.split(p)
        if bn in native_pairs:
            has_client = True
            worker = native_pairs[bn]
            wp = posixpath.join(d, worker)
            skip_co_loc = allow_client_only_inspection and bundle_arg == "client-only"
            if wp not in entries and not skip_co_loc:
                errors.append(f"{worker} missing beside {bn}: expected {wp} (worker must sit next to resolved library)")
        elif bn in native_pairs.values():
            has_worker = True
            if not any(posixpath.join(d, lib) in entries for lib, worker in native_pairs.items() if worker == bn):
                errors.append(f"{p} has no matching client library beside it")
            mode = entries[p][1]
            if bn == "uat-worker" and not windows_npm_tree and not (mode & 0o111):
                errors.append(f"uat-worker is not executable at {p} (mode {oct(mode)})")
        elif bn == "uat.node":
            has_node = True
            if not any(posixpath.join(d, lib) in entries for lib in native_pairs):
                errors.append(f"Native library missing beside uat.node at {p}: expected one of {', '.join(native_pairs)}")

    # Choose effective bundle profile.
    if bundle_arg == "auto":
        if has_node:
            eff_bundle = "node-native"
        elif has_worker or has_client:
            eff_bundle = "worker-and-client"
        else:
            eff_bundle = "worker-and-client"
            if kind not in ("python-tree", "npm-tree", "c-prefix", "generic-dir"):
                errors.append("Could not auto-select bundle profile (no native binaries found); pass --bundle explicitly")
    else:
        eff_bundle = bundle_arg
        if eff_bundle == "client-only":
            if not allow_client_only_inspection:
                errors.append("Bundle 'client-only' is an inspection-only license subset, not for distribution; pass --allow-client-only-inspection to inspect subset completeness or use worker-and-client")
            if has_worker or has_node:
                errors.append("Bundle 'client-only' is never sufficient for packages containing uat-worker or uat.node")
        if eff_bundle == "worker-and-client" and has_node:
            errors.append("Package contains uat.node; use node-native bundle so node-addon-api MIT text is verified")

    if eff_bundle not in lock["bundles"]:
        raise VerifyLoadError(f"Bundle {eff_bundle!r} missing from lock file")
    lb = lock["bundles"][eff_bundle]
    expected_files_meta: dict[str, dict[str, Any]] = lb["files"]
    req_sha_to_names: dict[str, list[str]] = {}
    for rel, meta in sorted(expected_files_meta.items()):
        if rel == "SHA256SUMS":
            continue
        req_sha_to_names.setdefault(meta["sha256"], []).append(posixpath.basename(rel))

    present_hashes = set(hash_to_paths.keys())

    if strict_lock_files:
        for rel, meta in sorted(expected_files_meta.items()):
            if rel == "SHA256SUMS":
                continue
            if meta["sha256"] not in present_hashes:
                errors.append(f"Missing required notice file content: {rel} (expected sha256 {meta['sha256'][:16]}...)")
    else:
        for fn in ("LICENSE-MIT", "LICENSE-APACHE"):
            if manifest["first_party"][fn]["sha256"] not in present_hashes:
                errors.append(f"Missing first-party {fn} file even in merged-notices mode")

    # Markers on bundled notice text (even when merged into one file).
    notice_blobs: list[bytes] = []
    for rel, (data, _) in entries.items():
        low = rel.lower()
        if len(data) <= MAX_NOTICE_FILE_BYTES and (
            "licens" in low or "notice" in low or ".dist-info/licenses/" in low or "sha256sums" in low
        ):
            notice_blobs.append(data)
    notice_text = b"\n".join(notice_blobs)
    missing_markers = [m for m in lb["required_markers"] if m.encode("utf-8") not in notice_text]
    for m in missing_markers[:20]:
        errors.append(f"Missing required license/attribution marker in bundled notices: {m[:100]!r}")
    if len(missing_markers) > 20:
        errors.append(f"... and {len(missing_markers) - 20} more missing markers")

    # Layout-specific metadata and placement checks.
    if kind == "python-tree":
        if require_pyproject and "pyproject.toml" not in entries:
            errors.append("pyproject.toml missing in python-tree (required by --require-pyproject)")
        for fn in ("LICENSE-MIT", "LICENSE-APACHE"):
            if fn not in entries:
                errors.append(f"Missing {fn} at staging root")
            elif sha_cache.get(fn) != manifest["first_party"][fn]["sha256"]:
                errors.append(f"{fn} at staging root has wrong content hash")
        if "third-party-licenses" in {p.split("/", 1)[0] for p in all_paths if "/" in p}:
            actual_tp = {p.split("/", 1)[1] for p in all_paths if p.startswith("third-party-licenses/")}
            expected_tp = set(lb["third_party_filenames"])
            extra_tp = sorted(actual_tp - expected_tp)
            missing_tp = sorted(expected_tp - actual_tp)
            if extra_tp:
                errors.append(f"Unexpected extra files in third-party-licenses/: {extra_tp[:8]}")
            if missing_tp:
                errors.append(f"Missing files in third-party-licenses/: {missing_tp[:8]} (total {len(missing_tp)})")
        else:
            errors.append("third-party-licenses/ directory missing at staging root")
        if "pyproject.toml" in entries:
            if root_on_disk is not None:
                py_errs = check_pyproject(
                    entries["pyproject.toml"][0], root_on_disk, entries, exp_license, lb["third_party_filenames"]
                )
            else:
                # Simulate glob relative to a temp layout by building temp dir for pattern evaluation
                import tempfile
                with tempfile.TemporaryDirectory() as td:
                    r = Path(td)
                    for rel, (data, _) in entries.items():
                        p = r / rel
                        p.parent.mkdir(parents=True, exist_ok=True)
                        p.write_bytes(data)
                    py_errs = check_pyproject(
                        entries["pyproject.toml"][0], r, entries, exp_license, lb["third_party_filenames"]
                    )
            errors.extend(py_errs)

    elif kind == "python-wheel":
        md_entries = [k for k in entries if k.endswith(".dist-info/METADATA") and k.count("/") == 1]
        if len(md_entries) != 1:
            errors.append(f"Expected exactly one <dist>.dist-info/METADATA in wheel, found {md_entries}")
        else:
            md_path = md_entries[0]
            dist_dir = md_path[: -len("METADATA")]
            lic_dir = dist_dir + "licenses/"
            md_errs, lfiles = metadata_license_check(entries[md_path][0], exp_license, md_path)
            errors.extend(md_errs)
            lic_dir_files = {k[len(lic_dir):]: k for k in entries if k.startswith(lic_dir) and k != lic_dir}
            if strict_lock_files:
                for sha, names in sorted(req_sha_to_names.items()):
                    paths_with_hash = [p for p in hash_to_paths.get(sha, []) if p.startswith(lic_dir)]
                    if not paths_with_hash:
                        errors.append(f"Required license/notice file missing under {lic_dir}: expected one of {names[:3]}")
            else:
                for fn in ("LICENSE-MIT", "LICENSE-APACHE"):
                    fsha = manifest["first_party"][fn]["sha256"]
                    if not any(p.startswith(lic_dir) for p in hash_to_paths.get(fsha, [])):
                        errors.append(f"First-party {fn} missing under {lic_dir} in merged-notices mode")
            if len(lfiles) != len(set(lfiles)):
                errors.append("Duplicate License-File entries in wheel METADATA")
            lset = set(lfiles)
            for lf in sorted(lset):
                target = lic_dir + lf
                if ".." in PurePosixPath(lf).parts or lf.startswith("/"):
                    continue
                if target not in entries:
                    errors.append(f"License-File {lf!r} listed in METADATA does not exist at {target} inside wheel")
            unlisted = sorted(set(lic_dir_files.keys()) - lset)
            if unlisted:
                errors.append(
                    f"{len(unlisted)} files under {lic_dir} lack License-File entries in METADATA: {unlisted[:8]}"
                )

    elif kind == "python-sdist-root":
        if "PKG-INFO" not in entries:
            errors.append("PKG-INFO missing at sdist root")
        else:
            md_errs, lfiles = metadata_license_check(entries["PKG-INFO"][0], exp_license, "PKG-INFO")
            errors.extend(md_errs)
            lset = set(lfiles)
            for lf in sorted(lset):
                if ".." in PurePosixPath(lf).parts or lf.startswith("/"):
                    continue
                if lf not in entries:
                    errors.append(f"License-File {lf!r} listed in PKG-INFO does not exist at sdist root path {lf}")
            tp_root_files = {p for p in all_paths if p.startswith("third-party-licenses/")}
            unlisted_tp = sorted(tp_root_files - lset)
            if unlisted_tp:
                errors.append(f"sdist third-party-licenses files missing from License-File metadata: {unlisted_tp[:8]}")
            if strict_lock_files:
                for sha, names in sorted(req_sha_to_names.items()):
                    if not any(p in lset for p in hash_to_paths.get(sha, [])):
                        errors.append(f"Required license/notice file in sdist lacks License-File entry: {names[:2]}")

    elif kind == "npm-tree":
        if "package.json" not in entries:
            errors.append("package.json missing at npm package root")
        else:
            try:
                pj = json.loads(entries["package.json"][0].decode("utf-8"))
            except Exception as e:
                pj = {}
                errors.append(f"package.json parse error: {e}")
            if pj.get("license") != exp_license:
                errors.append(f"package.json license must be {exp_license!r}, got {pj.get('license')!r}")
            bin_field = pj.get("bin")
            bin_str = json.dumps(bin_field) if bin_field is not None else ""
            if "uat-worker" in bin_str:
                errors.append("package.json bin field references uat-worker (uat-worker must not be a public bin)")
            if not is_archive:
                sim = simulate_npm_files(pj.get("files"), entries)
                sim_hashes = {sha_cache[p] for p in sim if p in sha_cache}
                missing_sim = []
                for sha, names in sorted(req_sha_to_names.items()):
                    if sha not in sim_hashes:
                        missing_sim.append(names[0])
                if missing_sim:
                    errors.append(
                        f"package.json files allowlist ({pj.get('files')!r}) would exclude {len(missing_sim)} required license/notice files "
                        f"from npm pack: first {missing_sim[:8]}. List LICENSE-MIT, LICENSE-APACHE and notices directory explicitly."
                    )
                # Simulate canonical bare LICENSE auto-inclusion rule of npm-packlist
                for bare in ("LICENSE", "LICENCE", "LICENSE.md", "LICENCE.md"):
                    if bare in entries:
                        errors.append(f"npm would force-include bare {bare} regardless of files allowlist")

    return {
        "ok": not errors,
        "errors": errors,
        "kind": kind,
        "bundle": eff_bundle,
        "entries_seen": orig_count,
        "required_hashes": len(req_sha_to_names),
        "required_markers": len(lb["required_markers"]),
    }


def verify_path(
    path: Path,
    kind: str = "auto",
    bundle: str = "auto",
    manifest_path: Path = ROOT / "manifest.json",
    lock_path: Path = ROOT / "generated/bundles.lock.json",
    allow_merged_notices: bool = False,
    require_pyproject: bool = False,
    allow_client_only_inspection: bool = False,
) -> dict[str, Any]:
    manifest_bytes = manifest_path.read_bytes()
    lock_bytes = lock_path.read_bytes()
    manifest = json.loads(manifest_bytes.decode("utf-8"))
    lock = json.loads(lock_bytes.decode("utf-8"))
    actual_msha = sha256_hex(manifest_bytes)
    if lock.get("manifest_sha256") != actual_msha:
        raise VerifyLoadError(
            f"bundles.lock.json manifest_sha256 ({lock.get('manifest_sha256')}) != manifest.json sha256 ({actual_msha}); "
            f"re-run generate_notices.py to synchronize outputs"
        )

    is_dir = path.is_dir()
    if is_dir:
        entries = load_dir(path)
    else:
        if kind == "auto":
            if path.name.endswith(".whl"):
                kind = "python-wheel"
            elif path.name.endswith(".zip"):
                kind = "c-archive"
            elif path.name.endswith(".tgz") or path.name.endswith(".tar.gz"):
                t_entries = load_tar(path)
                kind = infer_kind(path, False, t_entries)
                entries = t_entries
            else:
                raise VerifyLoadError(f"Cannot infer archive type for {path}; pass --kind")
        if kind == "python-wheel" or (kind == "c-archive" and path.name.endswith(".zip")):
            entries = load_zip(path)
        elif kind in ("npm-tarball", "python-sdist", "c-archive"):
            entries = load_tar(path)
        else:
            entries = load_tar(path) if (path.name.endswith(".tgz") or path.name.endswith(".tar.gz")) else load_zip(path)

    eff_kind = infer_kind(path, is_dir, entries) if kind == "auto" else kind
    root_on_disk = path.resolve() if is_dir else None
    res = verify_entries(
        entries,
        eff_kind,
        bundle,
        manifest,
        lock,
        root_on_disk,
        allow_merged_notices,
        require_pyproject,
        strict_lock_files=not allow_merged_notices,
        allow_client_only_inspection=allow_client_only_inspection,
    )
    res["path"] = str(path)
    return res


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("path", type=Path, help="Staged directory or .whl / .tgz / .tar.gz / .zip archive to verify")
    ap.add_argument("--kind", choices=KIND_CHOICES, default="auto")
    ap.add_argument("--bundle", choices=BUNDLE_CHOICES, default="auto")
    ap.add_argument("--manifest", type=Path, default=ROOT / "manifest.json")
    ap.add_argument("--lock", type=Path, default=ROOT / "generated/bundles.lock.json")
    ap.add_argument("--allow-merged-notices", action="store_true", help="Allow third-party notices merged into fewer files; still enforces first-party LICENSE hashes, required markers (including MPL source lines), and layout/metadata rules")
    ap.add_argument("--require-pyproject", action="store_true")
    ap.add_argument("--allow-client-only-inspection", action="store_true", help="Explicitly inspect client-only license subset without enforcing uat-worker presence; not for distribution sign-off")
    args = ap.parse_args(argv)

    try:
        res = verify_path(
            args.path,
            kind=args.kind,
            bundle=args.bundle,
            manifest_path=args.manifest,
            lock_path=args.lock,
            allow_merged_notices=args.allow_merged_notices,
            require_pyproject=args.require_pyproject,
            allow_client_only_inspection=args.allow_client_only_inspection,
        )
    except (VerifyLoadError, OSError, ValueError, KeyError, json.JSONDecodeError) as e:
        print(f"VERIFY ERROR: {e}", file=sys.stderr)
        return 2

    if res["ok"]:
        print(
            f"PASS: {res['path']} kind={res['kind']} bundle={res['bundle']} "
            f"entries={res['entries_seen']} required_hashes={res['required_hashes']} markers={res['required_markers']}"
        )
        return 0
    print(
        f"FAIL: {res['path']} kind={res['kind']} bundle={res['bundle']} ({len(res['errors'])} problem(s))",
        file=sys.stderr,
    )
    for e in res["errors"]:
        print("  - " + e, file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
