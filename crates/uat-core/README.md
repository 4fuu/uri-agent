# uat-core

`uat-core` is the library crate for [UAT](https://github.com/4fuu/uri-agent): the
model backends and failure taxonomy, tool/plugin registry, `code_exec` script
runner, MCP client modules, and durable session/agent runtime.

## License

`uat-core` is dual-licensed under either of:

- Apache License, Version 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE))
- MIT license ([`LICENSE-MIT`](LICENSE-MIT))

at your option (`MIT OR Apache-2.0`).

This is different from the root `uat` package in this repository, which builds
the `uat` CLI binary and is licensed under MITNC-1.0. Depend on `uat-core` (and
`use uat_core::...`) to embed the library under permissive terms.

## Using it

The library enables no optional features by default. Only `retrieval` requires `libzvec_c_api`.
See the repository's [library guide](https://github.com/4fuu/uri-agent/blob/main/docs/library.md)
for Cargo features and
`CodeExecRunner`, `DirectModelBuilder`, and `AgentHostBuilder` examples.

`uat-core` is not published to crates.io (`publish = false`); depend on it via
git with a tag or commit and pin your `Cargo.lock`. Both `uat-core` and the `uat`
CLI package share the same `YYYY.MDD.REVISION` version number.
