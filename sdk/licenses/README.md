# SDK third-party license and attribution materials (draft, non-legal-advice)

These files prepare reviewable, reproducible third-party license and attribution materials for the Linux SDK candidate built from MIT OR Apache-2.0 `uat-core` (`features = ["agent"]`), the `libuat_ffi.so` client library, and the private `uat-worker` executable, plus the Node `uat.node` native addon.

The eight entries in `manifest.json` under `legal_review_items` record distribution choices, conditional obligations and questions for professional review. Each generated `third-party-licenses/000-THIRD-PARTY-INDEX.txt` includes them. Package checks verify file contents and coverage. They do not establish legal clearance.

## 1. Integration and release checks

The Python and C/C++ staging scripts include the `worker-and-client` bundle. The Node tarball includes `node-native`. All three scripts verify the staged files and actual archives.

Build the native pair with `sdk/uat-ffi/Cargo.lock` and `--locked`. Re-audit the dependency graph and notices when the lockfile, target or toolchain changes. Verify each final package as described in Section 4, and never include the CLI's MITNC `LICENSE` in SDK packages.

## 2. Files in this directory

- `manifest.json` pins 192 crate archives, 9 URL sources, the npm tarball, 3 toolchain documents and 2 first-party licenses. It maps 186 target crates to notices and records the distribution choices below.
- `generate_notices.py` — Python 3.11+ stdlib-only generator. Verifies SHA-256 of every source/member (and SRI SHA-512 for npm tarball) and verifies every rendered document's output SHA-256. Deterministic (no timestamps, sorted order, fixed LF line endings, hash-seed independent).
- `verify_sdk_licenses.py` — Python stdlib-only artifact/staging verifier (no Cargo, rustc, network, or npm needed to run checks). Exit codes: `0` = PASS; `1` = verification FAIL (prints every problem on stderr); `2` = tool/config error (unreadable archive, or `bundles.lock.json` `manifest_sha256` does not match `manifest.json`).
- `test_license_materials.py` — offline default test suite (`--generator` opt-in adds source fetch/cache/tamper/sysroot/policy tests).
- `generated/` — checked-in reviewable draft outputs:
  - `bundles.lock.json` records the manifest hash, per-file hashes and required markers.
  - `client-only/` covers the client `.so` for inspection only.
  - `worker-and-client/` covers `libuat_ffi.so` and `uat-worker` for Python and C/C++ packages.
  - `node-native/` adds the `node-addon-api` MIT text, Node.js license blocks and N-API scope notes.
  - Each bundle directory contains `LICENSE-MIT`, `LICENSE-APACHE`, `SHA256SUMS` (GNU format, `sha256sum -c SHA256SUMS` works inside the bundle directory), and **flat** `third-party-licenses/` (files only, no subdirectories).

## 3. Source coverage and provenance design

1. **First-party licenses:** `LICENSE-MIT` and `LICENSE-APACHE` copied from repo root and verified against SHA-256 `8008fbb4...` and `cfc7749b...`. Root MITNC `LICENSE` (`efd30a52...`) is never included and is explicitly forbidden by hash and byte markers.
2. **Rust crate baseline (186 registry crates, not raw `cargo tree` 218/229):** target normal non-proc-macro closure for `x86_64-unknown-linux-gnu` with `uat-core` `default-features = false, features = ["agent"]` (`set_sha256 = 04d8ace6c1270e3550087e0c102ff3a9160acc7a1d96310f319391b1bf6bc661`). Raw `cargo tree --edges normal` (218 registry) wrongly includes 32 host-only proc-macro closure crates; `--edges normal,build` (229) adds 11 host build-script crates. Root `uat` package has 0 presence.
   - **186 conservative candidate superset vs 105 linker-map rlib-member set:** real linker maps (`-Wl,-Map` on byte-identical ELFs) showed 105 registry crates contributing `.rlib` members to `uat-worker` and 5 (`itoa`, `memchr`, `serde_core`, `serde_json`, `zmij`) to client `libuat_ffi.so`. However, 0-map-row crates still contribute code or data: `webpki-roots` `pub const TLS_SERVER_ROOTS` is copied into downstream `.rodata` (`ISRG Root X1` string verified inside `uat-worker` with 0 `libwebpki_roots` map lines), and `option-ext` generic `contains` is monomorphized/inlined from MPL-covered source (rustc probe proof). Hence notices cover the 186 target graph rather than brittle map membership.
   - **Verbatim upstream crate license file bytes** are used (deduplicated by exact SHA-256) rather than generic SPDX text substitution. This preserves per-crate copyright lines and appended notices, including `miniz_oxide`'s 4 miniz heritage copyright lines, `brotli`'s `LICENSE.MIT` (`Brotli Authors`) plus `LICENSE.BSD-3-Clause` (`Dropbox`), `subtle`'s two copyright lines, and `icu_*` `LICENSE` trailing notice `ICU 1.8.1 to ICU 57.1 © 1995-2016 International Business Machines Corporation and others.` which generic SPDX `Unicode-3.0` text omits.
   - **Selected branch policy:** `accepted_license_priority = [MIT, Apache-2.0, ISC, BSD-3-Clause, Zlib, 0BSD, Unicode-3.0, CDLA-Permissive-2.0, MPL-2.0]`; `AND` keeps all mandatory branches (e.g. `encoding_rs` includes `LICENSE-WHATWG` + `COPYRIGHT` + `LICENSE-MIT`; `brotli` includes both BSD and MIT files). Non-SPDX `MIT/Apache-2.0` (8 crates) and `Apache-2.0 / MIT` (`fnv`) are normalized to `MIT OR Apache-2.0` with notes. `brotli-decompressor` (`BSD-3-Clause/MIT` non-SPDX) selects its verbatim BSD `LICENSE` and is flagged `LR-04`.
