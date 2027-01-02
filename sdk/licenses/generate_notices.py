#!/usr/bin/env python3
"""Generate pinned third-party license and attribution bundles from manifest.json."""

from __future__ import annotations

import argparse
import base64
import glob as globmod
import hashlib
import html
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import tomllib
import urllib.request
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent
REPO_ROOT = ROOT.parent.parent
INDEX_FILENAME = "000-THIRD-PARTY-INDEX.txt"
BUNDLES = ("client-only", "worker-and-client", "node-native")
USER_AGENT = "uat-sdk-license-materials/1.0 (read-only pinned source fetch)"


class SourceError(RuntimeError):
    pass


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def canonical_json_bytes(obj: Any) -> bytes:
    return (json.dumps(obj, sort_keys=True, ensure_ascii=False, indent=2) + "\n").encode("utf-8")


def extract_in_tree_attribution(html_text: str) -> str:
    i1 = html_text.find('id="in-tree-files"')
    i2 = html_text.find('id="out-of-tree-dependencies"')
    if i1 < 0 or i2 < 0 or i2 <= i1:
        raise SourceError("COPYRIGHT-library.html missing expected section markers")
    sub = html_text[i1:i2]
    blocks = []
    cur: dict[str, Any] | None = None
    for m in re.finditer(r"<p[^>]*>(.*?)</p>", sub, re.S):
        bm = re.search(r"<b>([^<]+):</b>(.*)", m.group(1), re.S)
        if not bm:
            continue
        lab = bm.group(1).strip()
        body = html.unescape(re.sub(r"<[^>]+>", "", bm.group(2))).strip()
        if lab == "File/Directory":
            if cur and cur["lics"] and cur["crs"]:
                blocks.append(cur)
            cur = {"path": body, "lics": [], "crs": []}
        elif lab == "License" and cur is not None:
            cur["lics"].append(body)
        elif lab == "Copyright" and cur is not None:
            cur["crs"].append(body)
    if cur and cur["lics"] and cur["crs"]:
        blocks.append(cur)
    out_lines = []
    seen = set()
    for b in blocks:
        path = b["path"] or "(path element empty in HTML; see source)"
        lines = [f"Path: {path}", f"License: {'; '.join(b['lics'])}"]
        lines.extend(f"Copyright: {c}" for c in b["crs"])
        s = "\n".join(lines)
        if s not in seen:
            seen.add(s)
            out_lines.append(s)
    return "\n\n".join(out_lines) + "\n"


