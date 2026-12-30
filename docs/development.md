# Development

UAT is a stable-Rust application with one model-tool loop, one session store,
and a small set of linked tools. The runtime does not special-case tool names;
tools are registered by built-in plugins and the linked MCP provider.

## Module map

Workspace layout (`uat-core` is MIT OR Apache-2.0; root package `uat` is the MITNC-1.0 CLI):

- Root `Cargo.toml` and `src/` belong to package `uat` (MITNC-1.0): `src/main.rs`
  is the `uat` CLI binary entry point, and `src/lib.rs` is a compatibility
  re-export that also exposes the CLI's embedded documents (`src/uat_docs.rs`).
- `crates/uat-core/` is package `uat-core` (Rust import `uat_core`, MIT OR
  Apache-2.0) and owns all library code, features, and unit tests.

| Path (under `crates/uat-core/` unless noted) | Ownership |
| --- | --- |
| `src/lib.rs` | Library crate root (`uat_core`): feature-gated module exposure |
| `src/types.rs` | Pure prompt, spec, capability, session-choice, and thinking types shared across layers |
| `src/environment.rs` | Agent Environment (`AgentEnvironment`), including in-memory mode |
| `src/tools.rs` | Reusable workspace, apply-patch, and MCP tool plugin factories |
| `src/code_exec.rs` | Public `code_exec` re-export and standalone script runner (`code-exec` feature) |
| `src/prelude.rs` | Common library traits and types re-exported in one place |
| `src/config.rs` | CLI, layered settings, credentials, Agent Environment, MCP paths |
| `src/catalog.rs` | Model catalog, provider discovery, model limits |
| `src/model/` | Provider HTTP/WebSocket transports, direct builder, retry/failure rules |
| `src/agent.rs` and `src/agent/` | `AgentHost`, `AgentHostBuilder`, services, tool selection, startup context |
| `src/runtime.rs` | Turn loop, tool dispatch, steering queue, context rollover, `run_turn` completion |
| `src/session.rs` | Append-only SQLite sessions, replay, usage, rollover and notes events |
| `src/context_meter.rs` | Context measurement, token estimates, and rollover thresholds |
| `src/builtins/history.rs` | Stable conversation records, window ranges, and anchors |
| `src/builtins/` | Tools, project instructions, MCP, notes, search, code exec |
| `src/plugin.rs` | Model-tool registry and linked-plugin boundary |
| `src/prompts.rs` | Generated text-mode system prompt |
| `src/context_block.rs` | XML escaping and structured rule-block rendering for host tags |
| `src/execute.rs` | Non-interactive `-x` mode and shared turn helper |
| `src/repl.rs` | Line REPL |
| `src/serve.rs` | HTTP ingress |
| `src/auth.rs` | HTTP authentication, administrator token, scoped API tokens |
| `src/remote/` | SQLite control-plane state, allocator/executor WSS, stdio adapter bridge, remote tool routing |
| `src/acp.rs` | ACP v1/v2 stdio adapter over the ordinary session runtime |
| `src/retrieval/` | Local semantic code and conversation indexes (`retrieval` feature) |
| `src/tool_download.rs` | Download and verify ripgrep and binary assets |
| Root `src/main.rs` | CLI dispatch: docs, models, REPL, execute, serve, ACP, MCP OAuth (package `uat`, MITNC-1.0) |

## Native retrieval assets

Release archives bundle a fixed zvec native library, Jieba dictionaries, and a
Model2Vec embedding model. A Cargo build does not copy them next to the
executable. For a Unix development build:

```bash
target=x86_64-unknown-linux-gnu # or aarch64-unknown-linux-gnu / aarch64-apple-darwin
stage="target/retrieval-assets/$target"
python3 scripts/prepare-retrieval-assets.py --target "$target" --output "$stage"
ZVEC_LIB_DIR="$stage" cargo build --locked --package uat
cp target/debug/uat "$stage/"
LD_LIBRARY_PATH="$stage${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
  "$stage/uat" --version
```

Windows uses `x86_64-pc-windows-msvc`, `uat.exe`, and `zvec_c_api.dll`. To
exercise the native retrieval path:

```bash
UAT_TEST_RETRIEVAL_ASSETS="$stage" ZVEC_LIB_DIR="$stage" \
  LD_LIBRARY_PATH="$stage${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
  cargo test --locked --package uat-core --all-features --lib \
  retrieval::tests::bundled_assets_rebuild_and_search -- --ignored --exact
```

