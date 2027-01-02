# Using UAT as a Rust library

UAT's core is a reusable Rust library crate named **`uat-core`** (imported in
Rust as `uat_core`), and the `uat` command-line binary is a separate package in
the same Cargo workspace. External Rust programs depend on `uat-core` and
enable only the subsystems they need. When
`retrieval` is not enabled, linking your binary never requires
`libzvec_c_api`.

## Packages and licenses

| Package | Directory | Rust crate name | License | What it contains |
| --- | --- | --- | --- | --- |
| `uat-core` | `crates/uat-core/` | `uat_core` (by default) | **MIT OR Apache-2.0** (`LICENSE-MIT`, `LICENSE-APACHE`) | All library modules: models, tools, `code_exec`, MCP, sessions, agent runtime |
| `uat` | repository root | `uat` (lib re-export + CLI `bin`) | **MITNC-1.0** (`LICENSE`) | The `uat` CLI binary (`src/main.rs`) and a thin `pub use uat_core::*` compatibility re-export |

> [!IMPORTANT]
> - **Depend on `uat-core`, not the root `uat` package**, for permissive library
>   licensing. `uat-core` is dual-licensed `MIT OR Apache-2.0` (standard SPDX,
>   no NO CLAUDE restriction). The root `uat` package and the prebuilt `uat` CLI
>   binary remain under MIT + NO CLAUDE License (MITNC-1.0), which restricts
>   excluded parties and flows down to derivative works.
> - Both packages are `publish = false` (not on crates.io). Depend on `uat-core`
>   via git with an exact `tag` or `rev` and commit your `Cargo.lock`.
> - Both packages share the same `YYYY.MDD.REVISION` version number.
> - Preferring `use uat_core::...` with permissive licensing? Alias the package in
>   `Cargo.toml`: `uat = { package = "uat-core", git = "...", tag = "..." }`.
>   The root package `uat` is *not* MIT-licensed — never point a permissive
>   dependency at it without the `package = "uat-core"` alias.

## Adding the dependency

```toml
[dependencies]
uat-core = { git = "https://github.com/4fuu/uri-agent", tag = "v2026.1230.1", features = ["agent", "code-exec"] }
tokio = { version = "1", features = ["macros", "rt", "rt-multi-thread", "time"] }
tokio-util = "0.7"
async-trait = "0.1"
anyhow = "1"
serde_json = "1"
```

Pin an exact `tag` or `rev`. UAT versions use calendar numbering such as `2026.1230.0`, which Cargo reads
as semver major `2026`; a loose semver range can select a later calendar release
with breaking Rust API changes.

You do not need a direct `rig` dependency to implement `ModelBackend` or read
messages: message, tool, and completion types are re-exported from `uat_core::model`
(`Message`, `UserContent`, `AssistantContent`, `ToolCall`, `ToolCallId`,
`ToolFunction`, `ToolDefinition`, `Usage`, `FinishReason`, and `uat_core::model::rig`
for anything else).

## Cargo features

`uat-core` enables no optional features by default. The root `uat` package still enables `cli` and `retrieval` and forwards them to `uat-core`. Cargo combines features across dependents, so use `cargo tree -p uat-core` in this repository to inspect the library alone.

When upgrading from `v2026.1230.0`, explicitly enable the features you use. Set `features = ["cli", "retrieval"]` to restore the previous library defaults.

