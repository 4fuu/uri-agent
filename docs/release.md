# Release

UAT versions use a calendar form `YYYY.MDD.REVISION`, for example
`2026.1030.0`. Both workspace packages (`uat` CLI under MITNC-1.0 and `uat-core`
library under MIT OR Apache-2.0) share the same version number; the version,
tag, release assets, Formula, and Scoop manifest must all agree.

## Preconditions

- `main` is green with `cargo fmt --all -- --check`, `cargo check --workspace --all-targets --all-features`, and `cargo test --workspace`.
- The version matches the Asia/Hong_Kong date prefix used by the release
  workflow.
- The tag points at the exact commit being released.
- Retrieval assets are staged for every target by
  `scripts/prepare-retrieval-assets.py`.

## Workflow

1. Run `python3 scripts/set-version.py <YYYY.MDD.REVISION>` to update the
   version in both `Cargo.toml` (`uat`) and `crates/uat-core/Cargo.toml`
   (`uat-core`) and synchronize `Cargo.lock`.
2. Run the local verification commands from [Development](development.md).
3. Commit the version change (`release: prepare v<version>`) and push to `main`.
4. Run the `Release` GitHub workflow (`workflow_dispatch`) from `main`:
   `gh workflow run Release --ref main`. The workflow validates the version,
   runs workspace fmt/clippy/tests and builds for all release targets. Its
   `release` job runs `scripts/update-package-metadata.py` to commit updated
   Formula and Scoop manifests to `main`, then creates tag `v<version>` and the
   GitHub Release (or updates an existing release for that version).
5. The workflow's `smoke-installers` job tests the Linux installer, Homebrew
   formula, and Scoop manifest against the published release.

Do not move a published tag. If a release is wrong, publish a new revision.

## Assets

Each archive contains:

- the `uat` executable (or `uat.exe`), built with `--package uat` and licensed
  under MITNC-1.0;
- `LICENSE` (MITNC-1.0 for the CLI) plus `LICENSE-MIT` and `LICENSE-APACHE` (for
  the statically linked `uat-core` library);
- `libzvec_c_api` for the platform;
- the embedding model under `retrieval/models/potion-code-16M-v2/`;
- the Jieba dictionary files under `retrieval/jieba/`.

The Linux installer verifies SHA256SUMS and requires those files. The Homebrew
and Scoop installers use the same archive contents. UAT never downloads these
assets at runtime; semantic search reads them from the installation directory.

## Compatibility

Versions before the text-only migration used the URI/protocol interface. That
implementation remains on `legacy/uri-protocol`; its last version is
`2026.1030.0`. Current releases ship the `uat` binary (MITNC-1.0) with the
traditional tool form, and the workspace package `uat-core` (MIT OR Apache-2.0)
is consumable as a Rust library via git tags or commits (`publish = false`).

Release archives and installers always build the root package `uat` with
default Cargo features (`default = ["cli", "retrieval"]`), so library feature
additions do not change release archive contents, `libzvec_c_api` staging, or
installer requirements. Library consumers depending on `uat-core` with
`default-features = false` can omit `retrieval` and avoid linking
`libzvec_c_api`; CI's `library` job (`scripts/check-library-features.sh`)
checks `uat-core` feature isolation and external consumer fixtures on every
change.

Because package versions follow calendar numbering (`2026.1216.0`), Cargo
treats the year as the semver major version and month/day as minor/patch.
Library consumers are advised in [Library](library.md) to pin an exact `tag` or
`rev` rather than a semver range. Keep `zvec-rust` and `zvec-rust-sys` pins in
sync with `ZVEC_VERSION` in `scripts/prepare-retrieval-assets.py` so default
release builds keep linking the exact bundled native library.