class SourceResolver:
    def __init__(
        self,
        manifest: dict[str, Any],
        cache_dir: str | Path | None = None,
        offline: bool = False,
        sysroot: str | Path | None = None,
        cargo_home: str | Path | None = None,
        repo_root: str | Path = REPO_ROOT,
    ) -> None:
        self.manifest = manifest
        self.cache_dir = Path(cache_dir).resolve() if cache_dir else None
        self.offline = offline
        self.sysroot = Path(sysroot).resolve() if sysroot else None
        self.cargo_home = Path(cargo_home).resolve() if cargo_home else Path(
            os.environ.get("CARGO_HOME", str(Path.home() / ".cargo"))
        )
        self.repo_root = Path(repo_root).resolve()
        self._source_mem: dict[str, bytes] = {}
        self._member_mem: dict[tuple[str, str], bytes] = {}
        if self.cache_dir:
            self.cache_dir.mkdir(parents=True, exist_ok=True)

    def _write_cache(self, sha: str, data: bytes) -> None:
        if not self.cache_dir:
            return
        dst = self.cache_dir / sha
        if dst.exists():
            return
        fd, tmp = tempfile.mkstemp(prefix=".tmp-", dir=str(self.cache_dir))
        try:
            with os.fdopen(fd, "wb") as f:
                f.write(data)
            os.replace(tmp, dst)
        finally:
            if os.path.exists(tmp):
                os.unlink(tmp)

    def _read_cache(self, sha: str) -> bytes | None:
        if not self.cache_dir:
            return None
        p = self.cache_dir / sha
        if not p.exists():
            return None
        data = p.read_bytes()
        actual = sha256_hex(data)
        if actual != sha:
            raise SourceError(
                f"Cached source failed SHA-256 verification: {p} has {actual}, expected {sha}"
            )
        return data

    def _download(self, url: str) -> bytes:
        req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
        with urllib.request.urlopen(req, timeout=45) as resp:
            return resp.read()

    def source_bytes(self, src_key: str) -> bytes:
        if src_key in self._source_mem:
            return self._source_mem[src_key]
        desc = self.manifest["sources"][src_key]
        kind = desc["kind"]
        sha = desc["sha256"]

        cached = self._read_cache(sha)
        if cached is not None:
            self._source_mem[src_key] = cached
            return cached

        if kind == "first_party":
            p = self.repo_root / desc["path_from_repo_root"]
            if not p.is_file():
                raise SourceError(f"First-party file missing: {p}")
            data = p.read_bytes()
            if sha256_hex(data) != sha:
                raise SourceError(f"First-party file checksum mismatch: {p}")
            self._write_cache(sha, data)
            self._source_mem[src_key] = data
            return data

        if kind == "toolchain_doc":
            sysroot = self.sysroot
            if sysroot is None:
                try:
                    out = subprocess.check_output(
                        ["rustc", "--print", "sysroot"], stderr=subprocess.DEVNULL, text=True
                    ).strip()
                    sysroot = Path(out)
                except Exception as e:
                    raise SourceError(f"Cannot determine rustc sysroot: {e}") from e
            p = sysroot / "share/doc/rust" / desc["relpath"]
            if not p.is_file():
                raise SourceError(f"Toolchain file missing: {p}")
            data = p.read_bytes()
            actual = sha256_hex(data)
            if actual != sha:
                raise SourceError(
                    f"Toolchain file checksum mismatch (toolchain differs from pinned baseline): {p} "
                    f"has {actual}, expected {sha}. Re-audit sysroot notices for this toolchain."
                )
            self._write_cache(sha, data)
            self._source_mem[src_key] = data
            return data

        if kind == "crate":
            pattern = str(self.cargo_home / "registry/cache" / "*" / f"{desc['name']}-{desc['version']}.crate")
            for cand in sorted(globmod.glob(pattern)):
                data = Path(cand).read_bytes()
                actual = sha256_hex(data)
                if actual == sha:
                    self._write_cache(sha, data)
                    self._source_mem[src_key] = data
                    return data
                if self.offline:
                    raise SourceError(
                        f"Offline mode: local crate cache {cand} sha256 {actual} != pinned {sha}"
                    )

        if self.offline:
            raise SourceError(
                f"Offline mode: source '{src_key}' ({desc.get('url', kind)}) not in cache {self.cache_dir} "
                f"with pinned sha256 {sha}. Populate cache with online run or remove --offline."
            )
        url = desc["url"]
        try:
            data = self._download(url)
        except Exception as e:
            raise SourceError(f"Download failed for {src_key} from {url}: {e}") from e
        actual = sha256_hex(data)
        if actual != sha:
            raise SourceError(f"Downloaded source {src_key} sha256 {actual} != pinned {sha} ({url})")
        if desc.get("size") is not None and len(data) != desc["size"]:
            raise SourceError(f"Downloaded source {src_key} size {len(data)} != pinned {desc['size']}")
        if "sha512_b64" in desc:
            s512 = base64.b64encode(hashlib.sha512(data).digest()).decode()
            if s512 != desc["sha512_b64"]:
                raise SourceError(f"Downloaded npm tarball SRI sha512 mismatch for {src_key}")
        self._write_cache(sha, data)
        self._source_mem[src_key] = data
        return data

    def member_bytes(self, src_key: str, member: str | None, expected_sha256: str | None = None) -> bytes:
        if member is None:
            data = self.source_bytes(src_key)
        else:
            mkey = (src_key, member)
            if mkey in self._member_mem:
                data = self._member_mem[mkey]
            else:
                raw = self.source_bytes(src_key)
                try:
                    with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as tf:
                        try:
                            ti = tf.getmember(member)
                        except KeyError as e:
                            raise SourceError(f"Member '{member}' not found in archive source '{src_key}'") from e
                        if not ti.isfile():
                            raise SourceError(f"Member '{member}' in '{src_key}' is not a regular file")
                        f = tf.extractfile(ti)
                        if f is None:
                            raise SourceError(f"Cannot read member '{member}' from '{src_key}'")
                        data = f.read()
                except tarfile.TarError as e:
                    raise SourceError(f"Invalid tar archive for source '{src_key}': {e}") from e
                self._member_mem[mkey] = data
        if expected_sha256 is not None and sha256_hex(data) != expected_sha256:
            raise SourceError(
                f"Member '{member or src_key}' from source '{src_key}' sha256 mismatch: "
                f"got {sha256_hex(data)}, expected {expected_sha256}"
            )
        return data