3. **Toolchain / sysroot materials:** 13 sysroot rlibs proven linked in client `.so`, 14 in worker. Includes sysroot-only crates' `LICENSE-MIT` (`object`, `addr2line`, `gimli`, `rustc-demangle`, `std_detect`), `miniz_oxide`/`adler2` MIT texts, pinned `compiler-builtins/LICENSE.txt` (`MIT AND Apache-2.0 WITH LLVM-exception...`), `libm/LICENSE.txt`, LLVM `compiler-rt/CREDITS.TXT` at `llvmorg-23.1.8` (matching rustc's LLVM 23.1.8), toolchain `Unicode-3.0.txt` (`1991-2024 Unicode, Inc.`), and `in-tree-files` attribution parsed from hash-pinned toolchain `COPYRIGHT-library.html` (`The Rust Project Developers`, `Alex Crichton`, `Crossbeam`, `University of Illinois`, `Fuchsia Authors` lines).
4. **AWS-LC and SQLite C code:** 168 AWS-LC C/ASM `.o` members are linked in `uat-worker` (5 `jitterentropy` `.o` linked; 29 `bignum*`; 20 `mlkem*`; 18 `mldsa`/`dilithium`). Bundle includes verbatim `aws-lc-sys/LICENSE`, nested `third_party/fiat/LICENSE`, and from pinned `aws-lc` commit `02561621ffa4cf17c0c4f70bc11a82df36b42ae9` the `s2n-bignum` and `jitterentropy` LICENSE files that are **missing from the published crate**, plus copyright lines extracted from the 5 linked Jitter Entropy `.c` files (catching `Joshua E. Hill` in `jitterentropy-gcd.c`, which upstream LICENSE header omits) and x86 asm/crypto extra headers (`HRSS authors`, exact-year `mlkem-native`, etc.). SQLite 3.53.2 `sqlite3/sqlite3.c` public-domain blessing is sliced verbatim from hash-pinned `sqlite3.c` (`sqlcipher` feature off; `libsqlite3-sys/LICENSE` MIT covers Rust wrapper).
5. **MPL-2.0 `option-ext` source materials (dependency retained):** `option-ext` `LICENSE.txt` verbatim plus 5 unmodified source/manifest files (`Cargo.toml`, `Cargo.toml.orig`, `LICENSE.txt`, `src/impl.rs`, `src/lib.rs`) placed **flat** in `third-party-licenses/` with **byte-identical content** (file SHA-256 equals upstream member SHA-256). Exact flat filename to original path mapping is printed in `000-THIRD-PARTY-INDEX.txt` section `MPL-2.0 SOURCE MATERIALS`.
   - Filenames end in `.txt` (and `Cargo.toml-orig.txt` uses hyphen `-orig`) because **real `npm pack` test showed npm-packlist silently drops `*.orig` files**. Using `.txt` endings makes npm, hatchling, and C archives carry identical source sets (regression-guarded by test `test_04b`).
