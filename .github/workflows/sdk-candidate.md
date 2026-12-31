# Linux SDK build and test

[`sdk-candidate.yml`](sdk-candidate.yml) is a **manual, CI-artifact-only**
workflow, separate from the CLI [release process](../../docs/release.md).
It neither approves a release nor publishes packages. It has only
`contents: read`, does not retain checkout credentials, and contains no package
upload, tag/release creation, version rewrite, git mutation or production step.
All three language packages use the same native library and worker build.

## Run and inspect

First integrate and commit the reviewed SDK, its standalone lockfile, generated
license materials and required core changes on the selected ref. GitHub cannot
build recovered files that exist only in someone's working tree. The workflow
must also be registered on the default branch for GitHub's manual dispatch UI.
Then select **SDK build and test** in Actions, or run:

```sh
gh workflow run sdk-candidate.yml --ref <reviewed-ref>
```

After all checks succeed, download the run's
`libuat-sdk-candidate-linux-x86_64-<sha>-<run>-<attempt>` artifact. Its seven-day
retention is for review, not a permanent distribution channel. It contains only:

- Python wheel, wrapper sdist and their `python/SHA256SUMS`;
- C/C++ archive and its checksum sidecar under `cpp/`;
- [Node tarball](../../sdk/typescript/packaging/README.md), checksum and build input hashes under `node/`;
- compiler, Cargo, rustup, Python/build-package, C/linker/CMake, runner image and
  glibc versions; source/workflow revisions and run URL; pinned input/native
  checksums; target dependency listing; and both ELFs' dynamic dependencies and
  symbol-version reports under `provenance/`.

The raw native pair is inside the wheel, Node tarball and C/C++ archive, not uploaded as an
unlicensed standalone pair. Unpacked staging trees, source checkout, credentials,
session databases, build caches and scratch transfer files are not uploaded.
Use the wheel or tar archive for installation: GitHub's outer artifact ZIP is
only a transport, not the installed prefix or a promise to preserve Unix modes.

## Build and audit boundaries

- Native build: `ubuntu-24.04`, `x86_64-unknown-linux-gnu`, release profile,
  `--lib --bin uat-worker` in the same Cargo invocation using the SDK manifest
  and **`--locked --offline`**. An explicit locked fetch warms dependencies first.
  No root CLI package, retrieval assets, stripping or manylinux repair is used.
- Rust acquisition: runner-provided rustup downloads **1.101.0** from
  `https://static.rust-lang.org`, including `rust-docs`. The compiler must report
  commit `4fe83d837d4fb63f0c49e9bf5c74ea07cb8ced25`, LLVM `23.1.8`, and the
  audited version/host. All three sysroot notice files are hash-checked directly
  against `sdk/licenses/manifest.json`; unavailable or mismatching inputs fail
  closed. The orb's installed toolchain having a `stable` alias does not establish
  how a fresh runner obtains the audited compiler.
- SDK manifest and lockfile hashes must match the license baseline. The resolved
  normal target dependency set must exactly match the manifest's audited crates;
  host proc-macro subtrees and build dependencies are excluded from this target
  attribution comparison. This is not a fresh legal or supply-chain audit.
  Dependency/license conclusions apply **only to matching pinned inputs**.
  Changes to dependencies, features, target, compiler/sysroot or native vendoring
  require re-audit and updated authoritative materials, not bypassing the gates.
- Python uses system Python **3.12** plus the exact versions in
  `sdk/python/requirements-build.txt`. The `uat-sdk` wheel uses PEP 440 alpha numbering.
- Node 26.15.1 builds the addon. CI installs the tarball offline in a fresh directory,
  verifies the loaded native pair, runs loopback sessions and checks external TypeScript types.
  The C/C++ archive uses the same alpha version as the Node tarball.
- Packaging uses the existing allowlisted Python, Node and C/C++ scripts. They verify
  staged and final package licenses. CI also runs the offline license suite and
  bundle checksums, Python source-wrapper suite, C/C++ staging negatives and
  relocated archive consumers, and an isolated installed-wheel loopback test
  with no package index, provider credentials or loader/source overrides.
  The license generator's online source-fetch tests are not run.
- This is a **glibc 2.39 candidate**, not manylinux or an older-glibc guarantee.
  Both ELF reports are retained; unexpected dynamic dependencies or GLIBC symbol
  requirements above 2.39 fail. A lower observed maximum alone does not certify
  older hosts. The Linux kernel/process/filesystem requirements in the
  [Python SDK documentation](../../sdk/python/README.md) still apply.

The hosted runner image, apt package revisions, Python patch release and rustup
bootstrap are recorded, not made immutable by this workflow. Python requirements
are version-pinned but are not a hash-locked wheelhouse. Packaging is deterministic
for matching inputs/tooling; this is not proof of reproducible native compilation,
a signed provenance attestation, multi-platform support or legal approval.
Counsel review items and remaining publication gates in the
[SDK license materials](../../sdk/licenses/README.md) remain open.

## Local validation versus hosted CI

Syntax checking and local runs of the scripts cannot establish Actions runner
availability, official toolchain download/component integrity, apt/index
availability, Python 3.12 behavior on the hosted image, action execution or
artifact-upload permissions. A manually dispatched run on the integrated commit
is still required. Do not interpret checks against a reused orb-native pair as
proof that a fresh hosted release build succeeded.