## Model-facing interface

The model sees exactly the selected tools. Built-ins register through
`Plugin::register` into `ModelToolRegistry`; a plugin declares the same
descriptors through `model_tool_descriptors`, and `PluginRegistry::install`
rejects a mismatch. A model tool implements:

```rust
#[async_trait]
trait ModelTool {
    fn descriptor(&self) -> ModelToolDescriptor;
    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput>;
}
```

Tool results are text plus optional images. A direct `read` returns a supported
image as text plus an image content block; binary non-image content stays base64
or a local file path. `code_exec` calls the same registry through internal
dispatch, so a tool cannot behave differently in a script, but scripts cannot
attach images. `write_binary(path, data)` saves base64 data to a workspace file;
download an MCP image with `server.resources.get`, write it, then `read` the file
to attach it. The runtime drops image blocks when the active model does not
accept image input, and replay replaces stored tool-result images with a text
placeholder. MCP is registered but excluded from the direct model tool selection.

Each session freezes one `ToolCatalog` before registering `code_exec` and
`tool_search`. The prompt's module index, signature lookups, generated JavaScript
wrappers, and MCP dispatch all read that snapshot. Direct tools keep flat
positional functions; script-only tools become native `module.function(args)`
members. `tool_describe` is a script global, not a registry tool.

Plugins contribute startup context as structured rule blocks or notices rather
than raw prompt strings. `src/context_block.rs` owns XML escaping and rule-block
rendering, and collaboration and runtime code reuse the same escaping for host
tags. External text inside host tags, including project instructions, peer
messages, rollover handoffs, and `<system-interrupt>` tool names, arguments, and
result summaries, is escaped so it cannot close or forge host markup. A startup
notice is a host message persisted as a `Notice` event, not system prompt text;
a project instruction read failure becomes a notice and does not block startup.

Configured MCP server names are length-validated at configuration entry (100
characters). MCP module descriptions are single-lined and XML-escaped in the
system prompt's `<modules>` index; the direct `mcp` descriptor single-lines and
length-bounds its server description; catalog MCP failure text is single-lined
and length-limited. These field-level bounds do not make `tool_search` or
`tool_describe` output trusted; those results remain untrusted tool output.

A user prompt is an ordered `AgentPrompt` of `PromptContent::Text` and
`PromptContent::Image`. CLI `--image`, HTTP `content`, and ACP image blocks all
convert to the same model-level `UserContent::Image`; callers send inline base64
and a supported image MIME type. The runtime rejects images before dispatch when
the active model does not advertise image input.

## Invariants

- `notes_*`, `session_*`, `context_*`, `code_exec`, `tool_search`, and the hidden `mcp` tool are ordinary registered tools. Each direct tool has one action; `code_exec` exposes direct tools as flat JavaScript functions and script-only tools as native module members.
- `tool_search` and `tool_describe` read the session's frozen catalog independently of direct-tool selection; MCP server tools, `session_*`, and `context_*` stay script-only in the standard surface.
- Context rollover replaces model replay with one host bootstrap after all tool results are durable. Project instructions stay in the frozen system prompt and are not moved into history, and the handoff is serialized as JSON and XML-escaped as untrusted data; its 4,096-token budget is measured on the final escaped text and over-limit handoffs are rejected. Raw events and notes remain append-only, and resume selects the latest rollover or legacy compaction checkpoint.
- Context query calls and results are ordinary recoverable records returned in full. Record IDs come from event sequences and remain stable across windows.
- The model returns text; answer files and process composition belong to callers.
- Event APIs expose complete persisted events and live updates. Field selection
  and filtering belong to callers, not the runtime.
- Sessions remain append-only. A turn boundary is durable before completion is
  published.
- Session tools resolve open handles in the current process. The archived flag
  is persistent and excludes a session from the online set. Archiving the
  current session ends its active turn after the tool result is persisted;
  skipped sibling tool calls receive failed not-executed results so history
  stays paired.
- A steer accepted while a turn is active is injected at a model boundary. If
  the session is idle, it becomes a queued prompt.
- Project instructions are read only from `<cwd>/AGENTS.md`, rendered as an XML-escaped `<uat-rule>` block, and frozen in the startup system prompt; resume never rereads them. A read failure is a notice, not prompt content.
- Plugins contribute structured startup rules or notices. Replacing the system prompt returns the supplied prompt unchanged without generating the base prompt, producing project rule blocks, or collecting plugin prompt contributions; runtime setup still initializes plugins and the MCP catalog. Appending follows the complete generated prompt, and empty fragments are rejected.
- Host tags escape external text through the shared implementation in `src/context_block.rs`; frozen or replayed content never creates a new request or authorization.
- Tool calls and results are recorded as paired session events.
- Peer messages and MCP content are marked untrusted. Peer content never grants
  authorization, and host tags describe a source rather than grant permission.
