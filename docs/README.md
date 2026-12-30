# UAT documentation

The root [README](../README.md) explains what UAT is and the shortest path to a
working session. This directory owns the detailed behavior.

| Topic | Document |
| --- | --- |
| Installation and first verification | [Installation](installation.md) |
| Embedding UAT as a Rust library (Cargo features, builders, examples) | [Library](library.md) |
| Tools, code exec, context recovery, search, notes, MCP, steering | [Tools](tools.md) |
| Models, credentials, settings, environment variables, MCP config | [Configuration](configuration.md) |
| Sessions, HTTP API, ACP, resume, context rollover | [Sessions and HTTP](sessions.md) |
| HTTP authentication, scoped API tokens | [Authentication](authentication.md) |
| Allocators, remote executors, WSS, stdio adapters | [Allocators and executors](executors.md) |
| Project instructions and frozen startup context | [Context](context.md) |
| Module ownership, change rules, verification | [Development](development.md) |
| Versioning and release workflow | [Release](release.md) |

## Sources of truth

- `uat --help` defines the command-line interface.
- `uat docs [<topic>]` lists or prints the documents embedded in this binary.
- The model-tool schemas in `crates/uat-core/src/builtins/` define exact tool arguments.
- [README.md](README.md) is the index.

## Documentation rules

- Describe only behavior that exists on the current branch.
- Keep the root READMEs equivalent and focused on adoption and navigation.
- Put mutable details in one owning document, then link to it instead of
  copying them into other layers.
- When a tool's model-facing operations change, update its descriptor and this
  documentation together.
