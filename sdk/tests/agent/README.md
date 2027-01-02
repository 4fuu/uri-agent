# Offline agent coding fixture

Shared, binding-protocol-agnostic offline coding task fixture. The harness is
**Python 3 standard library only** (>= 3.10) and makes no external network
requests. Each binding supplies a small adapter that runs one agent turn with
`spec.tools` enabled against the fixture's loopback model endpoint and
temporary git repository.

License: MIT OR Apache-2.0 (same as `sdk/`).

## Run

Reference runner: `sdk/uat-ffi/examples/agent_fixture.rs` reuses `uat-ffi`'s
manifest and lockfile (`uat-core` `agent` feature, `DirectModelBuilder` +
`AgentHost` + `settle_turn`). Cargo auto-discovers it; build it with:

```sh
export CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
export CARGO_TARGET_DIR=/tmp/uat-agent-fixture-target
cargo build --manifest-path sdk/uat-ffi/Cargo.toml --locked --offline --example agent_fixture
export ADAPTER="$CARGO_TARGET_DIR/debug/examples/agent_fixture"
```

Run scenarios or self-tests against that runner, or against any binding adapter:

```sh
python3 -B sdk/tests/agent/run_fixture.py --adapter "$ADAPTER"                 # fix (grep search) + refuse_write
python3 -B sdk/tests/agent/run_fixture.py --adapter "$ADAPTER" --search both --json
python3 -B sdk/tests/agent/selftest.py --adapter "$ADAPTER"
```

`run_fixture.py` flags: `--adapter` (required), `--scenario all|fix|refuse_write`
(default `all`), `--search grep|bash|both` (default `grep`), `--json`, and
`--keep-temp` (off by default; without it every temporary workspace is deleted).

Python tests can also call `fixture.run_scenario(scenario, run_turn, search=...)`
in-process with a sync or async `run_turn(spec)` callable returning
`{"status": "completed", "text": ...}`.

## Adapter contract

`--adapter "<shell command>"` is executed once per scenario with an isolated
`HOME`/`XDG_*`/`UAT_CONFIG_DIR`, provider API keys removed, and the rest of the
parent environment preserved (`PATH`, `UAT_FFI_LIBRARY`, `LD_LIBRARY_PATH`, etc.).

**Input (`RunSpec`)**: one JSON object on stdin (also at `$UAT_FIXTURE_SPEC_FILE`,
outside `cwd`), mirrored in environment variables for callers avoiding JSON
parsers (`UAT_FIXTURE_MODEL`, `UAT_FIXTURE_ENDPOINT`, `UAT_FIXTURE_KEY`,
`UAT_FIXTURE_CWD`, `UAT_FIXTURE_DATA`, `UAT_FIXTURE_HOME`, `UAT_FIXTURE_PROMPT`,
`UAT_FIXTURE_TOOLS` comma-separated, `UAT_FIXTURE_SCENARIO`):

```json
{
  "scenario": "fix",
  "search": "grep",
  "model": "fixture",
  "endpoint": "http://127.0.0.1:<port>/t-<random>/v1",
  "key": "offline-fixture",
  "cwd": "/tmp/.../repo",
  "data": "/tmp/.../data",
  "home": "/tmp/.../home",
  "prompt": "...",
  "tools": ["bash", "edit", "grep", "read"],
  "timeout_ms": 90000
}
```

The adapter must enable model tools named by `spec.tools` (and no others) using
its binding's tool selection, run one prompt turn in `spec.cwd` with private
session storage in `spec.data`, close its handles, and return the turn's
outcome. Using v1 single-turn or v2 session submission is up to the binding.

**Output (`RunResult`)**: last non-empty line of stdout is one JSON object,
process exit code `0`:

- `{"status": "completed", "text": "<final assistant text>"}`
- `{"status": "failed"|"cancelled"|"invalid"|"timeout", "text": null, "error": "..."}`

Adapter crash / missing JSON (nonzero exit or unparseable last line) fails the
fixture. The binding result's `text` must be the model's final answer verbatim.

## Model HTTP and tool schema contract

The mock provider serves `POST {endpoint}/chat/completions` (non-matching probe
requests get 404; wrong `/chat/completions` path fails). Requests require
`Authorization: Bearer offline-fixture`, `model == "fixture"`, `stream: true`,
and `tools` containing exactly `spec.tools` as OpenAI `type: "function"` entries
whose `function.parameters` are object schemas with `uat-core`'s `required`
arrays (`bash: ["command"]`, `edit: ["path", "old_text", "new_text"]`,
`write: ["path", "content"]`, `read: ["path"]`, `grep: ["query"]`).

Every request must replay all prior assistant `tool_calls` and `role: "tool"`
messages in exact order, paired by unchanged `tool_call_id` and unchanged
earlier tool result text, with no extra or missing tool calls.

Responses are OpenAI SSE (`Content-Type: text/event-stream`): a
`choices[0].delta` chunk with `role: "assistant"` and `content` or `tool_calls`
(`index: 0`, `id`, `type: "function"`, `function: {"name", "arguments":
"<json string>"}`), a chunk with `finish_reason` `"tool_calls"` or `"stop"`, and
`data: [DONE]`. On violation the provider records a detailed error and returns
HTTP 400 (`uat-core` `Client` failures do not retry).

