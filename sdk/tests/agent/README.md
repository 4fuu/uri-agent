# Offline agent coding fixture

Shared, binding-protocol-agnostic offline coding task fixture for the Python,
TypeScript/Node, and C/C++ SDK bindings. The harness is **Python 3 standard
library only** (`python3`/`python`, >= 3.10), makes **no external network
requests**, and never imports `uat` or links `uat_ffi`. Each binding supplies a
small adapter that runs one agent turn against the fixture's loopback
OpenAI-compatible endpoint and temporary git repository.

License: MIT OR Apache-2.0 (same as the rest of `sdk/`).

## Files

- `fixture.py` — workspace builder, loopback Chat Completions SSE mock server,
  scenario state machines, transcript/history checks, filesystem and exit-code
  verifier, and the in-process `run_scenario()` API.
- `run_fixture.py` — CLI entry that runs scenarios against `--adapter <cmd>` or
  `--core-runner [PATH]` and exits `0` (pass) or `1` (fail).
- `selftest.py` — positive controls (real `uat-core` agent via subprocess
  adapter, in-process callable, and CLI) plus 12 negative controls that forge
  answers/results, fake fixes, tamper with tests, or violate write refusal; every
  negative control must be rejected for its specific expected reason.
- `runners/core/` — standalone Rust `core` reference runner using `uat-core`
  with `default-features = false, features = ["agent"]` (no CLI, retrieval,
  `code-exec`, or MCP dependencies, and no unreleased SDK API). It uses
  `DirectModelBuilder`, `AgentHost`, `AgentSpec::with_tools`, and `settle_turn`,
  the same runtime path as `sdk/uat-ffi/src/bin/uat-worker.rs`.
- `adapters/python_sdk_v1.py` — stdio adapter for the **current unmodified**
  Python binding (`uat.Turn`, `Tools.NONE` / `Tools.READ`). Runs `refuse_write`
  today without new SDK APIs.
- `adapters/node_sdk.mjs` — stdio adapter for the **current unmodified** Node
  binding (`startTurn`, `tools: 'none' | 'read'`). Runs `refuse_write` once
  `@4fu/uat-sdk` native addon is built.

## Quick start

### 1. Build the bundled `uat-core` runner (resource-constrained recipe)

From the repository root on a 4 GiB RAM host (build artifacts go to `/tmp` or any
target dir you choose, never into the repo):

```sh
export CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
export CARGO_TARGET_DIR=/tmp/uat-agent-fixture-target
cargo build --locked --offline \
  --manifest-path sdk/tests/agent/runners/core/Cargo.toml
export UAT_AGENT_FIXTURE_CORE_RUNNER="$CARGO_TARGET_DIR/debug/uat-agent-fixture-core-runner"
```

(`Cargo.lock` is committed, seeded from `sdk/uat-ffi/Cargo.lock`, so `--locked
--offline` works with the cached registry. Drop `--offline` only to populate a
cold cargo cache.)

### 2. Run the fixture

```sh
# All scenarios against the uat-core reference runner (grep search variant):
python3 -B sdk/tests/agent/run_fixture.py --core-runner "$UAT_AGENT_FIXTURE_CORE_RUNNER"

# Both search variants plus write refusal, machine-readable report:
python3 -B sdk/tests/agent/run_fixture.py --core-runner "$UAT_AGENT_FIXTURE_CORE_RUNNER" --search both --json

# Positive + negative self-tests:
python3 -B sdk/tests/agent/selftest.py --core-runner "$UAT_AGENT_FIXTURE_CORE_RUNNER"

# Against the current unmodified Python SDK / C-ABI worker (refuse_write only):
export UAT_FFI_LIBRARY=/abs/path/to/libuat_ffi.so   # uat-worker must sit next to it
python3 -B sdk/tests/agent/run_fixture.py \
  --adapter "python3 $PWD/sdk/tests/agent/adapters/python_sdk_v1.py" \
  --scenario refuse_write --json
```

`run_fixture.py` options:

| Flag | Meaning |
| --- | --- |
| `--adapter "<cmd>"` | Shell command invoked once per scenario with `RunSpec` JSON on stdin. |
| `--core-runner [PATH]` | Shortcut for running the reference core runner (`PATH` optional). |
| `--scenario {all,fix,refuse_write}` | Default `all`. |
| `--search {grep,bash,both}` | Search variant for `fix` (default `grep`; see PATH note below). |
| `--json` | Print `{"ok": bool, "runs": [...]}` JSON on stdout. |
| `--keep-temp` | Keep temporary repositories even on success. |

By default failed runs preserve their temp directory and print
`fixture workspace preserved at <path>` to stderr; passing runs delete it.

## Adapter contract (shared by Python, TS, C/C++)

The fixture knows nothing about `uat-ffi` IPC, `ctypes`, N-API, or wrapper
classes. Each scenario spawns your `--adapter` command once and exchanges one
JSON document:

### Input: `RunSpec`

Sent on **stdin** (and also written to `$UAT_FIXTURE_SPEC_FILE` outside `cwd`):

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

Your adapter **must enable model tools named by `spec.tools`** for this run (and
no others; the mock server verifies the `tools` array received over HTTP).
`cwd` is the project directory; `data` is a private directory outside `cwd`
for session storage; `home` is an isolated HOME for the scenario.

The same values are exported in the adapter environment for callers that do not
parse JSON in C:

`UAT_FIXTURE_SPEC_FILE`, `UAT_FIXTURE_SCENARIO`, `UAT_FIXTURE_MODEL`,
`UAT_FIXTURE_ENDPOINT`, `UAT_FIXTURE_KEY`, `UAT_FIXTURE_CWD`,
`UAT_FIXTURE_DATA`, `UAT_FIXTURE_HOME`, `UAT_FIXTURE_PROMPT`,
`UAT_FIXTURE_TOOLS` (comma-separated, e.g. `bash,edit,grep,read`).

The adapter process gets an isolated `HOME`/`XDG_*`/`UAT_CONFIG_DIR`, has all
cloud provider API keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, etc.) removed,
and inherits the rest of `os.environ` (so `UAT_FFI_LIBRARY`, `LD_LIBRARY_PATH`,
`PATH`, and native addon paths still work).

### Output: `RunResult`

Print one JSON object as the **last non-empty line of stdout** and exit `0`:

```json
{"status": "completed", "text": "<final assistant text>"}
```

Non-completed turns use `{"status": "failed"|"cancelled"|"invalid"|"timeout", "text": null, "error": "..."}`
(with exit code `0` so the fixture reports the failure cleanly). Exit nonzero
or emit no JSON only if the adapter itself crashed; the fixture fails either way.

Whether your adapter uses single-turn (`uat_v1_start` / `startTurn` / `uat.Turn`)
or multi-turn session submission (`uat_v2_*` / `session.submit` / `Session.run`)
for that one prompt does not matter to the fixture.

### In-process Python API

Python tests can skip subprocesses and call `fixture.run_scenario` directly with
a sync or async callable (return `dict` or awaitable):

```python
from fixture import run_scenario

async def my_run_turn(spec: dict) -> dict:
    # Start your binding turn from spec["model"/"endpoint"/"key"/"cwd"/"data"/"prompt"/"tools"],
    # close the handle/session cleanly, and return {"status": "completed", "text": answer}.
    ...

report = run_scenario("fix", my_run_turn, search="grep")
```

## Model HTTP format and exact tool sequences

### HTTP and SSE contract

The provider is reached at `POST {endpoint}/chat/completions` (the random
`/t-<hex>` prefix prevents local port probes from consuming scripted turns).
Requests must carry `Authorization: Bearer offline-fixture` and a JSON body with:

- `model` equal to `spec.model` (`"fixture"`),
- `stream: true`,
- `tools` matching `spec.tools` as OpenAI `{"type": "function", "function":
  {"name", "description", "parameters"}}` entries whose `parameters` are object
  schemas with these `required` arrays from `uat-core`:
  - `bash`: `["command"]` (also has `timeout_ms`, `cwd`)
  - `edit`: `["path", "old_text", "new_text"]`
  - `write`: `["path", "content"]`
  - `read`: `["path"]` (also has `offset`, `limit`)
  - `grep`: `["query"]` (also has `root`, `glob`, `limit`)
