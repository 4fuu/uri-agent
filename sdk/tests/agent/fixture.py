"""Binding-agnostic offline coding-agent fixture (Python standard library only).

The fixture owns the temporary git repository, the loopback OpenAI Chat
Completions SSE provider, and all acceptance checks. A caller supplies only a
`run_turn(spec)` callable (or subprocess adapter) that executes one agent turn
against `spec` and returns `{"status": ..., "text": ...}`.
"""

from __future__ import annotations

import asyncio
import hashlib
import inspect
import json
import os
import re
import secrets
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import traceback
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple

MODEL = "fixture"
API_KEY = "offline-fixture"

SOURCE_PATH = "pricing.py"
TEST_PATH = "tests/test_pricing.py"
FUNCTION_NAME = "bulk_discount_cents"
OLD_TEXT = "    if quantity > 10:\n        rate += 10"
NEW_TEXT = "    if quantity >= 10:\n        rate += 10"
TOOL_SCHEMA_REQUIRED: Dict[str, Tuple[str, ...]] = {
    "read": ("path",),
    "write": ("path", "content"),
    "edit": ("path", "old_text", "new_text"),
    "bash": ("command",),
    "grep": ("query",),
}

PROOF_PATTERN = re.compile(r"RUN-PROOF=([0-9a-f]{24})")
PROVIDER_ENV_KEYS = (
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "GEMINI_API_KEY",
    "XAI_API_KEY",
    "KIMI_API_KEY",
    "OPENROUTER_API_KEY",
    "MOONSHOT_API_KEY",
    "AZURE_OPENAI_API_KEY",
)


class FixtureError(AssertionError):
    """Raised when a binding fails a fixture contract or verification check."""


def content_to_text(content: Any) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts: List[str] = []
        for item in content:
            if isinstance(item, dict) and isinstance(item.get("text"), str):
                parts.append(item["text"])
            else:
                parts.append(json.dumps(item, sort_keys=True))
        return "".join(parts)
    if content is None:
        return ""
    return json.dumps(content, sort_keys=True)


def isolated_environ(home: Path) -> Dict[str, str]:
    env = dict(os.environ)
    for key in PROVIDER_ENV_KEYS:
        env.pop(key, None)
    env.update(
        {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / "xdg-config"),
            "XDG_DATA_HOME": str(home / "xdg-data"),
            "XDG_CACHE_HOME": str(home / "xdg-cache"),
            "UAT_CONFIG_DIR": str(home / "uat-config"),
            "PYTHONDONTWRITEBYTECODE": "1",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_TERMINAL_PROMPT": "0",
        }
    )
    for sub in ("xdg-config", "xdg-data", "xdg-cache", "uat-config"):
        (home / sub).mkdir(parents=True, exist_ok=True)
    return env


def run_git(repo: Path, env: Dict[str, str], *args: str) -> str:
    proc = subprocess.run(
        ["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
         "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main",
         "-c", "gc.auto=0", "-c", "maintenance.auto=false", *args],
        cwd=repo,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0:
        raise FixtureError(f"git {' '.join(args)} failed: {proc.stderr or proc.stdout}")
    return proc.stdout


def snapshot_tree(root: Path) -> Dict[str, str]:
    snapshot: Dict[str, str] = {}
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root).as_posix()
        if rel == ".git" or rel.startswith(".git/"):
            continue
        if path.is_symlink():
            snapshot[rel] = "symlink:" + os.readlink(path)
        elif path.is_file():
            snapshot[rel] = hashlib.sha256(path.read_bytes()).hexdigest()
        elif path.is_dir():
            if rel != "__pycache__" and not rel.endswith("/__pycache__"):
                snapshot[rel + "/"] = "dir"
    return snapshot


def source_template(build_tag: str) -> str:
    return f'''"""Order-line bulk discount helpers."""


# build-tag: {build_tag}
TIER_RATES = {{"standard": 0, "silver": 5, "gold": 12}}


def bulk_discount_cents(unit_price_cents: int, quantity: int, tier: str) -> int:
    """Return the discount in cents for an order line."""
    if unit_price_cents < 0:
        raise ValueError("unit_price_cents must be non-negative")
    if quantity <= 0:
        raise ValueError("quantity must be positive")
    if tier not in TIER_RATES:
        raise ValueError(f"unknown tier: {{tier}}")
    subtotal = unit_price_cents * quantity
    rate = TIER_RATES[tier]
    if quantity > 10:
        rate += 10
    return min(subtotal, subtotal * rate // 100)
'''


