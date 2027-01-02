# UAT Node SDK

Install **`@4fu/uat-sdk`** from npm, or use `4fu-uat-sdk-<version>.tgz` from
regular [GitHub SDK releases](https://github.com/4fuu/uri-agent/releases?q=sdk-v)
tagged `sdk-v<version>`. Verify a downloaded tarball against release `SHA256SUMS`.

## Requirements and installation

This **ESM-only universal package** targets Node.js **>=26.15.1 <27** (test
baseline: 26.15.1), with three bundled native targets:

| Host | Native directory | Files |
| --- | --- | --- |
| Linux x86_64, **glibc 2.39+** | `dist/linux-x64` | `uat.node`, `libuat_ffi.so`, `uat-worker` |
| macOS **14+**, **Apple Silicon** | `dist/darwin-arm64` | `uat.node`, `libuat_ffi.dylib`, `uat-worker` |
| Windows **x64, MSVC** | `dist/win32-x64` | `uat.node`, `uat_ffi.dll`, `uat-worker.exe` |

The loader selects `process.platform`/`process.arch`. Other combinations,
musl/Alpine, browsers and CommonJS `require` are unsupported. npm metadata does
not enforce the glibc or macOS minimum. Linux also needs system
`libstdc++.so.6` (up to `GLIBCXX_3.4.30`/`CXXABI_1.3.9`), `libgcc_s`, `libm`
and the ELF loader; these system libraries are not bundled.

```sh
npm install @4fu/uat-sdk
```

Or install a trusted downloaded tarball without contacting a registry:

```sh
npm install --offline --ignore-scripts --no-audit --no-fund /absolute/path/to/4fu-uat-sdk-VERSION.tgz
```

No compilation, postinstall hook or runtime npm dependency is needed. Keep each
native triple together in its trusted platform directory. Linux uses literal
`$ORIGIN` RUNPATH and `NODELETE`; macOS uses `@loader_path`; Windows resolves the
sibling DLL. No loader environment override is needed. Do not move individual
binaries, expose the worker as a public command, or unload the native library.

## Open a session

```js
import { openSession } from '@4fu/uat-sdk';

// Supply explicit credentials and absolute directories from your application.
const session = await openSession({
  model, endpoint, key, cwd,
  data: privateDataDirectoryOutsideCwd,
  tools: 'none',
});
try {
  const result = await session.run('Hello');
  if (result.status === 'completed') console.log(result.text);
} finally {
  const closed = await session.close();
  // Handle non-'closed' statuses; never automatically retry 'unknown'.
  if (closed.status !== 'closed') console.error(closed.status);
}
```

### Streaming agent v3

For real-time updates and per-call tool approvals on built-in tools, use
`startAgentTurn` (one-shot, closes before resolving) or `openAgentSession`
(multi-turn with strict `resume: session.id`):

```js
import { startAgentTurn } from '@4fu/uat-sdk';

const result = await startAgentTurn({
  model, endpoint, key, cwd,
  data: privateDataDirectoryOutsideCwd,
  tools: ['read', 'bash'],
  prompt: 'Run the tests and report the summary.',
  approve: request => request.name === 'bash' && String(request.arguments.command).startsWith('npm test'),
});
```

`tools` is an array of distinct names from built-ins `read`, `write`, `edit`,
`bash`, `grep`, `apply_patch` or names declared in `customTools` (default `[]`).
`customTools` entries `{ name, description, parameters, execute }` register async
host functions (or use `defineCustomTool`): after `approve` permits the call and
the worker validates schema arguments, `execute(args, { inputId, signal })` runs
only on a `CALLBACK` frame and returns `{ ok: true, content, images? }` or
`{ ok: false, message }`. Handler exceptions return a fixed generic error to the
model (never raw exception text); late replies after cancel/close are ignored;
`signal` aborts on cancel/close. See `examples/ask-user.mjs` on GitHub.

**Every selected tool call needs a
decision:** only a resolved literal `true` from `approve` permits execution;
a missing approver, exceptions, rejections and any non-`true` value deny.
Set `imageInput: true` and pass `[{ type: 'text', text }, { type: 'image', mimeType, data }]`
to send images. Approval arguments are deeply frozen and independently cloned
per recipient; `stream()` and native TSFN update queues are bounded (excess
updates coalesce into `gap`; approvals, callbacks and `final` are never dropped).
`onEvent` or `session.stream()` deliver real-time `update`
(`persisted`, `transient` or `gap`), `approval` and `final` events. Per-input
`outputSchema` (omit or `null` for text) returns `{ status: 'completed', text, value }`
on validated success, or `'invalid_schema'` (`FINAL.status` 7, no model call) /
`'invalid_output'` (`FINAL.status` 6) as non-call, non-poisoning final statuses
that are never auto-retried. Per-task `budget` (`maxModelCalls`/`maxTokens` safe integers >= 0,
finite nonneg `maxCostUsd`/`pricing` rates, `'auto'|'unknown'` or explicit four rates;
omit/`null` restores unlimited auto-pricing) exposes `result.budget` (plus `update:'budget'`
event) and independent `budget_exceeded` (`FINAL.status` 8) status, all preserved under
slow reads and never auto-retried. Opt-in `hooks: { beforeInput, beforeModel, timeoutMs }`
registers independent async gates per open handle (explicit `true` only; never mixed with
`approve`), yielding `hook_denied` (9) or `hook_timeout` (10) on `FINAL.status`, `cancelled` (3)
on cancel, and requiring explicit `hooks` on reopen. `hooks` must be a plain object with
only `beforeInput`, `beforeModel`, `timeoutMs` keys: unknown keys (such as `before_model`
or `beforeModle`) or non-plain records throw `TypeError` before opening any session or
making a model request. Opt-in `queue: true` opens a task-queue session
(`AgentQueueSession` with `submit`/`run` with `mode: 'prompt'|'steer'`, `getTask`/`waitTask`/
`listTasks`/`cancelTask`/`reconcile`, `shutdown`) using one persistent `next_ex` reader,
`opId` routing and exact decimal-string 64-bit IDs (`interrupted` and `unexecuted` stay
distinct from `failed` and are never auto-retried); `reconcileOnly: true` (with `resume`)
opens inspection/reconcile-only handles. `queue: true` runs against the durable task
ledger in bundled `uat-worker` from native revision `59851f0`+ (earlier workers reject
`queue: true` at open with `SessionOpenError('failed')` and clean teardown); default
`queue: false` is unchanged. On real workers, targeted cancellation lets the next queued
task run while a failed turn leaves skipped tasks `'unexecuted'` (distinct from
`'failed'`), and unclean sessions require `reconcileOnly` + `reconcile()` before a clean
`queue: true` resume.
Offline `manageSessions({ cwd, data, command })` directly links `uat_v3_manage` from
the paired library and runs it on a dedicated background thread (request JSON has
only `cwd`, `data`, `command`; buffers freed once via `uat_v3_free`): `list`/`history`
paginate with string `after`/`next_after` and `limit` 1..100 (default 50; first history
event `sequence: 0`), `rename` returns `{ name }` and `archive`/`restore` return
`{ archived }`. Close all sessions on the same `data` directory before calling;
directory lock conflicts and other store errors return `FAILED (2)` (`ManageError`
`code: 'failed'`, `statusCode: 2`) and invalid syntax returns `INVALID (1)`; after
`UNKNOWN` read back state first. Errors are never automatically retried.
Cancel via
`submission.cancel()`, `cancelTask({opId}|{inputId})`, `command({op:'cancel',...})` or `AbortSignal`
(default mode: scoped to that input ID; queue mode: scoped to that handle-local `opId` or exact durable
`inputId`). On queue handles every accepted cancel synchronously voids pending host tokens, aborts
in-flight callback/hook signals and blocks late `decide`/`respond` without touching neighbor tasks or
an absorbed steer's main task; `cancelTask` rejects extra keys (`op`, `input_id`, etc.) with `TypeError`
before FFI. An `'unknown'`
turn poisons the session — close and reconcile history, never auto-retry.
`dist/index.d.ts` and the source `README.md` on GitHub describe all v3 types.

`dist/index.d.ts` describes `openSession`, `SessionOpenError`, `startTurn`,
`startAgentTurn`, `openAgentSession` and all result types. v2 `Session` supports sequential `run`, explicit `submit` IDs,
`AbortSignal` cancellation and strict `resume: session.id`. One outstanding turn
is allowed per handle; use distinct data directories for parallel sessions.
Strict resume requires matching cwd/model/tools/endpoint, an idle compatible
history tail, no pending input and no other owner; it is not crash recovery.
Always `await session.close()`, even after an error. Finalizers are only a
backstop. Keep sessions reachable while their turns should continue.

An `unknown` outcome poisons a session: stop submitting, close it and reconcile
its durable history manually from a separate process. Never automatically retry
an unknown operation; it may have reached the provider or committed history.
Cancellation can race completion. Do not infer cancellation from provider error
text, timeouts or worker death.

## Safety boundaries

- Use a dedicated private `data` directory **outside `cwd`**; never use a home,
  project or shared directory. Unix can chmod it to `0700`; **Windows inherits
  ACLs and installs no private DACL**, so pre-provision restricted storage.
  The worker retains a control
  key, database, SQLite sidecars and tool output. Keep its ancestors trusted and
  stable and protect the directory after close. Startup rejects symlinked,
  multiply linked or nonregular storage files but is not race-proof against
  hostile directory replacement.
- Never open `sessions.db` with SQLite in the host Node process, including
  `node:sqlite`, even after close. Inspect it in a **separate process** using
  short read-only transactions. Keep unrelated writers out. Use a local
  filesystem with working locks/file identities. Unix uses directory `flock`;
  Windows holds `.uat-worker.lock` open with sharing denied.
- `tools: 'read'` is explicit opt-in, **not a sandbox**. It can read outside
  `cwd` and send data to the endpoint. The private key/database/sidecars are
  denied by Unix device/inode or Windows volume/file ID. Reads use checked
  regular-file handles. Use an appropriately isolated process and a trusted
  endpoint. Default tools are none; inherited properties do not opt in.
- Tool approval on v3 is not a sandbox: shell commands and file tools reach
  anything the worker can access, including paths outside `cwd`. Unselected
  tools are refused; selected tools run only after your `approve` returns
  literal `true`. Updates, replay and model text never grant permission.
- Use the Node main thread only. `worker_threads` may import the package but
  cannot open sessions or start turns. For containment, use separate OS
  processes. `startTurn` uses libuv pool threads; bound concurrent v1 turns.
- Linux needs Unix sockets, process spawning/reaping, `/proc/self/fd` for read,
  and `close_range(CLOSE_RANGE_CLOEXEC)` (Linux 5.11 or equivalent). Containers
  need an init that reaps orphans. macOS uses `posix_spawn` with close-on-exec
  defaults; Windows uses local named pipes with non-inheritable endpoints and
  mutual PID checks (`UAT_WORKER_PIPE` supplies the name to the child). On Unix
  do not ignore `SIGCHLD`, reap SDK children or fork and retain live handles. Do not
  call `process.exit()` with active sessions. The hello checks compatibility,
  not authenticity: protect adjacent binaries from modification.
- Unix workers inherit only `HOME`, `SSL_CERT_FILE` and `SSL_CERT_DIR`; Windows
  also forwards `SystemRoot`, `TEMP`, `TMP` and `USERPROFILE`. Proxy variables
  are not forwarded. Credentials travel over private IPC after hello, not
  command-line arguments. Normal turns have no timeout.
  Startup, cancellation and close use bounded grace periods and may kill/reap
  the worker; forced stop does not imply safe retry.

For macOS descriptor quarantine, Windows local-volume requirements and the
full lifecycle contract, read the
[native ABI](https://github.com/4fuu/uri-agent/blob/main/sdk/uat-ffi/ABI.md#native-platform-limits).

First-party code is MIT OR Apache-2.0. Both license texts and the complete
`node-native` attribution/source-material bundle are included. This does not
constitute legal advice or release approval.