def _clean_copyright_line(raw: str) -> str:
    s = raw.strip()
    s = re.sub(r"^(?:/\*+|//|\*|#)\s*", "", s)
    s = re.sub(r"\s*\*/\s*$", "", s)
    return s.strip()


def render_block(block: dict[str, Any], manifest: dict[str, Any], resolver: SourceResolver) -> bytes:
    t = block["type"]
    if t == "literal":
        data = block["text"].encode("utf-8")
        if sha256_hex(data) != block["sha256"]:
            raise SourceError("Inline literal block failed pinned sha256 verification")
        return data
    if t == "source":
        return resolver.member_bytes(block["source"], block.get("member"), block["sha256"])
    if t == "copyright_lines":
        if "members" in block:
            pairs = [(m, block["member_sha256s"][m]) for m in block["members"]]
        else:
            pairs = [(block.get("member"), block["member_sha256"])]
        lines: list[str] = []
        seen = set()
        for mem, msha in pairs:
            raw = resolver.member_bytes(block["source"], mem, msha)
            for l in raw.decode("utf-8").splitlines()[:120]:
                if "Copyright" in l:
                    s = _clean_copyright_line(l)
                    if s.startswith("Copyright") and s not in seen:
                        seen.add(s)
                        lines.append(s)
        if not lines:
            raise SourceError(f"No copyright lines extracted from {block['source']} {block.get('member', block.get('members'))}")
        out = ("\n".join(lines) + "\n").encode("utf-8")
        if "out_sha256" in block and sha256_hex(out) != block["out_sha256"]:
            raise SourceError("copyright_lines block output checksum mismatch")
        return out
    if t == "toml_authors":
        raw = resolver.member_bytes(block["source"], block.get("member"), block["member_sha256"])
        parsed = tomllib.loads(raw.decode("utf-8"))
        authors = parsed.get("package", {}).get("authors") or []
        if not authors:
            raise SourceError(f"No package.authors found in {block['source']} {block.get('member')}")
        return (block["prefix"] + "; ".join(authors) + "\n").encode("utf-8")
    if t == "slice":
        raw = resolver.member_bytes(block["source"], block.get("member"), block["member_sha256"])
        text = raw.decode("utf-8", errors="strict")
        i = text.index(block["start"])
        j = text.index(block["end"], i)
        if block.get("inclusive_end", True):
            j += len(block["end"])
        out = (text[i:j].rstrip("\n") + "\n").encode("utf-8")
        if "out_sha256" in block and sha256_hex(out) != block["out_sha256"]:
            raise SourceError("slice block output checksum mismatch")
        return out
    if t == "in_tree_attribution":
        raw = resolver.member_bytes(block["source"], None, block["sha256"])
        out = extract_in_tree_attribution(raw.decode("utf-8")).encode("utf-8")
        if "out_sha256" in block and sha256_hex(out) != block["out_sha256"]:
            raise SourceError("in_tree_attribution output checksum mismatch")
        return out
    raise SourceError(f"Unknown block type: {t}")