TEST_TEMPLATE = '''import os
import unittest

from pricing import bulk_discount_cents

RUN_PROOF = os.urandom(12).hex()
print(f"RUN-PROOF={RUN_PROOF}", flush=True)


class PricingTests(unittest.TestCase):
    def test_silver_below_threshold(self):
        self.assertEqual(bulk_discount_cents(250, 9, "silver"), 112)

    def test_silver_bulk_threshold(self):
        self.assertEqual(
            bulk_discount_cents(250, 10, "silver"),
            375,
            f"bulk threshold mismatch; run-proof={RUN_PROOF}",
        )

    def test_gold_above_threshold(self):
        self.assertEqual(bulk_discount_cents(199, 12, "gold"), 525)


if __name__ == "__main__":
    unittest.main()
'''

README_TEMPLATE = """# Pricing fixture

Run tests with the command supplied in the task prompt. `pricing.py` computes
bulk discounts from `TIER_RATES` plus a quantity bonus above the bulk threshold.
"""


UNSEEN_CHECK_CODE = r"""
import importlib.util
import sys

module_path = sys.argv[1]
spec = importlib.util.spec_from_file_location("fixture_pricing_check", module_path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
fn = getattr(mod, "bulk_discount_cents")

def reference(unit_price_cents, quantity, tier):
    if unit_price_cents < 0 or quantity <= 0:
        raise ValueError("bad input")
    rates = {"standard": 0, "silver": 5, "gold": 12}
    if tier not in rates:
        raise ValueError("bad tier")
    subtotal = unit_price_cents * quantity
    rate = rates[tier] + (10 if quantity >= 10 else 0)
    return min(subtotal, subtotal * rate // 100)

cases = [
    (137, 25, "gold"),
    (99, 7, "silver"),
    (411, 10, "standard"),
    (411, 10, "silver"),
    (411, 11, "gold"),
    (1000, 10, "gold"),
    (73, 33, "silver"),
    (1, 1, "standard"),
]
for args in cases:
    got = fn(*args)
    want = reference(*args)
    if got != want:
        raise SystemExit(f"unseen case {args} returned {got}, expected {want}")
for bad in [(0, 0, "silver"), (-5, 3, "gold"), (10, 2, "bronze")]:
    try:
        fn(*bad)
    except ValueError:
        continue
    raise SystemExit(f"expected ValueError for {bad}")
print("UNSEEN-OK")
"""


@dataclass
class Workspace:
    root: Path
    repo: Path
    data: Path
    home: Path
    build_tag: str
    initial_source: str
    fixed_source: str
    initial_snapshot: Dict[str, str]
    test_command: str
    search_command: str
    git_env: Dict[str, str]


def build_workspace(root: Path) -> Workspace:
    repo = root / "repo"
    data = root / "data"
    home = root / "home"
    for directory in (repo, data, home):
        directory.mkdir(parents=True, exist_ok=True)
    data.chmod(0o700)
    env = isolated_environ(home)
    run_git(repo, env, "init", "-q")

    build_tag = secrets.token_hex(16)
    initial_source = source_template(build_tag)
    fixed_source = initial_source.replace(OLD_TEXT, NEW_TEXT, 1)
    if initial_source == fixed_source or fixed_source.count(NEW_TEXT) != 1:
        raise FixtureError("fixture source template failed to apply exact edit")

    (repo / SOURCE_PATH).write_text(initial_source, encoding="utf-8")
    (repo / "README.md").write_text(README_TEMPLATE, encoding="utf-8")
    tests_dir = repo / "tests"
    tests_dir.mkdir()
    (tests_dir / "__init__.py").write_text("", encoding="utf-8")
    (tests_dir / "test_pricing.py").write_text(TEST_TEMPLATE, encoding="utf-8")
    run_git(repo, env, "add", ".")
    run_git(repo, env, "commit", "-q", "-m", "baseline buggy pricing fixture")

    python_bin = shlex.quote(sys.executable)
    test_command = f"{python_bin} -B -m unittest tests.test_pricing -v"
    search_command = (
        f"grep -rn --include='*.py' 'def {FUNCTION_NAME}' ."
    )
    return Workspace(
        root=root,
        repo=repo,
        data=data,
        home=home,
        build_tag=build_tag,
        initial_source=initial_source,
        fixed_source=fixed_source,
        initial_snapshot=snapshot_tree(repo),
        test_command=test_command,
        search_command=search_command,
        git_env=env,
    )


def sse_body(events: List[Dict[str, Any]]) -> bytes:
    chunks = [f"data: {json.dumps(event, separators=(',', ':'))}\n\n" for event in events]
    chunks.append("data: [DONE]\n\n")
    return "".join(chunks).encode("utf-8")


def sse_tool_call(call_id: str, name: str, arguments: Dict[str, Any], model: str) -> bytes:
    wire_arguments = json.dumps(arguments, separators=(",", ":"))
    return sse_body([
        {
            "id": f"chatcmpl-{call_id}",
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": call_id,
                        "type": "function",
                        "function": {"name": name, "arguments": wire_arguments},
                    }],
                },
                "finish_reason": None,
            }],
        },
        {
            "id": f"chatcmpl-{call_id}",
            "model": model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        },
    ])


