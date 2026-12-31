# UAT C++ wrapper

Download the platform's `libuat-sdk-cpp-<version>-*.tar.gz` from regular
[GitHub SDK releases](https://github.com/4fuu/uri-agent/releases?q=sdk-v)
(`sdk-v<version>` tags). The C++17 wrapper uses
the [v1 and v2 C ABIs](../uat-ffi/ABI.md). Supported hosts are Linux x86_64
(glibc 2.39+), macOS 14+ on Apple Silicon, and Windows x64 with MSVC. Keep
[`include/uat/uat.hpp`](include/uat/uat.hpp), `uat.h`, the platform shared
library and its adjacent private worker from the same release together.

For archive installation, compiler/linker commands and runtime requirements,
start with [Install the C/C++ SDK](INSTALL.md). Maintainers can [stage an
archive](#stage-an-archive) without starting a Cargo build. The snippets below
are function bodies; supply real credentials and existing absolute directories
(Windows paths such as `C:/work` and `C:/private/uat-data` on Windows).

```cpp
#include <uat/uat.hpp>

uat::options options;
options.model = "model";
options.endpoint = "https://provider.example/v1";
options.key = "api-key";
options.cwd = "/absolute/working/directory";
options.data = "/absolute/private/data-directory";
options.prompt = "read proof.txt";
options.tools = uat::tool::read;

auto started = uat::turn::start(options);
if (!started) {
    // started.code is invalid or failed; started.handle is empty.
    return;
}
auto turn = std::move(*started.handle);
auto result = turn.wait();
if (result.ok()) {
    std::string answer = std::move(result.text);
}
// turn.cancel() may run on another native thread while wait() is blocked.
// close() returns the close status; the destructor closes and discards it.
```

```cpp
#include <uat/uat.hpp>

uat::session_options options;
options.model = "model";
options.endpoint = "https://provider.example/v1";
options.key = "api-key";
options.cwd = "/absolute/working/directory";
options.data = "/absolute/private/data-directory";
options.tools = uat::tool::none;

auto opened = uat::session::open(options);
if (!opened) {
    // opened.code is invalid or failed; opened.handle is empty.
    return;
}
auto session = std::move(*opened.handle);
std::string session_id = session.id(); // owned copy, safe to keep after close

auto first = session.submit("first prompt");
if (first) {
    auto answer = session.wait(first.id);
    if (answer.ok()) {
        std::string text = std::move(answer.text);
    }
}
auto first_close = session.close();
if (first_close != uat::status::ok) {
    return;
}

// Set options.resume only to an existing idle session ID. Leave it empty for a fresh session.
options.resume = session_id;
auto reopened = uat::session::open(options);
if (reopened) {
    auto resumed = std::move(*reopened.handle);
    auto next = resumed.submit("second prompt");
    if (next) {
        auto answer = resumed.wait(next.id);
    }
    auto closed = resumed.close();
    // closed may be ok, failed, or unknown; the handle is consumed in every case.
}
```

## Results and ownership

- `status` maps the six C codes one-to-one: `ok`, `invalid`, `failed`, `cancelled`, `busy`, and `unknown`. The single-turn v1 API uses the first four; the v2 session API can also return `busy` and `unknown`. `start_result::handle` and `open_result::handle` are engaged only for `ok`; `wait_result::text` is populated only for `ok`. `wait_result::text` is an owned copy, so it remains valid after `close()` and may contain embedded NUL bytes.
- `turn::start` rejects embedded NUL bytes in all six input strings with `invalid` before calling the C ABI, so a truncated path never crosses into the library. `session::open` does the same for the five session strings and for an engaged `resume`, and `session::submit` rejects embedded NUL bytes in the prompt with `invalid` before the C ABI. Otherwise the wrapper passes copies valid for the duration of the call. The ABI validates nonempty UTF-8 strings, absolute working and data directories, the `none` or `read` tool selection, and frame limits.
- `wait()` blocks for the final response and may return `invalid` if the result was already consumed or the wrapper has no handle. The wrapper never passes null output slots. Copying into `std::string` can throw `std::bad_alloc`; the v2 result buffer is freed even if the copy throws, and close or destruction is still required afterward.
- `cancel()` returns `ok` only when the C ABI latched the idempotent request. Cancellation may overlap `wait()` on another native thread, but it can race an HTTP request or lose to a settled answer or failure. In v1, cancellation before user input is delivered may leave no terminal event. Cancellation does not prevent the provider request in flight.
- `close()` is exclusive, consumes the handle even when it returns `failed` or `unknown`, and returns `invalid` if the wrapper has no handle. Without a prior wait it cancels and joins the task, returning `failed` for an unobserved failed turn; v1 reports a join failure as `failed`, while v2 reports abnormal shutdown as `unknown`. Completion and cancellation both count as successful disposal. After a wait it does not repeat the turn status. A second close on a closed or moved-from wrapper returns `invalid` without calling the C ABI.
- The destructor calls `close()` and discards its status. Call `close()` explicitly when disposal status matters. After close or a move, `valid()` is false and the handle cannot be reused; for a session, `submit()`, `cancel()`, `wait()`, and `close()` return `invalid`.
- Both wrappers are move-only: copies are deleted, moves are `noexcept`, and move assignment closes any handle currently owned by the destination. They expose no raw handle or borrowed response pointer. For a session, `id()` returns an owned copy that remains readable after close and is empty after a move.

## Multi-turn session

- `session::open` creates a persistent session when `session_options::resume` is disengaged and opens an existing idle session when it is engaged. An engaged empty string is invalid rather than a fresh session. Resume is strict: a missing or archived ID, pending input, wrong model, endpoint, tools, or working directory, or a tail other than initial context, a clean finish, or a recorded cancellation fails with `failed` or `invalid`. A new handle starts its submission IDs over at 1, and `id()` returns the session ID for a later reopen.
- `submit()` returns a `submit_result` with the status and handle-local increasing ID, populated only for `ok`. Only one submission may be outstanding until `wait()` consumes it; a competing submission returns `busy` with ID 0. `submit()`, `cancel()`, and `wait()` may overlap on ordinary native threads while an ID is outstanding.
- `wait(id)` blocks for the matching settlement. A stale ID, unknown ID, second waiter, or repeated wait returns `invalid`. On `ok` the text is copied into `wait_result::text` and the C buffer is freed with its exact pointer and length. `cancelled` and `failed` allow another submission; `unknown` poisons the session so further submissions fail with `unknown` and the handle must be closed to reconcile history manually. `failed` collapses setup, provider, runtime, missing-text, and unexpected outcomes; no raw error string crosses the ABI.
- `cancel(id)` latches only for the outstanding ID and is idempotent while that ID is active. A stale or future ID returns `invalid`. It may overlap `wait()` and cannot change a settled result or interrupt the next submission. Cancellation can lose to a settled answer or failure and does not prevent an HTTP request already in flight.
- `session::close()` is exclusive and consumes the handle on `ok`, `failed`, or `unknown`. It cancels and drains an active turn and waits for worker shutdown; an unobserved failed turn reports `failed`, and a broken session or abnormal shutdown reports `unknown`. Call it after all other calls return.

## Threading and lifetime constraints

- On a single-turn `turn`, only `cancel()` may overlap `wait()`, on ordinary native threads outside a Tokio runtime. On a `session`, `submit()`, `cancel()`, and `wait()` may overlap subject to the one-outstanding-turn and one-waiter-per-ID rules. Do not overlap any call with `close()`, destruction, move construction, or move assignment, and do not read `id()` concurrently with those. Call `close()` after other calls return.
- Invalid pointers, double close at the C layer, process aborts, and unloading a live library cannot be recovered by the C ABI panic boundary. The wrapper prevents double close through its own null state but does not make concurrent misuse safe.
- Keep `libuat_ffi` loaded for the process lifetime. Successful close waits for worker exit and releases its descriptors, but cannot certify core shutdown-hook success or safe library unloading.

## Preserved C ABI limits

- The single-turn `turn` owns one fresh session and one submission/one wait, with no resume. The `session` wrapper adds sequential turns and strict resume but still has no timeout, streaming, custom tool API, or typed provider error transport. Provider, setup, runtime, missing-text, and unexpected failures map to `failed`; a broken protocol or worker death maps to `unknown` and requires closing the handle.
- All platforms need the matching worker beside the resolved library. Linux needs `close_range(CLOSE_RANGE_CLOEXEC)`, `/proc/self/fd`, Unix sockets and a host that owns child reaping. macOS uses native `posix_spawn`; Windows uses private non-inheritable pipes. Windows data uses inherited ACLs, not an SDK-installed private DACL. Follow the full [native platform limits](../uat-ffi/ABI.md#native-platform-limits).
- Use a dedicated absolute private data directory outside the working directory, with one owner per directory. Core may create it or change it to `0700` on Unix and writes `sessions.key`, `sessions.db`, and temporary SQLite sidecars. Never pass a project, home, or shared directory, and protect the key and history after close. Session history, including tool output, persists in `data/sessions.db`; the direct backend needs no CLI credentials or configuration.
- Do not open the session database with another SQLite library in the same process, even read-only or after close. Multiple SQLite copies can lose file locks and crash the process. Inspect the database from a separate process.
- **The working directory is not a sandbox.** With `tool::read`, the read tool can access files outside the working directory and send their contents to the provider. Use only a trusted endpoint and an appropriately isolated process.
- The C ABI exports `uat_v1_start`, `uat_v1_wait`, `uat_v1_cancel`, `uat_v1_close`, `uat_v2_open`, `uat_v2_submit`, `uat_v2_cancel`, `uat_v2_wait`, `uat_v2_free`, and `uat_v2_close`. The wrapper uses matching headers/library and checks every mapped constant with `static_assert`.

## Linux developer checks

Build the matching C ABI library and worker first, following
[`sdk/uat-ffi/ABI.md`](../uat-ffi/ABI.md), or use an existing completed build.
Do not overwrite another build's lockfile or run concurrent Cargo builds in its
target directory. From the repository root:

```sh
UAT_FFI_LIB_DIR="$PWD/sdk/uat-ffi/target/debug" python3 sdk/cpp/tests/offline.py
```

`tests/offline.py` compiles `tests/consumer.cpp` with `g++ -std=c++17 -pthread -Wall -Wextra -Werror` against `sdk/cpp/include`, `sdk/uat-ffi/include`, and `libuat_ffi`, then runs the consumer against a loopback Chat Completions provider. The v1 modes cover embedded-NUL rejection for every input with probe-directory side-effect checks, a real model/read tool turn with embedded-NUL response, disabled tools, concurrent and early cancellation, active close, rejected terminal database write, provider failure containing cancellation language, active destructor cleanup, move-assignment cleanup and transfer, moved-from/closed wrapper behavior, session database events, `0700` data permissions, and `sessions.key`. The v2 session modes cover sequential two-turn history with embedded-NUL answers, busy/result IDs, concurrent cancellation, provider failure recovery, strict resume rejection of missing, empty, and mismatched options followed by a valid resume, active close, rejected terminal write, destructor cleanup, move assignment across data directories, worker death poisoning, input validation with probe-directory checks, and session database events. Override the compiler with `CXX` and the library directory with `UAT_FFI_LIB_DIR`.

## Stage an archive

The host-aware stager consumes a completed matching native build and never
invokes Cargo. It selects the archive suffix and binaries from the build host;
Windows additionally needs the MSVC import library `uat_ffi.dll.lib`. From the
repository root with Python 3.11+:

```sh
python3 sdk/cpp/stage.py --build-dir "$PWD/sdk/uat-ffi/target/debug" \
  --output /tmp/uat-cpp-candidate --version VERSION --epoch 0
```

Use a fresh output directory or a new version; existing outputs are never
overwritten. For an actual candidate replace the version and build directory
with the approved version and completed release-profile build. Artifact names
start with `libuat-sdk-cpp-`, outside the CLI's `uat-*` asset namespace.

The prefix contains `include/uat.h`, `include/uat/uat.hpp`, the platform
library and adjacent worker in `lib/` (plus the Windows import library),
`INSTALL.md`, `licenses/`, and `SHA256SUMS`. Only allowlisted sources are copied; the
root CLI license, CLI executable, caches and untracked transfer files are not.
The complete `worker-and-client` notice bundle is flattened into `licenses/`
as prescribed in [license integration section 5](../licenses/README.md#5-integration-recipes-for-file-owners-not-applied-by-us).
The existing verifier must pass both prefix and archive before either is
exposed as final output. It checks required notice contents, worker adjacency,
executable permission, and forbidden CLI license markers, including binaries.

The `.tar.gz` and its `.sha256` sidecar accompany the unpacked prefix. Archive
entries are sorted, ownership is normalized to `0:0`, directory/binary modes
to `0755`, other modes to `0644`, and tar/gzip timestamps to `--epoch` (or
`SOURCE_DATE_EPOCH`, default `0`). Identical input files, version, epoch and
Python/zlib tooling produce identical archive bytes. This is **reproducible
packaging**, not proof of reproducible Rust compilation or binary provenance.
Stop modifying the source files and binaries before staging.

### Linux archive regression checks

These checks are Linux-only and additionally need C11/C++17 compilers,
`readelf`, `sha256sum`, and Python with tar extraction filters (Python 3.12+
or a patched 3.11). They are not macOS/Windows portability checks:

```sh
python3 sdk/cpp/tests/staging.py -v
python3 sdk/cpp/tests/archive.py --build-dir "$PWD/sdk/uat-ffi/target/debug"
```

`tests/staging.py` uses non-runnable ELF-header fixtures for negative checks.
`tests/archive.py` uses the real supplied binaries: it stages twice, compares
archive bytes, verifies checksums and metadata, compiles C and C++ consumers
against only archived headers, moves the prefix to a path containing spaces,
removes original staging outputs, and runs both prelinked executables with an
`$ORIGIN/../lib` rpath and no loader overrides. It then runs all 15 C++ offline
modes against the relocated headers/library/worker. `UAT_CPP_INCLUDE_DIR` and
`UAT_FFI_INCLUDE_DIR` select installed headers in that fixture. Temporary
archives, private session data and consumers are deleted after the check.

### Final release validation

- Publish only approved archives through regular `sdk-v` GitHub
  releases. Staging does not publish or certify a release.
- Pin the toolchain, retain build provenance, and match the locked SDK's
  resolved target dependency graph to the audited license materials.
  Review the [license release gates](../licenses/README.md#7-differences-from-the-final-release-build-explicit)
  and [legal judgments](../licenses/README.md#8-professional-judgment-items-summary-full-text-in-manifest-and-index).
  A passing archive verifier proves notice completeness against that manifest,
  not that an arbitrary binary was built from the audited graph.
- On Linux check `readelf -d` and `readelf --version-info` on **both** release
  binaries against the glibc 2.39 baseline. ELF-header validation alone does
  not prove glibc compatibility or an acceptable dependency set.
- Re-run the archive integration check on the final release-profile artifacts
  and every supported host baseline. `tests/installed.py <archive>` compiles
  and opens/closes installed C and C++ sessions on Linux, macOS and Windows;
  this smoke check is narrower than the Linux lifecycle suite. Review native
  loader/dependency and license coverage on each platform. Other architectures
  and musl remain outside this release's support scope.