6. **Node native (`node-native` only):** `node-addon-api@8.9.2` `package/LICENSE.md` extracted from pinned npm tarball verified by SRI `sha512` (`package-lock.json` `integrity`) and member SHA-256 (`89024017...`), plus verbatim contiguous prefix of Node.js `v26.15.1` `LICENSE` covering Node's own license blocks (stopping before external runtime deps like `c-ares`, so we do not misleadingly ship OpenSSL/V8 notices for an addon that does not link Node), plus N-API scope note (headers have 0 `static inline` functions; N-API symbols resolved from host `node`; `uat.node` has no `DT_NEEDED` on `libnode`).
7. **crossbeam policy toggle:** `baseline.policy.crossbeam_include_third_party_file` (default `false`) genuinely controls emission of `crossbeam-channel/LICENSE-THIRD-PARTY` in full bundles. Default `false` is for binary-only distribution (upstream README scopes its CC-BY-3.0 / Go BSD content to `examples/matching.rs` and `tests/*`, not compiled into the library; verified `src/` has no `matching` module). Set `true` in `manifest.json` and run `generate_notices.py` (regenerates bundles and lock together) if shipping source/vendor trees; default offline tests read `generated/` and `bundles.lock.json` together so they stay consistent after regeneration.

## 4. Commands: generate, check, test, verify

Run from repository root. All commands use Python stdlib only.

### Regenerate / verify reproducibility

```sh
# Regenerate into sdk/licenses/generated (online fetch only for sources not already in --cache or local .crate cache; toolchain_doc uses local sysroot unless already in cache)
python3 sdk/licenses/generate_notices.py --cache /tmp/uat-lic-cache

# Offline regeneration using only warm content-addressed cache (zero network)
python3 sdk/licenses/generate_notices.py --offline --cache /tmp/uat-lic-cache --out /tmp/regen-check

# Byte-for-byte verification that checked-in generated/ matches manifest regeneration (writes nothing, fails on extra stale files)
python3 sdk/licenses/generate_notices.py --offline --cache /tmp/uat-lic-cache --check

# Note: to run --check without a --cache on a machine with local Cargo .crate cache and the exact pinned toolchain:
# toolchain_doc sources read local rustc --print sysroot, and crate sources read ~/.cargo/registry/cache/*/*.crate, then download missing ones unless --offline.
python3 sdk/licenses/generate_notices.py --check

# Verify bundle-internal GNU checksum files
(cd sdk/licenses/generated/worker-and-client && sha256sum -c SHA256SUMS)
```

Source lookup order in `generate_notices.py` for `crate` sources: `--cache` (content-addressed by sha256; corrupted cache file fails immediately without silent replacement) -> local `~/.cargo/registry/cache/*/<name>-<version>.crate` (hash-verified) -> download `static.crates.io` pinned URL (hash-verified) -> atomic cache write. `toolchain_doc` sources read `--cache` first, then `$(rustc --print sysroot)/share/doc/rust/...` with strict SHA-256 pin (mismatch fails closed and tells operator to re-audit sysroot notices for that toolchain). `--offline` never accesses network and fails closed with `"Offline mode"` if a pinned source is absent.

### Run tests

```sh
# Default: 11 offline test methods (no network, no Cargo needed, ~5-8s), incl. sweeping every unique notice hash omission
python3 sdk/licenses/test_license_materials.py

# Full suite (15 tests, ~31s): adds fresh online fetch of all 192 crate archives into an empty temp cache and checks byte-identical output to checked-in generated/,
# then offline warm-cache --check, tampered cache failure, offline empty-cache failure, fake toolchain failure, crossbeam toggle.
python3 sdk/licenses/test_license_materials.py --generator
```

### Verify staged trees and built archives

`--bundle auto` (default) selects `node-native` if any `uat.node` is present, `worker-and-client` otherwise. Explicitly passing `worker-and-client` for a package with `uat.node` **fails** (to catch missing `node-addon-api` MIT notice). `client-only` fails unless `--allow-client-only-inspection` is passed and always fails if `uat-worker` or `uat.node` is present.