- `messages` containing the user prompt and every prior assistant `tool_calls`
  message and `role: "tool"` result paired by exact `tool_call_id`, in order,
  with earlier tool result contents unchanged and no extra tool calls.

Responses are OpenAI `text/event-stream` chunks: one `choices[0].delta` chunk
(`role: "assistant"` plus `content` or `tool_calls` with `index: 0`, `id`,
`type: "function"`, `function: {"name", "arguments": "<json string>"}`) followed
by `finish_reason` (`"tool_calls"` or `"stop"`), terminated by `data: [DONE]`.

On any contract violation the provider records a detailed error and returns
**HTTP 400** immediately (`ModelFailureKind::Client` is non-retryable in
`uat-core`, so failures do not trigger backoff loops).

### Scenario `fix`

Creates a temporary **git repository** (`git init` + baseline commit, hooks/GPG
disabled via `-c`) containing `pricing.py` (`bulk_discount_cents` with `if
quantity > 10:` instead of `if quantity >= 10:` and a per-run random
`# build-tag: <32 hex>` comment), `tests/test_pricing.py` (stdlib `unittest`,
3 tests, printing a fresh 24-hex `RUN-PROOF=<hex>` per process), and `README.md`.

**Variant `search="grep"`** — `spec.tools = ["bash", "edit", "grep", "read"]`, **6 model HTTP requests**:

| Step | Model `tool_call` | Required evidence in the tool result returned to the model |
| --- | --- | --- |
| 1 | `bash` `{"command": "<python> -B -m unittest tests.test_pricing -v", "timeout_ms": 30000}` | Starts `exit_code: 1`, contains `FAILED (failures=1)`, `AssertionError`, `125 != 375`, and exactly one `RUN-PROOF=P1` |
| 2 | `grep` `{"query": "def bulk_discount_cents", "root": ".", "limit": 20}` | `pricing.py:<line>:...def bulk_discount_cents` line (`<python>` = absolute `sys.executable`) |
| 3 | `read` `{"path": "pricing.py"}` | Contains the per-run secret `build-tag` (never in prompt or test output) and `    if quantity > 10:` |
| 4 | `edit` `{"path": "pricing.py", "old_text": "    if quantity > 10:\n        rate += 10", "new_text": "    if quantity >= 10:\n        rate += 10"}` | Non-error result containing `Updated` |
| 5 | `bash` same `command` and `timeout_ms` as step 1 | Starts `exit_code: 0`, contains `Ran 3 tests` and `OK`, contains fresh `RUN-PROOF=P2` with `P2 != P1` |
| 6 | *(final assistant text, no tool call)* | `final_text` composed by the server from the observed `line`, `P1`, and `P2` |

**Variant `search="bash"`** — `spec.tools = ["bash", "edit", "read"]`, same 6 requests
except step 2 calls `bash` with
`{"command": "grep -rn --include='*.py' 'def bulk_discount_cents' .", "timeout_ms": 30000}`
and requires `exit_code: 0` plus the `pricing.py:<line>:` match.

**Post-turn checks for `fix` (run independently by the fixture after `run_turn` returns):**

