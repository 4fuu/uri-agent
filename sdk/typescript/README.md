# UAT for Node.js

Run `npm install uat-sdk`, or download `uat-sdk-<version>.tgz`
from regular [GitHub SDK releases](https://github.com/4fuu/uri-agent/releases?q=sdk-v)
(`sdk-v<version>` tags). Follow the [installation guide](packaging/PACKAGE-README.md).
Use `openSession` for multi-turn sessions or `startTurn` for single turns.

The ESM-only universal package supports Node.js **>=26.15.1 <27**, Linux x86_64
(glibc 2.39+), macOS 14+ on Apple Silicon, and Windows x64 (MSVC). Its native
triples live under `dist/{linux-x64,darwin-arm64,win32-x64}`; the loader selects
`process.platform`/`process.arch`, not every OS/CPU combination in npm metadata.
Each session runs in an isolated worker. Keep its matching library/worker
together. There is no browser/CommonJS build, cross-release ABI guarantee,
streaming or custom tool callback support. Windows storage inherits ACLs;
read the [native platform limits](../uat-ffi/ABI.md#native-platform-limits).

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
import { openSession, SessionOpenError } from 'uat-sdk';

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
- Consequently, session waits do **not** occupy libuv pool threads and do not starve `fs`, `dns.lookup`, `crypto` or other libuv pool work. This is tested in a `UV_THREADPOOL_SIZE=1` subprocess that saturates the single pool thread with `pbkdf2` work: `openSession`, a full turn and `close` all finish while pool jobs and `fs.stat` are still queued behind the busy pool thread, with timers continuing to fire.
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

Both `openSession` and `startTurn` require the **Node.js main thread**. Importing `uat-sdk` inside a `worker_threads` Worker does not load the native addon/library; calling either entry point inside a Worker throws synchronously with an error naming the main thread, creates no storage and makes no provider requests.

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