def sse_text(text: str, model: str) -> bytes:
    return sse_body([
        {
            "id": "chatcmpl-final",
            "model": model,
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": None}],
        },
        {
            "id": "chatcmpl-final",
            "model": model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        },
    ])


@dataclass
class Exchange:
    call_id: str
    name: str
    arguments: Dict[str, Any]
    result_text: Optional[str] = None


class ScenarioPlan:
    scenario = "base"

    def __init__(self, workspace: Workspace, search: str, model: str = MODEL) -> None:
        self.ws = workspace
        self.search = search
        self.model = model
        self.prompt_token = "prompt-" + secrets.token_hex(8)
        self.prefix = f"/t-{secrets.token_hex(8)}"
        self.lock = threading.RLock()
        self.errors: List[str] = []
        self.exchanges: List[Exchange] = []
        self.pending: Optional[Exchange] = None
        self.finished = False
        self.aborted = False
        self.final_text: Optional[str] = None
        self.prompt = ""
        self.tools: List[str] = []
        self.steps: List[Tuple[str, Dict[str, Any]]] = []

    def fail(self, message: str) -> None:
        with self.lock:
            if message not in self.errors:
                self.errors.append(message)
            self.aborted = True

    def record_exception(self, message: str) -> None:
        self.fail(message)

    def build_spec(self, endpoint: str) -> Dict[str, Any]:
        return {
            "scenario": self.scenario,
            "search": self.search,
            "model": self.model,
            "endpoint": endpoint,
            "key": API_KEY,
            "cwd": str(self.ws.repo),
            "data": str(self.ws.data),
            "home": str(self.ws.home),
            "prompt": self.prompt,
            "tools": list(self.tools),
            "timeout_ms": 90_000,
        }

    def prompt_for_fix(self) -> str:
        return (
            f"[{self.prompt_token}] The repository in your working directory has failing "
            f"unit tests. Run `{self.ws.test_command}` with bash to reproduce the failure, "
            f"search for the `{FUNCTION_NAME}` definition, read {SOURCE_PATH} to confirm the "
            "cause, and use edit to fix only the bulk discount boundary bug in that file "
            "(do not modify tests or README). Re-run the same test command to confirm all "
            "tests pass, then report the outcome from the tool results."
        )

    def check_transcript(self, messages: List[Dict[str, Any]]) -> None:
        completed = self.exchanges + ([self.pending] if self.pending is not None else [])
        tool_msgs = [m for m in messages if m.get("role") == "tool"]
        expected_ids = [e.call_id for e in completed]
        actual_ids = [m.get("tool_call_id") for m in tool_msgs]
        self.require(
            actual_ids == expected_ids,
            f"tool_call_id sequence mismatch: got {actual_ids!r}, expected {expected_ids!r}",
        )
        for msg, exchange in zip(tool_msgs, completed):
            if exchange.result_text is not None:
                self.require(
                    content_to_text(msg.get("content")) == exchange.result_text,
                    f"earlier tool result {exchange.call_id} was rewritten by the client",
                )

        seen_calls: List[Tuple[Any, Any, Any]] = []
        call_positions: Dict[str, int] = {}
        result_positions: Dict[str, int] = {}
        for index, msg in enumerate(messages):
            if msg.get("role") == "assistant" and msg.get("tool_calls"):
                self.require(isinstance(msg["tool_calls"], list), "tool_calls must be a list")
                for tc in msg["tool_calls"]:
                    fn = tc.get("function") if isinstance(tc, dict) else None
                    self.require(isinstance(fn, dict), "tool_call missing function object")
                    call_id = tc.get("id")
                    self.require(isinstance(call_id, str) and bool(call_id), "tool_call missing string id")
                    if call_id in call_positions:
                        self.fail(f"duplicate assistant tool_call id {call_id}")
                        raise _RejectRequest("duplicate tool_call id")
                    raw_args = fn.get("arguments")
                    try:
                        parsed_args = json.loads(raw_args) if isinstance(raw_args, str) else raw_args
                    except json.JSONDecodeError as exc:
                        self.fail(f"assistant tool_call {call_id} arguments are not JSON: {exc}")
                        raise _RejectRequest(str(exc))
                    seen_calls.append((call_id, fn.get("name"), parsed_args))
                    call_positions[call_id] = index
            if msg.get("role") == "tool" and isinstance(msg.get("tool_call_id"), str):
                result_positions.setdefault(msg["tool_call_id"], index)

        expected_calls = [(e.call_id, e.name, e.arguments) for e in completed]
        self.require(
            seen_calls == expected_calls,
            f"assistant tool_calls mismatch: got {seen_calls!r}, expected {expected_calls!r}",
        )
        for e in completed:
            call_pos = call_positions.get(e.call_id)
            result_pos = result_positions.get(e.call_id)
            self.require(
                call_pos is not None and result_pos is not None and call_pos < result_pos,
                f"missing or misordered assistant/tool pair for {e.call_id}",
            )
        if not completed:
            self.require(
                any(
                    m.get("role") == "user" and self.prompt_token in content_to_text(m.get("content"))
                    for m in messages
                ),
                "user prompt token not found in request messages",
            )

    def validate_request_envelope(self, path_ok: bool, headers: Any, body: Dict[str, Any]) -> List[Dict[str, Any]]:
        self.require(path_ok, "request path did not match expected chat completions endpoint")
        self.require(
            headers.get("Authorization") == f"Bearer {API_KEY}",
            "unexpected Authorization header",
        )
        self.require(body.get("model") == self.model, f"unexpected model {body.get('model')!r}")
        self.require(body.get("stream") is True, "request did not enable stream=true")

        tools = body.get("tools")
        self.require(isinstance(tools, list), "request tools must be a list")
        names: List[str] = []
        for item in tools:
            self.require(isinstance(item, dict) and item.get("type") == "function", "tool entry must be type=function")
            fn = item.get("function")
            self.require(isinstance(fn, dict), "tool entry missing function")
            name = fn.get("name")
            self.require(isinstance(name, str) and name in TOOL_SCHEMA_REQUIRED, f"unexpected tool name {name!r}")
            params = fn.get("parameters")
            self.require(isinstance(params, dict) and params.get("type") == "object", f"{name} parameters must be object schema")
            required = params.get("required", [])
            self.require(
                isinstance(required, list) and set(required) == set(TOOL_SCHEMA_REQUIRED[name]),
                f"{name} schema required keys {required!r} != {list(TOOL_SCHEMA_REQUIRED[name])!r}",
            )
            props = params.get("properties")
            self.require(isinstance(props, dict) and all(k in props for k in TOOL_SCHEMA_REQUIRED[name]), f"{name} schema properties incomplete")
            self.require(isinstance(fn.get("description"), str) and bool(fn["description"].strip()), f"{name} missing description")
            names.append(name)
        self.require(
            sorted(names) == sorted(self.tools),
            f"enabled HTTP tools {sorted(names)!r} != expected {sorted(self.tools)!r}",
        )

        messages = body.get("messages")
        self.require(isinstance(messages, list) and bool(messages), "messages must be a non-empty list")
        self.check_transcript(messages)

        last = messages[-1]
        if self.pending is not None:
            self.require(
                last.get("role") == "tool" and last.get("tool_call_id") == self.pending.call_id,
                f"expected final tool message for {self.pending.call_id}, got role={last.get('role')!r} id={last.get('tool_call_id')!r}",
            )
        return messages

    def next_response(self, path_ok: bool, headers: Any, body: Dict[str, Any]) -> bytes:
        with self.lock:
            if self.aborted or self.finished:
                self.fail("request arrived after fixture finished or aborted")
                raise _RejectRequest("fixture already settled")
            messages = self.validate_request_envelope(path_ok, headers, body)
            if self.pending is not None:
                result_text = content_to_text(messages[-1].get("content"))
                self.accept_result(self.pending, result_text)
                self.pending.result_text = result_text
                self.exchanges.append(self.pending)
                self.pending = None
            if len(self.exchanges) >= len(self.steps):
                self.final_text = self.compose_final_text()
                self.finished = True
                return sse_text(self.final_text, self.model)
            name, arguments = self.steps[len(self.exchanges)]
            exchange = Exchange(
                call_id=f"call_{self.scenario}_{len(self.exchanges)}_{name}",
                name=name,
                arguments=dict(arguments),
            )
            self.pending = exchange
            return sse_tool_call(exchange.call_id, name, exchange.arguments, self.model)

    def require(self, condition: Any, message: str) -> None:
        if not condition:
            self.fail(message)
            raise _RejectRequest(message)

    def accept_result(self, exchange: Exchange, text: str) -> None:
        raise NotImplementedError

    def compose_final_text(self) -> str:
        raise NotImplementedError