```sh
# Python
python3 sdk/licenses/verify_sdk_licenses.py <staging-dir> --kind python-tree --require-pyproject
python3 sdk/licenses/verify_sdk_licenses.py <file>.whl --kind python-wheel
python3 sdk/licenses/verify_sdk_licenses.py <sdist>.tar.gz --kind python-sdist

# npm
python3 sdk/licenses/verify_sdk_licenses.py <staging-dir> --kind npm-tree
python3 sdk/licenses/verify_sdk_licenses.py <package>.tgz --kind npm-tarball

# C/C++ archive (handles optional single top-level wrapper directory)
python3 sdk/licenses/verify_sdk_licenses.py <stage-prefix> --kind c-prefix
python3 sdk/licenses/verify_sdk_licenses.py <archive>.tar.gz --kind c-archive

# Unpacked/installed tree of any layout (hash search anywhere, native pairing, MITNC scan)
python3 sdk/licenses/verify_sdk_licenses.py <dir-or-extracted-tree> --kind generic-dir

# If coordinator later merges third-party texts into one file instead of separate files:
python3 sdk/licenses/verify_sdk_licenses.py <path> --allow-merged-notices
```

What `verify_sdk_licenses.py` checks:
- All expected `LICENSE-MIT`/`LICENSE-APACHE` hashes and all expected third-party file hashes (unless `--allow-merged-notices` for third-party texts; first-party hashes always enforced) present in appropriate package locations.
- All `required_markers` present in bundled notice text (includes `option-ext` source lines `pub trait OptionExt<T>` and `impl<T> OptionExt<T> for Option<T>`, `Joshua E. Hill` copyright line, ICU/IBM copyright, CDLA, WHATWG, MPL, AWS-LC subfiles markers).
- MITNC absence across **every file (including binary bytes)** for markers `MIT + NO CLAUDE License`, `NO CLAUDE EXCLUSION`, `LicenseRef-MITNC-1.0` and exact root `LICENSE` SHA-256; bare `LICENSE`/`LICENCE`/`LICENSE.md` rejected at package root and directly inside `.dist-info/licenses/`.
- Native co-location and permissions: `uat-worker` in the **same directory** as each `libuat_ffi.so`, `uat-worker` executable bits set, `libuat_ffi.so` beside each `uat.node`, `uat-worker` never without `libuat_ffi.so`, `uat-worker` absent from npm `"bin"`.
- Python PEP 639 checks on `.whl` and sdist `PKG-INFO`: `Metadata-Version >= 2.4`, `License-Expression` exactly `MIT OR Apache-2.0`, no deprecated `License` field, all `License-File` paths safe and existing, and **bijection** between `License-File` entries and files under `.dist-info/licenses/` (no unlisted files and no dangling entries). On `python-tree`, validates `pyproject.toml` `project.license`, explicit `LICENSE-MIT`/`LICENSE-APACHE` in `license-files`, forbids wildcards outside `third-party-licenses/`, and evaluates globs with **hatchling's non-recursive `glob.glob` semantics** to prove they select every expected file and never a bare `LICENSE`.
- npm checks: `package.json` `license` equals `MIT OR Apache-2.0`; on pre-pack `npm-tree`, simulates `files` allowlist over package files so `files` that omit `LICENSE-MIT`/`LICENSE-APACHE`/notices fail before packing (because npm does not auto-include `LICENSE-MIT`/`LICENSE-APACHE`, while it force-includes bare `LICENSE`/`LICENSE.md`).

## 5. Integration recipes for file owners (not applied by us)

### Python (`worker-and-client` bundle)

Stage into `sdk/python/` (or a clean staging dir):

```sh
cp sdk/licenses/generated/worker-and-client/LICENSE-MIT sdk/python/LICENSE-MIT
cp sdk/licenses/generated/worker-and-client/LICENSE-APACHE sdk/python/LICENSE-APACHE
mkdir -p sdk/python/third-party-licenses
cp sdk/licenses/generated/worker-and-client/third-party-licenses/* sdk/python/third-party-licenses/
# Native build outputs staged inside package directory:
cp <build-release-dir>/libuat_ffi.so sdk/python/uat/libuat_ffi.so
cp <build-release-dir>/uat-worker sdk/python/uat/uat-worker
chmod 755 sdk/python/uat/libuat_ffi.so sdk/python/uat/uat-worker
# Never copy root LICENSE into sdk/python.
```

`pyproject.toml` fields for packaging owner (tested with real hatchling 1.33.0 in `/tmp`):

```toml
[build-system]
requires = ["hatchling==1.33.0"]
build-backend = "hatchling.build"

[project]
name = "<non-colliding-name>"
version = "<version>"
requires-python = ">=3.11"
readme = "README.md"
license = "MIT OR Apache-2.0"
license-files = ["LICENSE-MIT", "LICENSE-APACHE", "third-party-licenses/*"]
```