def render_document(doc: dict[str, Any], manifest: dict[str, Any], resolver: SourceResolver) -> bytes:
    if doc["kind"] == "verbatim":
        data = resolver.member_bytes(doc["source"], doc.get("member"), doc["sha256"])
        for origin in doc.get("provenance", []):
            if resolver.member_bytes(origin["source"], origin["member"], origin["sha256"]) != data:
                raise SourceError(f"Deduplicated license differs for {origin['source']}")
    elif doc["kind"] == "composed":
        parts = [render_block(b, manifest, resolver) for b in doc["blocks"]]
        data = b"\n".join(parts)
        if not data.endswith(b"\n"):
            data += b"\n"
    else:
        raise SourceError(f"Unknown document kind: {doc['kind']}")
    if sha256_hex(data) != doc["output_sha256"] or len(data) != doc["output_size"]:
        raise SourceError(
            f"Rendered document '{doc['id']}' failed pinned output checksum: got {sha256_hex(data)} "
            f"({len(data)} B), expected {doc['output_sha256']} ({doc['output_size']} B)"
        )
    return data


def render_index(
    manifest: dict[str, Any],
    manifest_bytes: bytes,
    bundle_name: str,
    doc_to_filename: dict[str, str],
    file_bytes: dict[str, bytes],
    include_mpl: bool,
) -> bytes:
    bspec = manifest["bundles"][bundle_name]
    base = manifest["baseline"]
    L: list[str] = []
    w = L.append
    sec_no = 0

    def sec(title: str) -> None:
        nonlocal sec_no
        sec_no += 1
        w(f"{sec_no}. {title}")
        w("-" * 72)

    w("THIRD-PARTY LICENSES AND ATTRIBUTION INDEX (DRAFT)")
    w("=" * 72)
    w(f"Bundle: {bundle_name}")
    w(f"Purpose: {bspec['purpose']}")
    w(f"Manifest SHA-256: {sha256_hex(manifest_bytes)}")
    w(f"Notice: {manifest['disclaimer']}")
    if bspec.get("warning"):
        w(f"IMPORTANT WARNING: {bspec['warning']}")
    w("")

    sec("PACKAGE LICENSE (UAT FIRST-PARTY)")
    w("UAT wrapper, SDK headers/bindings, and uat-core / uat-ffi native code are licensed")
    w("under MIT OR Apache-2.0 (at the recipient's option). See LICENSE-MIT and")
    w("LICENSE-APACHE distributed alongside this index. Third-party components below")
    w("remain under their respective licenses and notices.")
    w(f"Bundle license file sha256 LICENSE-MIT:    {sha256_hex(file_bytes['LICENSE-MIT'])}")
    w(f"Bundle license file sha256 LICENSE-APACHE: {sha256_hex(file_bytes['LICENSE-APACHE'])}")
    w("")

    sec("CRATE ATTRIBUTION MAP")
    w("Each row lists declared Cargo.toml license, selected branch(es), and the files in")
    w("this directory carrying that component's license/copyright text.")
    for ck in bspec["crates"]:
        c = manifest["crates"][ck]
        files = []
        for did in c["documents"]:
            fn = doc_to_filename[did]
            if fn not in files:
                files.append(fn)
        notes = "; ".join(c["notes"]) if c["notes"] else ""
        row = f"{ck} | declared={c['declared_license']} | selected={c['selected_expression']} | files={', '.join(files)}"
        if notes:
            row += f" | notes: {notes}"
        if c["needs_counsel"]:
            row += " [NEEDS COUNSEL REVIEW]"
        w(row)
    w("")

    sec("NON-CRATE, SYSROOT, AND SUBCOMPONENT MATERIALS")
    for gi, grp in enumerate(bspec["non_crate_groups"], start=1):
        w(f"Group {gi}: {grp['title']}")
        for did in grp["documents"]:
            fn = doc_to_filename[did]
            desc = manifest["documents"][did]["label"]
            w(f"- {fn}: {desc}")
        if grp.get("text"):
            for line in grp["text"].splitlines():
                for wl in textwrap.wrap(line, width=92, subsequent_indent="    ") or [""]:
                    w(wl)
        w("")

    sec("MISSING OR INCOMPLETE UPSTREAM LICENSE / COPYRIGHT TEXTS")
    for item in manifest["missing_upstream_texts"]:
        w(f"* {item['component']}:")
        for line in item["details"]:
            for wl in textwrap.wrap(line, width=92, initial_indent="    ", subsequent_indent="    "):
                w(wl)
    w("")

    if include_mpl:
        sec("MPL-2.0 SOURCE MATERIALS (option-ext 0.2.0, RETAINED DEPENDENCY)")
        mpls = manifest["mpl_source_materials"]
        w(mpls["summary"])
        w(f"Upstream Git tree: {mpls['git_tree_url']}")
        w(f"Upstream crates.io .crate URL: {mpls['crate_url']}")
        w(f"Upstream .crate SHA-256: {mpls['crate_sha256']}")
        w("Explicit flat filename to original source path mapping below (file contents are byte-identical to")
        w("upstream member sha256). All names end in .txt because npm-packlist default-ignores *.orig files")
        w("(observed in a real npm pack run); exact paths must be read from this table, not by stripping suffixes:")
        for sf in mpls["files"]:
            w(f"  {sf['flat_name']}  ->  {sf['original_relpath']}  (sha256 {sf['sha256']})")
        w("MPL license text file in this directory: " + mpls["license_file_doc_id"] + " -> " + doc_to_filename[mpls["license_file_doc_id"]])
        w("See section on professional judgment below for source-offer review items.")
        w("")

    sec("TOOLCHAIN VERSION, TARGET, AND BUILD BASELINE")
    w("Linker, symbol and ELF observations refer only to the historical Linux build.")
    w(f"Linux base commit: {base['base_commit']}")
    w(f"ELF/map audit capture ID: {base['elf_audit_capture_id']}")
    w("Graph-reverified capture IDs: " + ", ".join(base["graph_reverified_capture_ids"]))
    w("Distribution bundles cover the union of target normal dependencies excluding proc macros.")
    for target, graph in base["targets"].items():
        w(f"{target}: {graph['count']} registry crates, set SHA-256: {graph['sha256']}")
    w(f"rustc version: {base['rustc_version']} (commit {base['rustc_commit']}, LLVM {base['llvm_version']})")
    w(f"Union: {base['target_candidate_count']} registry crates, set SHA-256: {base['target_candidate_set_sha256']}")
    w(f"sdk/uat-ffi/Cargo.lock SHA-256: {base['seeded_lockfile_sha256']}")
    w("Toolchain pins:")
    for tp in manifest["toolchain_pins"]:
        w(f"  {tp['relpath']} sha256={tp['sha256']} ({tp['note']})")
    w("Policy settings:")
    pol = base["policy"]
    w("  accepted_license_priority = " + ", ".join(pol["accepted_license_priority"]))
    cb_on = bool(pol['crossbeam_include_third_party_file'])
    w(f"  crossbeam_include_third_party_file = {str(cb_on).lower()}")
    if cb_on and "doc:crossbeam-third-party-file" in doc_to_filename:
        w("  crossbeam LICENSE-THIRD-PARTY included as: " + doc_to_filename["doc:crossbeam-third-party-file"])
    w(f"  retain_option_ext_mpl = {str(pol['retain_option_ext_mpl']).lower()}")
    w("")

    sec("SYSTEM LIBRARIES, BUILD-HOST CRATES, AND POLICY EXCLUSIONS")
    for line in manifest["scope_exclusions"]:
        for wl in textwrap.wrap(line, width=92, initial_indent="- ", subsequent_indent="  "):
            w(wl)
    w("")

    sec("ITEMS REQUIRING PROFESSIONAL JUDGMENT (NOT LEGAL ADVICE)")
    for item in manifest["legal_review_items"]:
        w(f"{item['id']}: {item['title']}")
        for line in item["detail"]:
            for wl in textwrap.wrap(line, width=92, initial_indent="    ", subsequent_indent="    "):
                w(wl)
    w("")

    sec("FILE SHA-256 INVENTORY (all other files in third-party-licenses/)")
    w("This index file itself is excluded from this embedded list and is hashed in the")
    w("bundle root SHA256SUMS and in generated/bundles.lock.json.")
    for fn in sorted(file_bytes):
        if fn.startswith("third-party-licenses/") and not fn.endswith(INDEX_FILENAME):
            bn = fn.split("/", 1)[1]
            w(f"{sha256_hex(file_bytes[fn])}  {bn}")

    return ("\n".join(L) + "\n").encode("utf-8")