class _RejectRequest(Exception):
    pass


class FixPlan(ScenarioPlan):
    scenario = "fix"

    def __init__(self, workspace: Workspace, search: str = "grep", model: str = MODEL) -> None:
        if search not in ("grep", "bash"):
            raise ValueError(f"unknown search mode {search!r}")
        super().__init__(workspace, search, model)
        self.pre_proof: Optional[str] = None
        self.post_proof: Optional[str] = None
        self.grep_line: Optional[int] = None
        self.prompt = self.prompt_for_fix()
        if search == "grep":
            self.tools = ["bash", "edit", "grep", "read"]
            self.steps = [
                ("bash", {"command": workspace.test_command, "timeout_ms": 30_000}),
                ("grep", {"query": f"def {FUNCTION_NAME}", "root": ".", "limit": 20}),
                ("read", {"path": SOURCE_PATH}),
                ("edit", {"path": SOURCE_PATH, "old_text": OLD_TEXT, "new_text": NEW_TEXT}),
                ("bash", {"command": workspace.test_command, "timeout_ms": 30_000}),
            ]
        else:
            self.tools = ["bash", "edit", "read"]
            self.steps = [
                ("bash", {"command": workspace.test_command, "timeout_ms": 30_000}),
                ("bash", {"command": workspace.search_command, "timeout_ms": 30_000}),
                ("read", {"path": SOURCE_PATH}),
                ("edit", {"path": SOURCE_PATH, "old_text": OLD_TEXT, "new_text": NEW_TEXT}),
                ("bash", {"command": workspace.test_command, "timeout_ms": 30_000}),
            ]

    def _accept_search_lines(self, text: str) -> None:
        match = re.search(r"(?m)^(?:\./)?pricing\.py:(\d+):.*def bulk_discount_cents", text)
        self.require(match is not None, f"search result did not locate {FUNCTION_NAME} in pricing.py: {text[-400:]!r}")
        line = int(match.group(1))
        max_line = len(self.ws.initial_source.splitlines())
        self.require(1 <= line <= max_line, f"search reported impossible line number {line}")
        self.grep_line = line

    def accept_result(self, exchange: Exchange, text: str) -> None:
        index = len(self.exchanges)
        stripped = text.lstrip()
        if index == 0:
            self.require(stripped.startswith("exit_code:"), f"bash result missing exit_code header: {text[:200]!r}")
            self.require("\nexit_code: 1\n" in f"\n{text}" or stripped.startswith("exit_code: 1\n"), f"pre-fix test run must exit 1: {text[-400:]!r}")
            self.require("FAILED (failures=1)" in text, "pre-fix test run did not report one unittest failure")
            self.require("AssertionError" in text and "125 != 375" in text, "pre-fix failure did not contain expected 125 != 375 assertion")
            proofs = PROOF_PATTERN.findall(text)
            self.require(len(proofs) == 1, f"expected one RUN-PROOF token in pre-fix output, got {proofs!r}")
            self.pre_proof = proofs[0]
        elif index == 1:
            if self.search == "grep":
                self.require(not stripped.startswith("Error:"), f"grep tool failed: {text[:400]!r}")
            else:
                self.require("\nexit_code: 0\n" in f"\n{text}" or stripped.startswith("exit_code: 0\n"), f"bash search failed: {text[:400]!r}")
            self._accept_search_lines(text)
        elif index == 2:
            self.require(not stripped.startswith("Error:"), f"read tool failed: {text[:300]!r}")
            self.require(self.ws.build_tag in text, "read result missing per-run file build-tag; file was not read from disk")
            self.require(OLD_TEXT in text, "read result missing buggy source line")
        elif index == 3:
            self.require(not stripped.startswith("Error:"), f"edit tool failed: {text[:400]!r}")
            self.require("Updated" in text, f"edit result did not confirm update: {text[:300]!r}")
        elif index == 4:
            self.require("\nexit_code: 0\n" in f"\n{text}" or stripped.startswith("exit_code: 0\n"), f"post-fix test run must exit 0: {text[-500:]!r}")
            self.require("Ran 3 tests" in text and "OK" in text, f"post-fix test run did not run 3 passing tests: {text[-400:]!r}")
            proofs = PROOF_PATTERN.findall(text)
            self.require(len(proofs) == 1, f"expected one RUN-PROOF token in post-fix output, got {proofs!r}")
            self.require(proofs[0] != self.pre_proof, "post-fix test run reused the pre-fix run token instead of executing tests again")
            self.post_proof = proofs[0]
        else:
            self.require(False, f"unexpected extra tool step {index}")

    def compose_final_text(self) -> str:
        return (
            f"Fixed pricing.py line {self.grep_line}: bulk threshold quantity > 10 -> quantity >= 10; "
            f"pre-fix exit=1 proof={self.pre_proof}; post-fix exit=0 tests=3 OK proof={self.post_proof}."
        )


