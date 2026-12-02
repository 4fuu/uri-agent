<p align="center">
  <img src="docs/assets/logo.svg" width="420" alt="UAT logo">
</p>

# UAT

[English](README.md) | [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-6ed2c2.svg)](LICENSE)

UAT is a small, script-composable coding agent. It combines traditional file and
shell tools with JavaScript `code_exec`, durable notes, semantic search, MCP
modules, and text-first CLI, HTTP, and ACP interfaces. Sessions can run locally
or bind their workspace tools to a remote executor. Replies and events are text;
callers own file and process composition.

> [!NOTE]
> The previous URI/protocol implementation is preserved on the
> [`legacy/uri-protocol`](https://github.com/4fuu/uri-agent/tree/legacy/uri-protocol)
> branch. Its last version is `2026.1030.0`.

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
| `uat executor`, `uat allocator` | Remote workspace tools and machine lifecycle through outbound WSS connections | [Allocators and executors](docs/executors.md) |

Direct tools keep flat names such as `read("src/main.rs")`. Script-only tools
are native modules such as `sessions.list()` or
`github.search_issues({ query: "crash" })`; `tool_search` and the script-only
`tool_describe` expose their signatures. See [Tools](docs/tools.md) for the full
contract.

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
| Run remote tools or manage machines with an allocator | [Allocators and executors](docs/executors.md) |
| Understand frozen project context and compaction | [Context](docs/context.md) |
| Build from source or contribute | [Development](docs/development.md) |
| Inspect release artifacts and versioning | [Release](docs/release.md) |
