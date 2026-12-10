# Allocators and executors

UAT can keep the model loop and sessions in the control plane while running workspace tools on another machine. An allocator decides where an executor runs and starts it; the executor connects directly to the control plane over WSS.

Each executor serves exactly one session. A session has at most one executor, fixed for the session's lifetime. The executor keeps only its cwd in memory; the control plane persists the session-to-executor binding. There is no direct-executor mode and no machine or workspace entity in the control plane.

## Components

| Component | Responsibility |
| --- | --- |
| Control plane | Model credentials, model loop, sessions, notes, queues, SQLite, binding, tool routing |
| Allocator | Chooses the machine and cwd, starts the executor, returns its ID and cwd |
| Stdio adapter | External script that translates `allocate` commands into a machine provider API |
| Executor | Runs `read`, `write`, `write_binary`, `edit`, `bash`, `grep`, `semantic_search`, and `apply_patch` in one cwd |

Allocators and executors initiate their own WSS connections. The control plane never opens an inbound connection to them. The allocator is not in the tool-call path. `uat serve` speaks HTTP/WebSocket on its listener; a TLS terminator provides public WSS, and clients convert an `https://` control URL to `wss://` automatically.

Provider keys stay in the control plane. Executors receive tool calls only; they do not receive system prompts, notes, conversation history, or model credentials.

## Creating a session

`POST /v1/sessions` creates a control-plane session and asks an allocator for its executor:

```json
{
  "allocator": "allocator-id"
}
```

The executor's control URL is the control plane's configured `--public-url` or
`UAT_PUBLIC_URL`; it is not a request field. The request fails with `400` if it
still sends `control_url`, with `503` when the server has no public URL
configured, and with `409` if the allocator is offline.

Start the control plane with a reachable address before creating allocator
sessions:

```bash
uat serve --listen 127.0.0.1:8737 --public-url https://control.example
```

The control plane persists the session, creates an `allocating` binding and `allocate` command, then dispatches the command with the session ID and a candidate executor ID/token. The allocator starts the executor and answers the command with:

```json
{
  "executor_id": "executor-id",
  "cwd": "/workspace/project"
}
```

The control plane records the cwd and returns `201`. The adapter should answer once it has chosen the executor and cwd; booting the machine can continue in the background. The binding is `offline` until the executor connects, or `online` if it connected before the command result arrived:

```json
{
  "session": "019...",
  "status": "idle",
  "executor": {
    "id": "executor-id",
    "cwd": "/workspace/project",
    "state": "offline",
    "error": null
  }
}
```

The executor then connects to `/v1/executor/ws`. Once its `hello` matches the binding and cwd, the binding becomes `online`. Callers poll `GET /v1/sessions/{id}`; `POST /v1/messages` on an `allocating`, `offline`, or `failed` session returns `409`.

Allocation failure or timeout leaves the session and a `failed` binding with an error. The HTTP request waits up to 30 seconds for the allocator's result and returns `504` on timeout. A bound session never falls back to the control plane's filesystem.

## cwd

The allocator chooses the cwd and passes it to the executor at startup. It must be an absolute, existing directory. The control plane rejects `/`, `/proc`, `/sys`, `/dev`, `/boot`, and `/etc`; the executor applies the same rule and also checks that the directory exists. The allocator must return the same path it launches the executor with; trailing slashes are normalized.

The executor keeps this path in memory only. The control plane stores it in the session binding for display and validation. The cwd is fixed for the session lifetime; there is no rebinding or cwd change.

The cwd is the starting point for relative tool arguments, not a sandbox. `read("src/main.rs")` resolves under it, while `read("/etc/hosts")` and `bash("cd /tmp && ...")` can access anything the executor process can access. Use the allocator's container, OS permissions, or a sandbox for isolation.

## HTTP API

All management routes require a credential with the route's scope when
`UAT_HTTP_TOKEN` is configured. See [Authentication](authentication.md).

