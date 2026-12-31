# UAT Linux x86_64 C/C++ SDK

The native ABI may change between releases.
Keep its headers, library and worker together from the same build. C requires
C11; the header-only C++ wrapper requires C++17. Only glibc Linux x86_64 is
covered. The minimum glibc version depends on the supplied build, not the
archive name; inspect both binaries with `readelf --version-info` before
choosing deployment hosts. No static library or CMake package is provided.

## Install and link

Verify the archive's `.sha256` sidecar before extraction (obtain it through a
trusted channel; a checksum alone does not authenticate a download):

```sh
sha256sum -c libuat-sdk-cpp-VERSION-linux-x86_64-gnu.tar.gz.sha256
mkdir -p "$HOME/.local/opt"
tar -xzf libuat-sdk-cpp-VERSION-linux-x86_64-gnu.tar.gz -C "$HOME/.local/opt"
export UAT_SDK="$HOME/.local/opt/libuat-sdk-cpp-VERSION-linux-x86_64-gnu"
(cd "$UAT_SDK" && sha256sum -c SHA256SUMS)
```

Replace `VERSION` with the SDK version. Install into a trusted directory
not writable by projects or other untrusted users. Do not put `uat-worker` in
`bin/` or execute it directly: it is a private protocol peer. It **must** remain
executable next to the resolved `lib/libuat_ffi.so`, including when symlinks are
used. Moving the complete SDK prefix is supported; moving only the library is
not.

For a C program including `<uat.h>` or a C++ program including `<uat/uat.hpp>`:

```sh
cc -std=c11 -pthread -I"$UAT_SDK/include" main.c \
  -L"$UAT_SDK/lib" -Wl,-rpath,"$UAT_SDK/lib" -luat_ffi -o app-c
c++ -std=c++17 -pthread -I"$UAT_SDK/include" main.cpp \
  -L"$UAT_SDK/lib" -Wl,-rpath,"$UAT_SDK/lib" -luat_ffi -o app-cpp
```

Those commands embed the current absolute prefix. Relink after moving that
prefix, or deploy an application tree with `bin/app`, `lib/libuat_ffi.so` and
`lib/uat-worker` and use `-Wl,-rpath,'$ORIGIN/../lib'` instead. Keep the literal
`$ORIGIN` quoted so the dynamic loader, not the shell, expands it. Preserve the
complete `licenses/` directory when redistributing. A temporary alternative
to rpath is `LD_LIBRARY_PATH="$UAT_SDK/lib" ./app-cpp`; do not set it globally.

## Runtime requirements and safety

- The worker needs Unix sockets, child spawning/reaping, directory `flock`,
  `/proc/self/fd`, and `close_range(CLOSE_RANGE_CLOEXEC)` (Linux 5.11 or an
  equivalent implementation). Containers must allow these and reap orphans.
  Do not ignore `SIGCHLD` or reap the SDK's children in the host.
- Supply an explicit model, trusted OpenAI-compatible endpoint, key, existing
  absolute working directory and dedicated absolute private data directory
  outside it. The worker can chmod the data directory to `0700` and persists
  `sessions.key`, `sessions.db` and SQLite sidecars. One owner per data
  directory; use a local filesystem with working POSIX locks.
- Working-directory selection is **not a sandbox**. Enabling `read` can send
  files outside it to the provider. Worker isolation protects SQLite locks,
  not untrusted code. Only `HOME`, `SSL_CERT_FILE` and `SSL_CERT_DIR` pass into
  the worker; host proxy settings do not.
- Keep the library loaded for the process lifetime. Close handles exclusively
  after other calls return. Forced termination can mean unknown outcomes;
  never automatically retry. The v2 API supports sequential turns and strict
  idle resume, not crash recovery. There is no streaming or ordinary-turn
  timeout.

The UAT library and wrapper use MIT OR Apache-2.0; their texts and dependency
notices (including MPL source material) are under `licenses/`. This archive
does not grant a license to the separate UAT CLI. Consult the source checkout's
`sdk/uat-ffi/ABI.md` and `sdk/cpp/README.md` for the full API contract
and examples.
