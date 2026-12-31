"""Loopback Chat Completions fixture for the Python SDK tests."""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import threading
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Callable, List, Optional


def worker_child_pids() -> List[int]:
    if sys.platform != "linux":
        import psutil
        return sorted(p.pid for p in psutil.Process().children() if p.name() in {"uat-worker", "uat-worker.exe"})
    pids: List[int] = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            stat = Path(f"/proc/{entry}/stat").read_text()
            comm = Path(f"/proc/{entry}/comm").read_text().strip()
        except OSError:
            continue
        rest = stat.rpartition(")")[2].split()
        if len(rest) > 1 and int(rest[1]) == os.getpid() and comm == "uat-worker":
            pids.append(int(entry))
    return sorted(pids)


class Scenario:
    def __init__(
        self,
        mode: str,
        *,
        cwd: Path,
        data: Path,
        evidence: str,
        planner: Optional[Callable[[int, dict[str, Any], "Scenario"], dict[str, Any]]] = None,
        model_name: str = "fixture",
        api_key: str = "offline-fixture",
    ) -> None:
        self.mode = mode
        self.cwd = cwd
        self.data = data
        self.evidence = evidence
        self.planner = planner
        self.model_name = model_name
        self.api_key = api_key
        self.lock = threading.Lock()
        self.errors: List[str] = []
        self.requests: List[Any] = []
        self.request_seen = threading.Event()
        self.release = threading.Event()
        self.response_sent = threading.Event()

    def fail(self, condition: bool, message: str) -> None:
        if not condition:
            with self.lock:
                self.errors.append(message)

    def record_error(self, message: str) -> None:
        with self.lock:
            self.errors.append(message)

    def check(self) -> None:
        with self.lock:
            errors = list(self.errors)
        if errors:
            raise AssertionError("fixture provider errors: " + "; ".join(errors))