Plus wheel config to put `.so` and `uat-worker` inside `uat/` and mark wheel non-pure with a `manylinux_*` tag (packaging thread used a `hatch_build.py` `BuildHookInterface` hook setting `build_data["pure_python"] = False` and `build_data["tag"]`; prefer manylinux container build + `auditwheel repair` and verify final tag is `manylinux_*`, never `py3-none-any`). Keep `license-files` as the flat glob `"third-party-licenses/*"`: hatchling calls `glob.glob` without `recursive=True`, so `third-party-licenses/**/*` drops flat files (verified in tests). Run `python3 sdk/licenses/verify_sdk_licenses.py <dist>.whl` and sdist check in release CI. Note: `auditwheel` does not add these license texts and adds no SBOM when nothing external is grafted (packaging thread msg 158).

### Node native package (`node-native` bundle)

Stage into `sdk/typescript/` (or staging dir):

```sh
cp sdk/licenses/generated/node-native/LICENSE-MIT sdk/typescript/LICENSE-MIT
cp sdk/licenses/generated/node-native/LICENSE-APACHE sdk/typescript/LICENSE-APACHE
mkdir -p sdk/typescript/THIRD_PARTY_LICENSES
cp sdk/licenses/generated/node-native/third-party-licenses/* sdk/typescript/THIRD_PARTY_LICENSES/
```

`package.json` `"files"`: `["dist", "README.md", "LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_LICENSES"]`. Do not put `LICENSE` (MITNC) or `LICENSE.md` in package root — npm force-includes it even with `files`. Use `npm pack --pack-destination <outside-dir>` (packing inside package dir can self-include an earlier `.tgz`). Run pre-pack `--kind npm-tree` and post-pack `--kind npm-tarball` verification.

### C/C++ archive (`worker-and-client` bundle)

Stage prefix:

```sh
mkdir -p <stage>/include/uat <stage>/lib <stage>/licenses
cp sdk/uat-ffi/include/uat.h <stage>/include/uat.h
cp sdk/cpp/include/uat/uat.hpp <stage>/include/uat/uat.hpp
cp <build-release-dir>/libuat_ffi.so <stage>/lib/libuat_ffi.so
cp <build-release-dir>/uat-worker <stage>/lib/uat-worker
chmod 755 <stage>/lib/libuat_ffi.so <stage>/lib/uat-worker
cp sdk/licenses/generated/worker-and-client/LICENSE-MIT <stage>/licenses/LICENSE-MIT
cp sdk/licenses/generated/worker-and-client/LICENSE-APACHE <stage>/licenses/LICENSE-APACHE
cp sdk/licenses/generated/worker-and-client/third-party-licenses/* <stage>/licenses/
# Verify on prefix before tar, and on final tar after tar:
python3 sdk/licenses/verify_sdk_licenses.py <stage> --kind c-prefix
python3 sdk/licenses/verify_sdk_licenses.py <archive>.tar.gz --kind c-archive
tar -tvf <archive>.tar.gz | head -50
```

Keep `uat-worker` in `lib/` beside `libuat_ffi.so` (`lib.rs:124` uses `canonicalize()?.with_file_name("uat-worker")`). Keep asset names outside CLI `uat-*` namespace used by `scripts/update-package-metadata.py`.

## 6. Negative tests performed and verified

All default offline tests pass (`Ran 15 tests` with 4 generator tests skipped in default run, 11 offline test methods run, `OK`), and the full `--generator` run passed (`Ran 15 tests`, `OK`) including fresh network fetch of all pinned sources into an empty cache producing byte-identical bundles to checked-in `generated/`. `PYTHONHASHSEED=1` vs `PYTHONHASHSEED=424242` offline runs in different output directories produced byte-identical trees (`diff -r` clean).

