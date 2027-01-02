# UAT for Node.js

Run `npm install @4fu/uat-sdk`, or download `4fu-uat-sdk-<version>.tgz`
from regular [GitHub SDK releases](https://github.com/4fuu/uri-agent/releases?q=sdk-v)
(`sdk-v<version>` tags). Follow the [installation guide](packaging/PACKAGE-README.md).
Use `startAgentTurn` or `openAgentSession` for Streaming agent v3 (real-time
updates, tool approvals and multi-tool sessions). `openSession` (v2) and
`startTurn` (v1) remain available with their existing contracts.

The ESM-only universal package supports Node.js **>=26.15.1 <27**, Linux x86_64
(glibc 2.39+), macOS 14+ on Apple Silicon, and Windows x64 (MSVC). Its native
triples live under `dist/{linux-x64,darwin-arm64,win32-x64}`; the loader selects
`process.platform`/`process.arch`, not every OS/CPU combination in npm metadata.
Each session runs in an isolated worker. Keep its matching library/worker
together. There is no browser/CommonJS build or cross-release ABI guarantee.
Windows storage inherits ACLs; read the
[native platform limits](../uat-ffi/ABI.md#native-platform-limits).

## Streaming agent v3 (`startAgentTurn`, `openAgentSession`)

Streaming agent v3 talks to the `uat_v3_*` C ABI (`uat.h` / `ABI.md` "Streaming
agent v3" and "Host tools"). It supports built-in workspace tools (`read`, `write`,
`edit`, `bash`, `grep`, `apply_patch`) plus host-declared custom tools
(`customTools` with async `execute` handlers), **per-call host approval**, live
persisted and transient session updates, inline text + base64 image input, strict
resume of persistent roots, input-ID cancellation and bounded close. MCP and
script execution (`code_exec`) are not enabled on v3. Runnable examples live in
[`examples/`](examples) (`one-shot.mjs`, `session.mjs`, `image-input.mjs`, `ask-user.mjs`).

### One-shot call

```ts
import { startAgentTurn } from '@4fu/uat-sdk';

const result = await startAgentTurn({
  model: process.env.MODEL!,
  endpoint: process.env.OPENAI_BASE_URL!, // includes API prefix, e.g. /v1
  key: process.env.OPENAI_API_KEY!,
  cwd: '/absolute/project',
  data: '/absolute/private-data',        // outside cwd, dedicated to one worker
  tools: ['read', 'bash'],
  prompt: 'Run the tests and report the failure summary.',
  approve: request => request.name === 'bash' && String(request.arguments.command).startsWith('npm test'),
  onEvent: event => { /* optional real-time observer */ },
});
if (result.status === 'completed') console.log(result.text);
```

`startAgentTurn` opens a persistent v3 session, runs one input to its final
result and **closes and reaps the worker before resolving**. Pass `input`
(string, block array or `{ content }`) or `prompt` (text shorthand), never both.
`signal` (pre-aborted -> `{ id: null, status: 'cancelled' }` without spawning a
worker), `approve` and `onEvent` apply to that turn. Malformed options reject
with `TypeError`; open failures reject with `SessionOpenError` (`'invalid'` or
`'failed'`). If the turn completed but close did not report `'closed'`, the
result status is `'close_failed'`.

### Session and strict resume

`openAgentSession(options): Promise<AgentSession>` validates synchronously
(throws `TypeError`) and resolves with an `AgentSession` or rejects with
`SessionOpenError` (`status` `'invalid'` or `'failed'`):

- `session.id` — durable v3 session ID (safe to read after close).
- `session.closed` — `true` immediately once `close()` is called.
- `session.submit(input, options?)` — synchronous submission. Returns
  `{ status: 'submitted', id, result, cancel }` or
  `{ status: 'busy' | 'cancelled' | 'invalid' | 'unknown' | 'failed' }`.
  Handle-local IDs start at 1 and increase per accepted input on that handle.
- `session.run(input, options?)` — resolves `Promise<AgentTurnResult>` with
  `{ id, status: 'completed', text }` or `{ id, status }`. When no input starts,
  `id` is `null` and `status` is the non-submission status. Precedence matches v2:
  `TypeError` validation first -> closed session `'invalid'` -> poisoned session
  `'unknown'` -> pre-aborted `signal` `'cancelled'` -> submit.
- `session.stream(input, options?)` — returns an `AgentEventStream`
  (`AsyncIterable<AgentEvent>` with `id`, `status`, `result`, `cancel()`). The
  stream yields real-time events in order, always ends with one `final` event and
  then completes. Breaking out early detaches that iterator without cancelling
  the native input (`stream.result` still settles; call `cancel()` to cancel).
- `session.close()` — idempotent; repeated/concurrent calls return the same
  promise and status.

`options` for v3 open/one-shot:

| Field | Meaning |
| --- | --- |
| `model`, `endpoint`, `key`, `cwd`, `data` | Required non-empty strings; `cwd` and `data` absolute. |
| `resume` | Omit or `null` for a fresh persistent root. Exact idle v3 ID to resume; `'latest'` is rejected. |
| `tools` | Own-property array of distinct names from built-ins (`read`, `write`, `edit`, `bash`, `grep`, `apply_patch`) or declared `customTools` names. Default `[]`. Inherited `tools` is ignored. Ordered selection is frozen on the session. |
| `customTools` | Own-property array of `CustomToolDefinition` (`name`, `description`, `parameters`, `execute`). Default `[]`. Declaration alone never enables a tool; list its name in `tools` too. Frozen on session and required identically on resume. |
| `systemPrompt` | `{ mode: 'inherit' }` (default), `{ mode: 'append', content }` or `{ mode: 'replace', content }`. Frozen on session. |
| `api` | `openai-completions` (default), `openai-responses`, `anthropic-messages` or `google-generative-ai`. |
| `provider`, `thinking` | `provider` default `'custom'`; `thinking` in `off` (default), `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. |
| `contextWindow`, `maxOutputTokens` | Positive safe integers (omit for provider defaults). |
| `headers` | Plain object mapping non-empty header names to string values. |
| `imageInput` | Boolean, default `false`. Must be `true` to submit image blocks; image blocks without it are rejected as `'invalid'`. |
| `approve` | Session default `ToolApprover` (`(request) => boolean \| Promise<boolean>`). Omit to **deny** all approval requests. |
| `onEvent` | Session-level `(event: AgentEvent) => void` observer. Exceptions are isolated; listeners never authorize tools. |

Strict `resume` requires an existing unarchived v3 root with the **same**
`cwd`, `endpoint`, `model`, provider/model settings, `systemPrompt`, **ordered**
`tools`, `customTools` declarations (object key order ignored, array order and
descriptions/schemas exact), `api`, `contextWindow` and `imageInput`, a clean idle tail (same
clean-boundary rules as v2), no pending inputs and no other live worker owning
`data`. Mismatches and non-clean tails reject with `SessionOpenError('failed')`;
`resume: ''` or relative `data`/`cwd` reject with `SessionOpenError('invalid')`.
Credentials and `headers` may rotate; the caller owns tenant identity.

### Text, image and size rules

`input` accepts:
- a string (converted to one text block);
- an array of blocks, or `{ content: blocks }`, with ordered blocks:
  `{ type: 'text', text }` and `{ type: 'image', mimeType, data }` (`data` is
  base64 without a `data:` prefix; `imageBlock(bytesOrBase64, mimeType)` builds
  this block for you).

Malformed JS types, NUL characters and lone UTF-16 surrogates throw `TypeError`
synchronously (or reject `run`/`startAgentTurn`). Semantic input rejections —
empty content, whitespace-only text without an image, invalid base64, unsupported
MIME type, image without `imageInput: true`, or JSON input over **4 MiB** — return
`{ status: 'invalid' }` before any provider request. Buffers and `text` are
length-delimited UTF-8 and may contain NUL.

### Real-time events and gap handling

`AgentEvent` is a discriminated union on `type`:
- `{ type: 'update', inputId, update }` — `update` is the native `SessionUpdate`
  JSON or gap marker:
  - `{ update: 'persisted', event: { sequence, at, kind, ... } }`
  - `{ update: 'transient', event: { kind, ... } }`
  - `{ update: 'gap', after }`
  - `{ update: 'budget', usage, exceeded }` — non-persistent budget report sent right before `final` when budget limits were set
- `{ type: 'approval', inputId, request: { inputId, name, arguments } }` —
  observability only; emitted whether or not an approver is configured.
- `{ type: 'callback', inputId, name, arguments }` — observability for a host tool
  callback; executing the handler never depends on consuming this event.
- `{ type: 'final', inputId, result }` — terminal outcome of that input. Observers
  receive an independent deeply frozen result copy: mutating `e.result` cannot
  change the `result` promise value.

Persisted `assistant_text` text replaces provisional `transient` deltas. When a
`gap` marker arrives, discard provisional progress since sequence `after`: the
worker replays persisted events in sequence before delivering another approval
or the final result, **or** (under local queue saturation) excess UPDATE frames
were coalesced. Replay and updates never grant tool permission.

### Bounded queues and parameter isolation

- **Approvals, callbacks, budget reports and final results are never dropped**, and
  **cancel and `close()` never wait for queues to drain**. The native reader thread
  keeps draining `uat_v3_next` without blocking on JS.
- In C++ before TSFN handoff, unprocessed `UPDATE` items (excluding top-level budget
  reports — see below) are bounded to at most **256 items** and **8 MiB** total
  payload bytes; excess `UPDATE`s coalesce into a
  single backpressure `gap` notification (`after` = last delivered persisted
  sequence). On the JS side, `stream()` keeps a bounded local queue (at most 256
  buffered updates / 8 MiB plus at most one pending coalesced `gap` marker, and
  all `approval`/`callback`/`final` events). Local coalesced `gap.after` is the
  highest persisted sequence **actually enqueued** for that stream (never a
  dropped sequence number); consumers can also detect persisted `sequence` jumps
  and resync from durable history. `update` payloads and approval views delivered
  to JS are deeply frozen.
- **Parameter isolation (anti-tampering):** `approve`, `onEvent` observers (both
  session and per-run) and `stream()` consumers each receive **separate deep
  copies** of `arguments` (nested objects/arrays included), and approval/observer
  views are **deeply frozen**. Mutating an observer's view cannot change what
  `approve` sees or what the worker executes. Host `execute` receives its **own
  separate deep copy** of callback `arguments`, so local mutations inside a
  handler never affect `approve` or observers. Malformed `APPROVAL` frames are
  **denied (`allow=0`) immediately without calling `approve`**; malformed or
  unregistered `CALLBACK` frames never invoke `execute` and receive a fixed safe
  `ok:false` response. **Numerically lossy arguments are rejected before
  `approve`/`execute` in both default and queue modes:** a string-aware JSON token
  scanner (skipping string values and keys, so strings/keys containing digits like
  `"9007199254740993"` never false-trigger) rejects any numeric token that is
  non-finite or an integer outside `Number.isSafeInteger` (including nested or
  negative integers and scientific/exponent forms). Lossy `APPROVAL` frames deny
  via `decide(..., false)` without calling `approve` or emitting rounded argument
  events; lossy `CALLBACK` frames never call `execute` and reply with a fixed
  `ok:false` business error instead of operating on a rounded ID.

### Host tools (`customTools`)

Register async functions alongside JSON Schema declarations with
`defineCustomTool` or plain object literals:

```ts
import { defineCustomTool, startAgentTurn } from '@4fu/uat-sdk';

const lookupTicket = defineCustomTool<{ id: number }>({
  name: 'lookup_ticket',
  description: 'Look up a ticket by ID',
  parameters: {
    type: 'object',
    properties: { id: { type: 'integer' } },
    required: ['id'],
    additionalProperties: false,
  },
  execute: async (args, context) => {
    const res = await fetch(`https://tickets.internal/${args.id}`, { signal: context.signal });
    if (!res.ok) return { ok: false, message: `Ticket lookup failed (${res.status})` };
    return { ok: true, content: await res.text() };
  },
});
```

- **Names and schemas:** ASCII letters, digits and underscores only; no
  duplicates, built-in collisions or `context_`/`session_`/`write_binary`/
  `code_exec`/`mcp` names (structural violations throw `TypeError`). Descriptions
  must be nonblank. `parameters` must be an object JSON Schema using local `#`
  fragment references only (`additionalProperties: false` recommended/required
  by ABI); external `$ref`s or invalid schemas fail open with
  `SessionOpenError('failed')` without fetching URLs or opening referenced files.
  Malformed declaration types throw `TypeError`.
- **Execution order:** only a `CALLBACK` (`kind = 3`) frame invokes `execute`.
  Updates, model text, replay and `APPROVAL` frames never invoke it. Selected
  custom tools still emit `APPROVAL` first (`approve` must return literal `true`),
  and the worker validates `arguments` against the JSON Schema before sending
  `CALLBACK`: denied calls and schema-invalid arguments return a failed tool
  result to the model **without** invoking `execute`. Requests are serial.
- **Results:** return `{ ok: true, content: string, images?: [{ mimeType, data }] }`
  or `{ ok: false, message: string }` (`data` may be base64 string or `Uint8Array`;
  `mimeType` must be `image/png`, `image/jpeg`, `image/gif` or `image/webp`).
  Business errors (`ok: false`, nonblank `message`) reach the model as failed tool
  results and the turn continues. Images require session `imageInput: true`.
  Unknown extra fields (such as `stop_turn`) are **never forwarded**; malformed
  return values, invalid/oversized images or >4 MiB responses are converted to
  valid generic failure responses locally so `uat_v3_respond` never rejects the
  payload and leaves the worker hanging.
- **Errors and cancellation:** if `execute` throws synchronously or rejects, the
  model receives only the fixed generic message `Host tool execution failed`
  (`ok:false`) — exception messages, stacks or non-Error thrown values **never
  leak to the model** and the turn continues. `context.signal` aborts when the
  input is cancelled (including via `AbortSignal` or `submission.cancel()`),
  completes or closes; pass it to `fetch`/timers to cancel host-side work.
  Late handler resolutions/rejections after cancel, completion or close never
  call `uat_v3_respond` (tokens also expire natively). Cancellation does not undo
  external effects already performed by host code. See `examples/ask-user.mjs`
  for an `ask_user` human-question tool with `readline`.

### Per-task budgets (`budget`)

Pass `budget` on an individual submission (`submit`/`run`/`stream` `options.budget` or
`startAgentTurn` `options.budget`). Omitting it or passing `null` restores
unlimited use with automatic pricing for that task only.

```ts
const result = await session.run('Fix the pricing bug.', {
  budget: {
    maxModelCalls: 3,
    maxTokens: 10000,
    maxCostUsd: 0.25,
    pricing: { input: 2, output: 8, cache_read: 0.5, cache_write: 3 },
  },
});
if (result.budget) {
  console.log(result.budget.usage.total_tokens, result.budget.exceeded);
}
```

- **Limits and pricing:** `maxModelCalls` (also accepts snake_case `max_model_calls`),
  `maxTokens` (`max_tokens`), `maxCostUsd` (`max_cost_usd`). `pricing` defaults to
  `'auto'` (model catalog rates; absent/all-zero untiered rates treated as unknown);
  `'unknown'` forces unknown pricing; explicit object must give all four USD-per-1M
  rates (`input`, `output`, `cache_read`, `cache_write`, `cacheRead`/`cacheWrite` aliases
  accepted; four explicit zeros mean free use).
- **Strict JS numeric validation (no silent `null` budgets):** call/token limits must be
  **nonnegative safe integers** (`Number.isSafeInteger`, `0` allowed); `maxCostUsd`
  and explicit rates must be **finite non-negative numbers**. `NaN`, `Infinity`,
  `-Infinity`, negative values, non-safe integers, explicit `null` field values,
  partial rate objects, unknown keys (typos) or non-object budgets return
  `{ status: 'invalid' }` from `submit` and `{ id: null, status: 'invalid' }` from
  `run`/`startAgentTurn` **before calling FFI** — they never get stringified to JSON
  `null` (which native `Option` would interpret as "no limit"!) and never consume an
  input ID or reach the model.
- **Budget behavior:** zero in any limit blocks the first request; call limit includes
  retries; a dollar limit blocks requests with unknown pricing. A single response can
  exceed token/cost limit before usage arrives — the full response is counted and tools
  are **stopped before execution**. Reaching a limit exactly permits a final answer.
  Omitting/null `budget` or a pricing-only `budget` emits **no budget report**.
- **Budget report exposure (survives slow readers):** for each turn with a limit, worker
  sends one non-persistent `UPDATE` (`{"update":"budget","usage":{...},"exceeded":...}`) right
  before `FINAL`. The SDK exposes it both as a real-time `'update'` event
  (`event.update.update === 'budget'`) **and** on the final `AgentTurnResult.budget`
  (`{ usage, exceeded }` — also preserved on `session.stream()` `final` event and
  `result`, never coalesced or dropped by C++/JS update queues even under flood or
  when iterating only after `stream.result`). `usage.total_tokens` includes cache counts
  and reasoning once inside output; treat `cost_usd` as partial when
  `unreported_calls` or `unpriced_reports` is nonzero. `exceeded` is `null` unless a
  limit stopped the turn (`'model_calls'`, `'tokens'`, `'cost'` or `'unknown_price'`).
  Reports are non-persistent (never stored in `events` SQLite table).
  Only an UPDATE whose **top-level** JSON `"update"` member is the string `"budget"`
  is treated as a budget report (checked with a bounded structural JSON scanner, not
  a substring search); a nested `{"update":"budget"}` inside tool `arguments` or other
  event fields remains an ordinary coalescible update, while real budget reports are
  never coalesced regardless of key order or whitespace.
- **Independent terminal status 8:** budget-stopped turns produce
  `result.status === 'budget_exceeded'` (`FINAL.status = 8`, `UAT_V3_BUDGET_EXCEEDED`),
  even when `outputSchema` was requested (no `value` in that case). `8` is only a
  `FINAL.status` (call code is `OK`), never poisons the session and is never
  auto-retried; subsequent tasks continue and default back to unlimited when `budget`
  omitted/null.

### Lifecycle hooks (`hooks`)

Opt-in live gates per open handle via `options.hooks` on `openAgentSession` or
`startAgentTurn`:

```ts
const session = await openAgentSession({
  ...config,
  hooks: {
    timeoutMs: 10_000, // 1..600000 ms integer (default 30000)
    beforeInput: async (ev, ctx) => policyAllowsInput(ev.inputId, ctx.signal), // literal true only
    beforeModel: async (ev, ctx) => rateLimitAllows(ev.estimatedContext, ctx.signal),
  },
});
```

- **Handle-scoped, explicit on reopen:** hooks belong to the open handle. Reopening or
  `resume` never inherits prior hooks or replays past hook decisions; pass `hooks`
  explicitly on every open that needs gates. Only configured switches are enabled in
  native `hooks` JSON (`before_input`, `before_model`, `timeout_ms`); `timeoutMs`
  outside integer 1..600000 or non-function callbacks throw `TypeError`.
- **Strict shape and key check before any session is opened:** `hooks` must be a
  plain object (prototype `Object.prototype` or `null`) whose only own keys are
  `beforeInput`, `beforeModel` and `timeoutMs`. Unknown keys — including snake_case
  `before_input`/`before_model`/`timeout_ms`, misspellings like `beforeModle`, and
  unknown keys whose value is `undefined` — as well as class instances, `Date`, `Map`,
  arrays, custom-prototype objects or primitives throw **`TypeError` synchronously**
  in `openAgentSession` and reject with `TypeError` before native open in
  `startAgentTurn`. No worker is spawned, no database is created and no model HTTP
  request is sent, so a typo never silently runs without the intended gate.
- **Separate callbacks, never tool approval:** `beforeInput` fires after schema
  preflight and before recording input (`{ hook: 'before_input', inputId, textBlocks, imageBlocks }`).
  `beforeModel` fires before each provider request including retries and post-tool
  requests (`{ hook: 'before_model', inputId, attempt, estimatedContext }` — `attempt`
  starts at 1 per turn). Payloads contain **counts only** (no prompt text, images,
  history, tool arguments, credentials or system prompt). Hook tokens are answered via
  `uat_v3_decide` (`1` allow / `0` deny); `approve` is **never** called for hook frames
  and hook callbacks are never called for `APPROVAL`/`CALLBACK` frames.
- **Explicit allow required:** only a resolved literal `true` permits proceeding.
  `false`/`undefined`/non-`true` values or thrown/rejected errors deny (`0` -> `HOOK_DENIED`).
  Hook allow never authorizes a tool, and `approve` returning `true` never permits a hook.
- **Timeout, cancellation, late replies and close:**
  - Worker enforces a monotonic `timeout_ms` deadline per hook from issue time
    (`timeoutMs`). Expiry produces `{ id, status: 'hook_timeout' }` (`FINAL.status = 10`).
    Late resolutions of a timed-out hook promise never call `uat_v3_decide` locally
    (and native worker ignores late hook answers even in race windows).
  - `context.signal` (`AbortSignal`) aborts on input cancel, `close()` or hook
    settlement/timeout/invalidation so cooperative hook work (`fetch` etc.) can cancel.
  - Cancelling an input while waiting on a hook yields `cancelled` (`FINAL.status = 3`)
    and voids the token; `close()` voids pending hooks immediately and never waits for
    user hook promises (pending hooks answered by cancel/close never replay).
  - Blocking at `before_input` adds **no input history** and produces **no budget report**
    and **no model call**. Blocking at `before_model` keeps prior history and tool
    effects, and no request reaches the provider for that blocked attempt.
- **FINAL statuses 9 / 10 and budget precedence:** denied hooks finish with
  `'hook_denied'` (`FINAL.status = 9`), timed-out hooks with `'hook_timeout'`
  (`FINAL.status = 10`). Both are only `FINAL.status` (call code `OK`), do not poison
  the session and are never auto-retried. Budget checks run before `before_model`
  (zero call limit yields `budget_exceeded`/8 without a model hook). Once a model
  attempt starts at cap (`maxModelCalls: 1`), hook denial/timeout or cancellation
  while waiting preserves `hook_denied` (9) / `hook_timeout` (10) / `cancelled` (3)
  rather than reporting budget exceeded (8).

### Per-input structured output (`outputSchema`)

Pass `outputSchema` in `AgentRunOptions` (`session.submit`/`run`/`stream`) or
`AgentTurnOptions` (`startAgentTurn`) to request a JSON answer for **one input**:

```ts
const result = await session.run('Summarize ticket 42 as JSON.', {
  outputSchema: {
    type: 'object',
    properties: { open: { type: 'boolean' }, id: { type: 'integer' } },
    required: ['open', 'id'],
    additionalProperties: false,
  },
});
if (result.status === 'completed' && 'value' in result) {
  console.log(result.value, result.text); // parsed validated value + original text
}
```

- **Omitted or `null`** `outputSchema` keeps ordinary text behavior: result is
  `{ id, status: 'completed', text }` with no `value` property and no schema
  instruction added to model requests.
- **Non-object `outputSchema` values** (string, number, boolean, array) are
  rejected by `uat_v3_submit` with `INVALID` on submit: `submit` returns
  `{ status: 'invalid' }` and `run`/`startAgentTurn` resolve `{ id: null, status: 'invalid' }`
  without consuming an input ID or contacting the model.
- **Local schema compilation:** schemas using external `$ref`s (e.g. `https://...`,
  `file://...`) or invalid JSON Schema compile-fail **locally** and produce
  `result.status === 'invalid_schema'` (native `FINAL.status = 7`,
  `UAT_V3_INVALID_SCHEMA`) — `submit` itself still returned `'submitted'`, **no
  model request is sent, no tools run and no input history is recorded**.
- **Valid schema + model answer:** the schema is appended to the model's system
  instruction **for this input only** (including follow-up requests after tool
  calls; cleared afterwards, stored session prompt and user/assistant transcript
  unchanged). `FINAL.status = OK` returns original UTF-8 JSON bytes: result is
  `{ id, status: 'completed', text, value }` with `text` the exact original string
  and `value` its parsed value (already validated by the worker against the schema).
- **INVALID_OUTPUT (6):** a completed turn whose answer is missing, not valid JSON,
  wrapped in Markdown fences or fails schema validation produces
  `{ id, status: 'invalid_output' }` (`FINAL.status = 6`,
  `UAT_V3_INVALID_OUTPUT`), without `text`/`value` bytes. Model failure stays
  `'failed'` and cancellation stays `'cancelled'`.
- **No auto-retry, never poisons session:** neither `6` nor `7` is a C call return
  code (`uat_v3_next` returns `OK` with those `FINAL.status` values) and neither
  poisons the session. The SDK **never retries** (`6` turn already ran and tools
  may have had side effects; updates and persisted terminal events do not certify
  a valid result). The next submission on the same session proceeds normally.

### Async tool approval (fail closed)

**Every selected tool call requires a decision.** `approve(request)` receives
`{ inputId, name, arguments }`. Only a resolved literal **`true`** sends
`allow = 1`:

| Approver behavior | Decision |
| --- | --- |
| `approve` omitted | **deny** (`0`) |
| returns/resolves `true` | permit (`1`) — permission sent, not proof of execution |
| returns/resolves `false`, `undefined`, `null`, `0`, `'yes'`, `{ allow: true }` or any non-`true` value | **deny** (`0`) |
| throws synchronously or rejects its promise | **deny** (`0`) |

Unselected tools are rejected by `uat-core` tool selection before approval (the
model receives `Error: unknown model tool: ...` and the turn continues). Denied
selected tools produce an `Error:` tool result and the turn continues.

Tokens are 32-byte single-use secrets kept in native memory, never exposed on
public `ToolApprovalRequest` objects. Approval tokens only answer `APPROVAL`
(`uat_v3_decide`); `CALLBACK` tokens only answer host results (`uat_v3_respond`) —
cross-kind or stale tokens return `INVALID` natively without consuming the
pending request. Cancellation, turn completion, `close()` or session reopen
invalidates outstanding tokens: pending `approve` and host `execute` continuations
are marked void locally and **late results never call `uat_v3_decide` or
`uat_v3_respond`**. `request` and nested `arguments` passed to `approve` are
deeply frozen and isolated from observer copies.
Tool execution is not sandboxed: commands and file tools can reach anything the
worker can access, including outside `cwd`. Inspect `name` and `arguments`
carefully, isolate the worker, treat event/tool/error payloads as sensitive and
never log `options` (it contains `key`).

### Cancellation, close, errors and native threading

- **Input-scoped cancellation:** `submission.cancel()` (or `AbortSignal` abort
  during `run`/`submit`) cancels only that input ID. Cancellation during observer
  delivery (including synchronous `ac.abort()` or `submission.cancel()` inside
  `onEvent` on `'approval'`/`'callback'`, or microtasks queued before handler
  execution) prevents `approve`/`execute` from being invoked at all — even before
  native cancellation frames return. Repeated calls are
  idempotent; stale or late cancels never touch later inputs. Native `uat_v3_cancel`
  starts one 3-second deadline for reading the outcome; `uat_v3_next` skips queued
  approvals after cancellation and continues to the actual terminal frame
  (`completed` if cancellation lost the race, `cancelled` or `failed`). On normal
  cancellation/failure the session accepts further submissions.
- **Close:** `close()` sets `closed` immediately, voids pending approvals,
  cancels any active native input and **joins the native reader thread before
  calling exclusive `uat_v3_close`** on a background thread. Native close drains
  unread frames within its own deadline and consumes the handle even on failure.
  Turn `result` promises settle (they never wait for user `approve` promises or
  slow `stream()` consumers). Close statuses: `UAT_V3_OK` -> `'closed'`,
  `UAT_V3_INVALID` -> `'invalid'`, `UAT_V3_UNKNOWN` -> `'unknown'`, otherwise
  `'failed'` (a session poisoned by `UNKNOWN` also reports close `'unknown'`).
  Close after cancelling an active turn on a healthy session reports `'closed'`.
- **UNKNOWN poisons the session:** transport loss, oversized replies, worker
  death before response or uncertain completion surfaces as turn `'unknown'`
  and poisons the session: later `submit`/`run` return `'unknown'` **without
  calling `uat_v3_submit` or contacting the provider**. Close the session and
  reconcile `sessions.db` from a separate process. Never automatically retry an
  `'unknown'` turn; an HTTP 400 body containing "cancelled" is `'failed'`, not
  `'cancelled'`.
- **Threads and non-blocking reader:** `uat_v3_open` (`uat-v3-open`), blocking
  `uat_v3_next` loops (`uat-v3-next`) and exclusive `uat_v3_close` (`uat-v3-close`)
  run on dedicated `std::thread`s, never on libuv's pool. `submit`, `cancel` and
  `decide` run on the main thread under a mutex (`submit` has native bounded send
  budget). The native reader thread hands frames to the main thread through an
  unbounded TSFN with `napi_tsfn_nonblocking`: **it never waits for JS callbacks
  or slow consumers**. Every non-null `uat_v3_next` buffer is freed once with
  `uat_v3_free`; terminal items are preallocated on the main thread so heap
  exhaustion on the reader cannot strand a turn. Open/close `DeferredSlot` and
  TSFN handoff cleanup mirror v2's delivery-failure protections.
- **Main thread only & abandonment:** `openAgentSession` throws synchronously
  with `/main thread/` in `worker_threads` Workers (they do not load the native
  addon); async `startAgentTurn` rejects with the same error. GC of an abandoned
  wrapper triggers background `dispose()` via `FinalizationRegistry` (native
  callback routing uses `WeakRef`/`WeakMap` so it does not root the wrapper).
  Always `await session.close()` deterministically; do not rely on GC timing.

### Task queue (`queue: true`)

Opt-in concurrent submission queue over `uat_v3_next_ex` / `uat_v3_command` /
`uat_v3_shutdown` (contract in `sdk/uat-ffi/ABI.md` "### Task queue"). Omitting `queue`
(or passing `queue: false`) keeps single-task default mode with `BUSY`, numeric
`frame.input_id` and unchanged frame shapes. `startAgentTurn` is always default
single-task mode (passing `mode` on a default session throws `TypeError`).

> **Native build requirement:** the Node binding links `uat_v3_next_ex`,
> `uat_v3_command` and `uat_v3_shutdown` directly (native client revision
> `264b5510`+), and `queue: true` runs against the durable task ledger in the
> bundled `uat-worker` from native revision `59851f0b`+ (earlier workers reject
> `queue: true` at open with `SessionOpenError('failed')` and clean teardown).
> Default (non-queue) sessions work normally. Queue behavior below is verified
> end-to-end against the bundled `59851f0` `uat-worker` with a loopback HTTP model
> provider, against the real native client driven by a deterministic
> socket-protocol mock worker, and under an `LD_PRELOAD` C protocol shim.

```js
import { openAgentSession } from '@4fu/uat-sdk';

const s = await openAgentSession({
  ...config,
  queue: true,
  approve: req => policyAllows(req.name, req.arguments, req.opId, req.inputId),
  onEvent: ev => {
    // 'accepted' | 'update' | 'approval' | 'callback' | 'final' | 'closed'
    console.log(ev.type);
  },
});

const a = s.submit('Inspect module A');
const steer = s.submit('Focus on exports', { mode: 'steer' }); // mode: 'prompt' (default) | 'steer'
await Promise.all([a.result, steer.result]);
s.shutdown();            // stops admission, drains through CLOSED -> { type: 'closed' } onEvent
await s.close();         // exclusive close; also safe without prior shutdown()
```

See `examples/queue.mjs` for a complete runnable example.

- **Overloads and types:** `openAgentSession({ ...config, queue: true })` (typed
  `AgentQueueSessionOptions` or literal `queue: true`) returns `Promise<AgentQueueSession>`;
  default options return `Promise<AgentSession>`. `AgentQueueSession` has
  `queue: true`, `reconcileOnly: boolean`, `submit`, `run`, `command`, `getTask`,
  `waitTask`, `listTasks`, `cancelTask`, `reconcile`, `shutdown` and `close`.
- **One persistent reader, `op_id` routing, decimal string IDs:**
  - On open the native bridge starts **one persistent reader thread** looping on
    `uat_v3_next_ex` even while idle, and never calls `uat_v3_next` or `uat_v3_cancel`
    on a queue handle. Multiple concurrent `submit` calls do not return `BUSY`.
  - **64-bit IDs never pass through a JS `Number`.** `opId` (handle-local operation
    ID), durable `inputId` (durable task input ID), ledger `task.input_id` and
    `task.absorbed_by` are **decimal strings without leading zeros**. Nonzero decimal
    ID strings are required for `getTask`/`waitTask`/`cancelTask` IDs, `afterInputId`
    cursors and `command` inputs; invalid values throw `TypeError` synchronously
    before FFI. All JSON sent to `uat_v3_command` encodes IDs as strings (`"42"`, never
    `42` or `"042"`). Durable IDs are `null` in JS events/results until `ACCEPTED`
    assigns them (C frame `input_id == 0`), and on pre-admission `FINAL`.
  - Host frames (`APPROVAL`, `CALLBACK`, `HOOK`) and `RESULT` are routed by **`opId`**
    (`frame.op_id` from `next_ex`), never by `inputId`. `before_input` hooks have
    `inputId === null` and can overlap across several operations simultaneously;
    pending approvals, callbacks and hooks are tracked per token/entry and
    invalidated by `opId` only. `decide`/`respond` pass the exact `opId` string and
    32-byte single-use token to native FFI (parsed back to exact `uint64_t` in C++).
    Per-task host callbacks receive queue contexts (`req.opId`, `ctx.opId`,
    `ev.opId`); on `AgentQueueSessionOptions` inline `approve`/`hooks`/`customTools`/
    `onEvent` callbacks are contextually typed with union parameter types so both
    spread default `AgentSessionOptions` and queue-only shapes type-check — narrow
    `typeof ev.inputId === 'string'` or `'opId' in ev` when needed.
- **Submissions and results (`AgentQueueTaskResult`):**
  - `submit(input, options?)` validates input blocks, `outputSchema`, `budget` and
    `mode` (`'prompt'` or `'steer'`), returns
    `{ status: 'submitted', opId: string, result: Promise<AgentQueueTaskResult>, cancel(): void }`
    (or `{ status: 'invalid' | 'busy' | 'cancelled' | 'unknown' | 'failed' }` without
    throwing). Argument `TypeError`s are synchronous. `run(input, options?)` awaits
    `submit().result` and resolves `{ opId: '0', inputId: null, status: ... }` when
    submission did not start. Per-run `approve`, `onEvent`, `outputSchema`, `budget`
    and `AbortSignal` work like default mode; `AbortSignal` cancel uses queue cancel
    by `op_id`.
  - Events delivered to session `onEvent` and per-run `onEvent` (all listeners
    exception-isolated; `inputId`/`opId` strings or `null` where unknown/zero):
    - `{ type: 'accepted', opId, inputId: string, kind }` — durable admission
      confirmation (once per admitted submission, `kind` `'prompt'` or `'steer'`).
    - `{ type: 'update', opId: string | null, inputId: string | null, update }` —
      session/task updates (`opId`/`inputId` `null` for session-wide zero-ID updates).
    - `{ type: 'approval' | 'callback', opId, inputId, ... }` and `{ type: 'final', opId, inputId, result }`.
    - `{ type: 'closed' }` — native `CLOSED` (kind 7) frame after `shutdown()`, end of stream.
  - `result` (`AgentQueueTaskResult`) resolves with `{ opId, inputId, status, ... }`:
    - `'completed'`: `text` (from task record `text` only on success), `task` (verbatim
      deep-frozen ledger record with string `input_id`, all keys unchanged), and `value`
      when the result uses structured output; `budget` from task record when present.
      Structured decoding uses native task record `structured` (boolean schema-applies
      flag, which for an absorbed steer reflects the main task's schema rather than the
      steer's own `output_schema`) and falls back to the turn's submitted `outputSchema`
      presence only when `structured` is absent (older native or stubs).
    - Non-`completed` statuses keep `task` (and `state`, `budget`) when a task record was
      supplied. `status` is mapped **by `task.state` first**, never by merging on
      numeric `status`/`FINAL.status`:
      - `state: 'interrupted'` (`status: 2` in ledger) -> **`status: 'interrupted'`**:
        outcome is unknown/uncertain. **Never automatically resubmit or retry it.**
        It does not poison the handle for other tasks.
      - `state: 'unexecuted'` (`status: 2` in ledger) -> **`status: 'unexecuted'`**
        (skipped/queued work never executed — never merged into `'failed'`).
      - `state: 'cancelled'` -> `'cancelled'`; otherwise numeric `status` maps
        `8 -> 'budget_exceeded'`, `9 -> 'hook_denied'`, `10 -> 'hook_timeout'`,
        `6 -> 'invalid_output'`, `7 -> 'invalid_schema'`, `3 -> 'cancelled'`,
        `1 -> 'invalid'`, `2 -> 'failed'`, else `'unknown'`.
      - Pre-admission error `FINAL` (`input_id = 0`, no bytes) resolves its matching
        `opId`'s `result` with `inputId: null` and mapped status (e.g. `'hook_denied'`,
        `'cancelled'`), without a `task` record.
    - Steers absorbed by a main task keep `task.absorbed_by` (main task's durable
      `input_id` string) and share its outcome/answer/budget in their final record.
      `'absorbed'` is intermediate (visible via `getTask`); count budget usage once per
      `absorbed_by ?? input_id`.
- **Cancellation semantics (unified across all cancel entry points, never auto-retry):**
  - All cancel entry points share the same local host-side-effect blocking once the
    cancel command is accepted for transmission (`uat_v3_command` returns OK):
    - `sub.cancel()` (fire-and-forget, also used by `AbortSignal`), which works **even
      while `ACCEPTED` is still unread**;
    - `await s.cancelTask({ opId })` or `await s.cancelTask({ inputId })` (awaits the
      cancel command `RESULT` and resolves `{ inputId, absorbedBy }`);
    - `s.command({ op: 'cancel', opId })` or `s.command({ op: 'cancel', inputId })`.
  - **Immediate local host cancellation (synchronous with the call):** pending
    approvals/callbacks/hooks for the target are voided, their tokens are never
    answered late, pre-microtask `approver`/`execute`/hook callbacks never run, and
    **in-flight `execute` and hook `context.signal` abort immediately** (aborting
    cooperative work without waiting for worker `RESULT`/`FINAL`). Late resolutions
    of in-flight `approver`/`execute`/hook promises never call `uat_v3_decide` or
    `uat_v3_respond` after cancel. Queue handles never call `uat_v3_cancel`.
  - **Isolation:** local cancellation only touches tasks that already exist at the
    time of the call: `opId` cancel matches only that `opId`; `inputId` cancel matches
    local turns that already exist in JS with that exact durable `inputId` string, plus
    existing local turns whose `ACCEPTED` was still unread at cancel time whose
    subsequent binding matches that `inputId` (tracked per existing turn and cleared
    once bound or settled). An `inputId` that has no matching existing task (for
    example a future ID whose native cancel fails with `FAILED`) is **never latched**,
    so later submissions or submissions after a failed cancel are never affected and
    pending tracking never accumulates. Neighboring
    tasks' approvals, callbacks, hooks, `input_id=0` hooks and signals are untouched,
    and cancelling an absorbed steer (by its `opId` or its own durable `inputId`)
    never aborts or cancels the main task it was absorbed into (`absorbed_by`).
  - Local cancel does **not** pre-resolve `sub.result` with `'cancelled'`: actual
    outcome still comes from native `FINAL`/ledger because persistence or completion
    can win the race. `OK` on a command confirms transmission only.
  - **Strict `cancelTask` / cancel command input (no object spread rewriting):**
    `cancelTask` accepts only `{ opId: string }` or `{ inputId: string }`. Its target
    object is **never spread** into the command JSON; extra own keys such as `op`
    (`{ op: 'reconcile', inputId }`), `input_id`, `extra`, or passing both `opId` and
    `inputId` throw `TypeError` synchronously before any FFI call. `command({ op: 'cancel', ... })`
    likewise allows only `op` plus exactly one of `opId` or `inputId` and rejects other
    own keys with synchronous `TypeError`. Native client rules still apply: cancel by
    `op_id` for an unknown/already-consumed local operation is rejected locally with
    `AgentCommandError` code `'invalid'` — use the durable `inputId` after consuming
    `FINAL` or reopening. An absorbed steer reports its main ID without cancelling the
    main task.
- **Ledger and reconciliation commands (`RESULT` routed by command `opId`):**
  - `getTask(inputId)` -> `Promise<AgentTaskRecord | null>`; `waitTask(inputId)` ->
    `Promise<AgentTaskRecord | null>` (terminal record, `null` if missing, or immediate
    `orphaned: true` pending record when no worker owns it). Waits resolve via `RESULT`
    and never consume a task's `FINAL`/`result`; the persistent reader keeps draining
    the whole session while a `waitTask` is pending. `command({ op, ... })` is the
    generic command form returning the parsed deep-frozen JSON.
  - `listTasks({ afterInputId?, limit? })` -> `{ tasks, nextAfter, hasMore }` (limit
    default 50, integer 1..100; cursor exclusive). Follow `nextAfter` while `hasMore`
    is true (`has_more: true` always advances `next_after` per native contract).
  - `reconcile()` -> `{ reconciled: true }` only on reconciliation handles
    (`reconcileOnly: true`). Nonzero `RESULT.status` or command send failures reject
    with **`AgentCommandError`** (`err.code` in `'invalid' | 'failed' | 'unknown' |
    'cancelled' | 'busy'`, `err.statusCode` numeric native status). `'unknown'` means
    outcome uncertain: never auto-retry. Outstanding command promises never hang
    across close or stream end (they reject with `AgentCommandError`).
- **Reopening an unclean session and `reconcileOnly`:**
  - Pass `reconcileOnly: true` together with `queue: true` and an exact `resume`
    session ID (`TypeError` before native open if either requirement is missing).
    Open with `reconcile_only: true` for inspection and explicit `reconcile()` only:
    `submit()` returns `{ status: 'invalid' }` and `cancelTask` rejects with
    `AgentCommandError` `'invalid'` (native rejects both locally). After inspecting
    with `get`/`wait`/`list` and calling `reconcile()` (orphaned `running` and
    `absorbed` tasks become `'interrupted'`, queued tasks `'unexecuted'`, cancelled
    tasks stay `'cancelled'`), close and reopen normally (`queue: true`, no
    `reconcileOnly`) before submitting again.
  - Reopening never runs pending tasks and never auto-resubmits previous work.
  - Normal `queue: true` `resume` (native `TaskOpenPolicy::Clean`) requires a clean
    ledger tail and **no** `queued`/`running`/`absorbed` task rows. Resuming an
    unreconciled unclean session (e.g. after worker `SIGKILL`) rejects with
    `SessionOpenError('failed')`; run `reconcileOnly` + `reconcile()` + clean close
    first, then reopen normally with `queue: true` (pass `queue: true` on resume so
    the `"uat-ffi/3/queue"` binding matches). Verified reopen emits no replayed
    `accepted`/`final` events, makes zero model HTTP requests for old tasks, returns
    prior terminal records from `getTask`/`waitTask`/`listTasks`, and only executes
    newly submitted inputs.
- **Real worker ledger outcomes (verified against bundled `uat-worker` `59851f0`):**
  - Tasks admitted on one queue handle run serially; `queued` tasks stay `'queued'`
    until claimed, and per-task sequence bounds are contiguous across clean tasks.
  - **Targeted cancellation continues the queue:** cancelling a running task or a
    queued task by `op_id` or `input_id` lets the next queued task run. A queued task
    cancelled before it was claimed finishes `state: 'cancelled'` (`status: 'cancelled'`,
    `FINAL.status` 3) with `start_sequence`/`end_sequence` `null` and no task events.
    Pre-admission cancel during `before_input` yields `{ inputId: null, absorbedBy: null }`
    on `cancelTask` and `status: 'cancelled'` with `inputId: null` from `result`, with
    no ledger row written and any late `beforeInput` allow ignored.
  - **A failed turn stops queued work:** when a turn fails (hook rejection 9, invalid
    output 6, budget exceeded 8, model error, etc.), tasks already queued behind it
    finish with `FINAL.status = 2` and ledger `state: 'unexecuted'`. JS maps these to
    **`status: 'unexecuted'`** (never `'failed'`), with `start_sequence`/`end_sequence`
    `null`, `absorbed_by` `null`, no `budget` or `text` property, and a `reason`
    pointing at the failed `input_id`; they run neither hooks nor model requests.
    Once the failed task settles, a fresh `submit` on the same session is independent
    and runs normally, and a clean `resume` reopens without re-running either failed
    or `unexecuted` tasks.
  - Command error codes from the real worker: `getTask`/`waitTask` on missing in-range
    IDs resolve `null`; IDs outside SQLite's signed 64-bit integer range or oversized
    ledger payloads produce `RESULT.status = FAILED` (2) -> `AgentCommandError`
    (`code: 'failed'`, `statusCode: 2`); native C schema checks (`limit` outside 1..100,
    non-string or leading-zero IDs, `cancel` on a reconciliation handle, `reconcile` on
    a normal handle) return `INVALID` (1) synchronously (`code: 'invalid'`).
- **Shutdown, close, faults and backpressure:**
  - `s.shutdown()` is synchronous and idempotent: calls `uat_v3_shutdown` once (may
    overlap `next_ex`), stops admission (`submit` afterwards returns
    `'invalid'`), aborts local pending host callbacks/hooks and lets native drain
    remaining `FINAL`/`RESULT` frames through `CLOSED`, which emits `{ type: 'closed' }`
    and stops the persistent reader. Follow with `await s.close()`.
  - `s.close()` from **any** state (idle, tasks running, approvals unanswered, inside
    a callback, after `shutdown` or after a transport fault) is idempotent: it marks
    `closed` synchronously, voids all pending host tokens, calls `uat_v3_shutdown`
    once to wake a blocked idle `next_ex` on a background thread, waits for
    `readers_alive == 0` and then calls exclusive `uat_v3_close` (never overlapping
    `next_ex`, discarding unread frames if needed per ABI). Outstanding `run`/`result`
    promises settle (`'cancelled'` on clean close, `'unknown'` otherwise). Closing an
    unreferenced queue session via GC `FinalizationRegistry` uses the same disposer.
  - Native reader -> TSFN handoff is non-blocking. In queue mode the C++ producer
    bounds unprocessed non-budget `UPDATE` items to **256 items / 8 MiB**, coalescing
    excess into `gap` backpressure markers (`after` = last delivered persisted
    sequence); `ACCEPTED`, `RESULT`, `APPROVAL`, `CALLBACK`, `HOOK`, `CLOSED`,
    top-level budget reports and `FINAL` are **never** coalesced or dropped.
  - Transport/FFI failure (`next_ex` returns non-OK while not closing, command or
    submit returns `UNKNOWN`, or worker process dies) poisons the handle: outstanding
    `result` promises settle with **`'unknown'`** (not `'failed'`), later `submit`
    returns `{ status: 'unknown' }` without calling FFI, later `command` rejects with
    `AgentCommandError('unknown')`, and `close()` returns `{ status: 'unknown' }` while
    still joining the reader and reaping the worker. **Never auto-resubmit after
    `'unknown'`.**

### Offline session management (`manageSessions`)

`manageSessions({ cwd, data, command })` wraps the C entry point
`int32_t uat_v3_manage(const char *request_json, uint8_t **bytes, size_t *len)`
without requiring a live `AgentSession` handle.

- **Lifecycle precondition (required by contract):** **close every session using the
  same `data` directory before calling `manageSessions`** (including any background
  sessions on that directory). The manager takes the same exclusive data-directory
  lock as a live agent: while a session on that directory is still open, calls fail
  with `FAILED (2)` -> `ManageError` `code: 'failed'`, `statusCode: 2`. Lock conflicts
  are **never automatically retried**; close the sessions and call again explicitly.
- **Paired library and symbol linking:** `uat_v3_manage` is linked **directly** from
  the paired `libuat_ffi` (`uat.h`), matching the same native build that supplies
  `uat_v3_free`. There is no dynamic `dlsym` lookup and no cross-build symbol fallback.
- **Non-blocking thread model and buffer ownership:** each call runs
  `uat_v3_manage` on a dedicated detached background `std::thread` (never on the main
  JS thread and never on a libuv threadpool worker). Returned bytes on `status == OK`
  (and any non-null buffer pointer returned by native) are copied and freed **exactly
  once** with `uat_v3_free(bytes, len)` on that background thread via an RAII guard,
  then the parsed response is delivered to JS via TSFN. Results and nested arrays
  are deeply frozen.
- **Request JSON shape:** exactly three top-level fields are sent to native —
  `{ "cwd": ..., "data": ..., "command": ... }`. JS validates arguments first and
  throws **`TypeError` synchronously** (before spawning any native thread or FFI
  call) on invalid types, empty `cwd`/`data`/`session_id`, unknown `op`, extra
  command keys (never spreads caller objects), `after` given as a non-string, or
  `limit` outside integer `1..100`:
  - `{ op: 'list', after?, limit? }` -> `Promise<ManageSessionListResult>` resolving
    `{ sessions, has_more, next_after }`. `after` and `next_after` are strings (never
    numbers); `next_after` is `null` when there is no next page. Omit `limit` to use
    native default 50 (`1..100` allowed).
  - `{ op: 'history', session_id, after?, limit? }` -> `Promise<ManageHistoryResult>`
    resolving `{ events, has_more, next_after }` with the same cursor and `limit`
    rules (`session_id` is a string; the first history event carries `sequence: 0`
    and its cursor string is `'0'`).
  - `{ op: 'rename', session_id, name }` -> `Promise<ManageRenameResult>` resolving
    `{ name }` (`name` string).
  - `{ op: 'archive', session_id }` or `{ op: 'restore', session_id }` ->
    `Promise<ManageArchiveResult>` resolving `{ archived }` (boolean).
  - Overloads narrow `manageSessions` return types from the literal `command.op`.
- **Errors and retry safety (`ManageError`):** non-zero C return codes reject with
  `ManageError` (`err.name === 'ManageError'`, `err.code` in `'invalid' | 'failed' |
  'cancelled' | 'busy' | 'unknown'`, and exact numeric C status in `err.statusCode`).
  Native status conventions (`ABI.md`): invalid request syntax/paths/limits return
  `INVALID` (`1`, `code: 'invalid'`); directory ownership/lock conflict, inaccessible
  or missing session, invalid stored name, or oversized record return `FAILED` (`2`,
  `code: 'failed'`, `statusCode: 2`); transport or uncertain completion returns
  `UNKNOWN` (`5`, `code: 'unknown'`). `rc === 0` responses that are not valid JSON
  objects or do not match the expected command envelope also reject with
  `ManageError` `code: 'unknown'`. **After `unknown` or a `FAILED` lock conflict,
  never retry automatically:** close any live sessions first, and for `unknown`
  read back state with `list`/`history` before any explicit manual retry.

### Tests and shared acceptance fixture

From `sdk/typescript` (with `libuat_ffi.so` and `uat-worker` built by the same
`cargo build --locked` into the same directory — pass `CARGO_TARGET_DIR` to both
cargo and `npm test`/`build.sh` when overriding it):

```sh
CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo build --locked --offline --manifest-path ../uat-ffi/Cargo.toml
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/../uat-ffi/target}" npm test
```

In addition to the unchanged v1/v2 suites and `test:fault`, `test/*.mjs` runs
`agent-v3.mjs`, `agent-approval.mjs`, `agent-lifecycle.mjs`, `agent-isolation.mjs`
(tamper regression, deep isolation, malformed frames, 4,000-frame flood stress),
`agent-host-tools.mjs` (production host tool execution, ticket query, refusal,
errors/images, `ask_user`, resume and AbortSignal fetch cancellation),
`agent-protocol-shim.mjs` (Linux LD_PRELOAD test-only shim verifying non-blocking
native reader, exact `uat_v3_free` pairing, gap/replay ordering, exclusive close
ordering and buffer frees), `agent-queue.mjs` (task queue against the real native
`libuat_ffi.so` client paired with `test/lib/queue_worker.py` over UAT/2 socket IPC:
concurrent `op_id` routing with `input_id=0` hooks, >2^53 durable IDs, cancel before
unread `ACCEPTED`, cancel of unadmitted tasks without spill, `RESULT` while `wait`
pending, `state`-first `interrupted`/`unexecuted` mapping, `steer` absorb, `reconcileOnly`
reconcile after simulated unclean crash with a mock socket worker), and
`agent-queue-real-worker.mjs` (queue against the bundled native `uat-worker` durable
task ledger at `59851f0` with a loopback HTTP model provider: serial queueing and
sequence bounds, `steer` absorb with shared answer/budget and steer-cancel preserving
main task, targeted cancel continuing the queue and pre-admission cancel, failure-stop
leaving skipped tasks `'unexecuted'`, `SIGKILL` of worker with `'unknown'` outcomes and
clean zombie reaping, unclean resume rejection, `reconcileOnly` + `reconcile()` state
transitions, and clean reopen without replay), queue C++ invariants under
`test/agent-queue-shim.mjs` / `test/lib/queue_shim.c` (IDs above 2^53 up to near
`uint64_t` max, FFI `UNKNOWN` poisoning, idle-reader wake on `close()`, slow-consumer
flood non-drop and `close()` inside a callback), `agent-review-regressions.mjs`
(pre-binding `inputId` cancel race, lossy integer arguments in both modes including
real-worker tests, and `task.structured` absorbed-steer decode with fallback), and
`agent-manage.mjs` (direct-linked real `uat_v3_manage` against paired `libuat_ffi.so`
and short-lived real `uat-worker` over real session databases: `list` pagination and
project/owner scope, `history` first `sequence: 0` and string cursor pages, `rename`
conflict suffix, `archive`/`restore` effects on list/history/resume, `FAILED(2)`
lock conflict and nonexistent-session errors without retries, non-blocking main
thread and JS `TypeError` validation), and `agent-fixture.mjs` (shared RunSpec
acceptance via
`test/adapter/agent-adapter.mjs`, kept in a subdirectory so `test/*.mjs` does not
execute it directly). On a standalone branch without `sdk/tests/agent`, run with
`UAT_AGENT_FIXTURE_DIR=/path/to/fixture-dir npm test`.
`agent-fixture.mjs` locates the Python fixture via `UAT_AGENT_FIXTURE_DIR` (a
directory containing `run_fixture.py`/`fixture.py`, e.g. extracted to `/tmp` on a
standalone branch) or `sdk/tests/agent` in the checkout; if neither is present it
fails explicitly (no silent skip). It runs both `--search bash` and `--search both`
(real fix, unseen checks and write refusal).

## Linux developer checks

For host-aware relocatable packages, follow the [packaging guide](packaging/README.md).
The debug `build.sh`, lifecycle and fault-injection commands below are Linux-only.
Run from `sdk/typescript` with Rust dependencies cached and Node.js headers installed:

```sh
CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo build --locked --offline --manifest-path ../uat-ffi/Cargo.toml
npm ci
npm test
```

`cargo build` must build both `libuat_ffi.so` and the `uat-worker` binary into the same target `debug/` directory: the library locates `uat-worker` beside its own resolved image via `dladdr`. Keep `CARGO_BUILD_JOBS=1` and debug information off on memory-constrained machines; do not strip or unload `libuat_ffi.so`. Use `npm ci --offline` with a warm npm cache. `npm run build` compiles `dist/index.js`, `dist/index.d.ts` and `dist/uat.node` against the debug library (`NODE_INCLUDE_DIR` overrides Node header location; use an absolute `CARGO_TARGET_DIR` when overriding Cargo's target directory). Rebuild after moving `libuat_ffi.so`: the addon records its absolute `rpath` and links with `NODELETE` to keep the library loaded for process lifetime.

`npm test` runs loopback-only tests (no provider credentials or internet access): the pre-existing single-turn and lifecycle tests plus multi-turn session, strict resume, busy, cancellation, failure, worker-death, database fault-injection, GC abandonment, thread-pool, signal-validation/precedence and direct native close tests.

A separate native exception/delivery fault-injection suite runs with:

```sh
npm run test:fault
```

`npm run test:fault` builds the normal addon first, then compiles a separate test-only `uat.node` and `LD_PRELOAD` hook libraries from `test/fault/` into a temporary directory (never linking hooks into `dist/uat.node`) and runs child scenarios under linker `--wrap` and allocator fault injection. Where `unshare -Urpfm --mount-proc` is permitted, scenarios run inside isolated PID namespaces so failing probes never leave zombies under the host's PID 1.

## Sessions (`openSession`)

```ts
import { openSession, SessionOpenError } from '@4fu/uat-sdk';

const config = {
  model: process.env.MODEL!,
  endpoint: process.env.OPENAI_BASE_URL!, // Include API prefix, e.g. /v1
  key: process.env.OPENAI_API_KEY!,
  cwd: process.cwd(),                      // Absolute, must exist
  data: process.env.PRIVATE_SESSION_DIR!,  // Absolute, private, outside cwd
};

const session = await openSession(config);
try {
  const first = await session.run('Summarize caching.');
  if (first.status === 'completed') console.log(first.id, first.text);

  // Manual handle and cancellation:
  const turn = session.submit('Now list three caveats.');
  if (turn.status === 'submitted') {
    // turn.cancel() cancels only turn.id, even after turn settles.
    console.log(await turn.result); // { id: turn.id, status, ... }
  }
} finally {
  await session.close();
}

// Later, strict resume in a fresh handle (IDs restart at 1):
const resumed = await openSession({ ...config, resume: session.id });
await resumed.close();
```

### `SessionOptions`

| Field | Meaning |
| --- | --- |
| `model`, `endpoint`, `key` | Non-empty model name, OpenAI-compatible base URL including API prefix, API key. Trim-empty strings fail validation in the ABI. |
| `cwd` | Absolute existing working directory. **Not a sandbox.** |
| `data` | Absolute dedicated private data directory outside `cwd` for this session's storage. |
| `resume` | Omit (or `undefined`) to create and persist a fresh root. A string requests strict resume of that exact session ID. |
| `tools` | `'none'` (default) or `'read'`. Only an **own** `tools` property set to `'read'` grants read access; inherited `tools` is ignored. |

`openSession` returns a `Promise<Session>`:

- Validation errors throw **synchronously** (`TypeError` for non-strings, embedded NULs, lone UTF-16 surrogates or unsupported `tools`). Calling `openSession` in a `worker_threads` Worker also throws synchronously.
- ABI `INVALID` (`1`, e.g. relative `cwd`/`data` or empty `resume`) rejects the promise with `SessionOpenError` whose `status` is `'invalid'`.
- ABI `FAILED` (`2`, e.g. missing/mismatched/busy/archived resume target, worker handshake failure) rejects with `SessionOpenError` whose `status` is `'failed'`.

### `Session` members

- `session.id: string` — durable session ID copied at open (safe to read and reuse after `close()`). Pass as `resume` for strict resume.
- `session.closed: boolean` — `true` once `close()` has been called on this wrapper.
- `session.submit(prompt): SessionSubmission` — synchronous submission on the calling thread:
  - `{ status: 'submitted', id, result, cancel }` when `uat_v2_submit` returns `OK`. `id` is a handle-local integer starting at 1 and increasing by one per accepted submission on this handle (a new handle, including a resumed one, starts again at 1). `result` is a `Promise<SessionTurnResult>` carrying that same `id`.
  - `{ status: 'busy' | 'invalid' | 'unknown' | 'failed' }` when no turn was accepted. A turn remains busy until JavaScript receives its result, even after native wait returns. Losing that delivery poisons the session. Rejections consume no ID. Malformed prompts throw `TypeError` synchronously.
- `session.run(prompt, options?): Promise<RunResult>` — sequential convenience over `submit()`. `options.signal`, when given, must be `AbortSignal`-shaped (boolean `aborted`, function `addEventListener` and function `removeEventListener`); aborting after a turn starts requests cancellation of that turn's ID, and the listener is detached on settlement with guarded cleanup that never produces an unhandled rejection.
  **`run()` precedence when no turn starts:** `(1) argument validation` (`TypeError` rejection for invalid `runOptions`, `signal` shape or `prompt`, **even if `signal` is pre-aborted or the session is closed**) → `(2) closed or closing session` (`{ id: null, status: 'invalid' }`, identical to non-aborted `run` after `close()`) → `(3) pre-aborted signal on an open session` (`{ id: null, status: 'cancelled' }` with no turn submitted and no turn ID consumed). Otherwise `run` submits normally; if FFI `submit` returns `'busy'`/`'invalid'`/`'unknown'`/`'failed'`, `run` resolves to `{ id: null, status }`.
- `session.close(): Promise<SessionCloseResult>` sets `closed` immediately and permanently blocks new submissions. It cancels any active turn, waits for result delivery or cleanup, then runs exclusive `uat_v2_close` on a background thread. Repeated calls return the **same promise** during and after disposal. If setup fails before disposal starts, the attempt resolves to `{ status: 'failed' }`. Call `close()` again to retry setup with a new promise. Once native disposal runs, no call repeats it.

### Turn and close statuses

| C ABI status | Turn `status` | Meaning and effect on session |
| --- | --- | --- |
| `UAT_V2_OK` (`0`) | `'completed'` (with `text`) | Settled reply. `text` is length-delimited and may contain NUL. The FFI result buffer is freed with `uat_v2_free` on the **main thread** right after constructing the JS string on the normal path, or in the task destructor (`~Completion`) on an off-thread failure/delivery-failure cleanup path. |
| `UAT_V2_CANCELLED` (`3`) | `'cancelled'` | Typed cancellation won. Session remains usable for another turn. |
| `UAT_V2_FAILED` (`2`) | `'failed'` | Provider/runtime failure, missing text or terminal failure boundary. An HTTP 400 body saying "cancelled" is `'failed'`, not `'cancelled'`. Session remains usable. |
| `UAT_V2_INVALID` (`1`) | `'invalid'` | Invalid prompt (e.g. trim-empty or frame over 4 MiB), stale ID or wrapper already closing/closed. Session remains usable after invalid `submit`; rejected `submit` consumes no turn ID. |
| `UAT_V2_BUSY` (`4`) | `'busy'` (never on a started turn's `result`) | Another turn is outstanding on this handle. Only one turn may be outstanding until its `result` settles. |
| `UAT_V2_UNKNOWN` (`5`) | `'unknown'` | Communication failure, oversized response, worker death, a turn failure lacking a durable terminal boundary, **or a wrapper-level `'unknown'` fallback** (e.g. main-thread result-object allocation failure or failure to start a native wait for an accepted turn). **Poisons the session** in all these cases. |

**UNKNOWN contract (no exceptions for wrapper fallbacks):** once a turn produces `'unknown'`, the session is poisoned. Subsequent `submit(prompt)` returns `{ status: 'unknown' }` and `run(prompt)` resolves `{ id: null, status: 'unknown' }` **without calling `uat_v2_submit` or sending another prompt to the provider**. Calling `close()` then still closes and reaps the underlying worker cleanly (and releases its data-directory lock) but resolves to `{ status: 'unknown' }` on every concurrent or repeated call, matching close after ABI `UNKNOWN`.

Close statuses: `UAT_V2_OK` maps to `'closed'`, `FAILED` to `'failed'`, `UNKNOWN` to `'unknown'`, `INVALID` to `'invalid'`, except that a poisoned session's `close()` reports `'unknown'` as stated above. Close after cancelling an active turn or after a completed/failed/cancelled turn on a non-poisoned session still resolves to `{ status: 'closed' }`.

**Never automatically retry an `'unknown'` turn or close.** The request may have reached the provider or committed history. Call `await session.close()` and reconcile `sessions.db` manually from a separate process before starting a new session; strict resume will also reject a session whose tail is not a compatible idle boundary.

### Strict resume and one owner per data directory

`resume` never selects `'latest'`, creates a missing session or replays pending input. Resume succeeds only for an existing unarchived `v2` root with no `pending_inputs` and a compatible idle tail (initial context, finished turn, or recorded clean cancellation) opened with the **same** `cwd`, `model`, `tools` and exact `endpoint` string. Credentials can rotate; endpoint matching stores only an endpoint digest. A session whose last turn was interrupted by worker death or an uncommitted terminal write rejects resume.

Only one open handle (worker) may own a local data directory at a time: Unix uses a nonblocking exclusive directory `flock`; Windows holds `.uat-worker.lock` open with sharing denied. Opening a second session or resuming the same ID while another handle is open on that `data` directory fails `openSession` with `'failed'`. Use distinct `data` directories for parallel sessions. Failed opens release their worker locks, so a later valid resume can succeed (but per the ABI a failed open may initialize store metadata; it is not crash recovery).

## Cancellation, lifecycle and abandonment

- `turn.cancel()` (and `run` via `AbortSignal`) latches cancellation for that specific handle-local turn ID. Calling it repeatedly is safe. Calling it for an already-settled turn is a no-op in FFI and cannot cancel a later submission; verified by cancelling older turn handles during an active newer turn. Cancellation can still lose a race to a settled answer or a failure already in flight.
- Explicit `await session.close()` is the deterministic disposal API. Completed result strings remain valid afterward. `submit` and `cancel` after `close()` never touch the consumed native handle (`submit` returns `{ status: 'invalid' }`, `cancel` is a no-op).
- Keep the `Session` object reachable while its turns should keep running. As a backstop, a `FinalizationRegistry` watches each `Session` wrapper; if JavaScript garbage-collects an unclosed wrapper, a background native cleanup cancels any active wait and closes and reaps its worker. JavaScript does not guarantee when (or whether, on forced exit) finalizers run, and dropping `session` while retaining a turn promise can let finalization cancel that turn. Do not rely on finalizers instead of `close()`.
- Do not call `process.exit()` while sessions are active. Allow the event loop to drain: idle and closed sessions hold no thread-safe function references that keep Node running. Keep the native library loaded for process lifetime (Linux packages use `NODELETE`); never unload it.

## libuv thread-pool and `worker_threads` behavior

### libuv thread pool

`openSession` (`uat_v2_open`), blocking turn waiting (`uat_v2_wait`) and closing (`uat_v2_close`) run on **dedicated native `std::thread`s**, not on libuv's `UV_THREADPOOL_SIZE` pool. (`uat_v2_free` runs on the main thread after building the JS string on normal turns, or inside the completion/task destructor on failure or failed-delivery cleanup.)

- Each session has at most one outstanding turn. Linux names the dedicated threads `uat-open`, `uat-wait` and `uat-close`. Results reach the main thread through a Node-API thread-safe function (TSFN).
- Session waits leave libuv pool threads available. A test holds the only pool thread in a pending `startTurn` request. `openSession`, a timer-driven turn and `close` must all finish while `fs.stat` remains queued. Cancelling the first request releases the pool and lets `fs.stat` finish.
- The JS main thread is never blocked by `uat_v2_open`, `uat_v2_wait` or `uat_v2_close`. `submit` and `cancel` do run synchronously on the JS thread under a mutex: `uat_v2_cancel` writes only a tiny cancel frame, and `uat_v2_submit` writes one frame smaller than 4 MiB (FFI's bounded send budget is 3 seconds; a completely stalled worker could delay `submit` up to that budget).
- This eliminates libuv pool contention for sessions, **not** the cost of native threads and child processes: each open session owns a `uat-worker` process (and its own runtime thread) plus transient native threads. Bound concurrent sessions to what your host can support.
- **`startTurn` is unchanged and still uses libuv's thread pool.** Each running v1 turn occupies one pool thread until close. When the pool is saturated, other `startTurn` starts and `fs.stat()` stall (still asserted by the lifecycle test). Keep concurrent v1 turns below `UV_THREADPOOL_SIZE` and never depend on a loopback provider that itself needs the saturated pool.

### Completion ownership and delivery-failure boundary

Completion records (`Completion`) and their `DeferredSlot` promise slots are allocated on the **main thread before** the background thread starts. Background threads do no C++ heap allocation of their own (no `std::string` answer copy, `std::function` or `new Delivery`):

- `uat_v2_open` hands its handle pointer and borrowed session-ID pointer straight to the preallocated task; RAII (`Completion` and `SessionCore` destructors calling `uat_v2_close`) closes and reaps any still-owned handle on exception, handoff failure or failed main-thread wrapper creation. The session-ID string is only read on the main thread while that handle is still open.
- `uat_v2_wait` writes its returned buffer pointer and length directly into the preallocated task record, and `uat_v2_free` is called on that exact pointer and length on either the main thread (after building the JS string) or by the task destructor on the failure path. Buffers are valid across later turns and close per the C ABI.
- The worker passes the preallocated task directly to `napi_call_threadsafe_function`. It retries delivery once and releases its TSFN reference unless Node returns `napi_closing`, which forbids any further use, including release. Failed delivery and callbacks with a null environment clean up native resources without calling Node-API. Environment teardown reclaims remaining `napi_ref` entries.
- **Lost delivery:** open and turn promises can remain pending. A lost turn result makes further submissions return `unknown`; close the session. If native disposal finished but its callback was lost, calling `session.close()` again reads the recorded status and settles the original promise.

`npm run test:fault` exercises these paths repeatably: single and persistent `napi_call_threadsafe_function` failures, `napi_create_threadsafe_function` failures, `Napi::Object::New` failures, `LD_PRELOAD` `operator new` sweeps on the named threads, and an `LD_PRELOAD` exact-size (`1 MiB + 1` byte) allocation fault matching the old `text.assign` buffer-leak site.

### `worker_threads` Workers

Both `openSession` and `startTurn` require the **Node.js main thread**. Importing `@4fu/uat-sdk` inside a `worker_threads` Worker does not load the native addon/library; calling either entry point inside a Worker throws synchronously with an error naming the main thread, creates no storage and makes no provider requests.

Why this boundary is kept:

- `worker.terminate()` tears down a Worker's isolate without running JavaScript `finally` blocks or async cleanup. Sessions own native threads, pending `ThreadSafeFunction` callbacks and child processes tied to one isolate; forced isolate teardown cannot safely drain them.
- The native library owns child processes and transport state (on Unix the host must not ignore `SIGCHLD` or reap SDK children). Sharing live handles or addon state across Workers multiplies lifecycle hazards without providing process isolation.

Use sessions on the main thread of a host process, or place sessions in separate OS processes when you want per-session process containment. Importing the package and terminating Workers that merely import it is safe, and terminating an unrelated Worker does not disturb an active main-thread session (both are tested).

## Safety boundaries and platform requirements

Read [ABI.md](../uat-ffi/ABI.md) for the full platform-specific contract:

- **Dedicated private `data` directory outside `cwd`:** Unix can chmod it to `0700`; Windows inherits ACLs and installs no private DACL, so pre-provision restricted storage. The worker retains `sessions.key`, `sessions.db`, sidecars and tool output after close. Startup rejects symlinks/reparse points, multiply linked and nonregular private files. Keep the directory and ancestors trusted and stable. Never use a project, home or shared directory.
- **Never open `sessions.db` from SQLite linked into the host Node process**, including `node:sqlite`, even read-only or after close: independent SQLite copies in one process can drop each other's POSIX locks and crash or corrupt databases. Inspect the database from a separate process with short read-only transactions, as `test/database.js` (invoked via `execFile`) does.
- **`read` is not a sandbox:** opting into `tools: 'read'` lets the model read checked regular files outside `cwd`, excluding private files/aliases by Unix device/inode or Windows volume/file ID, and send contents to the endpoint. Use an isolated process and a trusted endpoint. Only an own `tools: 'read'` property opts in.
- **Linux worker launch:** `uat-worker` must be an executable matching `libuat_ffi.so` from the same build in a trusted directory adjacent to the resolved library that project code and untrusted users cannot modify. Launch uses anonymous Unix sockets and `close_range(CLOSE_RANGE_CLOEXEC)`, needs `/proc/self/fd` for `read`, local POSIX `flock`, permission to spawn/reap children, and an init that reaps orphans in containers. Do not ignore `SIGCHLD`, reap SDK children yourself, or fork and retain copies of live handles. These tests ran on a Linux gVisor orb where `close_range(CLOSE_RANGE_CLOEXEC)` is implemented despite the `4.19.0-gvisor` kernel release string.
- **macOS and Windows launch:** macOS uses `posix_spawn` with close-on-exec defaults; Windows uses private non-inheritable pipes. Both read checked file handles directly. See the ABI for macOS descriptor quarantine and Windows local-volume/ACL requirements; neither worker is a sandbox.
- **Trust and environment:** hello checks compatibility, not worker authenticity. Unix forwards only `HOME`, `SSL_CERT_FILE` and `SSL_CERT_DIR`; Windows also forwards `SystemRoot`, `TEMP`, `TMP` and `USERPROFILE`. Proxy variables are not forwarded. Credentials travel over private IPC after hello. Startup/close/cancellation use bounded grace periods as described in the ABI; normal turns have no timeout.
