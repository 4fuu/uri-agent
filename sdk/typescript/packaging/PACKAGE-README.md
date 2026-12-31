# UAT Node SDK for Linux x86_64

Install the `uat-node-*.tgz` tarball from [GitHub Releases](https://github.com/4fuu/uri-agent/releases). Verify its SHA-256 against `SHA256SUMS` before installation.

## Requirements and installation

This ESM-only package contains prebuilt binaries for Linux x86_64 with **glibc
2.39 or newer**. It was tested with Node.js **26.15.1**, not other Node releases.
The addon also needs a compatible system `libstdc++.so.6` (the candidate build
observed at most `GLIBCXX_3.4.30` and `CXXABI_1.3.9`), plus the ordinary system
`libgcc_s`, `libm` and ELF loader. Those system libraries are not bundled.
The package limits Node to `>=26.15.1 <27`; the range is not an interoperability
certification. It is not a manylinux compatibility claim and does not support
older glibc, musl/Alpine, ARM, macOS, Windows or browsers. Rebuild and audit in an
older-glibc environment before promising a lower minimum; packaging cannot lower
the symbol requirements of these binaries. npm's platform metadata does not
enforce a glibc version minimum.

Install only a trusted local tarball:

```sh
npm install --offline --ignore-scripts --no-audit --no-fund /absolute/path/to/uat-node-2026.1231.0.tgz
```

No compilation, registry download, postinstall hook or runtime npm dependency is
needed. Keep `dist/uat.node`, `dist/libuat_ffi.so` and executable `dist/uat-worker`
together in a trusted directory. The addon uses literal `$ORIGIN` RUNPATH, not a
build directory; no `LD_LIBRARY_PATH` is needed. Do not move individual binaries
or expose `uat-worker` as a public command. The library stays loaded for process
lifetime through the addon's `NODELETE` setting.

## Open a session

```js
import { openSession } from '@uat/node';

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

`dist/index.d.ts` describes `openSession`, `SessionOpenError`, `startTurn` and
all result types. Sessions support sequential `run`, explicit `submit` IDs,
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
  project or shared directory. Core can chmod it to `0700` and retains a control
  key, database, SQLite sidecars and tool output. Keep its ancestors trusted and
  stable and protect the directory after close. Startup rejects symlinked,
  multiply linked or nonregular storage files but is not race-proof against
  hostile directory replacement.
- Never open `sessions.db` with SQLite in the host Node process, including
  `node:sqlite`, even after close. Inspect it in a **separate process** using
  short read-only transactions. Keep unrelated writers out. Use a local
  filesystem with working POSIX locks and directory `flock`.
- `tools: 'read'` is explicit opt-in, **not a sandbox**. It can read outside
  `cwd` and send data to the endpoint. The private key/database/sidecars are
  denied by device/inode. Use an appropriately isolated process and a trusted
  endpoint. Default tools are none; inherited properties do not opt in.
- Use the Node main thread only. `worker_threads` may import the package but
  cannot open sessions or start turns. For containment, use separate OS
  processes. `startTurn` uses libuv pool threads; bound concurrent v1 turns.
- Linux needs Unix sockets, process spawning/reaping, `/proc/self/fd` for read,
  and `close_range(CLOSE_RANGE_CLOEXEC)` (Linux 5.11 or equivalent). Containers
  need an init that reaps orphans. Do not ignore `SIGCHLD`, reap SDK children,
  fork and retain live handles, unload the library or call `process.exit()`
  with active sessions. A worker protocol hello checks compatibility, not
  authenticity: protect the adjacent binaries from modification.
- The worker inherits only `HOME`, `SSL_CERT_FILE` and `SSL_CERT_DIR`; proxy
  environment variables are not forwarded. Credentials travel over anonymous
  sockets after hello, not command-line arguments. Normal turns have no timeout.
  Startup, cancellation and close use bounded grace periods and may kill/reap
  the worker; forced stop does not imply safe retry.

First-party code is MIT OR Apache-2.0. Both license texts and the complete
`node-native` attribution/source-material bundle are included. This does not
constitute legal advice or release approval.
