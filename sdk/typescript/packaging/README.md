# Private Linux x86_64 Node candidate packaging

This directory contains a local-only packaging flow for the private
`@uat/node` candidate. It builds directly from the current
`sdk/typescript` source and a supplied matching native pair
(`libuat_ffi.so` and `uat-worker`), then verifies a fresh offline installation.
It never runs Cargo, edits the checkout, downloads native inputs, or publishes.
`build.sh` is not used because it embeds an absolute debug-library rpath.

## Build and pack

From the repository root, with Linux x86_64, Node.js 26.15.x and matching
headers, npm, Python 3.12+, a C++17 compiler, GNU binutils and `sha256sum`:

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
with `sdk/licenses/verify_sdk_licenses.py`, audits ELF loader settings, and
runs actual `npm pack` into an outside `artifacts/` directory. Input hashes are
recorded in `provenance/input-SHA256SUMS` for review; no source-package or
binary hash is pinned.

The package is `private: true`, ESM-only, Linux/x64/glibc-only, has no runtime
dependencies, install scripts or public worker `bin`, and includes both
first-party licenses plus the complete flat `node-native` third-party bundle.
The addon uses `RUNPATH=$ORIGIN`, `NODELETE` and basename-only dynamic
dependencies; the reused Rust binaries are not rebuilt, stripped or changed.

## Verify the packed tarball offline

```sh
python3 sdk/typescript/packaging/verify_install.py \
  --tarball /tmp/uat-node-local-build-1/artifacts/uat-node-*.tgz \
  --build-dir /tmp/uat-node-local-build-1 \
  --output /tmp/uat-node-local-consumer-1
```

The consumer directory must not exist. The script creates a fresh private
consumer with empty `HOME`/npm cache, an unreachable registry, no loader/source
overrides and real `node_modules` installation (`npm install --offline
--ignore-scripts --no-audit --no-fund`). It then runs the license verifier and
ELF audit on the installed tree, checks that `/proc/self/maps` maps the
installed sibling library and the spawned worker executable is the installed
sibling (`loader-smoke.mjs`, which also opens and closes a real session), runs
the unmodified `offline.mjs` and `session.mjs` loopback fixtures against the
packed package, and type-checks `consumer.mts` with the builder's TypeScript.
No provider credentials or network service are required. If the build directory
is not supplied, pass `--tsc /path/to/typescript/bin/tsc`; an offline consumer
does not contain a compiler.

The existing license checks can also be run directly:

```sh
python3 sdk/licenses/verify_sdk_licenses.py \
  /tmp/uat-node-local-build-1/artifacts/uat-node-*.tgz \
  --kind npm-tarball --bundle node-native
python3 sdk/licenses/test_license_materials.py
```

## Files

- `build_package.py`: stage, build, audit, license-verify and `npm pack`.
- `audit_package.py`: private metadata, sibling native layout, `$ORIGIN`
  RUNPATH, basename-only `DT_NEEDED`, architecture, permissions and symbol-floor
  checks (<= glibc 2.39; <= GLIBCXX_3.4.30 and CXXABI_1.3.9 for the addon).
- `verify_install.py`, `loader-smoke.mjs`, `consumer.mts`: isolated offline
  installation, relative loading and real-session fixtures, and external type
  resolution checks.
- `package.json`, `PACKAGE-README.md`: packed package metadata and installed
  README.

This flow provides local candidate packaging evidence only. Independent review
of the session binding, lifecycle fixes, relocations and license judgments
remains separate. Do not commit generated outputs, publish, or treat the
candidate as a release.
