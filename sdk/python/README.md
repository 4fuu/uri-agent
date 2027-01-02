# UAT Python SDK

The asyncio wrapper uses only the Python standard library. The wheel bundles the matching native library and private worker.

Install **`uat-sdk`** from PyPI in a dedicated virtual environment,
then use **`import uat`**. PyPI's `uat` belongs to another project:

```sh
python -m venv .venv
# POSIX; on Windows use .venv\Scripts\python.exe instead.
.venv/bin/python -m pip install --only-binary=:all: uat-sdk
```

Requires **Python 3.11+**, on Linux x86_64 (**glibc 2.39+**), macOS 14+
(**Apple Silicon**) or Windows x64 (**MSVC**). Release wheel tags are
`py3-none-manylinux_2_39_x86_64`, `py3-none-macosx_14_0_arm64` and
`py3-none-win_amd64`. No musl, Linux ARM, Intel macOS or Windows ARM wheel is
provided. Regular GitHub
[SDK releases](https://github.com/4fuu/uri-agent/releases?q=sdk-v), tagged
`sdk-v<version>`, distribute the same platform
wheels; verify checksums and install the exact downloaded filename with
`python -m pip install --no-index --no-deps /path/to/uat_sdk-....whl`.
**No sdist is published.**

No stable cross-release native ABI is promised. Keep the matching native pair
adjacent in a trusted directory (`libuat_ffi.so`/`uat-worker` on Linux,
`libuat_ffi.dylib`/`uat-worker` on macOS, `uat_ffi.dll`/`uat-worker.exe` on
Windows) and never unload the library. Wheels resolve their bundled library
by absolute path automatically; `UAT_FFI_LIBRARY` remains an optional trusted
override. Windows data inherits ACLs; the SDK does not install a private DACL.
Read the [native platform limits](../uat-ffi/ABI.md#native-platform-limits).

Two pre-owned async scopes are provided:

- `Session` wraps the multi-turn `uat_v2_*` ABI: open once (fresh persistent session or strict resume by exact session ID), run sequential turns with handle-local IDs, cancel by turn ID, and close exclusively.
- `Turn` wraps the single-turn `uat_v1_*` ABI unchanged for existing callers.

## Build a local distribution candidate

From the repository root, use Python 3.11+ and an **already built matching native pair**. This workflow never runs Cargo, strips binaries, downloads native inputs, or stages into the checkout. Build-tool installation may require an index or a prepopulated wheel cache:

```sh
python3 -m venv /tmp/uat-python-build
/tmp/uat-python-build/bin/python -m pip install -r sdk/python/requirements-build.txt
/tmp/uat-python-build/bin/python sdk/python/build_distribution.py \
  --native-dir "$PWD/sdk/uat-ffi/target/debug" \
  --output /tmp/uat-python-candidate
```

Use a new output path each time. The host-aware builder produces `stage/`,
`dist/`, and `SHA256SUMS`, copying only wrapper sources, metadata, the unchanged
matching native pair and the generated `worker-and-client` license bundle.
It verifies the stage and artifacts with
[`verify_sdk_licenses.py`](../licenses/verify_sdk_licenses.py). It still creates
a local wrapper sdist for packaging checks; **do not publish it**. Local Linux
wheels start as `py3-none-linux_x86_64`; the release workflow uses
`auditwheel repair --plat manylinux_2_39_x86_64` before distribution. Normalized
packaging is not proof of reproducible Rust compilation. The commands here use
POSIX shell paths; use a Windows venv's `Scripts/python.exe` on Windows.

Install the wheel into a fresh environment and exercise v1/v2 turns, `read`,
strict resume, database integrity and worker reaping against the checkout's
offline loopback fixture (the macOS/Windows fixture also requires `psutil`):

```sh
python3 -m venv /tmp/uat-python-installed
/tmp/uat-python-installed/bin/python -m pip install --no-index --no-deps \
  /tmp/uat-python-candidate/dist/*.whl
env -u UAT_FFI_LIBRARY -u PYTHONPATH -u LD_LIBRARY_PATH \
  /tmp/uat-python-installed/bin/python -I sdk/python/check_installed.py
```

Success prints `PASS installed=... requests=5 v2_turns=3 v1_turns=1 integrity=ok workers=reaped`. No provider credentials or external model/network service is needed.

### Local-only wrapper source archive

The locally generated `.tar.gz` is a **wrapper-only test artifact**, not a
published SDK source release. It excludes native binaries, Rust sources and
vendored Rust dependencies. Building its wheel requires an externally supplied
matching native pair for the build host (mode `0755` on Unix); a missing pair
fails explicitly rather than producing a pure wheel or invoking Cargo:

```sh
UAT_NATIVE_DIR="$PWD/sdk/uat-ffi/target/debug" \
  /tmp/uat-python-build/bin/python -m pip wheel --no-deps --no-build-isolation \
  /tmp/uat-python-candidate/dist/*.tar.gz -w /tmp/uat-python-from-sdist
```

Use the pinned build environment and verify rebuilt artifacts too. For this native-free sdist the verifier needs an explicit `--bundle worker-and-client` (auto-detection requires native files). Running `pip install sdk/python` directly is not the distribution workflow: required license files are staged from the authoritative generated bundle, not duplicated in this directory.

### Linux source-wrapper regression tests

The existing source tests can also run against the prebuilt pair:

```sh
UAT_FFI_LIBRARY="$PWD/sdk/uat-ffi/target/debug/libuat_ffi.so" \
PYTHONPATH="$PWD/sdk/python" \
python3 -m unittest discover -s sdk/python/tests -v
```

All model traffic in tests goes to an offline loopback Chat Completions fixture on `127.0.0.1` with isolated temporary working, data, and home directories and no live credentials or external network access. The original 31 `Turn` tests cover v1 model/tool turns, cancellation, close, and the full signal/loop-close/heartbeat probe matrix in `tests/process_probe.py`. `tests/test_session.py` adds real offline `Session` tests for sequential multi-turn and history, strict resume and its rejection cases, credential rotation, concurrent/busy submission races, stale and duplicate IDs, per-ID cancellation and post-cancellation continuation, cancelled asyncio waiters, HTTP failure status and continuation, un-waited failure close, `UNKNOWN` poisoning, worker `SIGKILL` and database integrity, frame limits without ID burn, private-file `read` protection, in-process read-only SQLite inspection of live WAL, buffer-free safety, construction rollback, deterministic-barrier fault injection in the published-but-unclaimed wait close window (retryable `FAILED`/`UNKNOWN`/exception cancel failures and benign `INVALID`), lifetime-guard `.turn_id` retention, and the session signal/loop-close/close-cancel/close-failure/heartbeat probe matrix.

## Multi-turn `Session` usage

Create a scope and open a session or strictly resume one by exact ID. Replace
credentials and paths below; on Windows use absolute paths such as `C:/work`
and `C:/private/uat-data`. A successful turn yields `Status.OK` and model text:

```python
import asyncio
import uat


async def main() -> None:
    async with uat.Session.scope() as session:
        session_id = await session.open(
            model="your-model",
            endpoint="https://trusted.example/v1",
            key="your-key",
            cwd="/abs/working-directory",
            data="/abs/private-session-data",
            tools=uat.Tools.NONE,
            resume=None,  # or an exact existing session ID string
        )
        first = session.submit("First question")
        r1 = await first  # or: await first.wait() or await session.wait(first)
        assert r1.id == first.id and r1.status is uat.Status.OK

        second = session.submit("Follow-up question")
        r2 = await session.wait(second.id)
        assert r2.id == second.id

    # Reopen later in a new scope with strict existing-only resume:
    async with uat.Session.scope() as resumed:
        assert await resumed.open(
            model="your-model",
            endpoint="https://trusted.example/v1",
            key="your-rotated-or-same-key",
            cwd="/abs/working-directory",
            data="/abs/private-session-data",
            tools=uat.Tools.NONE,
            resume=session_id,
        ) == session_id
        r3 = await resumed.submit("Next turn")
        assert r3.id == 1  # handle-local IDs start over on each new native handle


asyncio.run(main())
```

`Session.scope()` creates a pre-owned scope before any native resource exists; use `async with Session.scope() as session:` so scope exit and explicit `close()` share one disposal record. Direct construction (`Session()`, `Session(123)`) and `copy.copy`/`copy.deepcopy` raise `TypeError`. One `Session` instance opens at most once and does not reopen after close; use a fresh `Session.scope()` to resume later.

### Opening and strict resume (`uat_v2_open`)

`await session.open(*, model, endpoint, key, cwd, data, tools=Tools.NONE, resume=None) -> str` returns the persisted session ID (an owned Python `str`, also exposed as `session.session_id`, which remains readable after close). Opening creates and binds a persistent root without submitting a model prompt. Inputs are validated and copied before launch: strings and path-like `cwd`/`data` must be `str` (or `PathLike` for paths) and contain no NUL (`TypeError`/`ValueError` otherwise); `tools` must be `Tools.NONE` or `Tools.READ` (integers other than `0`/`1` return native `INVALID`).

With `resume=None`, `open` persists a fresh session. With `resume` set to an exact session ID string, native strict resume only opens an existing unarchived idle v2 session owned by this SDK binding whose restored spec matches `cwd`, `model`, exact `endpoint` string (only its SHA-256 digest is stored in the binding), and `tools`, and whose durable tail is initial context, a finished turn, or a clean pre-delivery cancellation carrying a matching private marker. Resume rejects `"latest"`, unknown IDs, missing stores, archived sessions, pending inputs, stranded or interrupted work, unmatched trailing errors (including a clean-cancel marker that was deleted or made stale), concurrent data-directory owners, and mismatched options. Rejected strict resume returns `FAILED` (`UatFailedError`) and makes no provider calls; empty or whitespace-only `resume` returns `INVALID` (`UatInvalidError`). Credentials (`key`) may rotate on resume; the host remains responsible for tenant identity and endpoint trust.

A failed open can still initialize store metadata or leave a created session if readiness was lost; this is not crash recovery. Close is called on scope exit after a failed open and finishes cleanly without touching a null handle.

### Submitting, IDs, busy, and results (`uat_v2_submit` / `uat_v2_wait`)

`session.submit(prompt: str) -> Submission` admits one prompt synchronously under the session lock (on the calling thread) and returns a `Submission` with `.id` (handle-local `uint64` starting at 1 and increasing per accepted submission), `.session_id`, `.cancel()`, and `async .wait()` (also awaitable directly via `await sub`). `submit` is synchronous so a competing submission observes native `BUSY` immediately even while the owner thread is blocked inside native `wait`, and so `submit` can never overlap native `close`. The call itself only runs native admission and a bounded socket frame write when the session is idle.

Only one submission may be outstanding on a handle until its native `wait` completes. A competing `submit` (while idle-outstanding or while `wait` is in flight) raises `UatBusyError` (`Status.BUSY`, value `4`, operation `uat_v2_submit`). Empty, whitespace-only, or frame-overflowing prompts (the 4 MiB JSON frame limit includes escaping and metadata) raise `UatInvalidError` (`Status.INVALID`) without burning a turn ID or poisoning the session. Embedded NUL raises `ValueError` before FFI.

`await sub.wait()`, `await sub`, or `await session.wait(sub_or_id)` performs the single native wait for that ID on the owner thread, copies the returned UTF-8 bytes, and frees the native buffer with `uat_v2_free` exactly once before native close can run (even if the copy raises). On `OK` it returns `TurnResult(id, status, text)` where `status` is `Status.OK` and `text` is `str` preserving embedded NUL. Each ID can be waited on once: a stale ID, an ID not outstanding on this session, a `Submission` from another session, a second concurrent `wait`, or a `wait` after close raises `UatInvalidError` (`uat_v2_wait`).

`CANCELLED` from `wait` raises `UatCancelledError` (`Status.CANCELLED`) and `FAILED` raises `UatFailedError` (`Status.FAILED`, for example an HTTP 400 response whose body says `"cancelled"`). After `CANCELLED` or `FAILED` results (and after a turn consumed natively by the owner), further sequential `submit` calls are allowed. Cancellation is typed only; an ordinary failure containing cancellation language is `FAILED`, never classified by parsing strings.

If communication fails, worker dies, response exceeds limits, or durable settlement lacks a clean terminal boundary, `wait` raises `UatUnknownError` (`Status.UNKNOWN`, value `5`, outcome unknown). `UNKNOWN` poisons the native handle: subsequent `submit` raises `UatUnknownError` (`uat_v2_submit`) without calling the provider. Never automatically retry an `UNKNOWN` submission; close the session (native close then also reports `UNKNOWN`) and reconcile the database history manually.

### Cancellation (`uat_v2_cancel`)

`session.cancel(turn=None)` (or `sub.cancel()`) synchronously latches native cancellation for the specified `Submission`/ID, or for the current outstanding turn when omitted. It is idempotent while that turn is outstanding (`OK` confirms only the latch, never that cancellation won the race). A stale ID, an ID whose turn is no longer active, `None` with no outstanding turn, or use after close starts raises `UatInvalidError` (`uat_v2_cancel`). Late cancellation of an already-settled turn cannot interrupt the next submission. A stale cancel with the wrong ID does not cancel the active turn.

Cancelling the asyncio task awaiting `wait()` raises `asyncio.CancelledError` to that caller, not `UatCancelledError`. It does **not** call native cancel and does **not** close the session: the owner thread continues native `wait` to completion and consumes and frees the native result, after which the session accepts its next submission. Call `session.cancel(sub)` explicitly when native interruption is intended.

### Close and scope exit (`uat_v2_close`)

`await session.close()` and scope exit (`__aexit__`) share one close record and dispatch native close exactly once, exclusively, after all calls return and after any native `wait` (including its byte copy and `uat_v2_free`) has finished. Before publishing the close record (and while holding the session lock), close admission calls native `session_cancel` for every unfinished published `wait` record, both waits already running on the owner thread and published wait records not yet claimed by the owner: `OK` or `INVALID` (turn already stopped being active) proceed to publish the close record. Any other non-OK status or raised exception aborts close admission **before** close publication. Non-OK statuses raise the corresponding `UatError` with `operation == "uat_v2_cancel"`, `.status`, and `.turn_id` of that turn; a Python exception raised by `session_cancel` propagates unchanged. In all such cases `session.closed` stays `False`, native `close` is not dispatched, and calling `close()` or exiting the scope again retries cleanly. Once close is committed, no new wait records can be admitted and every remaining published `wait` runs to completion on the owner thread before native `close` executes; the owner does not perform any additional swallowing cancel. A benign `INVALID` race is still drained safely because native `close` only runs after the owner finishes `wait`.

Native close cancels and drains outstanding un-waited work itself and reaps the worker. Clean completion or clean cancellation of drained work reports `OK` (`close()` returns `None`); an unobserved failed turn reports `FAILED` (`UatFailedError("uat_v2_close")`); an already-poisoned or abnormally shut-down worker reports `UNKNOWN` (`UatUnknownError("uat_v2_close")`). Native `uat_v2_close` consumes the handle regardless of status, so `session.closed` becomes `True` and the handle is dropped even when close raises `FAILED` or `UNKNOWN`. A second `close()`, or `submit`/`cancel`/`wait` after close starts or finishes, raises `UatInvalidError` without touching the freed handle. Explicit close (successful or failed) followed by scope exit never dispatches a second native close.

Once close is committed it drains disposal: cancelling the asyncio task awaiting `close()` or scope exit does not abandon a live handle, does not launch threads, and keeps the event loop running while the owner finishes native close. If native close reports a status error it takes precedence over cancellation; otherwise cancellation is re-raised. Native close failure on `UNKNOWN`/`FAILED` never leaves the handle reusable.

### Thread, signal, and shutdown contract for `Session`

Each successfully opened session owns **one** dedicated non-daemon Python thread (`uat-ffi-session-owner`) for its lifetime. That owner thread runs native `open` (via `session_open`), each native `wait`, and native `close` sequentially. `submit`, `cancel`, `wait`, and `close` do not launch additional threads (`close` and `wait` execute on the originating owner thread; `submit` and `cancel` make only brief lock-protected native calls on the caller thread). Close admission and publication are serialized under one lock so native `submit`, `cancel`, `wait`, and `close` never overlap `close` at the C ABI level.

Every scope must exit normally or be explicitly closed. Wait failures, `UNKNOWN` poisoning, waiter cancellation, and dropped waiters do not close the handle by themselves. Because the owner thread is non-daemon, an unclosed live session blocks interpreter shutdown until closed or killed.

The wrapper installs no signal handlers and relies on cooperative asyncio cancellation. Ordinary task cancellation, repeated cooperative cancellation during disposal, and a first `Ctrl-C` under `asyncio.run` drain committed disposal and propagate cancellation. For a single raw `KeyboardInterrupt` during scope exit it performs best-effort recheck/retry of uncommitted admission (native cancel is an idempotent latch) and drains committed disposal, with native close failure taking precedence. There is no universal guarantee under repeated raw asynchronous interruptions, forced process termination, interpreter destruction, or closing the event loop without unwinding the scope. An idle owner thread whose loop closes disposes its handle once no `wait` is active; it never performs an implicit close while a native `wait` or byte copy is live.

## Streaming agent v3 (`open_agent_session`)

`await uat.open_agent_session(...)` wraps the streaming `uat_v3_*` ABI: ordered
text and inline base64 image input, per-call tool approval, host tools
(`CALLBACK`), per-input structured output (`output_schema`), per-task budgets
and opt-in lifecycle hooks (`before_input` / `before_model`). One non-daemon
owner thread reads frames; callbacks run on the asyncio loop that opened the
session.

- `session.submit(input, ...)` returns an `AgentSubmission` with `.id`,
  `.cancel()` and awaitable `.wait()`; `session.run(...)` awaits the result;
  `session.stream(...)` yields `update` / `approval` / `callback` / `final`
  events. Only one submission is outstanding at a time; a competing `submit`
  raises `UatBusyError`.
- `approve=callable` receives `ToolApprovalRequest(input_id, name, arguments)`
  and only literal `True` permits the call. Omitted or failing approvers deny.
- `custom_tools=[uat.custom_tool(name=..., description=..., parameters={...})]`
  with `tools=[...]` registers Python handlers. Handlers receive
  `(arguments, CustomToolContext)` (or just arguments); return
  `{"ok": True, "content": "...", "images": [...]}` or
  `{"ok": False, "message": "..."}`. Raised exceptions become a generic failed
  tool result; they never leak to the model.
- Every observer, approver and handler receives an independent deep copy of
  arguments and results, so mutating an event cannot change what is approved
  or executed.
- `output_schema={...}` requests a validated JSON answer: `result.value` holds
  the parsed value and `result.has_value` is `True`, while `result.text` keeps
  the original bytes. Omitted/`None` keeps plain text. `invalid_schema` and
  `invalid_output` are terminal statuses, not call errors; neither retries.
- `budget={...}` sets per-task `max_model_calls`, `max_tokens`, `max_cost_usd`
  and `pricing` (`"auto"`, `"unknown"` or explicit rates). Reports arrive as
  `AgentUpdate(kind="budget", budget=BudgetReport(...))` and on `result.budget`;
  a stopped turn ends with status `budget_exceeded`. Omitting `budget` on the
  next submission restores unlimited defaults.
- `hooks={"before_input": fn, "before_model": fn, "timeout_ms": 30000}` gates
  input recording and each model request for that open handle only. Only
  literal `True` allows; denial, timeout or cancel end with `hook_denied`,
  `hook_timeout` or `cancelled`. Reopening never restores or replays hooks.
- `await session.close()` is exclusive; scope exit never repeats it and a
  second close raises `UatInvalidError`. `UNKNOWN` poisons the session: never
  resubmit automatically.

See `examples/host_tools.py` for ticket lookup, `ask_user`, images and
structured output.

## Single-turn `Turn` (v1) unchanged

`Turn` uses the worker's `uat_v1_*` compatibility exports:

```python
async with uat.Turn.scope() as turn:
    await turn.start(
        model="your-model",
        endpoint="https://trusted.example/v1",
        key="your-key",
        cwd="/abs/working-directory",
        data="/abs/private-session-data",
        prompt="Inspect README.md and summarize it.",
        tools=uat.Tools.READ,
    )
    answer = await turn.wait()  # or: answer = await turn
```

`Turn` owns one fresh non-persistent root and one submission. `Turn.scope()` must be used (direct construction and copying raise `TypeError`). One non-daemon owner thread per started `Turn` runs native `start`, the one native `wait`, and native `close` sequentially; `wait`/`close` launch no threads and `cancel()` latches cancellation synchronously. Start/Wait/Close admission publishes unique records under the lock only after construction and launch succeed; interrupted or failed pre-publication admission is retryable where documented. Second `wait`, use after close, or duplicate `close` raises `UatInvalidError`; close cancels an active wait and requires native cancel `OK` before publishing its close record, stays retryable on failed cancel admission, drains committed close under cancellation, and gives native close failure precedence while reporting a committed close outcome once. In v1 native `UNKNOWN` is mapped to `FAILED` by the C ABI's legacy shim. `Turn` exceptions carry `.status` and `.operation` (`uat_v1_*` names) and `.turn_id is None`.

## Exceptions and native statuses

All `UatError` exceptions expose `.operation`, `.status` (a `Status` `IntEnum`), and `.turn_id`. On `Session` `wait`/`cancel` errors, including `UatInvalidError` from lifetime guards before open, while closing, or after close, `.turn_id` is the known `int` turn ID when given a valid `uint64` `int` ID or a `Submission` belonging to this session (and for `cancel()` without an argument, the outstanding turn ID when one is known). `.turn_id` is `None` when no turn ID on this session applies (`cancel()` with no outstanding turn, a `Submission` belonging to a different session, or a non-integer/out-of-range argument rejected by a lifetime guard). `open`, `submit`, and committed `close` status errors have `turn_id` `None`. Close-admission cancel status errors are `uat_v2_cancel` errors and carry the failing turn's `turn_id`. Non-`UatError` Python exceptions (such as a Python exception raised by an injected `session_cancel` wrapper) propagate as-is and do not gain `UatError` attributes. No raw provider error text crosses the C ABI.

| `Status` (`IntEnum`) | Value | `Session` result / exception |
| --- | --- | --- |
| `OK` | 0 | `TurnResult` with text (`status == Status.OK`) from `wait`, or successful `cancel`/`close` (`None`) |
| `INVALID` | 1 | `UatInvalidError`: invalid open/submit input, stale/wrong/duplicate wait or cancel ID, or lifetime violation after close starts/finishes |
| `FAILED` | 2 | `UatFailedError`: strict resume rejection or open failure (`uat_v2_open`), provider/runtime/turn failure (`uat_v2_wait`), or unobserved failed turn drained by close (`uat_v2_close`) |
| `CANCELLED` | 3 | `UatCancelledError` from `wait` when core published typed cancellation; a clean drain of a cancelled turn lets `close` succeed |
| `BUSY` | 4 | `UatBusyError` from `submit` (`uat_v2_submit`) when a turn is already outstanding on this handle |
| `UNKNOWN` | 5 | `UatUnknownError`: `wait` outcome unknown (poisons handle), further `submit` rejected while poisoned, or `close` of a broken/abnormal session; `Turn` v1 maps native `UNKNOWN` to `FAILED` |

## Isolated worker, threads, and SQLite safety

These rules follow the [native ABI](../uat-ffi/ABI.md):

- **Adjacent trusted worker:** load the platform library by absolute path and keep its matching executable worker beside it in a trusted directory. Each handle starts one worker; UAT's SQLite runs only there, not in the host proxy.
- **Host runtime requirements:** Linux needs Unix sockets, `close_range(CLOSE_RANGE_CLOEXEC)` (Linux 5.11 or equivalent, permitted by seccomp), directory `flock`, and `/proc/self/fd` for read. macOS uses `posix_spawn` and directory locking; Windows uses private non-inheritable pipes and exclusive `.uat-worker.lock` ownership. On Unix do not ignore `SIGCHLD`, reap SDK children yourself, or fork and retain live handle sockets; Linux containers need an init that reaps orphans. There is no in-process fallback. See [platform limits](../uat-ffi/ABI.md#native-platform-limits) for direct checked reads and macOS descriptor quarantine.
- **Startup and secrets:** the protocol hello checks compatibility, not authenticity; protect the worker from replacement. Credentials travel over private IPC after hello. Unix forwards only `HOME`, `SSL_CERT_FILE`, and `SSL_CERT_DIR`; Windows also forwards `SystemRoot`, `TEMP`, `TMP`, and `USERPROFILE`. Proxy variables are not forwarded. Startup/close/cancellation have bounded grace periods; ordinary turns have no time limit. Forced termination can mean an unknown outcome.
- **One cooperating writer per data directory:** use dedicated private `data` outside `cwd`, never a project/home/shared directory. Unix may chmod it to `0700`; Windows inherits ACLs and does not install a private DACL, so pre-provision restricted storage. Keep ancestors trusted and stable, exclude CLI/unrelated writers, enforce tenant identity, and use separate directories for parallel sessions. Protect `sessions.key`, `sessions.db` and sidecars after close.
- **Host read-only SQLite coexistence:** SQLite runs in the child worker, not the proxy library. The host may use its own single SQLite implementation (such as Python's `sqlite3`) with a `mode=ro` URI and short read-only transactions on a local filesystem with working locks (ordinary Unix VFS on Unix). Never rename/replace live files, bypass SQLite for raw reads, or modify a live owned store. Keep trigger/fault setup strictly between closing one handle and opening the next; tests use `tests/db_tool.py` in a separate process. Never link a second SQLite copy into a host already using SQLite in-process: on Unix that can drop another copy's POSIX locks.
- **`read` tool is not a sandbox:** `Tools.NONE` (default) disables model tools; `Tools.READ` reads checked regular files, excluding the private key/database/sidecars and aliases by device/inode on Unix or volume/file ID on Windows. It can read outside `cwd` and send contents to your endpoint. Only use a trusted endpoint. History and tool output persist after close. Private storage rejects symlinks/reparse points, multiply linked and nonregular files; preflight is not protection against hostile concurrent directory replacement.

### Known limitations

- Installed-wheel smoke checks cover the supported platforms, but are narrower than the Linux lifecycle/signal regression suite; they do not certify every OS/Python combination.
- Streaming/progress events, custom Python tools, raw provider error strings, recovery policy, and automatic retry are not exposed by `uat_v2_*` or this wrapper.
- A crash before the clean-cancellation marker is persisted can still prevent strict resume (fail-closed). Exact endpoint binding stores a digest of the endpoint string and does not authenticate upstream account identity.
- Zero-row write checks harden durable settlement against no-op writes on the stock schema; they are not a guarantee against arbitrary schema tampering. Do not edit schema or install triggers against a live owned session.

Keep the shared library loaded for the process lifetime: the module caches the loaded `CDLL` globally and never unloads it. `close` returning `OK` waits for worker exit and reaps it, but core does not report shutdown-hook errors and close does not certify hook success or safe library unload.

## License

UAT SDK code is **MIT OR Apache-2.0**. Packages include `LICENSE-MIT`, `LICENSE-APACHE` and `third-party-licenses/` under `.dist-info/licenses/` in the wheel or at the source archive root. Third-party components retain their own licenses. The notices directory contains the unmodified MPL-2.0 `option-ext` source. See `000-THIRD-PARTY-INDEX.txt` for the original file paths and the [SDK license materials](../licenses/README.md) for distribution details.

Before publication, recheck final native dependencies and license coverage and
test the supported OS/Python matrix. Linux release wheels must pass the
manylinux 2.39 repair/audit workflow; do not simply retag a local build.