class _Handler(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: Any) -> None:
        pass

    def _fail(self, scenario: Scenario, condition: bool, message: str) -> None:
        scenario.fail(condition, message)

    def _send_sse(self, scenario: Scenario, delta: dict[str, Any], reason: str) -> None:
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for part, finish in [({"role": "assistant", **delta}, None), ({}, reason)]:
                choice = {"index": 0, "delta": part, "finish_reason": finish}
                event = {"id": "chatcmpl-test", "model": "fixture", "choices": [choice]}
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except OSError as exc:
            scenario.record_error(f"SSE write failed: {exc!r}")

    def _validate_request(
        self, scenario: Scenario, body: dict[str, Any], expected_tools: List[str]
    ) -> None:
        self._fail(scenario, self.path == "/v1/chat/completions", f"path {self.path}")
        self._fail(
            scenario,
            self.headers.get("Authorization") == "Bearer offline-fixture",
            "unexpected Authorization header",
        )
        self._fail(scenario, body.get("model") == "fixture", f"model {body.get('model')}")
        self._fail(scenario, body.get("stream") is True, "stream was not enabled")
        tools = [item["function"]["name"] for item in body.get("tools", [])]
        self._fail(
            scenario, tools == expected_tools, f"tools {tools!r} != {expected_tools!r}"
        )

    def _tool_turn(self, scenario: Scenario, body: dict[str, Any]) -> None:
        expected_tools = ["read"] if scenario.mode == "tool" else []
        self._validate_request(scenario, body, expected_tools)
        last = body["messages"][-1]
        if last.get("role") == "tool":
            self._fail(
                scenario,
                last.get("tool_call_id") == "read1",
                f"tool_call_id {last.get('tool_call_id')!r}",
            )
            content = str(last.get("content"))
            if scenario.mode == "tool":
                self._fail(
                    scenario,
                    scenario.evidence in content,
                    "read result did not contain file evidence",
                )
            else:
                self._fail(
                    scenario,
                    scenario.evidence not in content,
                    "disabled tool leaked file evidence",
                )
                self._fail(
                    scenario,
                    "unknown model tool: read" in content,
                    f"disabled tool result was {content!r}",
                )
            self._send_sse(scenario, {"content": "done\0ok"}, "stop")
        else:
            self._fail(scenario, last.get("role") == "user", f"role {last.get('role')}")
            self._fail(
                scenario,
                isinstance(last.get("content"), str) and bool(last.get("content")),
                "user prompt was empty",
            )
            call = {
                "index": 0,
                "id": "read1",
                "type": "function",
                "function": {
                    "name": "read",
                    "arguments": json.dumps({"path": "proof.txt"}),
                },
            }
            self._send_sse(scenario, {"tool_calls": [call]}, "tool_calls")

    def _planned_turn(self, scenario: Scenario, body: dict[str, Any]) -> None:
        self._fail(
            scenario,
            self.path == "/v1/chat/completions",
            f"path {self.path}",
        )
        self._fail(
            scenario,
            self.headers.get("Authorization") == f"Bearer {scenario.api_key}",
            "unexpected Authorization header",
        )
        self._fail(
            scenario,
            body.get("model") == scenario.model_name,
            f"model {body.get('model')!r}",
        )
        self._fail(
            scenario,
            body.get("stream") is True,
            "stream was not enabled",
        )
        tools = [item["function"]["name"] for item in body.get("tools", [])]
        self._fail(
            scenario,
            tools in ([], ["read"]),
            f"unexpected tools {tools!r}",
        )
        action = scenario.planner(len(scenario.requests), body, scenario)  # type: ignore[misc]
        kind = action["kind"]
        scenario.request_seen.set()
        if kind == "text":
            self._send_sse(scenario, {"content": action["text"]}, "stop")
            scenario.response_sent.set()
            return
        if kind == "race":
            self._send_tolerant_sse(scenario, action["text"])
            scenario.response_sent.set()
            return
        if kind == "read":
            last = body["messages"][-1]
            if last.get("role") == "tool":
                content = str(last.get("content"))
                if action.get("private_blocked"):
                    self._fail(
                        scenario,
                        "private session file" in content,
                        f"expected private session file refusal, got {content!r}",
                    )
                    self._fail(
                        scenario,
                        "SQLite format 3" not in content,
                        "private database bytes leaked into tool result",
                    )
                else:
                    self._fail(
                        scenario,
                        action.get("expect", "") in content,
                        f"read result {content!r} missing {action.get('expect')!r}",
                    )
                self._send_sse(scenario, {"content": action["then"]}, "stop")
                scenario.response_sent.set()
            else:
                call_id = f"call-{len(scenario.requests)}"
                call = {
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": json.dumps({"path": action["path"]}),
                    },
                }
                self._send_sse(scenario, {"tool_calls": [call]}, "tool_calls")
                scenario.response_sent.set()
            return
        if kind == "error":
            self.send_error(int(action.get("status", 400)), action.get("message", "cancelled"))
            scenario.response_sent.set()
            return
        if kind == "gated":
            scenario.release.wait(10)
            if action.get("tolerant"):
                self._send_tolerant_sse(scenario, action["text"])
            else:
                self._send_sse(scenario, {"content": action["text"]}, "stop")
            scenario.response_sent.set()
            return
        if kind == "stall":
            scenario.release.wait(10)
            return
        if kind == "kill":
            targets = worker_child_pids()
            for child in targets:
                try:
                    os.kill(child, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            self._fail(scenario, len(targets) == 1, f"expected one worker child, found {targets}")
            return
        scenario.fail(False, f"unknown planner action {kind!r}")
        self.send_error(500, "unknown planner action")

    def _send_tolerant_sse(self, scenario: Scenario, text: str) -> None:
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for part, finish in [
                ({"role": "assistant", "content": text}, None),
                ({}, "stop"),
            ]:
                choice = {"index": 0, "delta": part, "finish_reason": finish}
                event = {"id": "chatcmpl-test", "model": "fixture", "choices": [choice]}
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except OSError:
            pass

    def do_POST(self) -> None:
        scenario: Scenario = self.server.scenario  # type: ignore[attr-defined]
        try:
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length))
            with scenario.lock:
                scenario.requests.append(body)

            if scenario.planner is not None:
                self._planned_turn(scenario, body)
                return

            if scenario.mode == "fault_close":
                installed = subprocess.run(
                    [
                        sys.executable,
                        str(Path(__file__).with_name("db_tool.py")),
                        "install-trigger",
                        str(scenario.data / "sessions.db"),
                    ],
                    capture_output=True,
                    text=True,
                )
                if installed.returncode != 0:
                    scenario.record_error(
                        f"install-trigger failed: {installed.stderr or installed.stdout}"
                    )
                scenario.request_seen.set()
                scenario.release.wait(10)
                return

            if scenario.mode in ("stall", "gated_simple"):
                self._validate_request(scenario, body, [])
                scenario.request_seen.set()
                if scenario.mode == "stall":
                    scenario.release.wait(10)
                    return
                scenario.release.wait(10)
                self._send_sse(scenario, {"content": "dropped-waiter\0ok"}, "stop")
                scenario.response_sent.set()
                return

            if scenario.mode == "failure":
                scenario.request_seen.set()
                self.send_error(400, "the turn was cancelled")
                return

            if scenario.mode in ("tool", "tool_disabled"):
                scenario.request_seen.set()
                self._tool_turn(scenario, body)
                scenario.response_sent.set()
                return

            scenario.request_seen.set()
            scenario.record_error(f"unknown scenario mode {scenario.mode!r}")
            self.send_error(500, "unknown scenario")
        except Exception as exc:
            scenario.record_error(f"handler exception: {exc!r}\n{traceback.format_exc()}")
            try:
                self.send_error(500, "fixture error")
            except Exception:
                pass


class _Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request: Any, client_address: Any) -> None:
        self.scenario.record_error(  # type: ignore[attr-defined]
            f"server error for {client_address}: {traceback.format_exc()}"
        )


class FixtureServer:
    def __init__(self, scenario: Scenario) -> None:
        self.scenario = scenario
        self.httpd = _Server(("127.0.0.1", 0), _Handler)
        self.httpd.scenario = scenario  # type: ignore[attr-defined]
        self.thread = threading.Thread(
            target=self.httpd.serve_forever,
            kwargs={"poll_interval": 0.02},
            name="uat-test-provider",
            daemon=True,
        )
        self.thread.start()
        self.endpoint = f"http://127.0.0.1:{self.httpd.server_port}/v1"

    def close(self) -> None:
        self.scenario.release.set()
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)
