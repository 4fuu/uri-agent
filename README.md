<p align="center">
  <img src="docs/assets/logo.svg" width="420" alt="UAT logo">
</p>

# UAT

[English](README.md) | [简体中文](README.zh-CN.md)

[![Library license: MIT OR Apache-2.0](https://img.shields.io/badge/library-MIT%20OR%20Apache--2.0-blue.svg)](crates/uat-core/README.md) [![CLI license: MITNC-1.0](https://img.shields.io/badge/CLI-MITNC--1.0-red.svg)](LICENSE)

UAT is a small, script-composable coding agent. It combines traditional file and
shell tools with JavaScript `code_exec`, durable notes, semantic search, MCP
modules, and text-first CLI, HTTP, and ACP interfaces. Sessions can run locally
or on an allocator-created remote executor. Replies and events are text;
callers own file and process composition.

> [!NOTE]
> The previous URI/protocol implementation is preserved on the
> [`legacy/uri-protocol`](https://github.com/4fuu/uri-agent/tree/legacy/uri-protocol)
> branch. Its last version is `2026.1030.0`; that version was a coding agent
> with a terminal UI.

## Features

- **Script-composable tool loop.** Traditional file, shell, `grep`,
  `semantic_search`, and notes tools stay flat, while `code_exec` combines them
  with native modules such as
  `github.search_issues({ query: "crash" })`. `tool_search` and the script-only
  `tool_describe` expose signatures on demand; only `text(...)`, `print`, and
  returned values reach the model.
- **Durable session state.** SQLite preserves transcripts, notes, pending
  input, archive state, and frozen project context. Context rollover starts a
  fresh window without summarizing old turns; the script-only `context` module
  recovers exact records through stable IDs, anchors, pagination, and
  exact/semantic/hybrid search.
- **Multiple sessions and steering.** One process can host independent sessions.
  Scripts can queue or steer messages between online sessions and archive or
  restore another open session.
- **MCP as native modules.** Configured servers become script modules instead of
  direct model tools. UAT supports resources, prompts, tasks, subscriptions,
  MRTR input requests, progress notifications, and OAuth for remote servers.
- **Text-first integration.** CLI, HTTP, and ACP accept text and image prompts.
  `--jsonl`, HTTP event routes, and SSE expose complete persisted events for
  `grep`, `jq`, or another agent to filter; the HTTP API accepts an
  administrator token or scoped API tokens, and its configuration routes can
  update settings, credentials, Agent Environment, and MCP servers.
- **Local or allocator-created remote sessions.** A session can run its workspace
  tools on one executor over an outbound WSS connection. An allocator starts the
  executor and decides its cwd; each executor serves one session and keeps the
  cwd in memory. The allocator is a script adapter, and UAT does not expose its
  machines.

## Quick start

1. Install UAT with [Homebrew, Scoop, or the Linux installer](docs/installation.md).
2. Set a provider credential and run one turn:

```bash
export DEEPSEEK_API_KEY=...
uat -x "summarize this repository"
```

The final reply goes to stdout and progress goes to stderr. See
[Configuration](docs/configuration.md#choosing-a-model) for other providers and
credential sources.

## Interfaces

| Command | Use it for | Details |
| --- | --- | --- |
| `uat -x`, `uat` | One-shot turns, a line REPL, images, and JSONL event output | [CLI entry modes](docs/sessions.md#cli-entry-modes) |
| `uat serve` | HTTP access for scripts and services, multiple sessions, steering, and the configuration API | [Sessions and HTTP](docs/sessions.md#http-ingress) |
| `uat acp` | ACP v1/v2 over stdio for editors and other clients | [ACP sessions](docs/sessions.md#acp-sessions) |
| `uat executor`, `uat allocator` | Remote tools on an allocator-created executor and the allocator WSS bridge | [Allocators and executors](docs/executors.md) |

Direct tools keep flat names such as `read("src/main.rs")`. Script-only tools
are native modules such as `sessions.list()` or
`github.search_issues({ query: "crash" })`; `tool_search` and the script-only
`tool_describe` expose their signatures. See [Tools](docs/tools.md) for the full
contract.

## Use as a Rust library

Embed UAT in another Rust project via the `uat-core` crate (`use uat_core::...`)
and Cargo features:

```toml
uat-core = { git = "https://github.com/4fuu/uri-agent", tag = "v2026.1230.1", features = ["agent", "code-exec"] }
```

- `uat-core` enables no optional features by default. The base library provides tool/plugin composition, the `ModelBackend` trait, and context metering.
- `code-exec` adds `CodeExecRunner` and the `code_exec` tool; `model` adds
  `DirectModelBuilder` and `ModelFailureKind`; `agent` adds `AgentHostBuilder`
  and `AgentHandle::run_turn`.
- Only `retrieval` requires `libzvec_c_api`. The root `uat` package still enables `cli` and `retrieval` by default.
- **Licenses**: `uat-core` is `MIT OR Apache-2.0` (`crates/uat-core/LICENSE-MIT`,
  `LICENSE-APACHE`). The `uat` CLI package and binary remain under MITNC-1.0
  (`LICENSE`). To write `use uat::...` under the permissive license, alias the
  dependency as `uat = { package = "uat-core", git = "...", ... }`.

See [Using UAT as a Rust library](docs/library.md) for the full feature table,
examples, and isolation rules.

## SDKs

Install `@4fu/uat-sdk` from npm or `uat-sdk` from PyPI
(`import uat` in Python). Regular GitHub [SDK releases](https://github.com/4fuu/uri-agent/releases?q=sdk-v)
use `sdk-v<version>` tags and distribute C/C++ archives, Python wheels and the
Node `.tgz`; Python source distributions are not published.

Supported hosts are **Linux x86_64 with glibc 2.39+**, **macOS 14+ on Apple
Silicon**, and **Windows x64 (MSVC)**. The Node package is ESM-only and bundles
all three native targets. Follow the [C/C++](sdk/cpp/INSTALL.md),
[Python](sdk/python/README.md) or [Node.js/TypeScript](sdk/typescript/README.md)
guide for installation and a first session. All support sequential turns and
strict resume by exact session ID, not crash recovery. PyPI's `uat` belongs to
another project.

SDK workers are **not a sandbox**. Use private session storage; Windows uses
inherited ACLs rather than installing a private DACL. Read the
[native platform and storage limits](sdk/uat-ffi/ABI.md#native-platform-limits)
before embedding.

## Security and status

UAT is not a sandbox. File, shell, and MCP tools run with the authority of the
`uat` process. Only run it on projects and with MCP servers you trust. Peer
messages and MCP content are untrusted data, not authorization.

UAT is an early release and may change between dated versions. Model requests
and their context are sent to the provider you select. Unless offline mode is
enabled, UAT fetches model catalog metadata from pi.dev and supported providers.

## Documentation

| Task | Document |
| --- | --- |
| Install and verify UAT | [Installation](docs/installation.md) |
| Use tools, `code_exec`, notes, search, or MCP | [Tools](docs/tools.md) |
| Configure models, credentials, settings, or MCP | [Configuration](docs/configuration.md) |
| Use the CLI, HTTP API, ACP, or session lifecycle | [Sessions and HTTP](docs/sessions.md) |
| Configure HTTP authentication or API tokens | [Authentication](docs/authentication.md) |
| Run remote tools or connect an allocator | [Allocators and executors](docs/executors.md) |
| Understand frozen project context, rollover, and history recovery | [Context](docs/context.md) |
| Build from source or contribute | [Development](docs/development.md) |
| Embed UAT as a Rust library | [Library](docs/library.md) |
| Inspect release artifacts and versioning | [Release](docs/release.md) |
