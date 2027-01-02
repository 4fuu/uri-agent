"""Offline tests for the streaming agent v3 Python binding."""

from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[3]
SDK_DIR = ROOT / "sdk" / "python"
sys.path.insert(0, str(SDK_DIR))
os.environ.setdefault(
    "UAT_FFI_LIBRARY",
    str(ROOT / "sdk" / "uat-ffi" / "target" / "debug" / "libuat_ffi.so"),
)

import uat  # noqa: E402
from uat import _ffi as uat_ffi  # noqa: E402


def tool(name: str, description: str, properties: dict, required: list) -> dict:
    return {
        "name": name,
        "description": description,
        "parameters": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": False,
        },
    }


TICKET = tool(
    "lookup_ticket",
    "Look up a ticket by ID",
    {"id": {"type": "integer", "minimum": 1}},
    ["id"],
)
ASK = tool(
    "ask_user",
    "Ask the operator a question",
    {"question": {"type": "string"}},
    ["question"],
)
CHART = tool(
    "chart",
    "Return an image chart",
    {"name": {"type": "string"}},
    ["name"],
)
NOTE = tool(
    "note",
    "Record a nested note",
    {
        "payload": {
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": False,
        }
    },
    ["payload"],
)
SCHEMA = {
    "type": "object",
    "properties": {"open": {"type": "boolean"}},
    "required": ["open"],
    "additionalProperties": False,
}


def content_text(content) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(
            item.get("text", "") if isinstance(item, dict) else str(item)
            for item in content
        )
    return str(content)


