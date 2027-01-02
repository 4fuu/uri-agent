# UAT C binding

The SDK pairs a Rust `cdylib` with a private worker running `uat-core` with only
the `agent` feature. It has its own Cargo workspace and is licensed MIT OR
Apache-2.0. Use the library, worker and [header](include/uat.h) from the same
build because the ABI may change between releases. The
[C++](../cpp/README.md), [Python](../python/README.md) and
[Node](../typescript/README.md) wrappers support v1 turns and v2 sessions.

## Platforms and distribution

The SDK targets these native pairs:

| Host | Rust target | Library and adjacent private worker |
| --- | --- | --- |
| Linux x86_64, glibc 2.39+ | `x86_64-unknown-linux-gnu` | `libuat_ffi.so`, `uat-worker` |
| macOS 14+, Apple Silicon | `aarch64-apple-darwin` | `libuat_ffi.dylib`, `uat-worker` |
| Windows x64, MSVC | `x86_64-pc-windows-msvc` | `uat_ffi.dll`, `uat-worker.exe` |

There is no musl/Alpine, Linux ARM, Intel macOS or Windows ARM build. Regular
GitHub [SDK releases](https://github.com/4fuu/uri-agent/releases?q=sdk-v) use
`sdk-v<version>` tags, separately from CLI `v<version>` releases, and carry
C/C++ archives, Python wheels and a universal Node `.tgz`. Install `@4fu/uat-sdk`
from npm or `uat-sdk` from PyPI. Python imports `uat`. No Python sdist is published.

## Run the Linux fixture

From `sdk/uat-ffi` with stable Rust, a C11 compiler and Python 3 with `psutil`, build with the SDK's lockfile. With those dependencies cached:

```sh
cargo build --locked --offline
python3 tests/offline.py
python3 tests/coexist.py
python3 tests/worker.py
python3 tests/session.py
python3 tests/v3.py
python3 tests/callback.py
python3 tests/queue_transport.py
python3 tests/task_queue.py
python3 tests/management.py target/debug
```

The harness compiles and links [a C client](tests/consumer.c), runs it against a loopback Chat Completions provider and checks the session database before the client exits. The provider requests the same relative file with `read` enabled and disabled. Other cases cover immediate and concurrent cancellation, active close with and without a rejected terminal database write, and an HTTP error containing cancellation language.

## Offline session management

Close sessions using the data directory first. `uat_v3_manage(request_json, &bytes, &len)` uses a short-lived worker and the same exclusive directory lock as an agent. It needs no model, credentials, or open handle. Supply absolute `cwd` and `data` and a `command` object, for example `{"cwd":"/work/project","data":"/private/app","command":{"op":"list","limit":10}}`. Only SDK roots for that project are visible. The caller must isolate tenants in separate private data directories.

| Command | JSON result |
| --- | --- |
| `{"op":"list"}` | `sessions`, `has_more`, `next_after`. Each summary includes `id`, `name`, `archived` and `owner` (`uat-ffi/2`, `uat-ffi/3` or `uat-ffi/3/queue`). |
| `{"op":"history","session_id":"..."}` | `events` in sequence order, `has_more`, `next_after`. Events include sensitive prompts and tool data. Do not execute replayed events. |
| `{"op":"rename","session_id":"...","name":"Review"}` | `name` as stored, including a suffix for conflicts. |
| `{"op":"archive","session_id":"..."}` or `{"op":"restore","session_id":"..."}` | `archived` after the change. Restore adds a suffix to the restored name if it conflicts with an active session. It does not run pending work or repair interrupted turns. |

The resolved project path must be valid UTF-8. A link to a directory whose name cannot be represented in UTF-8 fails with `FAILED`, even when the link name itself is valid UTF-8.

Use exact IDs. For list and history, `limit` defaults to 50 (1 through 100). Pass the returned string `next_after` as `after` while `has_more` is true. Each call reads the current store. Restart pagination after changes. Free a successful result exactly once with `uat_v3_free(bytes,len)`. Invalid request syntax returns `INVALID`. An unavailable store, ownership conflict, inaccessible session or oversized record returns `FAILED`. After `UNKNOWN`, read back the state before retrying a mutation.

## Streaming agent v3

`uat_v3_open` copies a NUL-terminated UTF-8 JSON object. The required nonempty strings are `model`, `endpoint` (API base URL), `key`, `cwd` and `data` (absolute paths). The returned session ID is borrowed until close. Omit `resume` or use null for a fresh persistent root. To resume, pass an exact idle v3 ID, the same project, endpoint, model settings, system prompt and ordered tool selection. The v2 clean-boundary rules apply. Credentials and headers can rotate; the caller owns tenant identity. Never log the options.

Optional fields:

| Field | JSON value |
| --- | --- |
| `tools` | Array of distinct names, default `[]`. Choose from `read`, `write`, `edit`, `bash`, `grep`, `apply_patch` and tools declared in `custom_tools`. `"code_exec"` is also allowed only when `explicit_mcp` is set. `mcp` itself is never selectable. |
| `explicit_mcp` | Optional map from server names to UAT `mcp.json` server entries. Omit it or use null to disable MCP. Only this map supplies servers. Calling them requires `code_exec` in `tools`. |
| `custom_tools` | Array of host tool declarations, default `[]`. Declaration alone never enables a tool. |
| `system_prompt` | `{"mode":"inherit"}` (default), `{"mode":"append","content":"..."}` or `{"mode":"replace","content":"..."}`. The session freezes the prompt. |
| `api` | `openai-completions` (default), `openai-responses`, `anthropic-messages` or `google-generative-ai` |
| `provider`, `thinking` | Provider string (default `custom`); `off` (default), `minimal`, `low`, `medium`, `high`, `xhigh` or `max` |
| `context_window`, `max_output_tokens` | Positive integers; omit to use provider defaults |
| `headers` | Object of string names to string values, e.g. `{"X-Client":"example"}`. Default `{}`. |
| `image_input` | Boolean, default false. Enable only for a model that accepts images. |
| `hooks` | Optional lifecycle gates, disabled by default. Configure again on resume. |
| `queue` | Boolean, default false. Set true for the [task queue](#task-queue) and `uat_v3_next_ex`. |
| `reconcile_only` | Boolean, default false. Requires `queue:true` and an exact `resume` ID. Open for inspection and explicit reconciliation only. Supply the original MCP configuration for identity checks. The worker does not start or contact these servers during reconciliation. |

`uat_v3_submit` takes a JSON object such as `{"content":[{"type":"text","text":"Inspect this"},{"type":"image","mimeType":"image/png","data":"..."}]}`. Supply ordered text and/or inline base64 image blocks. It returns a nonzero handle-local operation ID on send, not proof of persistence. Default mode admits one input at a time and returns `BUSY` for competing submissions. Read the default stream with `uat_v3_next`; idle or concurrent reads return `INVALID` immediately. The following table describes default mode, where `frame.input_id` equals the operation ID.

| Kind | Payload |
| --- | --- |
| `UPDATE` (1) | JSON `{"update":"persisted","event":{"sequence":N,"at":"...","kind":"...",...}}`, `{"update":"transient","event":{"kind":"...",...}}`, a gap marker or a budget report. Persisted text replaces provisional deltas. |
| `APPROVAL` (2) | JSON `{"name":"write","arguments":{"path":"example.txt","content":"..."}}`. Answer with `uat_v3_decide`, the input ID, the exact 32-byte token and 0 (deny) or 1 (permit). Tokens are single-use and expire across cancellation, completion and reopen. |
| `CALLBACK` (3) | JSON `{"name":"lookup_ticket","arguments":{"id":42}}`. Execute the host tool only on this frame. Answer with `uat_v3_respond`, the input ID, this frame's 32-byte token and the JSON result below. |
| `HOOK` (4) | A live `before_input` or `before_model` decision. Answer with `uat_v3_decide` using this input ID and single-use token. |
| `FINAL` (0) | Exactly one terminal frame on a healthy transport. `status` is `OK` (0) with UTF-8 answer bytes, or `FAILED` (2), `CANCELLED` (3), `INVALID_OUTPUT` (6), `INVALID_SCHEMA` (7), `BUDGET_EXCEEDED` (8), `HOOK_DENIED` (9) or `HOOK_TIMEOUT` (10) without bytes. The next submission may proceed. |

The call status is separate from the frame status. Free each non-null buffer exactly once with `uat_v3_free(bytes,len)` even after close. Buffers are length-delimited, may contain NUL and have no trailing terminator. Output slots must be writable, disjoint and may be uninitialized. Inputs and encoded IPC payloads are limited to 4 MiB including JSON overhead. Invalid or oversized inputs return `INVALID` (1) before sending. Startup failure returns `FAILED`. Transport loss, oversized replies or uncertain completion return `UNKNOWN` (5); close the poisoned handle and reconcile history rather than retrying automatically.

**Every selected tool requires authorization.** Only `APPROVAL` frames request permission; updates, model text and replay never authorize or invoke a tool. An accepted decision means permission was sent, not that execution succeeded. This is not a sandbox. Commands and file tools can reach anything accessible to the worker, including private storage. Isolate the worker and inspect arguments before approving. Treat event payloads, including tool output and provider errors, as sensitive.

**Configure only trusted MCP servers.** Opening a session can start enabled servers and list their tools before any approval, even when `code_exec` is absent. Stdio servers run with the host user's filesystem permissions. A changed server map requires a new session.

Server tools run through `code_exec` (`server.tool(...)` or `mcp.*` inside the script). Each eligible nested `mcp` call sends its own `APPROVAL` frame with `{"name":"mcp","arguments":{"op":"call","server":"...","tool":"...","arguments":{...}}}`. Denying it prevents the server receiving `tools/call`. The worker rejects unselected tools and unknown servers before approval. `mcp.list_servers` needs no server name. Closing the session stops its servers.

If a slow reader falls behind the live broadcast, an update `{"update":"gap","after":N}` marks the last persisted sequence delivered. Discard provisional progress. The worker replays later persisted events in sequence before delivering another approval or final result. Replay cannot authorize a tool.

Answer or cancel before blocking again on the same thread. `uat_v3_cancel`, `uat_v3_decide` and `uat_v3_respond` may overlap a reader. After cancellation, `uat_v3_next` skips queued approvals and callbacks and continues to the actual outcome. The first cancellation starts a single three-second deadline for reading the outcome, even across successive frames. Join the reader before exclusive `uat_v3_close`, which cancels and drains unread frames within its own deadline and consumes the handle even on failure.

### Task queue

Set `queue:true` at open. Use one reader calling `uat_v3_next_ex(session, &frame, &op_id)` even while idle. A second reader, `next` or `cancel` on a queue handle, or `next_ex`, `command` or `shutdown` on a default handle returns `INVALID`. Submit and send commands from other threads while reading. Keep draining the stream while waiting for a particular result. A host decision for another operation may be needed first.

`submit` accepts the usual input plus `mode` (`"prompt"` by default or `"steer"`). Both `submit` and `command` return a unique nonzero **operation ID** scoped to this handle. Only `ACCEPTED` confirms durable admission and supplies the **input ID** in `frame.input_id`. Both are `uint64_t` in C. In task and command JSON, encode IDs and pagination cursors as unsigned decimal strings without leading zeros. Never round them through a JavaScript Number. Preserve existing session event JSON unchanged.

| Frame | Queue behavior |
| --- | --- |
| `HOOK`, `APPROVAL`, `CALLBACK` | Pass the **operation ID** and exact token to `decide` or `respond`. `before_input` has `input_id=0` and may overlap a different task's pending decision. Keep tokens separate. |
| `ACCEPTED` (5) | Once per admitted submission, before its task events and host requests. JSON `{"input_id":"42","kind":"prompt"}` or kind `"steer"`. |
| `UPDATE` | Session events belong to the executing task. Replay uses durable sequence ranges and never reissues host requests. Session-wide updates use zero IDs. Queue budget reports live in task records. |
| `FINAL` | Once per submission on a healthy stream. Before admission, `input_id=0` with no bytes and an error status. After admission, the payload is the JSON task record even on failure. Use `text` only on success. |
| `RESULT` (6) | Once per command, tagged with the command operation ID. `input_id=0`. `status=OK` carries the JSON below. Command errors carry a nonzero status and no bytes. |
| `CLOSED` (7) | End of stream after shutdown. Both IDs are zero and there are no bytes. Join the reader and call `close` to release the handle. |

Tasks execute serially. A steer absorbed at a model boundary uses its main task's budget and schema. `absorbed` is intermediate. Its final record retains `absorbed_by` and shares the main task's outcome, answer and budget. Count usage only once per `absorbed_by` or, when null, `input_id`. A late steer starts a separate turn with its own budget and schema. A failed turn leaves skipped work `unexecuted`. The task ledger determines completion even if session events arrive late.

Send these UTF-8 JSON objects to `uat_v3_command`. Waits never consume a task result.

| Command | Successful RESULT |
| --- | --- |
| `{"op":"get","input_id":"42"}` | Current task record, or `null` for a missing ID. |
| `{"op":"wait","input_id":"42"}` | Terminal task record, `null` for a missing ID, or an immediate pending record with `orphaned:true` if no worker owns the task. |
| `{"op":"list","after_input_id":"41","limit":50}` | `{"tasks":[...],"next_after":"42","has_more":true}` in increasing input ID order. Cursor is exclusive. Omit it for the first page. Limit defaults to 50, range 1 through 100. Pages may shrink to fit the frame. `has_more:true` always advances `next_after`. If the first record cannot fit, `RESULT.status=FAILED` without bytes. |
| `{"op":"cancel","op_id":"3"}` or `{"op":"cancel","input_id":"42"}` | `{"input_id":"42","absorbed_by":null}`. Before admission the input ID is null. An absorbed steer reports its main ID without cancelling it. Observe `FINAL` or query the ledger for the actual outcome. |
| `{"op":"reconcile"}` | `{"reconciled":true}` on a reconciliation handle. Inspect the ledger again to see the affected tasks. |
| `{"op":"context_status"}` | `window_id`, model capacity `context_window`, current `tokens`, `accuracy` (`estimated`, `api`, `hybrid` or `unknown`), `rollover_enabled`, `notes` with active count and token budgets, and `next_call`. Measures the next request from session history, prompt and tools, including before the first task and on resume. |
| `{"op":"context_windows"}` | `current_window` and `windows` in chronological order. Each has `id`, `current`, `start` and `end_exclusive` as `r`-prefixed event sequence bounds, recoverable `records` count and `history_call`. |
| `{"op":"context_history","window":1,"types":["user","assistant"],"before":"r42","limit":20}` | `window`, `records`, `next_before` and `next_call`. All filters are optional. Defaults to the current window. |
| `{"op":"context_search","query":"migration"}` | Case-insensitive substring search across windows. Accepts the same optional filters as history. Returns `mode:"exact"`, `records`, `next_before` and `next_call`. |
| `{"op":"context_users"}` | Original user statements across windows. Optional `before` and `limit`. Returns `records`, `next_before` and `next_call`. |
| `{"op":"context_record","record_id":"r42"}` | One record with `text`, zero-based character `offset` and nullable `next_offset`. Optional `offset` and `limit` (default 6000, maximum 7000). |
| `{"op":"context_around","record_id":"r42"}` | `anchor`, `records`, `previous_call`, `next_call`. Optional `types`, numeric `before` and `after` (default 10 each, sum at most 50). |
| `{"op":"notes_list"}` | `notes` including deleted entries. Each has `id`, `title`, `revision`, `window_id`, `anchor` and `deleted`. |
| `{"op":"notes_read","id":"n001"}` | Note metadata plus `content` (null when deleted) and nullable `next_offset`. Optional character `offset` and `limit` (default and maximum 7000). |
| `{"op":"context_note_revisions","id":"n001"}` | `note` ID and `revisions` with durable anchors, including deleted revisions. |
| `{"op":"context_note_context","id":"n001","revision":1}` | `note` and surrounding `context` as in `context_around`. Omit `revision` for the latest. Accepts `types`, `before` and `after`. |
| `{"op":"notes_add","title":"Checkpoint","content":"Tests passed"}` | New note metadata. Use `notes_replace` with the same fields plus `id` to create a new revision. |
| `{"op":"notes_delete","id":"n001"}` | Deleted note metadata. Repeating deletion preserves the revision. |
| `{"op":"context_rollover","handoff":"Continue with tests"}` | `window_id` of the committed new window. Optional handoff is untrusted reference text, limited to 4096 estimated tokens after JSON and XML escaping. Requires history and enabled rollover. |

History, search and user pages return up to 20 records by default, at most 50. Pass `next_before` as the exclusive `before` cursor until null. Each page is chronological. Records have stable `ref` values, `window_id`, `type`, `name`, `failed`, `text`, `text_truncated` and `next_offset`. Use `context_record` for the rest. Types are `user`, `assistant`, `tool_call`, `tool_result` and `error`. Call hints describe core `context` functions. An encoded result over 4 MiB returns `FAILED` without bytes and leaves the queue usable.

Context and note commands never run the model, replay pending inputs or grant tools to the model. Reconciliation handles allow reads and reject writes with `INVALID`. Send note mutations and rollover only after all submissions have returned `FINAL`. Pending admissions or active tasks return `RESULT.status=FAILED`. Writes persist as session events outside task ranges. Note content over 512 KiB returns `INVALID` before sending to leave room for escaped events. The core note budget still applies.

Cancel by submission operation ID even if `ACCEPTED` is still unread. The worker resolves the operation to the admitted task if persistence won the race. Cancellation never spills into the next task. Use the persistent input ID after consuming `FINAL` or reopening. A call returning `OK` confirms transmission only.

Targeted cancellation lets the next queued task run. A queued task cancelled before it was claimed has no events and both sequence bounds are null. If cancellation interrupts a claimed task before delivery, its range covers `error` and `turn_finished`. A reconciliation handle rejects `cancel` with `INVALID`. If the runtime reports an orphaned task on a cancellation request, `RESULT.status=FAILED` and no cancellation is sent.

Example task record (nullable fields use JSON null). `status` follows the v3 terminal codes and is null until terminal. `unexecuted` and `interrupted` use `FAILED`. `budget` is null or an object with `usage` and `exceeded` as in [task budgets](#task-budgets). Sequence bounds are inclusive.

Decode successful `text` as JSON when `structured` is true. This flag follows the main task for an absorbed steer. `output_schema` always preserves the individual input's requested schema.

```json
{"input_id":"42","kind":"prompt","state":"completed","status":0,"absorbed_by":null,"text":"Done","reason":null,"budget":null,"structured":false,"output_schema":null,"start_sequence":8,"end_sequence":12,"orphaned":false}
```

`uat_v3_shutdown` stops admission, cancels outstanding work and wakes an idle reader. Drain through `CLOSED` before exclusive `close`, or close exclusively to discard unread frames. A transport failure leaves outcomes uncertain. **Never resubmit automatically.** Reopening does not run pending tasks. For an unclean session open with `queue:true`, `reconcile_only:true` and `resume`, inspect `get`, `wait` or `list`, and explicitly `reconcile`. Orphaned `running` and `absorbed` tasks become `interrupted` because their outcomes are unknown. Queued tasks become `unexecuted`. Cancelled tasks stay `cancelled`. Close and reopen normally before submitting again.

### Lifecycle hooks

Pass `"hooks":{"before_input":true,"before_model":true,"timeout_ms":30000}` to `uat_v3_open`. Each switch defaults to false. The timeout is an integer from 1 through 600000 milliseconds and defaults to 30000. Hooks belong to the open handle. Reopening a session never replays a decision or restores a gate.

| Live HOOK payload | Decision point |
| --- | --- |
| `{"hook":"before_input","text_blocks":1,"image_blocks":0}` | After schema preflight, before recording input. Use `input_id` to look up the original submission in the application. Blocking here adds no history and produces no budget report. |
| `{"hook":"before_model","attempt":1,"estimated_context":123}` | Before each provider request, including retries and requests following tools. Attempts start at 1 per turn. The context estimate is in tokens. Blocking here keeps prior history and tool effects. |

Hook frames contain counts only alongside the hook name. They omit prompts, images, history, tool arguments, credentials, headers and system instructions. Treat other session events as sensitive. Never dispatch a hook from replayed history.

Send 1 to proceed or 0 to stop with `HOOK_DENIED`. The worker starts a separate monotonic deadline when it issues each hook. Queueing and host processing use that time. Expiry stops the turn with `HOOK_TIMEOUT`. A successful decision call only confirms sending. Late replies have no effect, even if a queued hook arrives after its deadline. Cancellation while waiting yields `CANCELLED` and invalidates the token. Close cancels pending decisions. Neither gate authorizes a tool.

Budget checks run before `before_model`. A zero call limit produces `BUDGET_EXCEEDED` without a model hook. Once the backend starts an attempt, a refusal, timeout or cancellation while waiting counts as one model call and one unreported call. **No request reaches the provider for that attempt**, and it adds no tokens or cost. Reaching the call limit on that attempt preserves the hook or cancellation status.

Observe session start and shutdown through `uat_v3_open` and `uat_v3_close` results. Use `APPROVAL` for tool permission, persisted `tool_result` for outcomes (including skipped tools), `error` for recorded failures and `FINAL` for the submission outcome. Live hook decisions have no duplicates in the event log.

### Task budgets

Set `budget` on one submission. Each turn starts with fresh counters and its own limits and rates. Omitting `budget` or sending `null` restores unlimited use with automatic pricing.

```json
{"content":[{"type":"text","text":"Check ticket 42"}],"budget":{"max_model_calls":3,"max_tokens":10000,"max_cost_usd":0.25,"pricing":{"input":2,"output":8,"cache_read":0.5,"cache_write":3}}}
```

Each limit is optional. Use unsigned 64-bit integers for calls and tokens. Dollar amounts and rates must be finite and nonnegative. Invalid budgets return `INVALID` at submission. `pricing` defaults to `"auto"` (model rates, with absent or all-zero untiered rates treated as unknown). Use `"unknown"` to force unknown pricing or supply all four USD rates per million tokens. Four explicit zeros declare free use. Explicit rates also price persisted `usage` events even without limits. With no limits the worker emits no budget report.

Zero in any limit blocks the first request. The call limit includes retries. A dollar limit blocks requests with unknown pricing. A single response can exceed a token or dollar limit before usage arrives. The worker counts the full response and stops before running its tools. Reaching a limit exactly permits a final answer but blocks another request.

For each turn with a limit, the worker sends one nonpersistent `UPDATE` after session events and immediately before `FINAL`. A schema rejected before the turn starts produces no report.

```json
{"update":"budget","usage":{"model_calls":1,"input_tokens":10,"output_tokens":5,"reasoning_tokens":2,"cache_read_tokens":0,"cache_write_tokens":0,"total_tokens":15,"cost_usd":0.00006,"usage_reports":1,"unpriced_reports":0,"unreported_calls":0},"exceeded":null}
```

`total_tokens` includes both cache counts and counts reasoning once inside output. Treat `cost_usd` as partial when `unreported_calls` or `unpriced_reports` is nonzero. `exceeded` is `null` unless a limit stopped the turn. In that case it names `model_calls`, `tokens`, `cost` or `unknown_price`, and `FINAL.status` is `UAT_V3_BUDGET_EXCEEDED` even when the input requested structured output.

### Structured results

Add `output_schema` to an individual `uat_v3_submit` input to request a JSON answer:

```json
{"content":[{"type":"text","text":"Check ticket 42"}],"output_schema":{"type":"object","properties":{"open":{"type":"boolean"}},"required":["open"],"additionalProperties":false}}
```

Omit the field or use `null` for ordinary text. Other non-object values return `INVALID` on submit. The worker compiles the JSON Schema locally before starting the turn. Use only local fragment references. A compilation failure or external reference produces `FINAL.status=INVALID_SCHEMA` without calling the model, running tools or recording input history.

**The schema is sent to the model** as a system instruction only for this input, including requests after tool calls. The worker validates the final text locally; the provider need not enforce the schema. `FINAL.status=OK` returns the original UTF-8 JSON bytes. A completed turn with missing text, malformed JSON, Markdown fences or a schema mismatch produces `FINAL.status=INVALID_OUTPUT`. Neither validation status is a function return code. Both allow another submission. Model failure and cancellation keep their usual statuses.

The stored user message, session prompt and assistant transcript remain unchanged. Updates and stored terminal events do not certify a valid result. Validation never retries a turn: tools may already have caused side effects.

### Host tools

Declare and select a tool in the open options. For a human question, declare a tool such as `ask_user` with a required string `question`, display the question on `CALLBACK`, then respond with the answer.

```json
{
  "custom_tools": [{"name":"lookup_ticket","description":"Look up a ticket by ID","parameters":{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"],"additionalProperties":false}}],
  "tools": ["lookup_ticket"]
}
```

Names use ASCII letters, digits and underscores only. Use distinct names that do not collide with built-ins or start with `context_` or `session_`. Descriptions must be nonblank. Provide an object JSON Schema with `properties`, `required` (possibly empty) and `additionalProperties:false`. Use only local fragment references. Resume requires the same declarations, including descriptions and schemas. Object key order does not matter; array order does.

Requests are serial. An approved call with invalid arguments returns a failed tool result without a callback. For a valid call, respond to `CALLBACK` with one of:

- `{"ok":true,"content":"Ticket 42 is open"}`. With `image_input:true`, optionally include `"images":[{"mimeType":"image/png","data":"..."}]` with inline base64 data and `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
- `{"ok":false,"message":"Ticket not found"}`. A nonblank business error reaches the model as a failed tool result and does not end the turn.

The token belongs to one request and one frame kind. Wrong, stale or consumed tokens and invalid responses (including `stop_turn`) return `INVALID` without consuming a pending request. `OK` confirms transmission only. Cancel host-side work separately: cancelling the turn expires the token but cannot undo external effects.

## Native platform limits

Load the platform library by absolute path. Install its matching executable
worker next to the **resolved library** in a trusted directory that neither
the project nor untrusted users can modify. Each handle starts one worker;
SQLite runs there, not in the host proxy. There is no in-process fallback.

- **Linux:** launch uses an anonymous Unix socketpair, a new process group and
  `close_range(CLOSE_RANGE_CLOEXEC)` (Linux 5.11 or an equivalent implementation;
  seccomp must allow it). `read` needs `/proc/self/fd` and pins the source inode
  with `O_PATH` before the reader reopens it. A kernel release string alone
  does not establish syscall availability.
- **macOS:** launch uses `posix_spawn` with
  `POSIX_SPAWN_CLOEXEC_DEFAULT` and a new process group, not Linux procfs or
  `close_range`. `read` reads the checked regular-file descriptor directly.
  An ambiguous/changed or private file
  opened during the post-open identity check is quarantined until worker exit
  (at most one descriptor), disabling further reads in that worker rather
  than closing a descriptor that might release SQLite's POSIX locks.
- **Windows:** `CreateProcessW` launches the worker with handle inheritance
  disabled. Local named pipes have non-inheritable endpoints and mutual PID
  checks; `UAT_WORKER_PIPE` in the child environment carries their generated
  name, not credentials. Blocked pipe I/O uses helper threads.
  The host terminates the worker with `TerminateProcess`. The v3 `bash` tool
  starts `WindowsPowerShell\v1.0\powershell.exe` under `GetSystemDirectoryW()`
  without searching `PATH` or the working directory. The worker assigns the
  shell to a kill-on-close Job Object after spawn and before sending the script.
  This leaves a startup window before assignment. After approval the SDK loads
  the Utility and Management modules from their manifests under `$PSHOME`
  before sending the approved text. This avoids slow command discovery with
  a cold module analysis cache. Private paths reject reparse points and linked or
  nonregular private files. Read protection compares local-volume identity
  (volume serial and file ID); network/UNC redirectors are not supported.
  `read` reads the checked regular-file handle directly.
  **No private Windows DACL is installed:** directories and storage files
  inherit ACLs. Provision an appropriately restricted data directory
  and trusted ancestors before opening a session; `chmod(0700)` is not a
  Windows privacy mechanism.

On Unix, hosts must allow child spawning/reaping, must not ignore `SIGCHLD` or
reap SDK children, and must not fork and retain copies of live handle sockets.
Linux containers need an init that reaps orphans. On every platform the host
must preserve SDK ownership of the child and transport handles.

When v3 enables `bash` on Unix, a separate supervisor starts the shell in
the supervisor's own session and process group. It kills that group when
the shell exits or the worker closes its control socket, including on
timeout, cancellation and worker death. Background jobs in that group
cannot be used as persistent services. Cleanup is asynchronous. A terminal
frame does not certify that every child has been reaped. An init that does
not reap orphans can accumulate zombies. Processes that leave the group
escape this cleanup, and a command can interfere with its supervisor.
This is not a sandbox.

The ABI waits for a matching protocol hello before sending request bytes
(including credentials) over private IPC (Unix worker fd 0; Windows named pipes).
The hello checks compatibility, not authenticity: anyone able to replace the
worker can read credentials. No request goes through arguments or temporary
files. Unix workers inherit only `HOME`, `SSL_CERT_FILE` and `SSL_CERT_DIR`;
Windows additionally allows `SystemRoot`, `TEMP`, `TMP` and `USERPROFILE`, and
sets the internal `UAT_WORKER_PIPE` value itself. V3 sets its own `PATH` to
`/usr/bin:/bin:/usr/local/bin` on Unix or the worker directory on Windows.
Keep those directories trusted. Install `rg` there for `grep`; the worker
does not download it.
Host proxy variables are not forwarded. This isolates SQLite locks; it is
**not a security sandbox**.

The host allows ten seconds on Windows and three seconds on Unix after spawn for the hello, request transfer and readiness together. Close has a three-second grace period. If a wait is active, call cancel first, let wait return, then close exclusively. A waiter starts its three-second grace period when it observes cancellation. The host checks deadlines at approximately 100 ms intervals. On timeout it kills the worker and allows one more second for reaping. Uninterruptible kernel I/O can delay exit beyond that point. The Unix host then attempts background reaping. Normal, uncancelled turns have no time limit. If the host disappears, the worker requests cancellation on transport EOF and allows five seconds before forcing exit.

**A forced stop during a turn reports `FAILED` in v1 and `UNKNOWN` in v2 and v3.** A request may have reached the provider or committed data. Never infer cancellation from a timeout or automatically retry. Worker death before a response makes wait fail; abnormal exit also makes close fail.

## One worker owns the data directory

**Use a dedicated private data directory outside the working directory.** Core can create it or change an existing directory's permissions to `0700` on Unix. It creates a private control key (`sessions.key`), SQLite history (`sessions.db`) and temporary SQLite sidecars. Startup rejects symlinks, multiply linked files and nonregular files at those storage paths before opening SQLite. Keep the directory and its ancestors trusted and stable throughout startup and use; the preflight cannot prevent concurrent replacement. Never pass a project, home or shared directory as data storage. Protect the key and history after close.

The host can inspect the live database with its own single SQLite implementation
on a local filesystem with working locks and short read-only transactions (the
ordinary Unix VFS on Unix). Never rename or replace live files, bypass SQLite
for raw reads, or edit the schema.
[Independent copies in one process can drop each other's locks](https://sqlite.org/howtocorrupt.html#multiple_copies_of_sqlite_linked_into_the_same_application).
The worker's `read` tool rejects the private key, database and sidecars,
including aliases, by Unix device/inode or Windows volume/file ID. The Linux
coexistence test checks WAL locks from a third process before and after host
and tool reads, then verifies the persisted answer and database integrity.

All versions enforce one cooperating worker per data directory for the
worker lifetime. Unix uses a nonblocking exclusive directory lock (`flock`);
Windows holds `.uat-worker.lock` open with sharing and deletion denied and
rejects a reparse-point data directory/lock path. Keep that lock file in place;
its existence after close does not itself mean a worker is active. Use a local
filesystem supporting the platform's locking and file identity operations.
These mechanisms exclude cooperating workers even for different sessions,
not a CLI, unrelated writer or hostile directory replacement. Keep all other
writers out and use separate directories for parallel sessions.

## Single-turn v1

1. Pass nonempty NUL-terminated UTF-8 strings to `uat_v1_start`: explicit model, OpenAI-compatible base URL including the API prefix, key, absolute working and data directories, and text prompt. The working directory must exist. Start copies inputs and returns an owned handle on success, null on failure. It initializes the host synchronously and schedules the turn on a private runtime.
2. Select exactly `UAT_V1_NONE` or `UAT_V1_READ`. **The working directory is not a sandbox.** Read can access files outside it and send contents to the provider. Only use a trusted endpoint and appropriately isolated process. Session history, including tool output, remains in `data/sessions.db` after close. The direct backend does not need CLI credentials or configuration.
3. Call `uat_v1_wait` once to block for the final response. Copy the returned UTF-8 bytes using the length; they can contain NUL. Never free or mutate them. Output slots can be uninitialized. With either output null, wait returns `INVALID` without consuming the result or writing either slot. With valid outputs, errors return null and zero. A second wait returns `INVALID`. `FAILED` covers setup, provider or runtime failure, missing text and unexpected outcomes. No raw error string crosses the ABI.
4. `uat_v1_cancel` latches an idempotent request immediately after start and may overlap wait on a different native thread. `OK` only confirms the latch. Wait reports `CANCELLED` for a typed cancellation. Before user input is delivered, there may be no terminal event. Cancellation can race an HTTP request or lose to a settled answer or failure.
5. After other calls return, call `uat_v1_close` exactly once, even after a failed wait. Without a prior wait, close requests cancellation, joins the task and reports `FAILED` for an unobserved turn or join failure. Completion and cancellation both count as successful disposal. After wait, close does not repeat the turn status. Close awaits `AgentHandle::close` and consumes the handle even on error. No access to the handle or answer is valid afterward.

**Keep the library loaded for the process lifetime.** Successful close waits for worker exit, releasing its SQLite descriptors. Core does not report shutdown-hook errors. Close does not certify hook success or safe unloading.

Use valid aligned pointers, disjoint writable outputs and ordinary native threads. In v1 only cancel and wait may overlap. Never mix handle types. Invalid pointers, double close, process aborts and unloading a live library cannot be recovered by the panic boundary.

## Multi-turn v2

`uat_v2_open` uses the same inputs as start, replacing prompt with a nullable resume ID. NULL creates and persists a fresh root before readiness. Copy the returned NUL-terminated session ID before close. A non-null ID must identify an existing unarchived v2 root with the same working directory, model, tools and exact endpoint string. Only an endpoint digest goes in the binding. Credentials can rotate; the host must enforce tenant identity and endpoint trust. The digest is neither authentication nor a guarantee of the same upstream account.

Resume never selects `latest`, creates a missing session or replays pending input. It rejects pending work. After skipping trailing archive and restore events, the last event must be initial context, a finished turn or a specifically recorded clean cancellation. Core checks that the persisted event sequence advanced beyond the pre-submit head, matches this submission's reply and has no pending input. When a typed cancellation added only a single error before delivery, core records its exact sequence privately before acknowledging it. A missing or stale marker cannot authorize a trailing error. A crash before that write can still block resume. A failed open can initialize store metadata or leave a created session if readiness was lost. This is not crash recovery.

1. `uat_v2_submit` copies a nonempty prompt and returns a handle-local increasing ID once sent. This does not confirm durable acceptance. Only one submission may be outstanding until wait consumes it. Competing submissions return `BUSY`. A new handle starts its IDs over.
2. Submit, wait and cancel may overlap. `uat_v2_cancel` latches only for the outstanding ID. Late cancellation cannot change a settled result or interrupt the next submission. A stale ID or duplicate waiter returns `INVALID`.
3. `uat_v2_wait` blocks for the matching typed result. On success the caller owns the length-delimited UTF-8 buffer across later turns and close. Call `uat_v2_free` exactly once with its original pointer and length. `CANCELLED` and `FAILED` permit another submission. If communication fails, a response exceeds the limit or a failure lacks a terminal boundary, `UNKNOWN` prevents further submissions. Close the handle and reconcile history manually.
4. Call `uat_v2_close` exclusively after all calls return, even after `UNKNOWN`. It consumes the handle, cancels and drains outstanding work and waits for shutdown. An unwaited failure reports `FAILED`; abnormal shutdown reports `UNKNOWN`.

After `UAT/2` and a newline, each IPC frame has a four-byte big-endian length and a JSON payload between one byte and 4 MiB. The limit includes escaping and metadata. A submit has three seconds to send. The worker buffers at most two decoded commands in its queue and uses a fresh cancellation token and a submission-specific core reply for every turn. These limits do not bound model history, provider traffic or tool memory. Streaming, custom tool callbacks and automatic recovery/retry policy are not exposed.