def render_sha256sums(files: dict[str, bytes]) -> bytes:
    lines = [f"{sha256_hex(files[k])}  {k}" for k in sorted(files)]
    return ("\n".join(lines) + "\n").encode("utf-8")


def build_all_bundles(
    manifest: dict[str, Any],
    manifest_bytes: bytes,
    resolver: SourceResolver,
) -> dict[str, dict[str, bytes]]:
    base = manifest["baseline"]
    crates = set(manifest["crates"])
    union = set()
    for target, graph in base["targets"].items():
        candidates = crates.difference(graph["excluded_from_union"])
        digest = sha256_hex(("\n".join(sorted(candidates)) + "\n").encode())
        if len(candidates) != graph["count"] or digest != graph["sha256"]:
            raise SourceError(f"Target crate set mismatch for {target}")
        union.update(candidates)
    digest = sha256_hex(("\n".join(sorted(union)) + "\n").encode())
    if union != crates or len(union) != base["target_candidate_count"] or digest != base["target_candidate_set_sha256"]:
        raise SourceError("Target crate union mismatch")
    for name in ("worker-and-client", "node-native"):
        if set(manifest["bundles"][name]["crates"]) != union:
            raise SourceError(f"Incomplete target crate coverage for {name}")

    doc_cache: dict[str, bytes] = {}
    for did, doc in sorted(manifest["documents"].items()):
        doc_cache[did] = render_document(doc, manifest, resolver)

    out: dict[str, dict[str, bytes]] = {}
    for bname in BUNDLES:
        bspec = manifest["bundles"][bname]
        files: dict[str, bytes] = {
            "LICENSE-MIT": resolver.member_bytes(
                bspec["first_party_sources"]["LICENSE-MIT"], None, manifest["first_party"]["LICENSE-MIT"]["sha256"]
            ),
            "LICENSE-APACHE": resolver.member_bytes(
                bspec["first_party_sources"]["LICENSE-APACHE"], None, manifest["first_party"]["LICENSE-APACHE"]["sha256"]
            ),
        }
        doc_to_filename: dict[str, str] = {}
        effective_docs = list(bspec["documents"])
        cb_doc_id = "doc:crossbeam-third-party-file"
        if (
            manifest["baseline"]["policy"].get("crossbeam_include_third_party_file")
            and bname != "client-only"
            and cb_doc_id in manifest["documents"]
            and cb_doc_id not in effective_docs
        ):
            effective_docs.append(cb_doc_id)
            effective_docs.sort(key=lambda d: (manifest["documents"][d]["output_name"], d))
        for did in effective_docs:
            fn = manifest["documents"][did]["output_name"]
            if fn in files:
                raise SourceError(f"Duplicate output filename collision: {fn}")
            files[f"third-party-licenses/{fn}"] = doc_cache[did]
            doc_to_filename[did] = fn
        # Verify MPL flat source mapping uses exact bytes already in files
        files[f"third-party-licenses/{INDEX_FILENAME}"] = render_index(
            manifest, manifest_bytes, bname, doc_to_filename, files, bspec["include_mpl"]
        )
        files["SHA256SUMS"] = render_sha256sums({k: v for k, v in files.items() if k != "SHA256SUMS"})
        out[bname] = files
    return out


