# AGENTS.md

Guidance for coding agents working anywhere in this repository. This file is the
entry point; detailed contracts belong to the linked documents.

## Project contract

UAT is a script-composable Rust coding agent. It registers a
small set of ordinary tools and a `code_exec` tool:

This repository is a Cargo workspace with two packages and two licenses:

- `crates/uat-core/` — package `uat-core` (Rust crate `uat_core`), the reusable
  library, licensed **MIT OR Apache-2.0**. All library modules, tools, session
  runtime, models, and library tests belong here.
- Root package `uat` (`src/main.rs` CLI binary and `src/lib.rs` compatibility
  re-export of `uat_core`) — the CLI package, licensed **MITNC-1.0** (`LICENSE`).

Keep library behavior in `crates/uat-core/`; only CLI entry dispatch belongs in
root `src/`. Do not mix MITNC-1.0-only code into `uat-core` or place library code
in the root package.

```text
read(path, offset?, limit?)
write(path, content)
edit(path, old_text, new_text)
bash(command, cwd?, timeout_ms?)
grep(query, root?, glob?, limit?)
semantic_search(query, root?, glob?, limit?)
notes_list()
notes_read(id, offset?, limit?)
notes_add(title, content)
notes_replace(id, title, content)
notes_delete(id)
apply_patch(patch)
code_exec(code)
tool_search(query)
```

`code_exec` runs JavaScript against the same tool registry; only `text(...)`,
`print` output, and a returned value reach the model. Direct tools keep flat
names. Script-only tools are native module members: `sessions.list()`,
`sessions.set_name(args)`, `sessions.send(args)`, `sessions.archive(args?)`,
`sessions.restore(args)`, and one module per MCP server such as
`github.search_issues({ query: "crash" })`. `tool_describe(name)` is available
only inside `code_exec`; the `mcp` object keeps server and protocol management
operations.

UAT exposes these entry modes:

- no prompt: a line-oriented REPL;
- `-x [PROMPT]`: one non-interactive turn, final reply to stdout, progress to
  stderr;
- `serve`: HTTP ingress with session, archive, steer, cancel, and health routes;
- `acp`: ACP v1/v2 over stdio, reusing the same sessions and runtime;
- `mcp auth`: OAuth authorization for a configured remote MCP server.

Replies and event payloads are text; callers own files and process composition.
Prompts may also carry ordered inline image blocks through `--image`, HTTP
`content`, or ACP image content. `uat --jsonl -x` and the HTTP event endpoints
expose complete session events; filtering belongs to the caller or another
tool.

## Read before changing

Read the applicable repository map, change rules, and verification guidance in
[`docs/development.md`](docs/development.md). Then read every focused document
that owns the affected behavior:

| Area | Authoritative detail |
| --- | --- |
| Tools, code exec, search, notes, MCP, steering | [`docs/tools.md`](docs/tools.md) |
| Models, authentication, configuration, CLI, MCP files | [`docs/configuration.md`](docs/configuration.md) |
| HTTP ingress, sessions, queue/steer, retries, compaction | [`docs/sessions.md`](docs/sessions.md) |
| Project instructions and frozen startup context | [`docs/context.md`](docs/context.md) |
| Module ownership, invariants, verification | [`docs/development.md`](docs/development.md) |
| Versioning and release | [`docs/release.md`](docs/release.md) |
| Documentation ownership or an unclear destination | [`docs/README.md`](docs/README.md) |

`uat --help` defines the exact CLI. Tool descriptors define the exact
model-facing contract. If implementation, tests, and documentation disagree,
make them consistent.

## Working rules

- Keep the tool surface small. Prefer `code_exec` or MCP over another
  always-visible tool. MCP must remain script-only.
- Put behavior in the module that owns its state and contract. Change the
  source of truth instead of adding a wrapper or duplicate type.
- Preserve sessions, steering, notes, search, and frozen project context when
  changing the runtime.
- Keep HTTP configuration writes authenticated, scoped, revision-checked, and
  secret-free in responses.
- Make the smallest complete change. Leave unrelated refactors alone.
- Follow references when removing behavior and remove code that exists only for
  that behavior.
- Do not commit credentials, generated sessions, complete-output files,
  `.uat/`, `.amp/`, or `target/` artifacts.

## Verification

Use stable Rust. Add focused tests beside changed behavior, then run the checks
required by [`docs/development.md#verification`](docs/development.md#verification).
Tests must not require live credentials or network access. Unset provider API
keys before running model-listing tests if the shell has them. Run
`scripts/check-library-features.sh` when changing `uat-core` features, module
gates, or library dependencies.

For documentation-only changes, run the embedded-docs tests and verify that
`uat docs` lists the updated document set. The full Rust suite is unnecessary
unless code or documentation generation changed.

## Documentation changes

- Keep `README.md` and `README.zh-CN.md` equivalent and focused on adoption,
  first success, critical warnings, and navigation.
- Update both root READMEs when public setup or top-level behavior changes.
- Update the owning detailed document when domain behavior changes; do not copy
  mutable detail into other layers.
- Update tool descriptors and [Tools](docs/tools.md) together when a
  model-facing operation changes.