The CLI package owns the embedded documentation. `uat docs` and `uat::builtins::docs_output` are unchanged. `uat_core::builtins::docs_output` is no longer available. Applications using only the permissively licensed library can link to the [documentation index](https://github.com/4fuu/uri-agent/tree/main/docs) instead.

| Feature | Enables | Pulls in | Enabled by default in root `uat` |
| --- | --- | --- | --- |
| *(none)* | `ModelTool`, `ModelToolRegistry`, `Plugin`, `PluginRegistry`, `ModelBackend` trait, workspace tools (`read`, `write`, `edit`, `bash`, `grep`, `apply_patch`), `context_meter`, `AgentEnvironment` (including `in_memory()`), `prompts`, `context_block` | No zvec, SQLite, Boa, MCP, or HTTP-server dependencies | Yes (base of every build) |
| `model` | Provider model catalog, OAuth, and `configured_backend` plus `DirectModelBuilder` / `DirectModelBackend` | `tokio-tungstenite`, `bytes`, `getrandom`, `chrono`, `futures-util` | Via `agent` |
| `agent` | SQLite `Session`, `AgentRuntime`, `AgentHost`, `AgentHostBuilder`, `AgentHandle::run_turn`, remote tool routing | `model`, `tokio-rusqlite`, Tokio standard I/O and signals | Via `cli` |
| `code-exec` | `code_exec` tool, `CodeExecTool`, `CodeExecRunner`, `tool_search` | `boa_engine` | Via `cli` |
| `mcp` | MCP client plugin and MCP modules inside `code_exec` | `model`, `rmcp`, `jsonschema` | Via `cli` / `serve` |
| `retrieval` | `semantic_search` and semantic/hybrid `context` search backed by zvec | `zvec-rust`, `zvec-rust-sys`, `tokenizers`, `safetensors`, `half`, `ignore`; **links `libzvec_c_api` at link time** | Yes |
| `serve` | HTTP ingress (`serve`) and bearer/scoped token auth | `agent`, `mcp`, `axum` | Via `cli` |
| `acp` | ACP v1/v2 stdio adapter | `agent`, `agent-client-protocol` | Via `cli` |
| `cli` | Clap `Cli` parsing, `Config::load`, REPL, `-x` execute, `serve`, ACP, MCP OAuth | `agent`, `serve`, `acp`, `mcp`, `code-exec`, `clap` | Via `default` |

`uat-core` has no `[[bin]]` target (`autobins = false`), and the root `uat`
package's binary target has `required-features = ["cli"]`. Library dependencies
on `uat-core` never build or link the `uat` CLI binary.

When `retrieval` is disabled:
- `notes_*` tools, context records, windows, anchors, exact `context` search, and
  context rollover work normally.
- `semantic_search` is not registered, and semantic/hybrid `context` search and
  index rebuild requests return a clear error that semantic search requires
  the `retrieval` feature.

## 1. Tools and `code_exec` without an agent session

Use `features = ["code-exec"]` (or `default-features = false` without
`code-exec` to get plain tool dispatch). None of these examples touch UAT's
configuration directory or require zvec.

```rust
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use uat_core::code_exec::CodeExecRunner;
use uat_core::plugin::{
    ModelTool, ModelToolDescriptor, ModelToolOutput, ToolCatalogCall, ToolCatalogEntry,
    ToolCatalogSource,
};

struct ShoutTool;

#[async_trait]
impl ModelTool for ShoutTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "shout".to_string(),
            description: "Uppercase a string.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let text = arguments["text"].as_str().context("missing text")?;
        Ok(ModelToolOutput::new(text.to_ascii_uppercase()))
    }
}

struct AcmeModules;

#[async_trait]
impl ToolCatalogSource for AcmeModules {
    async fn catalog_entries(&self) -> Result<Vec<ToolCatalogEntry>> {
        Ok(vec![ToolCatalogEntry {
            name: "acme.shout".to_string(),
            description: "Uppercase a string.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
            output_schema: None,
            module: "acme".to_string(),
            module_description: "Acme string helpers.".to_string(),
            examples: vec!["acme.shout({ text: \"hi\" })".to_string()],
            script_only: true,
            call: ToolCatalogCall::Builtin {
                tool: "shout".to_string(),
                call: "acme.shout".to_string(),
            },
        }])
    }
}

async fn example() -> Result<()> {
    let runner = CodeExecRunner::builder()
        .workspace_tools(".")
        .tool(ShoutTool)
        .catalog_source(Arc::new(AcmeModules))
        .build()
        .await?;

    let output = runner
        .run(r#"text(acme.shout({ text: read("Cargo.toml").split("\n")[0] }));"#)
        .await?;
    println!("{output}");
    runner.shutdown().await?;
    Ok(())
}
```

How `CodeExecRunner` behaves:
- `CodeExecRunner::builder()` starts empty with `tool_search` and `tool_describe`
  available. `.workspace_tools(cwd)` adds `read`, `write`, `edit`, `bash`,
  `grep` (plus `semantic_search` when `retrieval` is enabled), `apply_patch`, and
  script-only `write_binary`. `.tool_search(false)` omits `tool_search`.
- Flat JS functions (`read`, `bash`, `write`, `edit`, `grep`, `tool_search`)
  accept positional arguments. Custom tools are callable inside scripts through
  `module.member(args)` when exposed as `script_only` entries via a
  `ToolCatalogSource`:
  - `name` is the unique catalog identifier indexed by `tool_search` (use the
    `module.member` path such as `"acme.shout"`, so it never collides with a
    direct tool named `"shout"`);
  - `module` is the JS namespace (`"acme"`) and `call` in
    `ToolCatalogCall::Builtin { tool, call }` is the `"module.member"` call label
    (`"acme.shout"`), while `tool` is the registered `ModelTool` name in the
    registry (`"shout"`).

  Use `ToolCatalogSource` for script-only or module tools rather than trying to
  create new flat global function names.
- MCP support inside `code_exec` is off by default in `CodeExecRunner`. With the
  `mcp` feature, `.mcp(true)` opts into UAT's configuration/environment files
  and MCP servers at `build()` time; call `runner.shutdown().await` when done so
  MCP server processes are cleaned up.
- Each `.run(code)` call evaluates in **fresh JavaScript globals** (top-level JS
  variables do not persist between calls). Only `text(...)`, `print(...)`, and
  the script's return value become output text.
- Tool scripts run with synchronous JS semantics while awaiting async Rust
  tools over an internal channel bridge. They work on **both**
  `#[tokio::main(flavor = "current_thread")]` and `multi_thread` Tokio runtimes.
  Boa loop (5,000,000 iterations) and recursion (512 frames) limits apply.
  Cancellation closes tool dispatch and wakes JS calls waiting on tools, but
  pure-CPU JavaScript already executing between yield points is not preempted.
- **Not a sandbox**: `cwd` is the base directory for relative paths, not a
  security boundary. Absolute paths, `..`, and `bash` can reach anything your
  OS user account can reach. Only expose tools you trust model-generated or
  caller-provided scripts to run.

If you only want Rust-side tool dispatch without Boa, build a registry with
`uat_core::tools::standard_tool_registry(cwd)` and call
`registry.dispatch("read", &json!({"path": "..."}))` (or
`dispatch_with_cancel` with a `CancellationToken`). Script-only tools such as
`write_binary` (and `session_*` / `context_*` in an `AgentHost` session) return
an error from `dispatch` and are meant to be called through `code_exec`.

## 2. Calling models directly

Enable `features = ["model"]`. `DirectModelBuilder` constructs a
`ModelBackend` from explicit endpoint credentials without `ConfigManager` and
without creating or modifying `settings.json`, `auth.json`, or
`environment.json` on disk.

```rust
use anyhow::Result;
use tokio::sync::mpsc;
use uat_core::model::{
    AssistantContent, DirectModelBuilder, Message, ModelBackend, ModelFailureKind, ModelRequest,
    model_failure_kind,
};

async fn example() -> Result<()> {
    let backend = DirectModelBuilder::new(
        "my-model-id",
        "https://api.example.com/v1",
        std::env::var("MY_API_KEY")?,
    )
    .api("openai-completions") // or "openai-responses", "anthropic-messages", "google-generative-ai"
    .context_window(128_000)
    .max_output_tokens(8_192)
    .header("X-Custom-Header", "literal-value")
    .build()
    .await?;

    let limits = *backend.limits();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let result = backend
        .complete(
            ModelRequest::new("You are concise.", vec![Message::user("Say hello")]),
            tx,
        )
        .await;

    match result {
        Ok(response) => {
            for item in &response.content {
                if let AssistantContent::Text(text) = item {
                    println!("{}", text.text);
                }
            }
            println!("context window: {}", limits.context_window);
        }
        Err(error) => match model_failure_kind(&error) {
            Some(ModelFailureKind::RateLimit) => println!("rate limited, back off"),
            Some(ModelFailureKind::ContextOverflow) => println!("prompt too long"),
            Some(ModelFailureKind::Authentication) => println!("check API key"),
            _ => return Err(error),
        },
    }
    drop(rx);
    Ok(())
}
```

Notes on `DirectModelBuilder`:
- Supported `api` protocols: `"openai-completions"` (default), `"openai-responses"`,
  `"anthropic-messages"`, and `"google-generative-ai"`. Provider-internal
  protocols (`"antigravity"`, `"openai-codex-responses"`, `"pi-messages"`) rely on
  UAT's OAuth/credential stores and are rejected with an explicit error.
- `.header(name, value)` sends literal header values (no `$ENV` or `!command`
  interpolation). Pass `.strip_x_api_key(true)` when a gateway uses your custom
  auth header instead of `x-api-key`.
- `DirectModelBuilder::from_catalog(config_dir, provider, model_id, api_key)`
  reads an existing offline model catalog from `config_dir` (read-only, never
  refreshes over the network) and applies catalog limits/metadata, plus any
  builder overrides.
- `ModelFailureKind` classifies failures from both `DirectModelBuilder` and
  `configured_backend` (`ContextOverflow`, `RateLimit`, `Timeout`, `Network`,
  `Server`, `Authentication`, `Quota`, `Client`, etc.). Use
  `uat_core::model::model_failure(&err)` for HTTP status, retry-after, phase, and
  provider request ID.

## 3. Embedding a full agent (`AgentHost`)

Enable `features = ["agent"]` (and add `"code-exec"` if the model should have
`code_exec`). Use `AgentHost::builder()` and set `.data_directory(...)` to
isolate sessions and fallback configuration from the `uat` CLI.

```rust
use anyhow::Result;
use std::sync::Arc;
use uat_core::agent::{AgentHost, AgentSpec, TurnOutcome};
use uat_core::catalog::{ModelLimits, ThinkingLevel};
use uat_core::model::ModelBackend;

async fn run_agent(
    project_dir: &std::path::Path,
    data_dir: &std::path::Path,
    backend: Arc<dyn ModelBackend>,
) -> Result<()> {
    let host = AgentHost::builder()
        .working_directory(project_dir)
        .data_directory(data_dir)
        .model_backend(backend.clone(), ModelLimits::default())
        .mcp(false)
        .local_tools_only(true)
        .build()
        .await?;

    let spec = AgentSpec::root("custom", "custom-model", ThinkingLevel::default(), project_dir)
        .with_tools(["read", "bash", "code_exec"]); // omit tools not registered in your feature set

    let handle = host.open_root(None, spec.clone()).await?;
    let turn = handle.run_turn("Summarize README.md in three bullets").await?;
    assert_eq!(turn.outcome, TurnOutcome::Completed);
    println!("{}", turn.text.as_deref().unwrap_or_default());

    let cancellation = tokio_util::sync::CancellationToken::new();
    let token = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        token.cancel();
    });
    if let Err(error) = handle
        .run_turn_with_options("Now run tests", |line| eprintln!("progress: {line}"), cancellation)
        .await
    {
        eprintln!("second turn ended: {error}");
    }

    let session_id = handle.session_id().to_string();
    handle.close().await;
    drop(host);

    // Reopen the same isolated data directory to resume the session.
    let host2 = AgentHost::builder()
        .working_directory(project_dir)
        .data_directory(data_dir)
        .model_backend(backend, ModelLimits::default())
        .mcp(false)
        .local_tools_only(true)
        .build()
        .await?;
    let resumed = host2.open_root(Some(&session_id), spec).await?;
    let next = resumed.run_turn("Continue from where you left off").await?;
    println!("resumed: {:?}", next.text);
    resumed.close().await;
    Ok(())
}
```

Key builder and handle contracts:
- **Storage and config isolation**
  - Without `.data_directory(...)` or `.session_database_path(...)` (and without
    an injected model backend), the host behaves like the CLI: sessions use the
    platform UAT database (`Session::default_database_path(&cwd)`) and
    environment/settings fall back to the user config directory. This is what
    `uat serve` and `uat acp` rely on.
  - With `.data_directory(dir)`, the host writes `sessions.db` (sessions plus
    host control-plane tables in the same SQLite file) under `dir`, and any
    fallback configuration under `dir/config/`. Explicit
    `.session_database_path(path)` overrides the SQLite file and defaults
    fallback `config/` to its sibling directory.
  - When a model backend (or backend factory returning `Some`) is supplied and
    `.environment(...)` is not set, plugins get `AgentEnvironment::in_memory()`
    and no `environment.json` is written. Catalog loading in that mode is
    offline and read-only.
  - For custom session discovery on a host, use `host.sessions()`,
    `host.session_database_path()`, and `host.persisted_session_spec(&id)`
    instead of the global-path associated functions `Session::list_for` and
    `Session::persisted_spec`.
- **Model resolution**
  - `.model_backend(backend, limits)` uses that backend for every session and
    bypasses configured model settings and API-key checks.
  - `.model_backend_factory(|spec| async move { ... })` chooses per session from
    the (restored) `AgentSpec`; returning `Ok(None)` falls back to UAT's layered
    settings and credentials (loaded lazily from the host's config directory).
  - Without either, `AgentHost` resolves models through `ConfigManager` exactly
    as the CLI does. `config_directory()` or `<data_dir>/config` is loaded on
    demand only.
- **Tools, plugins, and MCP**
  - Builtin plugins (`ProjectInstructions`, workspace tools, `apply_patch`)
    default to enabled; `.builtin_plugins(false)` disables them and omits
    `write_binary`. Session collaboration, notes, and context tools plus
    `tool_search` (and `code_exec` when the feature is enabled) are registered
    by the host itself and stay available in either mode.
  - `.local_tools_only(true)` skips wrapping workspace tools in remote-executor
    routing (recommended when embedding locally; default `false` delegates to
    local tools whenever no remote executor is bound).
  - `.plugin(...)` / `.plugin_arc(...)` adds your own `Plugin`s. A `Plugin`'s
    `model_tool_descriptors()` must match what `register(&mut PluginHost)`
    installs; `PluginRegistry::install` rejects mismatches. When multiple
    plugins are registered, keep them in distinct names — duplicate tool names
    are rejected.
  - MCP is on by default when built with the `mcp` feature and builtin plugins
    are enabled; `.mcp(false)` disables the MCP plugin for sessions on that host
    without recompiling. `AgentOpenOptions::extra_mcp` (via `open_root_with_options`)
    can also pass per-session MCP server entries.
  - `AgentSpec::with_tools([...])` selects which tools are advertised to the
    model (and allowed through direct model-facing dispatch). Script-only tools
    (`session_*`, `context_*`, `write_binary`) are callable inside `code_exec`
    even though `ModelToolRegistry::dispatch` rejects them directly. Note that
    tool selection is **not** a script sandbox: scripts inside `code_exec` can
    reach registered internal tools.
- **Turns, progress, and cancellation**
  - `handle.run_turn(prompt)` submits an exclusive turn, waits for any prior
    active or recovered input to settle (`runtime.wait_until_idle()`), and
    returns `TurnResult { submission_id, session_id, outcome, text }` without
    writing to stdout or stderr. Completed turns carry `text: Some(answer)`;
    `TurnOutcome::Archived` returns `text: None`; cancellation and model/tool
    failures return `Err`.
  - `handle.run_turn_with_options(prompt, progress, cancellation_token)` calls
    `progress(line)` once per tool call/result, task change, model retry, notice,
    or error (same line format used by `-x` progress). Cancelling the token
    interrupts the active submission and waits until the turn settles so child
    processes are reaped before returning.
  - `AgentHandle::result()` is still available for the last assistant text on
    an idle handle; prefer `run_turn` results to correlate an exact submission.
- **Frozen project instructions and resume**
  - Project instructions come from `<cwd>/AGENTS.md` only (rendered as an
    escaped `<uat-rule>` block) and are frozen into a new session's system
    prompt. Resuming (`open_root(Some(&session_id), spec)`) reuses the frozen
    system prompt and does not reread `AGENTS.md`.
  - Context rollover replaces model replay with the bounded handoff without
    deleting append-only session events; `retrieval` is only needed for
    semantic/hybrid record search.

### Explicit MCP servers with `.mcp(false)`

With features `["agent", "code-exec", "mcp"]`, `uat_core::tools::mcp_explicit_plugin`
(same `mcp` feature gate as `mcp_plugin`) installs an MCP plugin backed only by a
server map supplied by your application. Use it with `.mcp(false)` so the built-in
file-backed MCP plugin is not installed:

```rust
use std::collections::BTreeMap;
use std::sync::Arc;
use serde_json::{json, Value};
use uat_core::agent::AgentHost;
use uat_core::catalog::ModelLimits;
use uat_core::model::ModelBackend;
use uat_core::tools::mcp_explicit_plugin;

async fn build_host(
    project_dir: &std::path::Path,
    data_dir: &std::path::Path,
    backend: Arc<dyn ModelBackend>,
    limits: ModelLimits,
    host_supplied_literal_token: &str,
) -> anyhow::Result<AgentHost> {
    let mut servers = BTreeMap::<String, Value>::new();
    servers.insert("docs".to_string(), json!({
        "description": "Documentation search",
        "transport": "stdio",
        "command": "python3",
        "args": ["-m", "docs_mcp_server"],
        "environment": {"DOCS_TOKEN": host_supplied_literal_token},
    }));

    AgentHost::builder()
        .working_directory(project_dir)
        .data_directory(data_dir)
        .model_backend(backend, limits)
        .mcp(false)
        .plugin(mcp_explicit_plugin(project_dir, &servers))
        .tool_authorizer(|call| async move {
            match call.name.as_str() {
                "code_exec" => Ok(true),
                "mcp" => {
                    // Applies to nested tool calls and mcp.* management calls alike.
                    Ok(call.arguments["server"] == "docs")
                }
                _ => Ok(false),
            }
        })
        .build()
        .await
}
```

The first argument to `mcp_explicit_plugin(cwd, &servers)` is the base working
directory: stdio servers default to it for their working directory, and relative
stdio `cwd` values resolve against it. Contracts and boundaries:

- **Only the supplied map is used**: neither the global `<config>/mcp.json` nor
  `<cwd>/.agents/mcp.json` is read, merged, spawned, or written, whether those
  files contain valid same-name/different-name decoys or corrupt JSON. This also
  holds for `mcp.list_servers`, server resolution on every call, and catalog
  refresh. Under `.mcp(false)` both `AgentHostBuilder::extra_mcp` and
  `AgentOpenOptions::extra_mcp` are ignored as well. Explicit config stores reject
  file-management reads/writes and file OAuth credential paths. Do not combine
  this plugin with `.mcp(true)` or another `mcp` plugin on the same host, which
  registers the same `"mcp"` tool name and fails registration.
- **Literal values, no user auth inheritance**: `environment` and `headers`
  entries are passed verbatim as literal strings (no `${NAME}` expansion from
  `AgentEnvironment` or `environment.json`, so host-supplied header values such
  as `Authorization` work directly). Cached connections for these literal
  servers are reused and are not invalidated by `AgentEnvironment` changes. OAuth
  on streamable-HTTP servers uses a fresh in-memory credential store per
  connection instead of `<config>/mcp-oauth`, never loading previously stored
  user OAuth tokens or writing token files.
- **Stdio child environment boundary**: child processes start from the crate's
  non-secret environment baseline (`PATH`, `HOME`, locale/temp variables) plus the
  server's literal `environment` map; ambient process variables such as API keys
  are cleared. This is not an OS sandbox — a local stdio server still runs with
  your OS user's filesystem permissions and can read files that user can read.
- **Discovery runs before approval**: opening a session freezes its script
  catalog, which starts enabled explicit stdio servers and calls `tools/list`
  before any model tool call (and before `tool_authorizer` runs). `enabled: false`
  entries are neither started nor listed. Once the session runs, every nested
  `code_exec` call — including `mcp.list_servers` and `mcp.list_tools` management
  operations — goes through `tool_authorizer` individually with
  `call.name == "mcp"` and the `op`/`server`/`tool`/`arguments` payload. Denied
  calls never send `tools/call` to the server.
- **Script-only calls and direct tool selection**: server tools and `mcp.*`
  operations are exposed as `script_only` catalog entries (`server.tool(...)` and
  the `mcp` object inside `code_exec`), with no extra direct tool names. On current
  `ModelToolRegistry` versions, `mcp` is hidden from direct model tools through
  tool selection rather than `script_only_builtin`: pass
  `AgentSpec::with_tools(["code_exec", ...])` omitting `"mcp"` so direct model
  dispatch of `mcp` is rejected and `tool_authorizer` sees every `mcp` call. Under
  `CapabilitySelection::All` (the default `AgentSpec::root` tools setting),
  `ModelToolRegistry` currently advertises `mcp` directly for both the default
  and explicit plugins alike.
- **Shutdown and cleanup**: `AgentHandle::close().await` calls plugin shutdown,
  closing MCP connections and terminating/reaping stdio server process trees
  (`CodeExecRunner::shutdown` does the same when used with `CodeExecRunner`).
  Because `AgentHostBuilder::plugin` shares one plugin instance across the host's
  sessions and each session's `close()` calls its `shutdown()`, closing one handle
  closes connections for all sessions sharing that instance (a still-open session
  reconnects on its next MCP call). Use one host per session if cross-session
  connection isolation matters.

## Runtime requirements

- All host, model, and session APIs are async and run on Tokio. Both
  `#[tokio::main(flavor = "current_thread")]` and multi-thread runtimes are
  supported, including turns that invoke `code_exec`.
- `ModelBackend` implementers should treat `ModelRequest.history` and `tools`
  as borrowed data to serialize for a provider call and send optional streaming
  `ModelDelta` events on the provided `mpsc::UnboundedSender`.
