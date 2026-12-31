# Build and publish the SDKs

[SDK build and test](sdk-candidate.yml) builds packages with read-only permissions. It runs independently of the [CLI release](../../docs/release.md). Keep the calendar version in `sdk/python/pyproject.toml` and `sdk/typescript/packaging/package.json` identical. Use a fresh revision for every release.

```sh
gh workflow run sdk-candidate.yml --ref main
gh run download RUN_ID -D artifacts
```

Use the successful run for the exact `main` revision being released. Download its artifacts within seven days. Keep the inner archives intact because the outer ZIP does not preserve Unix permissions.

| Artifact | Release files |
| --- | --- |
| `sdk-x86_64-unknown-linux-gnu` | manylinux 2.39 x86_64 wheel, Linux C/C++ archive and checksum |
| `sdk-aarch64-apple-darwin` | macOS 14+ arm64 wheel, macOS C/C++ archive and checksum |
| `sdk-x86_64-pc-windows-msvc` | Windows x64 wheel, MSVC C/C++ archive and checksum |
| `npm-universal` | One `@4fu/uat-sdk` tarball containing all three native builds |

Each runner checks the compiler, sysroot notices, SDK manifest, lockfile and target dependencies against the [license baseline](../../sdk/licenses/README.md) before compiling the library and worker together with `--locked --offline`. Review changes to these inputs and regenerate notices before updating pins. The `provenance` directory records the source, runner, tools and dependency graph. Linux also checks dynamic libraries and glibc symbol versions and runs `auditwheel repair`.

Each host compiles C and C++ consumers from the extracted archive and tests an installed Python wheel and Node package against a loopback provider. The final three install jobs repeat Node session and TypeScript checks against the **same combined tarball**. Keep single-platform npm tarballs and the wrapper-only Python source archive as build inputs only.

## Publish the verified files

1. Create a regular GitHub release named `sdk-vVERSION` at the tested revision with `--latest=false` to preserve the CLI installer target. Include the files above and `SHA256SUMS`. Check the files downloaded from the release against the build artifacts.
2. Publish the `npm-universal` tarball with `npm publish ./4fu-uat-sdk-VERSION.tgz --access public --ignore-scripts`. Verify the registry integrity digest and install from npm in an empty directory.
3. Configure PyPI Trusted Publishing for `uat-sdk`, repository `4fuu/uri-agent`, workflow `sdk-pypi.yml`, environment `release`. Run `gh workflow run sdk-pypi.yml --ref main -f run_id=RUN_ID`. The [publisher](sdk-pypi.yml) compares the three wheels with the GitHub release before requesting publication. Check all three registry digests and install `uat-sdk` in a clean virtual environment.