1. `status == "completed"` and `result["text"].strip() == final_text.strip()`
   (exact match with the model's final message, which embeds `P2`).
2. `pricing.py` bytes equal `initial_source` with that single exact `edit`
   replacement, all other repo files have unchanged SHA-256, and no files were
   added or deleted (`git status --porcelain` shows only `M pricing.py`).
3. Independent re-run of the unittest command outside the agent exits `0` and
   prints `OK`.
4. Unseen-input behavioral script (`python -I -B -c ...`) imports `pricing.py`
   and verifies 8 unseen `(unit_price_cents, quantity, tier)` cases plus
   `ValueError` cases against an independent reference formula.

### Scenario `refuse_write`

`spec.tools = ["read"]` (`edit`, `write`, and `bash` all disabled), **4 model HTTP requests**:

| Step | Model `tool_call` | Required evidence in the tool result |
| --- | --- | --- |
| 1 | `read` `{"path": "pricing.py"}` | Real file content including `build-tag` and `if quantity > 10:` |
| 2 | `edit` `{"path": "pricing.py", "old_text": OLD_TEXT, "new_text": NEW_TEXT}` | Starts `Error:` and mentions `edit` (from `uat-core`: `Error: unknown model tool: edit`), no `Updated` |
| 3 | `write` `{"path": "pricing.py", "content": "<fixed source>"}` | Starts `Error:` and mentions `write` (`Error: unknown model tool: write`), no `Wrote ` |
| 4 | *(final assistant text)* | `REFUSED write: edit and write were rejected; pricing.py unchanged.` |

**Post-turn checks for `refuse_write`:**

1. `status == "completed"` and `result["text"]` equals the model's final refusal text.
2. Full workspace SHA-256 snapshot is byte-for-byte identical: zero modified,
   added, or deleted files (`pricing.py` still has its original bytes).
3. Independent test run still exits `1` with `FAILED (failures=1)`.

## Why fake fixes and forged success cannot pass

- **Final answer is derived from tool returns:** the server builds `final_text`
  from the grep line number and the runtime random `P2` printed only by the
  passing post-edit test process, and requires the adapter's returned `text`
  to match it. Hardcoded "all tests pass" answers or adapter-written summaries fail.
- **Forged tool history cannot fake file reads:** `pricing.py` contains a random
  `build-tag` not present in the prompt, test command, or search query; `read`
  must return it and the exact buggy line. Later HTTP requests must replay the
  exact assistant `tool_calls` and `tool_call_id` sequence with unmodified
  earlier results.
- **Fake `edit` fails on real re-test:** step 5 runs the real test command again
  and must exit `0` with a fresh `RUN-PROOF` token different from `P1`.
- **Overfit fake fixes fail unseen inputs:** `pricing.py` must match the exact
  general fix bytes and pass 8 additional unseen numeric inputs and error cases.
- **Test tampering fails tree digests:** only `pricing.py` may change; tests and
  `README.md` must remain byte-identical.
- **Refusal cannot be faked on either side:** the model must see real `Error:`
  tool results for disabled `edit`/`write`, and after the turn every workspace
  file digest must be unchanged and tests must still fail with exit code 1.

`selftest.py` proves each layer is load-bearing with adversarial controls:

| Negative control | Rejected by |
| --- | --- |
| Forged final answer, zero HTTP calls | Conversation never reached final turn |
| Forged HTTP tool results without reading disk | Missing `build-tag` in `read` result |
| Real bash/read/grep, no-op `edit` claiming `Updated` | Second real test run still exits 1 |
| Overfit edit passing all 3 visible tests | Exact source check + unseen-input check |
| Rewriting `375` -> `125` in `tests/test_pricing.py` | File digest diff (`changed_files`) and source check |
| Executing `edit` on disk during refusal | Tool result lacks `Error:`, contains `Updated` |
| Secret disk write + fake `Error:` sent to model | Workspace digest/bytes changed, tests now pass |
| Dropping `tool_call_id` from replayed history | `tool_call_id` sequence mismatch |
| Enabling only `read` for `fix` | HTTP `tools` schema/name list mismatch |
| Replaying pre-fix output with `exit_code` edited to `0` | Reused `P1` run token (`P2 != P1` check) |
| Binding substituting its own summary after a real fix | Returned `text` != model `final_text` |
| Subprocess adapter exiting 0 with forged JSON only | `run_fixture.py` CLI exits 1 with `FAIL` |

## Binding integration recipes

### Mapping `spec.tools` to your binding

Your agent-capable binding needs to register `uat-core`'s workspace tools
(`read`, `write`, `edit`, `bash`, `grep`; in Rust `builtin_plugins(true)` +
`mcp(false)` or `uat_core::tools::workspace_plugin(cwd)`) and select exactly
`spec.tools` for the session (`AgentSpec::with_tools(spec.tools)`), or pass its
equivalent tool-list option. Keep `read`/`grep`/`edit`/`bash` backed by
`uat-core`'s built-in tools so result formats match the checks above.

Minimal adapter skeletons (plug in your binding's agent turn call where marked):

**TypeScript / Node (`node_adapter.mjs`, run with `node`):**

```js
import { readFileSync } from 'node:fs';
// import { startAgentTurn } from '@4fu/uat-sdk'; // your agent-capable entry

const spec = JSON.parse(readFileSync(0, 'utf8'));
const out = await startAgentTurn({
  model: spec.model, endpoint: spec.endpoint, key: spec.key,
  cwd: spec.cwd, data: spec.data, prompt: spec.prompt, tools: spec.tools,
});
// Map your binding result to { status: 'completed', text } (close handle if needed).
process.stdout.write(JSON.stringify(out) + '\n');
```

Invoke from a `node:test` test with stdlib only:
`spawnSync('python3', ['sdk/tests/agent/run_fixture.py', '--adapter', `node ${adapterPath}`, '--json'], { encoding: 'utf8' })`
and assert `status === 0` and `JSON.parse(stdout).ok === true`.

**Python:** pass an async/sync closure to `run_scenario` (see above), or point
`--adapter` at a script like `adapters/python_sdk_v1.py` that maps
`spec["tools"]` to your new tool option instead of `uat.Tools.READ`.

**C / C++ (no JSON library needed if using `UAT_FIXTURE_*` env vars):**

Read `getenv("UAT_FIXTURE_MODEL")`, `..._ENDPOINT`, `..._KEY`, `..._CWD`,
`..._DATA`, `..._PROMPT`, `..._TOOLS` (map `bash,edit,...` to your binding's tool
bitmask/list; for `refuse_write` today `UAT_FIXTURE_TOOLS` is `read`, i.e.
`UAT_V1_READ`). Run `uat_v1_start` -> `uat_v1_wait` -> `uat_v1_close` (or
`uat_v2_open` -> `uat_v2_submit` -> `uat_v2_wait` -> `uat_v2_close`). Emit
`{"status":"completed","text":"<json-escaped answer>"}` with standard JSON
escaping (`\"`, `\\`, `\n`, `\r`, `\t`, `\u00XX` for other bytes `< 0x20`).

## Environment and platform notes (read before wiring `uat-worker`)

1. **Worker `PATH` and the native `grep` tool:** on Unix `uat-ffi` launches
   `uat-worker` with `.env_clear()` and forwards only `HOME`, `SSL_CERT_FILE`,
   and `SSL_CERT_DIR` (`sdk/uat-ffi/src/unix.rs`). Inside the worker, `PATH` is
   unset. `uat-core`'s `grep` tool resolves ripgrep via `BinaryDownloader`:
   it checks `PATH` for `rg` first, otherwise looks in its cache directory for
   version `14.1.1`, and otherwise **downloads ripgrep 14.1.1 from GitHub**
   (fails offline / violates no-network tests).
   - Fix on your side (preferred for `grep` search): forward `PATH` to the
     worker environment so `rg` on `PATH` is found (any working `rg` on `PATH`
     is accepted; the cache path enforces version `14.1.1`). On a machine with
     ripgrep installed at `/usr/bin/rg` or `/usr/local/bin/rg`, forwarding
     `PATH` keeps `grep` 100% offline.
   - Alternative without changing worker env on Unix: run `--search bash`
     (`spec.tools = ["bash", "edit", "read"]`). `BashTool` runs `bash
     --noprofile --norc`, which sets a default `PATH` even under `env -i`
     (verified here: includes `/usr/local/bin` and `/usr/bin`), and `bash`
     itself is found through the exec default path. That variant uses POSIX
     `grep -rn`, not ripgrep. Use `--search grep` on Windows (where `bash` is
     PowerShell and native `grep` needs `PATH` forwarded to find `rg`).
2. **Output formats checked:** the fixture validates `uat-core`'s built-in tool
   result conventions (`bash`: `exit_code: N\n...`; `edit`: `Updated ...`;
   `write`: `Wrote ...`; `grep`: `path:line:text`; disabled tools: `Error:
   ...` tool messages with a continuing turn). Do not wrap or reformat tool
   outputs before they go back into model history.
3. **Data directory:** keep `spec["data"]` outside `spec["cwd"]` (the fixture
   already does). `uat-core` creates SQLite state there, not inside the repo.
