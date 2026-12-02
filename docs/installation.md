# Installation

UAT releases bundle the `uat` executable, the native retrieval library, the
embedding model, and the Jieba dictionaries. Semantic search does not download
these assets at runtime.

## Requirements

- Credentials for a supported model provider.
- Rust is required only when building from source.

## macOS

On Apple Silicon macOS, install with Homebrew:

```bash
brew tap 4fuu/uri-agent https://github.com/4fuu/uri-agent
brew install 4fuu/uri-agent/uri-agent
```

## Windows

On 64-bit Windows, install with Scoop:

```powershell
scoop bucket add uri-agent https://github.com/4fuu/uri-agent
scoop install uri-agent
```

## Linux

On x86-64 or ARM64 Linux, the installer verifies the release checksum and
installs the complete versioned bundle under `~/.local/bin`:

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://raw.githubusercontent.com/4fuu/uri-agent/main/scripts/install.sh | sh
```

The installer requires `curl`, `tar`, and either `sha256sum` or `shasum`. Add
`~/.local/bin` to `PATH` if the installer reports that it is missing.

## Verify

```bash
uat --version
uat --help
```

Then configure a provider credential and run the first turn:

```bash
export DEEPSEEK_API_KEY=...
uat -x "summarize this repository"
```

See [Configuration](configuration.md#choosing-a-model) for other providers and
credential sources.

## Source builds

A Cargo build does not copy the retrieval assets next to the executable. Follow
the staged-asset procedure in
[Development](development.md#native-retrieval-assets) before running a source
build. Release archive contents and packaging rules are documented in
[Release](release.md#assets).