- `uat serve` refuses a non-loopback bind without `UAT_HTTP_TOKEN`, and
  allocator-created executors receive only the server's configured public URL,
  never a caller-supplied control URL.
- ACP stdout carries only JSON-RPC; v1/v2 adapters share UAT sessions and never replace the runtime.
- MCP calls return raw complete/input-required/task responses; `server.resources.get` returns normalized text, image, or binary parts. Scripts own retry, polling, and cancellation policy.

## Verification

Use stable Rust:

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --all-features
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

The full suite has one ignored test that needs staged retrieval assets:

```bash
cargo test --locked --package uat-core --all-features --lib \
  retrieval::tests::bundled_assets_rebuild_and_search -- --ignored --exact
```

For changes that affect the binary or HTTP surface, also run:

```bash
cargo build --bin uat
./target/debug/uat --help
./target/debug/uat docs tools.md
```

For allocator, executor, binding, or WSS changes, run the remote integration tests:

```bash
cargo test --package uat-core --all-features --lib remote::
```

Start the HTTP server and exercise `GET /v1/health`, `POST /v1/sessions`, `POST /v1/messages`, and
`GET /v1/sessions/{id}` against a local model or a stub provider. The HTTP
server refuses a non-loopback address without `UAT_HTTP_TOKEN`.

Tests must not require live credentials or network access. Unset provider API
keys when the environment has them, because model-listing tests can otherwise
see extra runnable providers.

### Library feature boundaries and license separation

Library features live on package `uat-core` (`crates/uat-core/Cargo.toml`) and
are exposed as Rust crate `uat_core`: `model`, `agent`, `code-exec`, `mcp`,
`retrieval`, `serve`, `acp`, and `cli`, with `default = []`.
Root package `uat` defaults to `cli` and `retrieval`, forwards the same feature names to `uat-core` and builds the
`uat` binary via `required-features = ["cli"]`. Both packages share the same
`YYYY.MDD.REVISION` version (`scripts/set-version.py` updates both manifests
and `Cargo.lock`), and both remain `publish = false` (consumed via git).

License boundary:
- `crates/uat-core/` is licensed **MIT OR Apache-2.0** (`LICENSE-MIT`,
  `LICENSE-APACHE` inside that directory, SPDX `license = "MIT OR Apache-2.0"`).
- Root package `uat` is licensed **MITNC-1.0** (`LICENSE`).
- New reusable/library code belongs in `crates/uat-core/`. Root `src/` holds only
  CLI dispatch (`src/main.rs`), embedded CLI docs (`src/uat_docs.rs`) and the compatibility re-export (`src/lib.rs`).
  Do not move MITNC-1.0-only logic into `uat-core`.

Keep `zvec-rust`, `zvec-rust-sys`, `tokenizers`, `safetensors`, `half`, and
`ignore` reachable only through `retrieval` so `default-features = false`
consumers never link `libzvec_c_api`. Keep shared pure types in `src/types.rs`
and `AgentEnvironment` in `src/environment.rs` so base modules never need
`config` or `agent` types.

Run the standalone Cargo package verification, library feature matrix and external consumer fixtures (no zvec assets
required; runs with `LD_LIBRARY_PATH` unset and isolated config directories):

```bash
scripts/check-library-features.sh
```

## Change rules

- Put behavior in its owning module; do not add a wrapper when the existing
  source of truth can change.
- Keep the tool surface small. Prefer `code_exec` composition or an MCP server
  over a new always-visible tool. MCP server tools, `session_*`, and `context_*`
  must remain script-only in the standard surface and use native module calls.
- Update the owning document for domain behavior and both root READMEs for
  public setup or top-level behavior.
- Do not commit credentials, session databases, generated run files, `.uat/`,
  `.amp/`, or `target/` artifacts.
- Preserve unrelated work in the tree. Remove temporary scripts and fixtures
  after validation.

## Release artifacts

Release workflows build the `uat` binary with bundled retrieval assets. The
`zvec-rust-sys` native library and model assets must match the pins in
`scripts/prepare-retrieval-assets.py`. See [Release](release.md).
