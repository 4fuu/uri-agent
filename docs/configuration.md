# Configuration

UAT combines the pi model catalog, layered settings, provider credentials, and
project MCP configuration. Run `uat --help` for the generated command-line
reference. `uat serve` also exposes an authenticated HTTP configuration API for
scripts.

## Precedence

For a normal setting:

1. command-line flag;
2. environment variable;
3. project `.uat/settings.json`;
4. global `<config>/settings.json`;
5. built-in default.

Project settings live in the startup working directory. They apply only to
sessions from that project.

## Files

| Path | Purpose |
| --- | --- |
| `<config>/settings.json` | Global model and context-rollover settings |
| `<project>/.uat/settings.json` | Project overrides |
| `<config>/auth.json` | Stored provider credentials |
| `<config>/environment.json` | Agent Environment values available to MCP servers |
| `<config>/mcp.json` | Global MCP servers |
| `<project>/.agents/mcp.json` | Project MCP servers |
| `<config>/mcp-oauth/` | OAuth credentials for remote MCP servers |
| `<config>/models.json` | Custom provider and model definitions |
| `<project>/AGENTS.md` | Project instructions, read once at session startup and frozen as an escaped `<uat-rule>` block |

`<config>` defaults to `~/.config/uat` on Linux and macOS. `UAT_CONFIG_DIR` overrides it. On Windows the conventional application config directory is used. The session database is stored in the same config directory.

UAT reads only `<cwd>/AGENTS.md` and does not scan parent directories or the home directory. A missing file contributes no rule block, and a read failure becomes a startup notice rather than blocking the session or entering the system prompt. The file content is XML-escaped inside the structured rule block, so markup in the file cannot close or forge host tags. See [Context](context.md) for the frozen startup prompt and rule-block format.

## Settings

```json
{
  "defaultProvider": "anthropic",
  "defaultModel": "claude-sonnet-4-5",
  "defaultThinkingLevel": "high",
  "modelThinkingLevels": {
    "openai/gpt-5.2": "medium"
  },
  "compaction": {
    "enabled": true,
    "reserveTokens": 16384
  }
}
```

| Key | Meaning | Default |
| --- | --- | --- |
| `defaultProvider` | Provider selected at startup | unset |
| `defaultModel` | Default model for that provider | unset |
| `defaultThinkingLevel` | Fallback reasoning effort | `off` |
| `modelThinkingLevels` | Per-model effort keyed by `provider/model` | `{}` |
| `compaction.enabled` | Roll over to a fresh context window automatically | `true` |
| `compaction.reserveTokens` | Tokens reserved before automatic rollover | `16384` |

The `compaction` key remains the settings namespace for rollover. UAT does not
summarize or retain old turns. Unknown fields, including legacy
`keepRecentTokens`, are preserved when UAT rewrites a settings file but are not
used.

## Environment variables

| Variable | Effect |
| --- | --- |
| `UAT_PROVIDER` | Provider for this process |
| `UAT_MODEL` | Model for this process |
| `UAT_API_KEY` | API key for every provider |
| `UAT_THINKING` | `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` |
| `UAT_CONFIG_DIR` | Override the configuration directory |
| `UAT_OFFLINE` | Disable catalog networking |
| `UAT_HTTP_TOKEN` | Administrator bearer token for `uat serve`; enables scoped API tokens and is mandatory for a non-loopback bind |
| `UAT_PUBLIC_URL` | Public base URL that `uat serve` gives to allocator-created executors |
| `UAT_CONTROL_URL` | Control-plane base URL for `uat allocator`, `uat executor`, and `uat token` |
| `UAT_CONTROL_TOKEN` | Control-plane bearer token for allocator, executor, and token commands; administrator or scoped API token |
| `UAT_ALLOCATOR_TOKEN` | Allocator token for `uat allocator connect` |
| `UAT_EXECUTOR_TOKEN` | Executor token for `uat executor run` |
| `PI_OFFLINE` | Compatibility alias for offline mode |