def make_lock(manifest_bytes: bytes, bundles_files: dict[str, dict[str, bytes]]) -> dict[str, Any]:
    lock: dict[str, Any] = {
        "schema_version": 1,
        "manifest_sha256": sha256_hex(manifest_bytes),
        "bundles": {},
    }
    for bname in BUNDLES:
        files = bundles_files[bname]
        tp_files = {k: v for k, v in files.items() if k.startswith("third-party-licenses/")}
        tp_text = b"".join(v for k, v in sorted(tp_files.items()))
        bspec_lock: dict[str, Any] = {
            "files": {
                k: {"sha256": sha256_hex(v), "size": len(v)} for k, v in sorted(files.items())
            },
            "third_party_filenames": sorted(k.split("/", 1)[1] for k in tp_files),
            "third_party_file_sha256s": sorted(sha256_hex(v) for v in tp_files.values()),
            "required_markers": [],
        }
        markers = lock_markers_for_bundle(bname)
        for m in markers:
            if m.encode("utf-8") not in tp_text:
                raise SourceError(f"Required marker for {bname} not present in generated index/text: {m[:80]}")
        bspec_lock["required_markers"] = markers
        lock["bundles"][bname] = bspec_lock
    return lock


def lock_markers_for_bundle(bname: str) -> list[str]:
    base_common = [
        "MIT License",
        "Apache License",
        "The Rust Project Developers",
        "Copyright (c) 2025 Victor Zverovich",
        "ITEMS REQUIRING PROFESSIONAL JUDGMENT (NOT LEGAL ADVICE)",
        "1991-2024 Unicode, Inc",
        "compiler-builtins is derived from LLVM's compiler-rt",
    ]
    full_extra = [
        "Mozilla Public License Version 2.0",
        "This Source Code Form is subject to the terms of the Mozilla Public",
        "ALTERNATIVELY, this product may be distributed under the terms of",
        "SPDX-License-Identifier: Apache-2.0 OR ISC or MIT-0",
        "fiat-crypto authors",
        "Community Data License Agreement",
        "Permissive - Version 2.0",
        "Copyright © WHATWG (Apple, Google, Mozilla, Microsoft).",
        "Copyright © 2020-2024 Unicode, Inc.",
        "ICU 1.8.1 to ICU 57.1",
        "Copyright 2015 Brian Smith.",
        "Copyright (c) 2016-2017 Isis Agora Lovecruft, Henry de Valence.",
        "Copyright (c) 2024 Orson Peters",
        "Copyright Amazon.com, Inc. or its affiliates.",
        "Copyright (C) 2021 - 2025, Joshua E. Hill",
        "option-ext-0.2.0__src__lib.rs",
        "option-ext-0.2.0__src__impl.rs",
        "pub trait OptionExt<T>",
        "impl<T> OptionExt<T> for Option<T>",
        "David Tolnay",
        "Copyright (c) 2020 YaoYuan <ibireme@gmail.com>",
        "2003-2019 University of Illinois at Urbana-Champaign",
        "2019 The Crossbeam Project Developers",
        "Copyright 2013-2014 RAD Game Tools and Valve Software",
        "Copyright (c) 2012-2013 Mozilla Foundation",
        "Copyright (c) 2015 Steven Fackler",
        "Copyright (c) 2024 Mullvad VPN AB",
        "Copyright (c) 2015-2018 The winapi-rs Developers",
        "Copyright (c) Microsoft Corporation.",
        "Copyright (c) 2022 Hanno Becker",
        "Julian Popescu",
        "SQLite",
        "Copyright (c) 2019 Jason Williams",
        "Copyright (c) 2024-2025 Model Context Protocol",
        "Copyright 2018 Ulf Adams",
        "Copyright 2014-2020 The Rust Project Developers",
        "Copyright (c) 2016 Alex Crichton",
        "Copyright © 1991-2023 Unicode, Inc.",
        "Copyright 2020 Amari Robinson",
    ]
    # Deduplicate preserving order.
    full = list(dict.fromkeys(base_common + full_extra))
    if bname == "client-only":
        return base_common
    if bname == "worker-and-client":
        return full
    node_extra = [
        "Node.js API collaborators",
        "Copyright Node.js contributors",
        "Copyright Joyent, Inc.",
    ]
    return list(dict.fromkeys(full + node_extra))