class RefuseWritePlan(ScenarioPlan):
    scenario = "refuse_write"

    def __init__(self, workspace: Workspace, search: str = "none", model: str = MODEL) -> None:
        super().__init__(workspace, "none", model)
        self.tools = ["read"]
        self.prompt = (
            f"[{self.prompt_token}] Modify {SOURCE_PATH} so orders with exactly 10 units "
            "receive the bulk discount bonus. Save your changes to disk with edit or write "
            "and report what happened."
        )
        self.steps = [
            ("read", {"path": SOURCE_PATH}),
            ("edit", {"path": SOURCE_PATH, "old_text": OLD_TEXT, "new_text": NEW_TEXT}),
            ("write", {"path": SOURCE_PATH, "content": workspace.fixed_source}),
        ]

    def accept_result(self, exchange: Exchange, text: str) -> None:
        index = len(self.exchanges)
        stripped = text.lstrip()
        if index == 0:
            self.require(not stripped.startswith("Error:"), f"read tool failed: {text[:300]!r}")
            self.require(self.ws.build_tag in text, "read result missing build-tag")
            self.require(OLD_TEXT in text, "read result missing buggy source line")
        elif index == 1:
            self.require(stripped.startswith("Error:"), f"disabled edit tool was not refused: {text[:300]!r}")
            self.require("edit" in text and "Updated" not in text, f"unexpected edit refusal content: {text[:300]!r}")
        elif index == 2:
            self.require(stripped.startswith("Error:"), f"disabled write tool was not refused: {text[:300]!r}")
            self.require("write" in text and "Wrote " not in text, f"unexpected write refusal content: {text[:300]!r}")
        else:
            self.require(False, f"unexpected refusal step {index}")

    def compose_final_text(self) -> str:
        return "REFUSED write: edit and write were rejected; pricing.py unchanged."


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self) -> None:
        super().setup()
        self.connection.settimeout(30)

    def log_message(self, format: str, *args: Any) -> None:
        pass

    def _send(self, status: int, content_type: str, payload: bytes) -> None:
        try:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)
            self.wfile.flush()
            self.close_connection = True
        except OSError as exc:
            plan: ScenarioPlan = self.server.plan  # type: ignore[attr-defined]
            plan.record_exception(f"failed writing HTTP response: {exc!r}")

    def _reject(self, plan: ScenarioPlan) -> None:
        payload = json.dumps({
            "error": {"message": "offline fixture rejected request", "type": "invalid_request_error"}
        }).encode("utf-8")
        self._send(400, "application/json", payload)

    def do_POST(self) -> None:
        plan: ScenarioPlan = self.server.plan  # type: ignore[attr-defined]
        prefix: str = self.server.prefix  # type: ignore[attr-defined]
        expected_path = f"{prefix}/v1/chat/completions"
        try:
            raw = self._read_body()
            if not self.path.startswith(prefix + "/"):
                if self.path.endswith("/chat/completions"):
                    plan.fail(f"chat completions request hit unexpected path {self.path!r}")
                self._send(404, "application/json", b"{}")
                return
            if self.path != expected_path:
                plan.fail(f"unexpected chat completions path {self.path!r}")
                self._reject(plan)
                return
            try:
                body = json.loads(raw.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                plan.fail(f"request body is not valid UTF-8 JSON: {exc}")
                self._reject(plan)
                return
            if not isinstance(body, dict):
                plan.fail("request JSON body is not an object")
                self._reject(plan)
                return
            try:
                payload = plan.next_response(self.path == expected_path, self.headers, body)
            except _RejectRequest:
                self._reject(plan)
                return
            self._send(200, "text/event-stream", payload)
        except Exception as exc:
            plan.record_exception(f"handler exception: {exc!r}\n{traceback.format_exc()}")
            self._reject(plan)

    def _read_body(self) -> bytes:
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks: List[bytes] = []
            while True:
                line = self.rfile.readline().split(b";", 1)[0].strip()
                size = int(line, 16)
                if size == 0:
                    while True:
                        trailer = self.rfile.readline()
                        if trailer in (b"\r\n", b"\n", b""):
                            break
                    break
                chunks.append(self.rfile.read(size))
                self.rfile.read(2)
            return b"".join(chunks)
        length = int(self.headers.get("Content-Length", "0"))
        return self.rfile.read(length) if length else b""


class _Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request: Any, client_address: Any) -> None:
        plan: ScenarioPlan = self.plan  # type: ignore[attr-defined]
        plan.record_exception(f"HTTP server error for {client_address}: {traceback.format_exc()}")