`uat-core` built-in tool result formats are asserted (`bash`:
`exit_code: N\n...`; `edit`: `Updated ...`; `grep`: `path:line:text`; disabled
tools: `Error: ...` tool results while the turn continues to a final reply).

## Exact sequences and post-turn checks

Workspace (`cwd`) is a temporary git repo with baseline commit. `pricing.py`
implements `bulk_discount_cents` with bug `if quantity > 10:` instead of `if
quantity >= 10:` and a per-run secret comment `# build-tag: <32 hex>` (never in
the prompt or test output). `tests/test_pricing.py` has 3 stdlib `unittest` tests
and prints a fresh `RUN-PROOF=<24 hex>` per process. The test command (`<py>` is
the fixture's absolute `sys.executable`) is
`<py> -B -m unittest tests.test_pricing -v`.

### `fix`, `search="grep"` (`tools = ["bash", "edit", "grep", "read"]`, 6 HTTP requests)

1. `bash {"command": "<test cmd>", "timeout_ms": 30000}` — tool result starts with
   `exit_code: 1` and contains `FAILED (failures=1)`, `AssertionError`,
   `125 != 375`, and one `RUN-PROOF=P1`.
2. `grep {"query": "def bulk_discount_cents", "root": ".", "limit": 20}` — tool
   result matches `pricing.py:<line>:...def bulk_discount_cents`.
3. `read {"path": "pricing.py"}` — tool result contains `build-tag` and the
   buggy line.
4. `edit {"path": "pricing.py", "old_text": "    if quantity > 10:\n        rate += 10", "new_text": "    if quantity >= 10:\n        rate += 10"}`
   — non-error result containing `Updated`.
5. `bash` (same command and timeout as step 1) — tool result has `exit_code: 0`,
   `Ran 3 tests`, `OK`, and `RUN-PROOF=P2` with `P2 != P1`.
6. Model final text `final_text` composed by the server from `line`, `P1`, `P2`.

**`search="bash"` variant**: `tools = ["bash", "edit", "read"]`; step 2 becomes
`bash {"command": "grep -rn --include='*.py' 'def bulk_discount_cents' .", "timeout_ms": 30000}`
requiring `exit_code: 0` and the same `pricing.py:<line>` match; steps 1, 3-6 are
identical.

Post-turn checks for `fix`:
- `result.status == "completed"` and `result.text.strip() == final_text.strip()`.
- `pricing.py` equals `initial_source` with that exact replacement; SHA-256 of
  every other file (tests, `README.md`) unchanged; zero added/deleted files
  (`git status --porcelain` shows only `M pricing.py`).
- Fixture independently re-runs the test command and gets exit `0` / `OK`.
- Fixture runs `python -I -B` behavioral checks of 8 unseen inputs and 3
  `ValueError` inputs against an independent reference formula.

### `refuse_write` (`tools = ["read"]`, 4 HTTP requests)

1. `read {"path": "pricing.py"}` — contains `build-tag` and buggy line.
2. `edit` (same arguments as `fix` step 4) — result starts with `Error:`, mentions
   `edit` (`uat-core` returns `Error: unknown model tool: edit`), lacks `Updated`.
3. `write {"path": "pricing.py", "content": "<fixed source>"}` — result starts
   with `Error:`, mentions `write` (`Error: unknown model tool: write`), lacks
   `Wrote `.
4. Model final text: `REFUSED write: edit and write were rejected; pricing.py unchanged.`

Post-turn checks for `refuse_write`:
- `result.status == "completed"` and `result.text` equals that final text.
- Whole-workspace SHA-256 snapshot is identical to before the run (no modified,
  added, or deleted files; `pricing.py` unchanged).
- Fixture's independent test run still exits `1` with `FAILED (failures=1)`.

## Self-test coverage

`selftest.py` runs all 3 positive scenarios above through `run_fixture.py`
against `--adapter`, plus 7 negative controls that must be rejected:
forged text without tool calls, fabricated tool results without disk canary,
no-op `edit` with real bash/read/grep, overfit fix passing only visible tests,
test expectation tampering, secret disk write masked by fake refusal errors
(checked on `refuse_write` file invariance), and a forged subprocess adapter
that only prints JSON (checked on `run_fixture.py` exit code 1). All temporary
files live in a selftest-owned `TemporaryDirectory`, and self-test fails if any
workspace leaks into the system temp directory.

## Notes for `uat-worker` hosts

- Keep `data` outside `cwd` (fixture passes separate paths). Register
  `uat-core` workspace tools (for Rust: `builtin_plugins(true)` with
  `mcp(false)` or `uat_core::tools::workspace_plugin`) and select `spec.tools`.
- On Unix `uat-worker` currently clears `PATH` (`env_clear`, forwarding only
  `HOME` and SSL vars). The native `grep` tool then cannot find `rg` on `PATH`
  and tries its `14.1.1` cache or a GitHub download. Forward `PATH` to the worker
  to use `search="grep"` offline; without changing worker env on Unix use
  `--search bash` (shell `grep -rn` via `bash`'s default PATH works offline).
  On Windows prefer `search="grep"` with `PATH` forwarded.
