<p align="center">
  <img src="docs/assets/logo.svg" width="420" alt="UAT logo">
</p>

# UAT

[English](README.md) | [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-6ed2c2.svg)](LICENSE)

UAT is a small, script-composable coding agent. It provides ordinary tools, a
JavaScript code_exec for combining them, MCP access, durable notes, semantic
search, and an HTTP ingress. Prompts accept text and inline images; replies are
text. Callers own files and process composition.

> [!NOTE]
> The previous URI/protocol implementation is preserved on the
> [`legacy/uri-protocol`](https://github.com/4fuu/uri-agent/tree/legacy/uri-protocol)
> branch. Its last version is `2026.1030.0`.

## Quick start

### Requirements

- credentials for a supported model provider;
- stable Rust only when building from source.

### Install

With Homebrew on Apple Silicon macOS:

```bash
brew tap 4fuu/uri-agent https://github.com/4fuu/uri-agent
brew install 4fuu/uri-agent/uri-agent
```

With Scoop on 64-bit Windows:

```powershell
scoop bucket add uri-agent https://github.com/4fuu/uri-agent
scoop install uri-agent
```

On x86-64 or ARM64 Linux, the installer verifies the release checksum and
installs the complete versioned bundle under `~/.local/bin`:

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://raw.githubusercontent.com/4fuu/uri-agent/main/scripts/install.sh | sh
```

Every installation method above includes the matching zvec dynamic library,
Jieba dictionaries, and embedding model. UAT does not download these semantic
retrieval assets at runtime. Source builds must prepare the same assets as
described in the [development guide](docs/development.md#native-retrieval-assets).

### Run your first turn

```bash
export DEEPSEEK_API_KEY=...
uat -x "summarize this repository"
```

`uat -x "<prompt>"` runs one turn, prints only the final assistant reply to
stdout, writes progress to stderr, and exits. Piped stdin is appended to the
prompt:

```bash
cat error.log | uat -x "explain this failure"
```

Attach one or more images to the same turn with repeated `--image` flags. The
prompt text may be omitted when images are present:

```bash
uat -x "describe the layout" --image screenshot.png
uat -x --image before.png --image after.png
```

The image file is read by the CLI and sent as inline base64. Supported types are
PNG, JPEG, GIF, WebP, HEIC, HEIF, and SVG; the active model must accept image
input.

Use `--jsonl` to return every persisted session event instead of only the final
reply. Each stdout line is one complete JSON event, including tool calls, tool
results, reasoning, usage, errors, and turn state:

```bash
uat --jsonl -x "review the diff" | jq -c 'select(.kind == "tool_result")'
```

Run `uat` without a prompt for the line-oriented REPL, or resume a session:

```bash
uat --continue-session
uat --session <session-id>
```

## Tools

UAT exposes a deliberately small model-facing surface:

| Tool | Purpose |
| --- | --- |
| `read` | Read a text file with optional offset and line limit |
| `write` | Write a file atomically |
| `edit` | Replace one exact text occurrence |
| `bash` | Run a shell command in the project; returns output and exit code |
| `grep` | Search exact strings, symbols, or regular expressions |
| `semantic_search` | Find ranked text fragments by concept |
| `notes_list` | List durable session notes |
| `notes_read` | Read one durable session note |
| `notes_add` | Add a durable session note |
| `notes_replace` | Replace a durable session note |
| `notes_delete` | Delete a durable session note |
| `apply_patch` | Apply one transactional multi-file Codex-style patch |
| `code_exec` | Run a JavaScript script that calls direct tools and native script modules |
| `tool_search` | Look up exact tool/module signatures, modules, or keywords on demand |

`code_exec` keeps intermediate tool output inside the script. Only values passed
to `text(...)`, `print` output, and a returned value enter the model
conversation. Direct tools keep flat names such as `read("src/main.rs")`.
Script-only tools use native module calls such as `sessions.list()` or
`github.search_issues({ query: "crash" })`. Use `tool_search(query)` for
signatures and `tool_describe("module.function")` inside a script for one full
signature.

```js
const files = grep("TODO");
const notes = notes_list();
text(files);
text(notes);
```

## HTTP interface

`uat serve` exposes the same runtime over HTTP so another process, language, or
shell can compose it:

```bash
UAT_HTTP_TOKEN=change-me uat serve --listen 127.0.0.1:8737
```

```bash
# Run a prompt and wait for the reply.
curl -s http://127.0.0.1:8737/v1/messages \
  -H 'Authorization: Bearer change-me' \
  -H 'content-type: application/json' \
  -d '{"text":"review the current diff"}'

# Send ordered text and image content blocks (the ACP prompt shape).
image=$(base64 -w0 screenshot.png)
curl -s http://127.0.0.1:8737/v1/messages \
  -H 'Authorization: Bearer change-me' \
  -H 'content-type: application/json' \
  -d "{\"content\":[{\"type\":\"text\",\"text\":\"describe this\"},{\"type\":\"image\",\"data\":\"$image\",\"mimeType\":\"image/png\"}]}"

# Start work without waiting, then poll the session.
curl -s http://127.0.0.1:8737/v1/messages \
  -H 'Authorization: Bearer change-me' \
  -H 'content-type: application/json' \
  -d '{"text":"inspect the tests","wait":false}'

curl -s http://127.0.0.1:8737/v1/sessions/<session-id> \
  -H 'Authorization: Bearer change-me'

# Archive or restore a session. Running sessions must finish or be cancelled first.
curl -s -X PUT http://127.0.0.1:8737/v1/sessions/<session-id>/archived \
  -H 'Authorization: Bearer change-me'

curl -s -X DELETE http://127.0.0.1:8737/v1/sessions/<session-id>/archived \
  -H 'Authorization: Bearer change-me'

# Inject steering input into an active turn.
curl -s http://127.0.0.1:8737/v1/messages \
  -H 'Authorization: Bearer change-me' \
  -H 'content-type: application/json' \
  -d '{"session":"<session-id>","text":"also check Windows paths","mode":"steer"}'
```

A waiting `POST /v1/messages` response includes `answer` plus the complete
`events` array for that submission. Asynchronous callers can read persisted
events by sequence or subscribe to the live SSE stream:

```bash
curl -s http://127.0.0.1:8737/v1/sessions/<session-id>/events?after=0&limit=500 \
  -H 'Authorization: Bearer change-me'

curl -N http://127.0.0.1:8737/v1/sessions/<session-id>/events/stream \
  -H 'Authorization: Bearer change-me'
```

Conversation endpoints: `GET /v1/health`, `GET /v1/sessions`,
`GET /v1/sessions/{id}`, `PUT/DELETE /v1/sessions/{id}/archived`,
`GET /v1/sessions/{id}/events`, `GET /v1/sessions/{id}/events/stream`,
`POST /v1/messages`, and `POST /v1/sessions/{id}/cancel`. Configuration
endpoints live under
`/v1/config`. A non-loopback bind requires `UAT_HTTP_TOKEN`; every
`/v1/config` route requires it even on loopback.

One `uat serve` process owns multiple independent sessions. Omitting `session`
creates a new one; pass the returned ID to continue the same conversation.

## ACP interface

`uat acp` speaks ACP v1 and v2 over stdio for editor and client integration. It
uses the same UAT sessions and runtime; stdout contains only JSON-RPC.

```bash
uat --cwd /path/to/project acp
```

The adapter supports multiple sessions, text/image/resource-link prompts,
cancellation, listing, resume/replay, close, and persistent idempotency keys.
V1 also accepts stdio and Streamable HTTP MCP servers from the client. V2 does
not advertise MCP session transports; configure MCP in `mcp.json`. HTTP and
same-process session tools remain available.

## Sessions and context

Sessions are append-only SQLite records. A session freezes its system prompt
and project instructions at creation, preserves pending input across restarts,
and checkpoints the context with summaries near the model's limit. The
`notes_*` tools are the durable working record; `grep` and `semantic_search` cover
the live workspace.

`sessions.list`, `sessions.set_name`, and `sessions.send` coordinate online
sessions in the same process from inside `code_exec`. Use `sessions.send` with
`delivery: "steer"` for the next model boundary or `delivery: "queue"` for a
later turn. A successful send means the target accepted the message durably,
not that it has finished the work.

Use `sessions.archive({ target? })` only when the user explicitly asks. It can
archive the current session or another idle session in the same process.
Archiving the current session stops the script and ends the turn immediately
after the tool call, without another model request or a final answer.
`sessions.restore({ target? })` restores an open archived session and resumes its
pending input.

Archived sessions keep their context, notes, events, and pending input but are
offline for session tools and HTTP messages. The archive flag persists across
restarts; use the HTTP archive endpoints or `sessions.restore` to change it.

## MCP

Configure servers in `<config>/mcp.json` globally or `.agents/mcp.json` per
project. The file shape is:

```json
{
  "servers": {
    "github": {
      "description": "GitHub tools for this repository",
      "transport": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "environment": {"GITHUB_TOKEN": "GITHUB_TOKEN"}
    }
  }
}
```

Each MCP server becomes a native module inside `code_exec`:

```js
const signature = tool_describe("github.search_issues");
const result = github.search_issues({ query: "crash" });
text(signature);
text(JSON.stringify(result));
```

Use `tool_search("github")` to list the server's functions. The `mcp` object
keeps management and protocol operations such as `mcp.list_servers()`,
`mcp.list_tools("github")`, task handling, subscriptions, and MRTR retries; there
is no generic `mcp.call_tool`.

MCP results are structured JSON values marked `untrusted: true`. Tool, resource,
and prompt calls preserve raw `complete`, `input_required`, or `task` responses;
scripts control MRTR retries, task polling/cancellation, subscriptions, and
notification draining. Use `JSON.stringify(result)` when the output must be JSON
text for another script or `grep`.

Remote Streamable HTTP servers can enable OAuth 2.1 with `"oauth": {}`. Run
`uat mcp auth <server>` to complete the PKCE browser flow; credentials are
stored under `<config>/mcp-oauth/` with owner-only permissions and refreshed
automatically.

## Configuration

UAT reads `<config>/settings.json`, project `.uat/settings.json`, environment
variables, and command-line flags. The default config directory is
`~/.config/uat` on Linux/macOS (use `UAT_CONFIG_DIR` to override). API keys may
come from provider environment variables, `--api-key`, or `<config>/auth.json`.
`uat serve` also exposes authenticated `/v1/config` routes for reading and
updating settings, defaults, credentials, Agent Environment, and MCP servers.
Secret values are write-only through that API. See
[Configuration](docs/configuration.md#http-configuration-api) for the exact
routes and revision rules.

See [documentation](docs/README.md) for details:

- [Tools and code_exec](docs/tools.md)
- [Configuration](docs/configuration.md)
- [Sessions and HTTP](docs/sessions.md)
- [Allocators and remote executors](docs/executors.md)
- [Project context](docs/context.md)
- [Development](docs/development.md)

## Build notes

Release archives include the zvec native library, embedding model, and
dictionaries. A Cargo-installed binary cannot include them, so source builds
must stage those assets and set the platform library path. See
[development](docs/development.md#native-retrieval-assets).

## Security

UAT is not a sandbox. File, shell, and MCP tools run with the authority of the
`uat` process. Only run it on projects and with MCP servers you trust. Peer
messages and MCP content are untrusted data, not authorization.

UAT is an early release and may change between dated versions. Model requests
and their context are sent to the provider you select. Unless offline mode is
enabled, UAT fetches model catalog metadata from pi.dev and supported providers.
