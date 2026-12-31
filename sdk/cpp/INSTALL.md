# UAT C/C++ SDK

The SDK is distributed through regular GitHub
[SDK releases](https://github.com/4fuu/uri-agent/releases?q=sdk-v), tagged
`sdk-v<version>`.
The C and C++ headers share one archive per platform:

| Host | Archive suffix | Files in `lib/` |
| --- | --- | --- |
| Linux x86_64, glibc 2.39+ | `linux-x86_64-gnu` | `libuat_ffi.so`, `uat-worker` |
| macOS 14+, Apple Silicon | `macos-arm64` | `libuat_ffi.dylib`, `uat-worker` |
| Windows x64, MSVC | `windows-x86_64-msvc` | `uat_ffi.dll`, `uat-worker.exe`, `uat_ffi.dll.lib` |

The native ABI may change between releases. Keep headers, library and worker
from the same build. C requires C11; the header-only wrapper requires C++17.
No static library or CMake package is provided. Other architectures, musl and
Intel macOS are not supported.

## Install and link

Download `libuat-sdk-cpp-VERSION-<suffix>.tar.gz` and its `.sha256` sidecar.
Verify the checksum through a trusted channel; it does not authenticate a
download by itself. For example, on **Linux**:

```sh
sha256sum -c libuat-sdk-cpp-VERSION-linux-x86_64-gnu.tar.gz.sha256
mkdir -p "$HOME/.local/opt"
tar -xzf libuat-sdk-cpp-VERSION-linux-x86_64-gnu.tar.gz -C "$HOME/.local/opt"
export UAT_SDK="$HOME/.local/opt/libuat-sdk-cpp-VERSION-linux-x86_64-gnu"
(cd "$UAT_SDK" && sha256sum -c SHA256SUMS)
```

Replace `VERSION` with the downloaded release version. On macOS use the
`macos-arm64` archive and `shasum -a 256 -c` for checksums.
On Windows compare `Get-FileHash -Algorithm SHA256 <archive>` with the sidecar
before extracting with `tar -xzf <archive>` in PowerShell.

Install into a trusted directory not writable by projects or untrusted users.
Do not expose the worker in `bin/` or run it directly: it is a private protocol
peer. It **must** remain next to the resolved library and executable on Unix,
including when symlinks are used. Move the complete SDK prefix, not individual
binaries. Preserve `licenses/` when redistributing.

For a C program including `<uat.h>` or a C++ program including `<uat/uat.hpp>`,
these commands work on **Linux and macOS**, with `UAT_SDK` set to the extracted
absolute prefix:

```sh
cc -std=c11 -pthread -I"$UAT_SDK/include" main.c \
  -L"$UAT_SDK/lib" -Wl,-rpath,"$UAT_SDK/lib" -luat_ffi -o app-c
c++ -std=c++17 -pthread -I"$UAT_SDK/include" main.cpp \
  -L"$UAT_SDK/lib" -Wl,-rpath,"$UAT_SDK/lib" -luat_ffi -o app-cpp
```

Those commands embed the current absolute prefix. Relink after moving it, or
use an application tree with `bin/app`, the platform library and worker in
`lib/`, and `-Wl,-rpath,'$ORIGIN/../lib'` on Linux or
`-Wl,-rpath,@executable_path/../lib` on macOS. Keep literal `$ORIGIN` quoted.
`LD_LIBRARY_PATH="$UAT_SDK/lib" ./app-cpp` is a temporary Linux-only alternative;
do not set it globally.

On **Windows**, use an x64 MSVC developer command prompt. Replace `C:\sdk` with
the extracted prefix and place the executable beside the DLL/worker so the
Windows loader finds the DLL:

```bat
set "UAT_SDK=C:\sdk\libuat-sdk-cpp-VERSION-windows-x86_64-msvc"
cl /nologo /std:c11 /I"%UAT_SDK%\include" main.c "%UAT_SDK%\lib\uat_ffi.dll.lib" /Fe:"%UAT_SDK%\lib\app-c.exe"
cl /nologo /std:c++17 /EHsc /I"%UAT_SDK%\include" main.cpp "%UAT_SDK%\lib\uat_ffi.dll.lib" /Fe:"%UAT_SDK%\lib\app-cpp.exe"
```

Use the [C++ session example](https://github.com/4fuu/uri-agent/blob/sdk-platforms/sdk/cpp/README.md#multi-turn-session)
or the [C ABI contract](https://github.com/4fuu/uri-agent/blob/sdk-platforms/sdk/uat-ffi/ABI.md)
to supply explicit model credentials and absolute working/private data paths.
Successful `wait` returns the model text; always close the handle afterward.

## Runtime requirements and safety

- Linux needs Unix sockets, child spawning/reaping, directory `flock`,
  `/proc/self/fd` for read, and `close_range(CLOSE_RANGE_CLOEXEC)` (Linux 5.11
  or equivalent). Containers must allow these and reap orphans. macOS uses
  `posix_spawn` with close-on-exec defaults and directory locking, not procfs.
  On Unix do not ignore `SIGCHLD` or reap SDK children in the host.
- Windows uses local named pipes with non-inheritable endpoints and mutual PID
  checks; the child receives their name through `UAT_WORKER_PIPE`. There is no Job Object
  or descendant-process containment guarantee.
- Supply an explicit model, trusted OpenAI-compatible endpoint, key, existing
  absolute working directory and dedicated absolute private data directory
  outside it. Unix can chmod it to `0700`; **Windows inherits ACLs and does not
  install a private DACL**. Pre-provision Windows storage with restricted ACLs.
  The worker persists `sessions.key`, `sessions.db` and SQLite sidecars. One
  owner per data directory; use a local filesystem with working locks and file
  identities. Windows ownership uses an exclusive `.uat-worker.lock` file.
- Working-directory selection is **not a sandbox**. Enabling `read` can send
  files outside it to the provider. Worker isolation protects SQLite locks,
  not untrusted code. Unix forwards only `HOME`, `SSL_CERT_FILE` and
  `SSL_CERT_DIR`; Windows also forwards `SystemRoot`, `TEMP`, `TMP` and
  `USERPROFILE`. Host proxy settings do not pass through.
- Keep the library loaded for the process lifetime. Close handles exclusively
  after other calls return. Forced termination can mean unknown outcomes;
  never automatically retry. The v2 API supports sequential turns and strict
  idle resume, not crash recovery. There is no streaming or ordinary-turn
  timeout.

The UAT library and wrapper use MIT OR Apache-2.0; their texts and dependency
notices (including MPL source material) are under `licenses/`. This archive
does not grant a license to the separate UAT CLI. Consult the
[native platform limits](https://github.com/4fuu/uri-agent/blob/sdk-platforms/sdk/uat-ffi/ABI.md#native-platform-limits)
for the full launch, read protection and storage contract.