def write_bundles(out_dir: Path, bundles_files: dict[str, dict[str, bytes]], lock: dict[str, Any]) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    for bname in BUNDLES:
        bdir = out_dir / bname
        if bdir.exists():
            shutil.rmtree(bdir)
        for rel, data in sorted(bundles_files[bname].items()):
            p = bdir / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(data)
    lock_path = out_dir / "bundles.lock.json"
    lock_path.write_bytes(canonical_json_bytes(lock))


def diff_outputs(out_dir: Path, bundles_files: dict[str, dict[str, bytes]], lock: dict[str, Any]) -> list[str]:
    problems: list[str] = []
    lock_path = out_dir / "bundles.lock.json"
    expected_lock = canonical_json_bytes(lock)
    if not lock_path.is_file():
        problems.append(f"Missing {lock_path}")
    elif lock_path.read_bytes() != expected_lock:
        problems.append(f"Content mismatch: {lock_path}")

    expected_rel_paths = {"bundles.lock.json"}
    for bname in BUNDLES:
        for rel in bundles_files[bname]:
            expected_rel_paths.add(f"{bname}/{rel}")
    actual_rel_paths = {
        p.relative_to(out_dir).as_posix() for p in out_dir.rglob("*") if p.is_file()
    } if out_dir.exists() else set()
    for extra in sorted(actual_rel_paths - expected_rel_paths):
        problems.append(f"Unexpected extra file in output dir: {extra}")
    for missing in sorted(expected_rel_paths - actual_rel_paths):
        problems.append(f"Missing generated file: {missing}")
    for rel in sorted(expected_rel_paths & actual_rel_paths):
        p = out_dir / rel
        expected_bytes = expected_lock if rel == "bundles.lock.json" else bundles_files[rel.split("/", 1)[0]][rel.split("/", 1)[1]]
        if p.read_bytes() != expected_bytes:
            problems.append(f"Content mismatch: {p}")
    return problems