Negative classes verified to FAIL verification:
1. **Omission sweep:** for every distinct required notice hash in `worker-and-client` (>130 distinct hashes), removing all files carrying that hash AND removing their `License-File` metadata lines so metadata is internally consistent still fails. Removing one duplicate filename also fails strict `python-tree`. Removing `node-addon-api` from Node package fails `--bundle auto` and passing `worker-and-client` for a Node package fails profile check.
2. **MITNC intrusion negatives:**
   - real root MITNC `LICENSE` placed at `LICENSE` in npm/C staging, in `.dist-info/licenses/LICENSE` in wheel -> fails.
   - real root MITNC `LICENSE` renamed to an ordinary license `.txt` filename with matching `License-File` metadata -> fails on content hash and markers.
   - MITNC strings inside a binary file (`uat-worker`) -> fails binary byte scan.
   - `package.json` `license = "LicenseRef-MITNC-1.0"` or wheel `License-Expression: LicenseRef-MITNC-1.0` -> fails.
   - bare `LICENSE` with non-MITNC MIT text -> fails bare-name guard.
3. **Native layout negatives:** missing `uat-worker`, `uat-worker` in `uat/bin` instead of beside `.so`, non-executable `uat-worker` (`0644`), `uat.node` without sibling `libuat_ffi.so`, `uat-worker` in npm `bin`, `client-only` misuse without explicit inspection flag or with `uat-worker` present.
4. **Python metadata/glob negatives:** missing `License-File` line for present file, dangling `License-File`, `..` in `License-File`, `Metadata-Version: 2.1`, missing `license-files` in `pyproject.toml`, `license-files = ["LICENSE*"]`, `third-party-licenses/**/*` (fails non-recursive glob selection), wrong `project.license`.
5. **npm pre-pack simulation negatives:** `files = ["dist"]` and `files = ["dist", "THIRD_PARTY_LICENSES"]` fail pre-pack simulation.
6. **Merged notices negatives:** removing `option-ext` trait/impl source lines or `Joshua E. Hill` copyright line from a merged notices file fails marker checks.
7. **Lock/source integrity negatives:** lock `manifest_sha256` mismatch exits `2`; tampered lock file hash fails verification; tampered byte in content-addressed `--cache` file fails closed with `SHA-256` mismatch (offline); empty cache in `--offline` fails closed; fake sysroot toolchain file fails toolchain checksum pin; `manifest.json` inline literal blocks have self-checked sha256s.

### Real external tool integration tests run in `/tmp` (all expectations met)

Ran real `npm pack` (npm 11.21.3) and real hatchling 1.33.0 PEP 517 `build_wheel`/`build_sdist` in `/tmp` (nothing staged inside `sdk/python` or `sdk/typescript` in repo):
- Clean npm staging dir -> pre-pack PASS -> real `npm pack` tarball -> tarball verify PASS.
- Real `npm pack` with root MITNC `LICENSE` -> real tarball contains `package/LICENSE` (confirmed via tar listing) -> verifier FAILS on real tarball; pre-pack check also FAILS.
- Clean Python staging dir -> pre-build PASS -> real hatchling 1.33.0 wheel (`py3-none-linux_x86_64.whl`, `uat/libuat_ffi.so`, `uat/uat-worker`, 138 `third-party-licenses` files in `.dist-info/licenses/`, all listed in `License-File`) -> PASS; real hatchling sdist -> PASS.
- Real hatchling wheel built with `license-files = ["LICENSE-MIT", "LICENSE-APACHE"]` (omitting third-party) -> verifier FAILS on real wheel.
- Real hatchling wheel built with `license-files = ["LICENSE*"]` and bare root MITNC `LICENSE` in staging -> confirmed hatchling packs `.dist-info/licenses/LICENSE` (bare MITNC license inside real wheel!) -> pre-build check FAILS and real wheel check FAILS.

## 7. Differences from the final release build (explicit)