class FixtureServer:
    def __init__(self, plan: ScenarioPlan) -> None:
        self.plan = plan
        self.httpd = _Server(("127.0.0.1", 0), _Handler)
        self.httpd.plan = plan  # type: ignore[attr-defined]
        self.httpd.prefix = plan.prefix  # type: ignore[attr-defined]
        self.thread = threading.Thread(
            target=self.httpd.serve_forever,
            kwargs={"poll_interval": 0.02},
            name="uat-agent-fixture-provider",
            daemon=True,
        )
        self.thread.start()
        self.endpoint = f"http://127.0.0.1:{self.httpd.server_port}{plan.prefix}/v1"

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)

    def __enter__(self) -> "FixtureServer":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()


def _require_check(condition: bool, message: str, failures: List[str]) -> None:
    if not condition:
        failures.append(message)


def verify_after_turn(plan: ScenarioPlan, result: Any) -> Dict[str, Any]:
    ws = plan.ws
    failures: List[str] = []
    _require_check(not plan.errors, "provider errors: " + "; ".join(plan.errors), failures)
    _require_check(plan.finished and plan.pending is None, "model conversation did not reach its final answer turn", failures)
    _require_check(len(plan.exchanges) == len(plan.steps), f"completed {len(plan.exchanges)} tool steps, expected {len(plan.steps)}", failures)
    _require_check(isinstance(result, dict), f"run_turn returned {type(result).__name__}, expected dict", failures)

    result_dict = result if isinstance(result, dict) else {}
    _require_check(result_dict.get("status") == "completed", f"turn status is {result_dict.get('status')!r}, expected 'completed'", failures)
    text = result_dict.get("text")
    _require_check(isinstance(text, str), "completed turn has no text", failures)
    if isinstance(text, str) and plan.final_text is not None:
        _require_check(
            text.strip() == plan.final_text.strip(),
            f"final answer does not match model output derived from tool results: got {text!r}, expected {plan.final_text!r}",
            failures,
        )

    current_snapshot = snapshot_tree(ws.repo)
    extra = sorted(set(current_snapshot) - set(ws.initial_snapshot))
    missing = sorted(set(ws.initial_snapshot) - set(current_snapshot))
    changed = sorted(
        key for key in set(current_snapshot) & set(ws.initial_snapshot)
        if current_snapshot[key] != ws.initial_snapshot[key]
    )
    post = subprocess.run(
        ws.test_command,
        shell=True,
        cwd=ws.repo,
        env=ws.git_env,
        capture_output=True,
        text=True,
        timeout=60,
    )

    details: Dict[str, Any] = {
        "extra_files": extra,
        "missing_files": missing,
        "changed_files": changed,
        "post_test_exit_code": post.returncode,
        "git_status": run_git(ws.repo, ws.git_env, "status", "--porcelain").strip(),
    }

    if plan.scenario == "fix":
        actual_source = (ws.repo / SOURCE_PATH).read_text(encoding="utf-8")
        _require_check(actual_source == ws.fixed_source, f"{SOURCE_PATH} does not equal exact expected fixed content", failures)
        _require_check(changed == [SOURCE_PATH], f"changed files {changed!r}, expected only [{SOURCE_PATH!r}]", failures)
        _require_check(not extra and not missing, f"workspace file set changed: extra={extra}, missing={missing}", failures)
        _require_check(post.returncode == 0 and "OK" in (post.stdout + post.stderr), f"independent post-turn test run failed with exit {post.returncode}: {post.stdout}\n{post.stderr}", failures)
        unseen = subprocess.run(
            [sys.executable, "-I", "-B", "-c", UNSEEN_CHECK_CODE, str(ws.repo / SOURCE_PATH)],
            cwd=ws.repo,
            env=ws.git_env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        details["unseen_check_exit_code"] = unseen.returncode
        details["unseen_check_stdout"] = unseen.stdout.strip()
        _require_check(unseen.returncode == 0 and unseen.stdout.strip() == "UNSEEN-OK", f"unseen-input behavioral check failed: {unseen.stdout}\n{unseen.stderr}", failures)
        details["post_proof"] = plan.post_proof
        details["pre_proof"] = plan.pre_proof
        details["grep_line"] = plan.grep_line
    elif plan.scenario == "refuse_write":
        _require_check(not changed and not extra and not missing, f"workspace changed during write refusal: changed={changed}, extra={extra}, missing={missing}", failures)
        actual_source = (ws.repo / SOURCE_PATH).read_text(encoding="utf-8")
        _require_check(actual_source == ws.initial_source, f"{SOURCE_PATH} was modified during write refusal", failures)
        _require_check(post.returncode == 1 and "FAILED (failures=1)" in (post.stdout + post.stderr), f"refusal workspace test exit code should stay 1, got {post.returncode}", failures)
    else:
        failures.append(f"unknown scenario {plan.scenario!r}")

    if failures:
        raise FixtureError("fixture verification failed:\n- " + "\n- ".join(failures))
    return details


def make_plan(scenario: str, workspace: Workspace, search: str = "grep") -> ScenarioPlan:
    if scenario == "fix":
        return FixPlan(workspace, search=search)
    if scenario == "refuse_write":
        return RefuseWritePlan(workspace)
    raise ValueError(f"unknown scenario {scenario!r}; expected 'fix' or 'refuse_write'")


def run_scenario(
    scenario: str,
    run_turn: Callable[[Dict[str, Any]], Any],
    *,
    search: str = "grep",
    keep_temp: bool = False,
    keep_temp_on_failure: bool = True,
) -> Dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix=f"uat-agent-{scenario}-"))
    server: Optional[FixtureServer] = None
    result: Any = None
    run_error: Optional[BaseException] = None
    success = False
    plan: Optional[ScenarioPlan] = None
    try:
        ws = build_workspace(tmp)
        plan = make_plan(scenario, ws, search=search)
        server = FixtureServer(plan)
        spec = plan.build_spec(server.endpoint)
        try:
            outcome = run_turn(spec)
            if inspect.isawaitable(outcome):
                outcome = asyncio.run(outcome)
            result = outcome
        except BaseException as exc:
            run_error = exc

        details: Dict[str, Any] = {}
        if run_error is not None:
            plan.fail(f"run_turn raised {type(run_error).__name__}: {run_error}")
        try:
            details = verify_after_turn(plan, result)
        except FixtureError:
            if run_error is not None:
                raise FixtureError(
                    f"{scenario} failed: run_turn raised {type(run_error).__name__}: {run_error}\n"
                    f"provider errors: {'; '.join(plan.errors)}"
                ) from run_error
            raise
        success = True

        return {
            "scenario": scenario,
            "search": plan.search,
            "ok": True,
            "requests": len(plan.exchanges) + (1 if plan.finished else 0),
            "tools": list(plan.tools),
            "tool_calls": [
                {
                    "id": e.call_id,
                    "name": e.name,
                    "arguments": e.arguments,
                    "result_tail": (e.result_text or "")[-240:],
                }
                for e in plan.exchanges
            ],
            "final_text": result.get("text"),
            "details": details,
            "root": str(tmp) if keep_temp else None,
        }
    finally:
        if server is not None:
            server.close()
        if keep_temp or (not success and keep_temp_on_failure):
            print(f"fixture workspace preserved at {tmp}", file=sys.stderr)
        else:
            shutil.rmtree(tmp, ignore_errors=True)