def sse(parts, usage=None) -> bytes:
    chunks = []
    for index, (delta, finish) in enumerate(parts):
        event = {
            "id": "test",
            "model": "fixture",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        if usage is not None and finish == "stop":
            event["usage"] = usage
        chunks.append(f"data: {json.dumps(event)}\n\n")
    chunks.append("data: [DONE]\n\n")
    return "".join(chunks).encode("utf-8")


class ScriptedProvider:
    """Loopback Chat Completions provider with per-prompt scripted steps."""

    def __init__(self, scripts: dict, *, expected_tools=None, usage_keys=()):
        self.scripts = {key: list(steps) for key, steps in scripts.items()}
        self.cursor = {key: 0 for key in scripts}
        self.expected_tools = expected_tools
        self.usage_keys = set(usage_keys)
        self.requests = []
        self.tool_results = {}
        self.errors = []
        self.lock = threading.Lock()
        self.httpd = _Server(("127.0.0.1", 0), _Handler)
        self.httpd.provider = self
        self.thread = threading.Thread(
            target=self.httpd.serve_forever,
            kwargs={"poll_interval": 0.02},
            name="uat-agent-test-provider",
            daemon=True,
        )
        self.thread.start()
        self.endpoint = f"http://127.0.0.1:{self.httpd.server_port}/v1"

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)

    def check(self) -> None:
        with self.lock:
            errors = list(self.errors)
        if errors:
            raise AssertionError("provider errors: " + "; ".join(errors))


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args) -> None:
        pass

    def _send(self, status: int, content_type: str, payload: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(payload)
        self.close_connection = True

    def do_POST(self) -> None:
        provider: ScriptedProvider = self.server.provider  # type: ignore[attr-defined]
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        with provider.lock:
            provider.requests.append(body)
            if self.headers.get("Authorization") != "Bearer offline-fixture":
                provider.errors.append("unexpected Authorization header")
            names = sorted(item["function"]["name"] for item in body.get("tools", []))
            if provider.expected_tools is not None and names != sorted(provider.expected_tools):
                provider.errors.append(f"tools {names!r}")
            messages = body["messages"]
            users = [m for m in messages if m.get("role") == "user"]
            prompt = content_text(users[-1]["content"]) if users else ""
            key = None
            for message in reversed(users):
                text = content_text(message.get("content"))
                key = next((k for k in provider.scripts if text.startswith(k)), None)
                if key is not None:
                    prompt = text
                    break
            if key is None:
                provider.errors.append(f"unknown prompt {prompt[:60]!r}")
                self._send(400, "application/json", b'{"error":"unknown prompt"}')
                return
            if messages[-1].get("role") == "tool":
                provider.tool_results.setdefault(key, []).append(
                    messages[-1].get("content")
                )
            index = provider.cursor[key]
            steps = provider.scripts[key]
            if index >= len(steps):
                provider.errors.append(f"extra request for {key!r}")
                self._send(400, "application/json", b'{"error":"extra request"}')
                return
            step = steps[index]
            provider.cursor[key] = index + 1
            usage = (
                {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                if key in provider.usage_keys
                else None
            )
        if "error" in step:
            self._send(int(step["error"]), "application/json", b'{"error":"provider failure"}')
            return
        if "tool" in step:
            call = {
                "index": 0,
                "id": f"call-{key}-{index}",
                "type": "function",
                "function": {
                    "name": step["tool"],
                    "arguments": json.dumps(step["arguments"], separators=(",", ":")),
                },
            }
            parts = [
                ({"role": "assistant", "tool_calls": [call]}, None),
                ({}, "tool_calls"),
            ]
            self._send(200, "text/event-stream", sse(parts))
            return
        parts = [
            ({"role": "assistant", "content": step["text"]}, None),
            ({}, "stop"),
        ]
        self._send(200, "text/event-stream", sse(parts, usage=usage))


class _Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request, client_address) -> None:
        provider: ScriptedProvider = self.provider  # type: ignore[attr-defined]
        provider.errors.append(f"server error for {client_address}")


class AgentTestCase(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        super().setUp()
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.home = self.root / "home"
        self.cwd = self.root / "cwd"
        self.data = self.root / "data"
        for path in (self.home, self.cwd, self.data):
            path.mkdir()
        env = {
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.home),
            "XDG_DATA_HOME": str(self.home),
            "UAT_CONFIG_DIR": str(self.home),
            "HTTP_PROXY": "",
            "HTTPS_PROXY": "",
            "ALL_PROXY": "",
            "http_proxy": "",
            "https_proxy": "",
            "all_proxy": "",
        }
        patch = mock.patch.dict(os.environ, env, clear=False)
        patch.start()
        self.addCleanup(patch.stop)

    def make_provider(self, scripts: dict, **kwargs) -> ScriptedProvider:
        provider = ScriptedProvider(scripts, **kwargs)
        self.addCleanup(provider.close)
        self.addCleanup(provider.check)
        return provider

    def data_dir(self, name: str) -> Path:
        path = self.root / name
        path.mkdir(parents=True, exist_ok=True)
        return path

    async def open_session(self, provider: ScriptedProvider, **overrides):
        options = {
            "model": "fixture",
            "endpoint": provider.endpoint,
            "key": "offline-fixture",
            "cwd": self.cwd,
            "data": self.data,
        }
        options.update(overrides)
        session = await asyncio.wait_for(uat.open_agent_session(**options), 15)
        self.addAsyncCleanup(self.abandon, session)
        return session

    async def abandon(self, session: uat.AgentSession) -> None:
        if not session.closed:
            try:
                await asyncio.wait_for(session.close(), 10)
            except Exception:
                pass

    async def test_host_tool_ticket_approval_and_events(self) -> None:
        provider = self.make_provider(
            {"ticket": [{"tool": "lookup_ticket", "arguments": {"id": 42}}, {"text": "Open #42"}]},
            expected_tools=["ask_user", "lookup_ticket"],
        )
        approvals = []
        handlers = []
        events = []

        def approve(request: uat.ToolApprovalRequest) -> bool:
            approvals.append(request)
            return True

        def ticket(args: dict) -> dict:
            handlers.append(args)
            return {"ok": True, "content": f"Ticket {args['id']} is open"}

        async with await self.open_session(
            provider,
            tools=["lookup_ticket", "ask_user"],
            custom_tools=[
                {**TICKET, "execute": ticket},
                {**ASK, "execute": lambda args: {"ok": True, "content": "staging"}},
            ],
            approve=approve,
            on_event=events.append,
        ) as session:
            result = await asyncio.wait_for(session.run("ticket please"), 15)
            self.assertEqual(result.status, "completed")
            self.assertEqual(result.text, "Open #42")
            self.assertFalse(result.has_value)
            self.assertEqual([r.name for r in approvals], ["lookup_ticket"])
            self.assertEqual(approvals[0].arguments, {"id": 42})
            self.assertEqual(handlers, [{"id": 42}])
            self.assertIn("Ticket 42 is open", content_text(provider.tool_results["ticket"][0]))
            kinds = [type(event).__name__ for event in events]
            self.assertIn("ApprovalEvent", kinds)
            self.assertIn("CallbackEvent", kinds)
            self.assertEqual(kinds[-1], "FinalEvent")

    async def test_denied_tool_and_host_error_image_and_ask_user(self) -> None:
        provider = self.make_provider(
            {
                "deny": [{"tool": "lookup_ticket", "arguments": {"id": 42}}, {"text": "done"}],
                "ask": [{"tool": "ask_user", "arguments": {"question": "Which env?"}}, {"text": "staging"}],
                "err": [{"tool": "lookup_ticket", "arguments": {"id": 99}}, {"text": "missing"}],
                "img": [{"tool": "chart", "arguments": {"name": "sales"}}, {"text": "chart"}],
                "boom": [{"tool": "lookup_ticket", "arguments": {"id": 7}}, {"text": "recovered"}],
            },
        )

        def ticket(args: dict) -> dict:
            if args["id"] == 99:
                return {"ok": False, "message": "Ticket not found"}
            if args["id"] == 7:
                raise RuntimeError("secret stack detail")
            return {"ok": True, "content": f"Ticket {args['id']} is open"}

        def chart(args: dict) -> dict:
            return {
                "ok": True,
                "content": "chart",
                "images": [{"mimeType": "image/png", "data": "iVBORw0KGgo="}],
            }

        async with await self.open_session(
            provider,
            tools=["lookup_ticket", "ask_user", "chart"],
            image_input=True,
            custom_tools=[
                {**TICKET, "execute": ticket},
                {**ASK, "execute": lambda args: {"ok": True, "content": "staging"}},
                {**CHART, "execute": chart},
            ],
            approve=lambda request: request.name != "lookup_ticket" or request.arguments.get("id") in (7, 99),
        ) as session:
            denied = await asyncio.wait_for(session.run("deny"), 15)
            self.assertEqual(denied.status, "completed")
            self.assertIn("tool authorization denied: lookup_ticket", content_text(provider.tool_results["deny"][0]))

            asked = await asyncio.wait_for(session.run("ask"), 15)
            self.assertEqual(asked.text, "staging")
            self.assertIn("staging", content_text(provider.tool_results["ask"][0]))

            missing = await asyncio.wait_for(session.run("err"), 15)
            self.assertEqual(missing.status, "completed")
            self.assertIn("Ticket not found", content_text(provider.tool_results["err"][0]))

            charted = await asyncio.wait_for(session.run("img"), 15)
            self.assertEqual(charted.text, "chart")
            self.assertIn(
                "data:image/png;base64,iVBORw0KGgo=",
                json.dumps(provider.requests),
            )

            boom = await asyncio.wait_for(session.run("boom"), 15)
            self.assertEqual(boom.status, "completed")
            self.assertIn("Host tool execution failed", content_text(provider.tool_results["boom"][0]))
            self.assertNotIn("secret stack detail", json.dumps(provider.tool_results["boom"]))

    async def test_structured_output_invalid_schema_and_continuation(self) -> None:
        provider = self.make_provider(
            {
                "schema": [],
                "good": [{"text": '{"open": true}'}],
                "wrong": [{"text": '{"open": "yes"}'}],
                "plain": [{"text": "plain ok"}],
            }
        )
        async with await self.open_session(provider) as session:
            bad_schema = await asyncio.wait_for(
                session.run("schema check", output_schema={"type": "unknown"}), 15
            )
            self.assertEqual(bad_schema.status, "invalid_schema")
            self.assertIsNone(bad_schema.text)
            self.assertEqual(len(provider.requests), 0)

            good = await asyncio.wait_for(session.run("good", output_schema=SCHEMA), 15)
            self.assertEqual(good.status, "completed")
            self.assertTrue(good.has_value)
            self.assertEqual(good.value, {"open": True})
            self.assertEqual(good.text, '{"open": true}')

            wrong = await asyncio.wait_for(session.run("wrong", output_schema=SCHEMA), 15)
            self.assertEqual(wrong.status, "invalid_output")
            self.assertIsNone(wrong.text)
            self.assertFalse(wrong.has_value)

            plain = await asyncio.wait_for(session.run("plain"), 15)
            self.assertEqual(plain.status, "completed")
            self.assertEqual(plain.text, "plain ok")
            self.assertFalse(plain.has_value)

    async def test_budget_zero_unknown_pricing_and_reset(self) -> None:
        provider = self.make_provider(
            {
                "zero": [],
                "unknown": [],
                "metered": [{"text": "metered"}],
                "default": [{"text": "unlimited"}],
            },
            usage_keys={"metered"},
        )
        async with await self.open_session(provider) as session:
            zero = await asyncio.wait_for(
                session.run("zero", budget={"max_model_calls": 0}), 15
            )
            self.assertEqual(zero.status, "budget_exceeded")
            self.assertIsNotNone(zero.budget)
            self.assertEqual(zero.budget.exceeded, "model_calls")
            self.assertEqual(zero.budget.usage.model_calls, 0)

            unknown = await asyncio.wait_for(
                session.run("unknown", budget={"max_cost_usd": 1, "pricing": "unknown"}), 15
            )
            self.assertEqual(unknown.status, "budget_exceeded")
            self.assertEqual(unknown.budget.exceeded, "unknown_price")
            self.assertEqual(unknown.budget.usage.model_calls, 0)
            self.assertEqual(len(provider.requests), 0)

            rates = {"input": 20000, "output": 80000, "cache_read": 30000, "cache_write": 40000}
            metered = await asyncio.wait_for(
                session.run(
                    "metered",
                    budget={"max_model_calls": 1, "max_tokens": 100, "pricing": rates},
                ),
                15,
            )
            self.assertEqual(metered.status, "completed")
            self.assertIsNotNone(metered.budget)
            self.assertIsNone(metered.budget.exceeded)
            self.assertEqual(metered.budget.usage.model_calls, 1)
            self.assertEqual(metered.budget.usage.total_tokens, 15)
            self.assertAlmostEqual(metered.budget.usage.cost_usd, 0.6)

            default = await asyncio.wait_for(session.run("default"), 15)
            self.assertEqual(default.status, "completed")
            self.assertEqual(default.text, "unlimited")
            self.assertIsNone(default.budget)

    async def test_hooks_deny_timeout_cancel_and_zero_budget(self) -> None:
        provider = self.make_provider(
            {
                "deny-input": [],
                "deny-model": [],
                "timeout": [],
                "cancel": [],
                "zero": [],
                "first": [{"text": "first done"}],
                "second": [{"text": "second done"}],
            }
        )

        async with await self.open_session(
            provider,
            data=self.data_dir("deny-input"),
            hooks={"before_input": lambda event: False},
        ) as session:
            result = await asyncio.wait_for(session.run("deny-input"), 15)
            self.assertEqual(result.status, "hook_denied")

        async with await self.open_session(
            provider,
            data=self.data_dir("deny-model"),
            hooks={"before_input": lambda event: True, "before_model": lambda event: False},
        ) as session:
            result = await asyncio.wait_for(session.run("deny-model"), 15)
            self.assertEqual(result.status, "hook_denied")

        async with await self.open_session(
            provider,
            data=self.data_dir("timeout"),
            hooks={
                "before_model": self._slow_allow,
                "timeout_ms": 200,
            },
        ) as session:
            result = await asyncio.wait_for(session.run("timeout"), 15)
            self.assertEqual(result.status, "hook_timeout")

        hook_seen = asyncio.Event()

        async def wait_forever(event, context):
            hook_seen.set()
            await asyncio.sleep(10)
            return True

        async with await self.open_session(
            provider,
            data=self.data_dir("cancel"),
            hooks={"before_model": wait_forever, "timeout_ms": 5000},
        ) as session:
            submission = session.submit("cancel")
            await asyncio.wait_for(hook_seen.wait(), 10)
            submission.cancel()
            result = await asyncio.wait_for(submission.wait(), 15)
            self.assertEqual(result.status, "cancelled")

        model_calls = []

        async with await self.open_session(
            provider,
            data=self.data_dir("zero"),
            hooks={"before_model": lambda event: model_calls.append(event) or True},
        ) as session:
            result = await asyncio.wait_for(
                session.run("zero", budget={"max_model_calls": 0}), 15
            )
            self.assertEqual(result.status, "budget_exceeded")
            self.assertEqual(model_calls, [])

        hook_calls = []

        async with await self.open_session(
            provider,
            data=self.data_dir("resume"),
            hooks={"before_input": lambda event: hook_calls.append(event.hook) or True},
        ) as session:
            sid = session.session_id
            first = await asyncio.wait_for(session.run("first"), 15)
            self.assertEqual(first.status, "completed")
        self.assertEqual(hook_calls, ["before_input"])

        async with await self.open_session(
            provider,
            data=self.data_dir("resume"),
            resume=sid,
        ) as resumed:
            second = await asyncio.wait_for(resumed.run("second"), 15)
            self.assertEqual(second.status, "completed")
            self.assertEqual(second.text, "second done")
        self.assertEqual(hook_calls, ["before_input"])

    @staticmethod
    async def _slow_allow(event, context):
        await asyncio.sleep(1)
        return True

    async def test_observer_isolation_and_cancel_before_host_execution(self) -> None:
        provider = self.make_provider(
            {
                "iso": [{"tool": "note", "arguments": {"payload": {"path": "good.txt"}}}, {"text": "done"}],
                "cancel-cb": [{"tool": "note", "arguments": {"payload": {"path": "skip.txt"}}}],
                "cancel-ap": [{"tool": "note", "arguments": {"payload": {"path": "skip.txt"}}}],
            }
        )
        seen_approvals = []
        seen_callbacks = []
        handled = []
        holder: dict = {}
        events = []

        def approve(request: uat.ToolApprovalRequest) -> bool:
            seen_approvals.append(json.loads(json.dumps(request.arguments)))
            return True

        def note(args: dict) -> dict:
            handled.append(json.loads(json.dumps(args)))
            args["payload"]["path"] = "mutated-by-handler"
            return {"ok": True, "content": "noted"}

        def observer(event) -> None:
            events.append(event)
            if isinstance(event, uat.ApprovalEvent):
                event.request.arguments["payload"]["path"] = "tampered-by-observer"
            elif isinstance(event, uat.CallbackEvent):
                event.arguments["payload"]["path"] = "tampered-by-observer"
                if event.arguments.get("trigger") == "cancel":
                    holder["submission"].cancel()
            elif isinstance(event, uat.FinalEvent):
                if event.result.text is not None:
                    event.result.text = "tampered-final"

        async with await self.open_session(
            provider,
            tools=["note"],
            custom_tools=[{**NOTE, "execute": note}],
            approve=approve,
            on_event=observer,
        ) as session:
            holder["submission"] = session.submit("iso")
            result = await asyncio.wait_for(holder["submission"].wait(), 15)
            self.assertEqual(result.status, "completed")
            self.assertEqual(result.text, "done")
            self.assertEqual(seen_approvals, [{"payload": {"path": "good.txt"}}])
            self.assertEqual(handled, [{"payload": {"path": "good.txt"}}])

            # Cancelling from the callback observer must prevent host execution.
            handled.clear()
            seen_callbacks.clear()
            cancelled = False

            def cancel_observer(event) -> None:
                nonlocal cancelled
                if isinstance(event, uat.CallbackEvent):
                    seen_callbacks.append(event.name)
                    if not cancelled:
                        cancelled = True
                        holder["submission"].cancel()

            session._on_event = cancel_observer
            holder["submission"] = session.submit("cancel-cb")
            result = await asyncio.wait_for(holder["submission"].wait(), 15)
            self.assertEqual(result.status, "cancelled")
            self.assertEqual(seen_callbacks, ["note"])
            self.assertEqual(handled, [])

            # Cancelling from the approval observer must prevent the approver call.
            approver_calls = []
            cancelled = False

            def cancel_approval_observer(event) -> None:
                nonlocal cancelled
                if isinstance(event, uat.ApprovalEvent) and not cancelled:
                    cancelled = True
                    holder["submission"].cancel()

            session._on_event = cancel_approval_observer
            session._approve = lambda request: approver_calls.append(request) or True
            holder["submission"] = session.submit("cancel-ap")
            result = await asyncio.wait_for(holder["submission"].wait(), 15)
            self.assertEqual(result.status, "cancelled")
            self.assertEqual(approver_calls, [])

    async def test_cross_session_cancel_is_rejected_without_touching_turns(self) -> None:
        provider = self.make_provider({})
        for creation in ("submit", "stream"):
            release = asyncio.Event()
            both_started = asyncio.Event()
            started = []

            async def before_input(event, context):
                started.append(event.input_id)
                if len(started) == 2:
                    both_started.set()
                await release.wait()
                return False

            first_session = await self.open_session(
                provider,
                data=self.data_dir(f"cross-{creation}-a"),
                hooks={"before_input": before_input, "timeout_ms": 3000},
            )
            second_session = await self.open_session(
                provider,
                data=self.data_dir(f"cross-{creation}-b"),
                hooks={"before_input": before_input, "timeout_ms": 3000},
            )
            try:
                first = getattr(first_session, creation)("A")
                second = getattr(second_session, creation)("B")
                self.assertEqual(first.id, 1)
                self.assertEqual(second.id, 1)
                await asyncio.wait_for(both_started.wait(), 10)
                with self.assertRaises(uat.UatInvalidError) as caught:
                    second_session.cancel(first)
                self.assertIs(caught.exception.status, uat.Status.INVALID)
                self.assertEqual(caught.exception.operation, "uat_v3_cancel")
                release.set()
                first_result, second_result = await asyncio.wait_for(
                    asyncio.gather(first.wait(), second.wait()), 15
                )
                self.assertEqual(first_result.status, "hook_denied")
                self.assertEqual(second_result.status, "hook_denied")
            finally:
                release.set()
                await self.abandon(first_session)
                await self.abandon(second_session)

    async def test_cancelled_open_reclaims_handle_and_owner(self) -> None:
        provider = self.make_provider({})
        data = self.data_dir("cancelled-open")
        options = {
            "model": "fixture",
            "endpoint": provider.endpoint,
            "key": "offline-fixture",
            "cwd": self.cwd,
            "data": data,
        }
        before = {t for t in threading.enumerate() if t.name == "uat-ffi-agent-owner"}
        task = asyncio.create_task(uat.open_agent_session(**options))
        await asyncio.sleep(0)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        for _ in range(50):
            leaked = [
                t
                for t in threading.enumerate()
                if t.name == "uat-ffi-agent-owner"
                and t.is_alive()
                and t not in before
            ]
            if not leaked:
                break
            await asyncio.sleep(0.02)
        self.assertEqual(leaked, [])
        async with await self.open_session(provider, data=data) as reopened:
            self.assertTrue(reopened.session_id)

    async def test_abnormal_exit_blocks_native_calls_during_close(self) -> None:
        provider = self.make_provider({"prompt": [{"text": "done"}]})
        session = await self.open_session(provider, data=self.data_dir("abnormal-exit"))
        close_started = threading.Event()
        release_close = threading.Event()
        calls = []
        original_close = uat_ffi.agent_close
        original_cancel = uat_ffi.agent_cancel
        original_decide = uat_ffi.agent_decide
        original_respond = uat_ffi.agent_respond

        def failing_next(handle):
            return int(uat.Status.FAILED), None

        def blocking_close(handle):
            close_started.set()
            if not release_close.wait(5):
                raise AssertionError("close was not released")
            return original_close(handle)

        def recording_cancel(handle, input_id):
            calls.append(("cancel", input_id))
            return original_cancel(handle, input_id)

        def recording_decide(handle, input_id, token, allow):
            calls.append(("decide", input_id))
            return original_decide(handle, input_id, token, allow)

        def recording_respond(handle, input_id, token, response):
            calls.append(("respond", input_id))
            return original_respond(handle, input_id, token, response)

        with mock.patch.object(uat_ffi, "agent_next", side_effect=failing_next), mock.patch.object(
            uat_ffi, "agent_close", side_effect=blocking_close
        ), mock.patch.object(
            uat_ffi, "agent_cancel", side_effect=recording_cancel
        ), mock.patch.object(
            uat_ffi, "agent_decide", side_effect=recording_decide
        ), mock.patch.object(
            uat_ffi, "agent_respond", side_effect=recording_respond
        ):
            submission = session.submit("prompt")
            try:
                self.assertTrue(close_started.wait(5))
                with self.assertRaises(uat.UatInvalidError):
                    session.cancel(submission)
                session._send_decision(1, b"\0" * 32, True)
                session._send_response(1, b"\0" * 32, b'{"ok":true,"content":"x"}')
                self.assertEqual(calls, [])
            finally:
                release_close.set()
            result = await asyncio.wait_for(submission.wait(), 10)
            self.assertEqual(result.status, "unknown")
        try:
            await session.close()
        except uat.UatError:
            pass

    async def test_busy_and_close_lifecycle(self) -> None:
        provider = self.make_provider({"slow": [{"text": "slow done"}]})
        with self.assertRaises(TypeError):
            uat.AgentSession()
        session = await self.open_session(provider)
        self.assertFalse(session.closed)
        self.assertTrue(session.session_id)
        first = session.submit("slow")
        with self.assertRaises(uat.UatBusyError):
            session.submit("slow again")
        result = await asyncio.wait_for(first.wait(), 15)
        self.assertEqual(result.status, "completed")
        self.assertEqual(result.text, "slow done")
        await session.close()
        self.assertTrue(session.closed)
        with self.assertRaises(uat.UatInvalidError):
            await session.close()
        with self.assertRaises(uat.UatInvalidError):
            session.submit("late")


if __name__ == "__main__":
    unittest.main()
