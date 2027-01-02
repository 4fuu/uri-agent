# Node SDK packaging

This directory builds a host-specific **`@4fu/uat-sdk`** package from
`sdk/typescript` and a supplied matching native pair, then verifies a fresh
offline installation. Supported build hosts are Linux x86_64 (glibc 2.39+),
macOS 14+ on Apple Silicon, and Windows x64 with MSVC.
It never runs Cargo, edits the checkout, downloads native inputs, or publishes.
`build.sh` is not used because it embeds an absolute debug-library rpath.

## Build and pack

From the repository root, use Node.js >=26.15.1 <27 and matching headers, npm,
Python 3.12+ and a C++17 compiler. Linux additionally needs GNU binutils;
macOS needs Xcode command-line tools; Windows needs an x64 MSVC developer
environment and matching `node.lib` (pass `--node-include` for its headers):

```sh
python3 sdk/typescript/packaging/build_package.py \
  --native-dir /path/to/matching/native/release \
  --output /tmp/uat-node-local-build-1
```

`--output` must not exist. Defaults select the current `sdk/typescript` source,
`sdk/uat-ffi/include/uat.h` and `sdk/licenses`; `--source`, `--ffi-include`,
`--licenses` and `--node-include` can override them. `CXX` selects the C++
compiler. The builder copies the five build inputs into `source/`, runs
`npm ci` using the unchanged lockfile (installing build-only dev dependencies;
network is used only if the npm cache is cold), compiles TypeScript and the
addon against the staged sibling library, stages the `node-native` license
bundle, checks bundle `SHA256SUMS`, verifies the staged tree and packed tarball
with `sdk/licenses/verify_sdk_licenses.py`, audits host loader settings, and
runs actual `npm pack` into an outside `artifacts/` directory. Input hashes are
recorded in `provenance/input-SHA256SUMS` for review; no source-package or
binary hash is pinned.

The distribution is ESM-only (the source development package is private),
with no runtime dependencies, install scripts or
public worker `bin`. It includes both first-party licenses and `node-native`
notices. Linux uses `RUNPATH=$ORIGIN`, `NODELETE` and basename-only dependencies;
macOS uses `@loader_path` with `@rpath/libuat_ffi.dylib`; Windows links the
supplied `uat_ffi.dll.lib` and loads the sibling DLL. Native inputs are not
rebuilt or stripped. On macOS supply a correctly signed library whose install
name is `@rpath/libuat_ffi.dylib` (the candidate workflow prepares it).

### Universal release layout

The npm/GitHub release artifact is **`4fu-uat-sdk-<version>.tgz`**, containing
`dist/index.js`, `dist/index.d.ts`, and all three native directories:

- `dist/linux-x64/{uat.node,libuat_ffi.so,uat-worker}`
- `dist/darwin-arm64/{uat.node,libuat_ffi.dylib,uat-worker}`
- `dist/win32-x64/{uat.node,uat_ffi.dll,uat-worker.exe}`

The loader selects by `process.platform` and `process.arch`. `build_package.py`
produces a **single-host flat `dist/`** package for tests. The Linux release
runner uses `combine.py` to assemble the three tested host archives, requiring
identical shared wrapper/metadata/notices, then packs and license-verifies the
universal tarball. The workflow installs that same combined tarball on all three
hosts. See [SDK build and publication](../../../.github/workflows/sdk-candidate.md)
for the `npm-universal` artifact, npm/PyPI publication and regular `sdk-v`
GitHub releases. Python publishes wheels only, not the local wrapper sdist.
These local commands never publish.

## Verify the packed tarball offline

```sh
python3 sdk/typescript/packaging/verify_install.py \
  --tarball /tmp/uat-node-local-build-1/artifacts/4fu-uat-sdk-*.tgz \
  --build-dir /tmp/uat-node-local-build-1 \
  --output /tmp/uat-node-local-consumer-1
```

The consumer directory must not exist. The script creates a fresh private
consumer with empty `HOME`/npm cache, an unreachable registry, no loader/source
overrides and real `node_modules` installation (`npm install --offline
--ignore-scripts --no-audit --no-fund`). It then runs the license verifier and
host loader audit on the installed tree, opens/closes a real v2 session with
`loader-smoke.mjs` (Linux additionally checks `/proc/self/maps` and the installed
worker executable), runs `agent-smoke.mjs` (v3 `startAgentTurn` and
`openAgentSession` with tool approval against a loopback provider), runs
the unmodified `offline.mjs` and `session.mjs` loopback fixtures against the
packed package, and type-checks `consumer.mts` (v1, v2, v3, v3 task-queue and
offline-management types) with the
builder's TypeScript.
No provider credentials or network service are required. If the build directory
is not supplied, pass `--tsc /path/to/typescript/bin/tsc`; an offline consumer
does not contain a compiler.

The existing license checks can also be run directly:

```sh
python3 sdk/licenses/verify_sdk_licenses.py \
  /tmp/uat-node-local-build-1/artifacts/4fu-uat-sdk-*.tgz \
  --kind npm-tarball --bundle node-native
python3 sdk/licenses/test_license_materials.py
```

## Files

- `build_package.py`: stage, build, audit, license-verify and `npm pack`.
- `audit_package.py`: metadata and flat/universal layout; host loader checks
  with `otool` on macOS or `dumpbin` on Windows. Linux additionally checks ELF
  architecture, permissions, `$ORIGIN` RUNPATH, `DT_NEEDED` and symbol ceilings
  (glibc 2.39; GLIBCXX_3.4.30 and CXXABI_1.3.9 for the addon).
- `verify_install.py`, `loader-smoke.mjs`, `agent-smoke.mjs`, `consumer.mts`:
  isolated offline installation, relative loading, real v2 and v3 session
  fixtures, and external type resolution checks.
- `package.json`, `PACKAGE-README.md`: packed package metadata and installed
  README.

Local packaging evidence does not certify publication or compatibility with
every supported baseline. Keep the Linux-only debug/lifecycle/`LD_PRELOAD`
fault suite in the [developer guide](../README.md#linux-developer-checks)
separate from host-aware installed-package tests. Do not commit generated
outputs; audit final native dependencies and license coverage before release.