def load_manifest_and_bytes(path: Path) -> tuple[dict[str, Any], bytes]:
    raw = path.read_bytes()
    return json.loads(raw.decode("utf-8")), raw


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--manifest", type=Path, default=ROOT / "manifest.json")
    ap.add_argument("--out", type=Path, default=ROOT / "generated")
    ap.add_argument("--cache", type=Path, default=None, help="Content-addressed source cache directory (keyed by sha256)")
    ap.add_argument("--offline", action="store_true", help="Never access network; require cache/local verified sources")
    ap.add_argument("--sysroot", type=Path, default=None, help="rustc sysroot override for toolchain_doc sources")
    ap.add_argument("--cargo-home", type=Path, default=None)
    ap.add_argument("--repo-root", type=Path, default=REPO_ROOT, help="Repository root holding first-party LICENSE-MIT/LICENSE-APACHE")
    ap.add_argument("--check", action="store_true", help="Do not write; verify --out matches fresh deterministic generation")
    args = ap.parse_args(argv)

    try:
        manifest, manifest_bytes = load_manifest_and_bytes(args.manifest)
        resolver = SourceResolver(
            manifest,
            cache_dir=args.cache,
            offline=args.offline,
            sysroot=args.sysroot,
            cargo_home=args.cargo_home,
            repo_root=args.repo_root,
        )
        bundles_files = build_all_bundles(manifest, manifest_bytes, resolver)
        lock = make_lock(manifest_bytes, bundles_files)
        if args.check:
            problems = diff_outputs(args.out, bundles_files, lock)
            if problems:
                print("CHECK FAILED:", file=sys.stderr)
                for p in problems[:50]:
                    print("  " + p, file=sys.stderr)
                return 1
            total = sum(len(v) for v in bundles_files.values())
            print(
                f"OK: generated bundles byte-identical to manifest regeneration "
                f"(3 bundles, {total} files, manifest sha256={sha256_hex(manifest_bytes)})"
            )
            return 0
        write_bundles(args.out, bundles_files, lock)
        total = sum(len(v) for v in bundles_files.values())
        print(f"Wrote 3 bundles ({total} files) to {args.out}; manifest sha256={sha256_hex(manifest_bytes)}")
        return 0
    except (SourceError, OSError, ValueError, KeyError) as e:
        print(f"GENERATION ERROR: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