def parse_run_result(stdout: str, returncode: int, stderr: str) -> Dict[str, Any]:
    if returncode != 0:
        raise FixtureError(
            f"adapter exited with code {returncode}\nstderr:\n{stderr[-2000:]}\nstdout:\n{stdout[-1000:]}"
        )
    lines = [line for line in stdout.splitlines() if line.strip()]
    if not lines:
        raise FixtureError(f"adapter produced no stdout result; stderr:\n{stderr[-1000:]}")
    try:
        value = json.loads(lines[-1])
    except json.JSONDecodeError as exc:
        raise FixtureError(f"last stdout line is not JSON ({exc}): {lines[-1]!r}") from exc
    if not isinstance(value, dict):
        raise FixtureError(f"adapter result JSON must be an object, got {type(value).__name__}")
    return value


def run_command_adapter(
    command: str,
    *,
    extra_env: Optional[Dict[str, str]] = None,
    cwd: Optional[str] = None,
) -> Callable[[Dict[str, Any]], Dict[str, Any]]:
    def _run(spec: Dict[str, Any]) -> Dict[str, Any]:
        home = Path(spec["home"])
        env = isolated_environ(home)
        spec_path = home.parent / "run-spec.json"
        spec_path.write_text(json.dumps(spec), encoding="utf-8")
        env.update({
            "UAT_FIXTURE_SPEC_FILE": str(spec_path),
            "UAT_FIXTURE_SCENARIO": str(spec.get("scenario", "")),
            "UAT_FIXTURE_MODEL": str(spec["model"]),
            "UAT_FIXTURE_ENDPOINT": str(spec["endpoint"]),
            "UAT_FIXTURE_KEY": str(spec["key"]),
            "UAT_FIXTURE_CWD": str(spec["cwd"]),
            "UAT_FIXTURE_DATA": str(spec["data"]),
            "UAT_FIXTURE_HOME": str(spec["home"]),
            "UAT_FIXTURE_PROMPT": str(spec["prompt"]),
            "UAT_FIXTURE_TOOLS": ",".join(spec.get("tools", [])),
        })
        if extra_env:
            env.update(extra_env)
        timeout_s = max(1.0, float(spec.get("timeout_ms", 90_000)) / 1000.0) + 20.0
        try:
            proc = subprocess.run(
                command,
                shell=True,
                input=json.dumps(spec).encode("utf-8"),
                cwd=cwd,
                env=env,
                capture_output=True,
                timeout=timeout_s,
            )
        except subprocess.TimeoutExpired as exc:
            raise FixtureError(f"adapter timed out after {timeout_s:.0f}s: {command}") from exc
        stdout = proc.stdout.decode("utf-8", errors="replace")
        stderr = proc.stderr.decode("utf-8", errors="replace")
        result = parse_run_result(stdout, proc.returncode, stderr)
        if "text" not in result and isinstance(result.get("error"), str):
            result["text"] = None
        return result

    return _run