| Method and path | Purpose |
| --- | --- |
| `POST /v1/sessions` | Create a local session or allocate an executor for it (see [Sessions and HTTP](sessions.md)) |
| `POST /v1/allocators` | Register an allocator and return its token once |
| `GET /v1/allocators` | List allocators |
| `GET /v1/allocators/{id}/commands` | List allocation commands |
| `GET /v1/executors` | List executors and their state |
| `GET /v1/sessions/{id}/executor` | Read a session's executor binding |
| `GET /v1/allocator/ws` | Allocator WSS endpoint |
| `GET /v1/executor/ws` | Executor WSS endpoint |

`POST /v1/sessions` requires `sessions:write`; its allocator form also requires
`sessions:allocate`. The other management routes use `allocators:read`,
`allocators:write`, `executors:read`, and `sessions:read`.

Session creation and session status are in [Sessions and HTTP](sessions.md).

## Allocator protocol

`uat allocator connect --allocator-token <token> --adapter <program>` opens the allocator WSS and starts the adapter. UAT writes one JSON object per line to stdin and reads one JSON object per line from stdout. Diagnostics belong on stderr.

On startup, UAT sends `describe`:

```json
{"command_id":"describe","idempotency_key":"describe","op":"describe","options":{}}
```

The adapter returns `{"command_id":"describe","ok":true}`. It need not list machines.

Allocation commands use the same envelope:

```json
{
  "command_id": "019...",
  "idempotency_key": "session-id",
  "op": "allocate",
  "session": {"id": "session-id"},
  "executor": {
    "id": "executor-id",
    "control_url": "https://control.example",
    "token": "one-time-executor-token"
  },
  "options": {}
}
```

The adapter starts:

```bash
uat executor run --control-url <control_url> \
  --token <token> --root /workspace/project
```

`control_url` is the control plane's configured public address. Pass it
explicitly, or set `UAT_CONTROL_URL` for the executor process. The executor
token is derived from the command and executor ID and is not stored in SQLite.

The adapter answers:

```json
{
  "command_id": "019...",
  "ok": true,
  "result": {"executor_id": "executor-id", "cwd": "/workspace/project"}
}
```

Commands are persisted in SQLite before delivery. Each command has a `command_id` and `idempotency_key`; reconnects resend unacknowledged commands. Treat the idempotency key as the stable identity of the operation. The result's `executor_id` must match the candidate ID in the command; UAT rejects a different executor.

## Executor protocol

Protocol version 2. The executor connects to `/v1/executor/ws` and sends:

```json
{
  "type": "hello",
  "version": 2,
  "token": "executor-token",
  "executor_id": null,
  "cwd": "/workspace/project",
  "capabilities": ["read", "write", "edit", "bash", "grep", "semantic_search", "apply_patch"]
}
```

The control plane authenticates the token, finds the unique binding for the executor, validates the cwd, and replies:

```json
{"type":"hello_ack","executor_id":"executor-id","session_id":"session-id","version":2}
```

Tool calls carry no session or cwd because each executor serves one session:

```json
{
  "type": "tool_call",
  "request_id": "019...",
  "binding_generation": 1,
  "tool": "read",
  "arguments": {"path": "src/main.rs"},
  "deadline_ms": 600000
}
```

Results carry the request ID and binding generation. Late results from a failed binding are rejected. If the executor disconnects, its binding becomes `offline`; the session stays and cannot run tools until the executor reconnects.

## Storage and recovery

SQLite stores allocators, executors, session bindings, and allocator commands. Executor tokens are stored as hashes. The server key used to derive executor tokens lives in a separate owner-only `.key` file next to the database and must be backed up separately. SQLite stores only a non-secret key fingerprint; startup fails if the key file is missing or does not match the database.

The control-plane schema is versioned. On upgrade from the machine/workspace schema, machines, workspaces, old executors, old bindings, and old allocator commands are dropped; existing allocators and their tokens are retained.

Adapter processes and executor `bash` subprocesses receive a sanitized environment. Control-plane tokens, provider keys, and other process credentials are not inherited.

## Limits

- One executor per session; no concurrent sessions on one executor.
- No direct executor, executor reuse, rebinding, or cwd change.
- No machine or workspace entity in the control plane; the allocator owns those details.
- No built-in Docker, cloud VM, or Proxmox adapter.
- No sandbox implementation.
- Project instructions for remote workspaces are not uploaded as a frozen manifest; remote sessions use the control plane's startup context.
