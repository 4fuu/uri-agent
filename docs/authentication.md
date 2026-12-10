# Authentication and API tokens

`UAT_HTTP_TOKEN` is the administrator credential for `uat serve`. Scoped API tokens let a client use only part of the HTTP API. Both use the same header:

```text
Authorization: Bearer <token>
```

## Credentials

| Credential | Source | Access | Lifetime |
| --- | --- | --- | --- |
| Administrator token | `UAT_HTTP_TOKEN` | Every route, including token management | Change the variable and restart |
| API token | SQLite `api_tokens` | The scopes chosen at creation | Optional expiry, revocable |
| Allocator and executor tokens | SQLite control tables | WSS `hello` only | Separate from this API |

The administrator token is never stored in SQLite. API tokens store only a SHA-256 hash; the plaintext appears once in the creation response. Allocator and executor tokens keep their existing WSS handshake and are not managed by `/v1/tokens`.

## Authentication flow

When `UAT_HTTP_TOKEN` is not set, a loopback server leaves ordinary routes anonymous. `/v1/config` and `/v1/tokens` still return `403`, because they require an authenticated credential. A non-loopback bind is refused at startup.

When `UAT_HTTP_TOKEN` is set, every request needs a bearer token. The server compares the administrator token first, then looks up an API token by hash. A missing, unknown, expired, or revoked token returns `401` with `WWW-Authenticate: Bearer`. A valid token without the route's scope returns `403`.

Every request reads the token row, so a revocation applies to the next request. An already open SSE stream is not closed by revocation; clients that need immediate stream termination must reconnect or use a shorter stream policy.

## Scopes

| Scope | Routes |
| --- | --- |
| `sessions:read` | `GET /v1/sessions`, `GET /v1/sessions/{id}`, `GET /v1/sessions/{id}/events`, `GET /v1/sessions/{id}/events/stream`, `GET /v1/sessions/{id}/executor` |
| `sessions:write` | `POST /v1/messages`, `POST /v1/sessions/{id}/cancel`, `PUT/DELETE /v1/sessions/{id}/archived`, `POST /v1/sessions` for a local session |
| `sessions:allocate` | Extra scope for `POST /v1/sessions` with `allocator`; must be paired with `sessions:write` |
| `config:read` | `GET /v1/config` |
| `config:write` | `PATCH /v1/config/settings`, `PUT /v1/config/model`, `PUT/DELETE /v1/config/credentials/{provider}`, `PUT/DELETE /v1/config/environment/{name}`, `PUT/DELETE /v1/config/mcp/{server}`, `POST /v1/config/reload` |
| `executors:read` | `GET /v1/executors` |
| `allocators:read` | `GET /v1/allocators`, `GET /v1/allocators/{id}/commands` |
| `allocators:write` | `POST /v1/allocators` |

`GET /v1/health` accepts any valid credential and has no separate scope. `executors:read` is diagnostic; executors are created internally by `POST /v1/sessions`, so there is no public executor write scope. `allocators:write` issues a long-lived allocator token.

`config:write` can store provider credentials, Agent Environment values, and MCP commands. `sessions:write` can run tools with the authority of the `uat serve` process on a local session. `sessions:allocate` asks an allocator for a machine. `allocators:write` issues credentials for that allocator. Treat all four as high privilege and give them only to trusted clients.

A token cannot include `*` or an unknown scope. `sessions:allocate` is an addition to `sessions:write`, not a replacement. Token scopes are immutable; create a new token and revoke the old one to change access.

## Token API

Token management requires the administrator token.

| Method and path | Purpose |
| --- | --- |
| `POST /v1/tokens` | Create a token and return its plaintext once |
| `GET /v1/tokens` | List metadata without plaintext or hashes |
| `DELETE /v1/tokens/{id}` | Revoke a token and keep its record |
| `GET /v1/auth/me` | Show the caller's identity and scopes |

Create a token:

```json
{
  "name": "web-ui",
  "scopes": ["sessions:read", "sessions:write", "config:read"],
  "expiresAt": "2027-01-01T00:00:00Z"
}
```

The response contains the token and its record:

```json
{
  "apiToken": {
    "id": "019...",
    "name": "web-ui",
    "scopes": ["sessions:read", "sessions:write", "config:read"],
    "state": "active",
    "createdAt": "2026-12-10T08:00:00Z",
    "expiresAt": "2027-01-01T00:00:00Z",
    "lastUsedAt": null,
    "revokedAt": null
  },
  "token": "uat_<64 hex>"
}
```

`name` is 1 to 64 characters and need not be unique. `scopes` must be non-empty. `expiresAt` is an RFC3339 timestamp and must be in the future; omit it for no expiry. `state` is `active`, `expired`, or `revoked`, with revocation taking precedence.

`GET /v1/tokens` returns the same records without `token`. `DELETE /v1/tokens/{id}` returns the updated record, is idempotent, and returns `404` for an unknown ID. A revoked or expired token cannot authenticate.

`GET /v1/auth/me` returns one of:

```json
{"kind": "admin", "scopes": ["*"]}
{"kind": "token", "id": "019...", "name": "web-ui", "scopes": ["sessions:read"]}
{"kind": "anonymous", "scopes": []}
```

## CLI

The `uat token` commands use `UAT_CONTROL_URL` and `UAT_CONTROL_TOKEN`, like the allocator commands:

```bash
export UAT_CONTROL_URL=http://127.0.0.1:8737
export UAT_CONTROL_TOKEN=<admin-token>

uat token create --name web-ui \
  --scope sessions:read --scope sessions:write
uat token list
uat token revoke --id 019...
uat token whoami
```

`uat token create` prints the plaintext token once. `uat token list` never prints plaintext or hashes. Only the administrator token can create or revoke tokens.

## Storage

API tokens live in the `api_tokens` table in the control SQLite database:

```sql
CREATE TABLE IF NOT EXISTS api_tokens (
  id           TEXT PRIMARY KEY,
  name         TEXT NOT NULL,
  token_hash   TEXT NOT NULL UNIQUE,
  scopes_json  TEXT NOT NULL,
  created_at   TEXT NOT NULL,
  expires_at   TEXT,
  last_used_at TEXT,
  revoked_at   TEXT
);
```

The table is created on startup with `CREATE TABLE IF NOT EXISTS`, so existing databases need no separate migration. The plaintext format is `uat_` followed by 64 lowercase hexadecimal characters. Tokens are high-entropy random values, so SHA-256 is sufficient; the database never stores the plaintext.

`last_used_at` is updated at most once per minute. Expiry is parsed and compared in UTC. Revocation keeps the row for inspection. There is no automatic purge of old token records.

## Limits

UAT remains single-user. Scopes limit HTTP operations, not the authority of a session: a local `sessions:write` token can ask the agent to run commands as the `uat serve` process, and `config:write` can install MCP commands or credentials. Use a separate process or machine if clients need a stronger boundary.

There is no per-user owner isolation, audit log, rate limiting, or built-in TLS. Put a TLS terminator in front of a public listener. Allocator and executor tokens still have their own lifetime and are not expired or revoked by this API.