| Dimension | This audited baseline | Expected final release build / impact |
| --- | --- | --- |
| Source tree / capture | Base `2f1d243d8890df279767d73c58135a5b9de203dc` + capture `cap_01a2cb736d72774b9ba7e87f39b90d72` (ELF/map build). The 186-crate target graph was re-verified on capture `cap_01a2cb9e4f7072b699b4bf6d3b7380a7` (`sdk/uat-ffi/Cargo.toml` sha256 `093d6371...`; `set_sha256` `04d8ace6...`). | Re-verify the final manifest, lockfile and package layouts against the audited baseline. Never include scratch transfer files in release packages. |
| `Cargo.lock` | The audited lockfile was seeded from the root lockfile and resolved offline; its SHA-256 is `f320b115a51297da92718b4f082c2e6ddd86202368fdcafe600a42490e628c1e`. The same lockfile is included in the SDK candidate. | Enforce `--locked` for release builds. If the lockfile changes any crate version, re-run the target graph check, compare `target_candidate_set_sha256` / selected versions, and update `manifest.json` pins and notices before release. |
| Rust toolchain / sysroot | `rustc 1.101.0 (4fe83d837 2026-12-22)`, commit `4fe83d837d4fb63f0c49e9bf5c74ea07cb8ced25`, LLVM `23.1.8`; `COPYRIGHT-library.html` sha256 `6ff267b906703be75054cd9148037ad347f3afa78f189108e60bd9933a0e3766`, `Unicode-3.0.txt` sha256 `f5062c9a...`. | Release CI must build with this exact toolchain (or re-pin sysroot `toolchain_doc` hashes and review changed sysroot attributions for the release toolchain — generator deliberately fails closed on toolchain mismatch on empty cache). Once cached in `--cache`, toolchain files are reused offline by sha256. |
| Target / native platform | Only `x86_64-unknown-linux-gnu` glibc. Built natively on Debian 13 (max symbol `GLIBC_2.39`); release profile default (no LTO, default `codegen-units`; `strip` applied only on test copies for size measurement). `DT_NEEDED` verified only system libs (`libgcc_s`, `libm`, `libc`, `ld-linux`; client has no `libm`). | Release builds targeting lower glibc via manylinux container or `cargo-zigbuild` (e.g. `2.27`/`2.38`), `strip`, or LTO do not change dependency license text bodies, and LTO/inlining only changes exact `.rlib` member counts (our notices use 186-crate superset so remain valid). Still run `readelf -d`/`auditwheel show` in release CI to confirm `DT_NEEDED` did not gain non-system libraries. macOS, Windows, musl, aarch64 were **not** audited and need separate target manifests and license sets (`windows-sys`, platform asm/crypto crates differ). |
| Package metadata & versions | `uat-ffi` is an internal crate. The Python distribution is `uat-sdk`. The Node package is marked private to prevent registry publication. | Run the verifier on the **actual release wheels, sdists, npm tarballs, and C archives**. |

## 8. Professional judgment items summary (full text in manifest and index)

- **LR-01:** MPL-2.0 `option-ext` retained (per project decision); monomorphized/inlined via `dirs-sys` despite 0 rlib members in release map. Included MPL `LICENSE.txt` and byte-identical source files; counsel must confirm §3.1/§3.2(a) source-offer adequacy, Exhibit A/notice placement, Larger Work terms (§3.3), and package `License-Expression` metadata interplay.
- LR-02. `eventsource-stream` 0.2.3 declares `MIT OR Apache-2.0` in [its README](https://github.com/jpopesculian/eventsource-stream/tree/3d46f1c758f9ee4681e9da0427556d24c53f9c01) and Cargo metadata. The SDK selects Apache-2.0 for this unmodified crate, includes `LICENSE-APACHE` and credits its author separately. The crate has no `NOTICE` file.
- **LR-03:** `zmij` 1.0.23 MIT `LICENSE-MIT` lacks copyright line; port of Victor Zverovich C++ (`Copyright (c) 2025 Victor Zverovich`), Cargo author David Tolnay, and `yy` citation (YaoYuan 2020) attributions included from pinned upstream files; counsel confirm wording and `yy` attribution necessity.
- **LR-04:** 10 non-SPDX `/` strings (`brotli-decompressor` `BSD-3-Clause/MIT` selected BSD branch flagged; `fnv` and 8 `MIT/Apache-2.0` normalized to `MIT OR Apache-2.0`); counsel confirm.
- LR-05. AWS-LC expressly selects the BSD option for Jitter Entropy. Keep its full license, disclaimer and source credits including Joshua E. Hill. GPLv2 is an alternative.
- **LR-06:** `crossbeam-channel` `LICENSE-THIRD-PARTY` omitted by default for binary builds (examples/tests only) with working policy toggle; counsel review if source/vendor trees are ever shipped.
- LR-07. UAT offers `MIT OR Apache-2.0`. When distributing modified files under Apache-2.0, mark changes in those files under §4(b). Apache-2.0 does not require distributing source with binaries.
- **LR-08:** `object` 0.39.1 (`library/Cargo.lock`) vs 0.40.0 (`COPYRIGHT-library.html`) discrepancy resolved as byte-identical `LICENSE-MIT`; `COPYRIGHT-library.html` verbatim extract includes Fuchsia-only path attribution (harmless extra); toolchain upgrades require re-pinning.