Provider-specific credentials are read from conventional variables, such as
`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `DEEPSEEK_API_KEY`, and
`COPILOT_GITHUB_TOKEN`. `uat --help` prints the full provider table for this
build.

## Choosing a model

```bash
uat models
uat -x "review the diff" --model anthropic/claude-sonnet-4-5
uat --provider openai --model gpt-5.2
```

`uat models` prints runnable `<provider>/<id>` values. With no configured model,
`-x` and the REPL fail with a message rather than guessing a default.

## Credentials

The simplest approach for scripts is the provider environment variable or
`--api-key`. API keys can also be stored in `<config>/auth.json`:

```json
{
  "deepseek": {"type": "api_key", "key": "..."}
}
```

`--api-key` applies only to the current process and is never written to
`auth.json`.

OAuth refresh data may appear in `auth.json` for providers that support OAuth,
but the simple mode has no login command. Supply a token through the provider's
documented environment variable or use an API-key provider when configuring a
headless runner.

## Offline and catalog behavior

Unless `--offline` or `UAT_OFFLINE=1` is set, UAT refreshes stale catalog data
from pi.dev and supported providers. A failed refresh falls back to the cached
catalog with a warning. Model access still depends on the selected provider's
credentials and entitlements.

Custom providers can be defined in `<config>/models.json`. See the generated
`uat --help` output and the pi model catalog format for the accepted fields.

## MCP

Global and project MCP files use the same shape:

```json
{
  "servers": {
    "github": {
      "description": "GitHub tools for this repository",
      "transport": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "environment": {"GITHUB_TOKEN": "GITHUB_TOKEN"}
    },
    "docs": {
      "description": "Documentation server",
      "transport": "streamable-http",
      "url": "https://mcp.example.com/mcp",
      "headers": {"Authorization": "Bearer ${DOCS_TOKEN}"}
    }
  }
}
```

Project entries override global entries with the same name. A server requires a non-empty `description`; `enabled: false` disables it. The description is model-facing text: UAT renders it on one line with XML escaping in the system prompt's `<modules>` index, and the direct `mcp` descriptor single-lines and length-bounds the server summary, so a configured description cannot forge host markup or add prompt structure. MCP failure text exposed to the model is normalized for the same reason.

For stdio servers, `environment` maps a child-process variable to an Agent
Environment name. Define values in `<config>/environment.json`:

```json
{
  "GITHUB_TOKEN": "github_pat_..."
}
```

For Streamable HTTP servers, headers may reference Agent Environment with
`${NAME}`. Credential-bearing headers must use such a reference; literal secrets
in MCP config are rejected.

Edit these files directly or use the HTTP configuration API below. MCP is
script-only inside `code_exec`; each configured server becomes a native module
such as `github.search_issues({ query: "crash" })`, with resource functions such
as `github.resources.list()` and `github.resources.get(uri)`. The `mcp` object
keeps server and protocol management operations. Change server configuration in
these files or through the HTTP API.

### OAuth for remote MCP servers

Add `"oauth": {}` to a Streamable HTTP server to enable OAuth 2.1 discovery,
PKCE, dynamic registration or CIMD, issuer-bound credential storage, and token
refresh. Optional fields are `clientId`, `clientSecret`, `scopes`, and
`redirectUri`. Global `clientSecret` values must reference Agent Environment
with `${NAME}`; session-provided literal values are also accepted. Do not set an
`Authorization` header on an OAuth-managed server.

```json
{
  "description": "Protected documentation server",
  "transport": "streamable-http",
  "url": "https://mcp.example.com/mcp",
  "oauth": {
    "clientId": "uat",
    "scopes": ["docs.read"],
    "redirectUri": "http://127.0.0.1:8765/callback"
  }
}
```

Authorize once from a terminal:

```bash
uat mcp auth docs
```

UAT prints the authorization URL, waits up to five minutes for the loopback
callback, exchanges the code, and stores credentials with owner-only file
permissions. Scripts can parse the URL from stderr and complete the browser
step themselves. Re-run the command to authorize again or after revocation.
MCP requests made before authorization fail with an explicit authorization
error; they never silently fall back to an unauthenticated request.

## ACP stdio interface

`uat acp` exposes the same sessions through the official ACP v1/v2 stdio router.
Stdout is reserved for JSON-RPC; diagnostics go to stderr. The process selects
v1 or v2 from the client's `initialize` request.

```bash
uat --cwd /path/to/project acp
```

The ACP adapter supports text, image, and resource-link prompts, multiple sessions,
prompt acceptance, cancellation, session listing, resume/replay, close, and
persistent ACP message IDs plus idempotency keys. V1 also accepts stdio and
Streamable HTTP MCP servers from `session/new`, `session/load`, and
`session/resume`. V2 does not advertise MCP session transports; configure those
in `mcp.json`. ACP uses the ordinary UAT runtime, so HTTP, notes, context
rollover, history search, and session collaboration remain unchanged.

## HTTP configuration API

All `/v1/config` routes require an authenticated credential with `config:read`
or `config:write`, including loopback servers. The administrator token works;
a scoped API token needs the matching scope. See
[Authentication](authentication.md) for the scope table and token management.

```text
Authorization: Bearer <token>
```

| Method and path | Purpose |
| --- | --- |
| `GET /v1/config` | Read the active configuration, raw settings layers, credential metadata, environment names, redacted MCP summaries, and revision |
| `PATCH /v1/config/settings` | Merge a partial settings patch into an explicit `global` or `project` layer |
| `PUT /v1/config/model` | Set the default provider, model, and optional thinking level in an explicit layer |
| `PUT /v1/config/credentials/{provider}` | Store an API key and optional provider metadata |
| `DELETE /v1/config/credentials/{provider}` | Remove a stored credential |
| `PUT /v1/config/environment/{name}` | Set an Agent Environment value |
| `DELETE /v1/config/environment/{name}` | Remove an Agent Environment value |
| `PUT /v1/config/mcp/{server}?scope=global\|project` | Create or replace an MCP server |
| `DELETE /v1/config/mcp/{server}?scope=global\|project` | Remove an MCP server |
| `POST /v1/config/reload` | Reload settings, credentials, model overrides, and Agent Environment from disk |

Settings and model writes name their layer explicitly:

```json
{
  "scope": "project",
  "patch": {
    "defaultThinkingLevel": "high",
    "compaction": {"enabled": true}
  }
}
```

```json
{
  "scope": "global",
  "provider": "openai",
  "model": "gpt-5.2",
  "thinking": "high"
}
```

A null patch value removes that setting. Nested objects merge, and unknown
fields already present in a settings file are preserved. Writes are atomic and
validated before the previous file is replaced.

Every successful mutation returns:

```json
{
  "revision": 43,
  "applies_to": "new_sessions",
  "changed": ["defaultProvider", "defaultModel"]
}
```

`applies_to` is `new_sessions` for settings and model changes, `new_connections`
for Agent Environment and MCP changes, and `new_sessions_and_connections` for
credential changes and reload. Existing sessions keep their frozen model,
thinking level, system prompt, and tool set; credential-backed transports and
MCP server listings/connections can observe changes on the next request.

Writes may include `If-Match: "<revision>"`. A stale revision returns `412
Precondition Failed`. The revision is process-local and changes after each
successful API mutation or reload.

Credential and Environment values are write-only through this API. Reads return
credential provider/kind metadata and Environment names, never secret values.
MCP reads redact argument values, header values, URL queries, and Environment
mapping values. MCP stdio configuration can execute arbitrary commands and is
therefore an administrator operation.

## Compaction

UAT estimates request size from the frozen system prompt, history, and tool schemas. When usage approaches the model window, it rolls over to a fresh window instead of summarizing old turns: one host bootstrap replaces model-visible history, and project instructions remain in the frozen system prompt. The `notes_*` tools and the `context` module remain available after rollover. See [Context](context.md#context-rollover).

## Security

UAT is not a sandbox. Tool and MCP processes inherit the authority of the `uat`
process. Keep configuration and environment files private, and review MCP
commands before enabling them.

`UAT_HTTP_TOKEN` grants every HTTP operation, including token management.
Scoped API tokens narrow HTTP operations but do not sandbox a session:
`sessions:write` can run tools with the server process's authority, and
`config:write` can store credentials or MCP commands. See
[Authentication](authentication.md).
