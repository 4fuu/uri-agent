"""Linux C++ wrapper smoke test. Run after building sdk/uat-ffi."""
import json
import os
from pathlib import Path
import select
import signal
import sqlite3
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer

session_prompts = {
    "session": {"first": 1, "second": 2, "cancel": 3, "failure": 4, "after": 5, "resumed": 6},
    "session_close": {"session-close": 1},
    "session_fault": {"session-fault": 1},
    "session_destroy": {"destroy": 1},
    "session_move_assign": {"session-move-first": 1, "session-move-source": 1},
    "session_unknown": {"kill": 1},
}


class Provider(BaseHTTPRequestHandler):
    def handle_session(self, body):
        messages = body["messages"]
        last = messages[-1]
        assert last["role"] == "user"
        prompt = str(last["content"])
        db_path = data2 if prompt == "session-move-source" else data
        db = sqlite3.connect(f"file:{db_path}/sessions.db?mode=ro", uri=True)
        assert db.execute("SELECT count(*) FROM events WHERE kind='user'").fetchone() == (
            session_prompts[mode][prompt],
        )
        db.close()
        if prompt == "second":
            assert any(m["role"] == "assistant" and "answer-first" in str(m["content"]) for m in messages)
        if prompt == "resumed":
            assert any(m["role"] == "assistant" and "answer-after" in str(m["content"]) for m in messages)
        if prompt == "cancel":
            child.stdin.write(b"g")
            child.stdin.flush()
            self.connection.settimeout(10)
            assert self.connection.recv(1) == b""
            return
        if prompt in ("destroy", "session-close", "session-move-first"):
            child.stdin.write(b"d" if prompt == "session-move-first" else b"g")
            child.stdin.flush()
            self.connection.settimeout(10)
            assert self.connection.recv(1) == b""
            return
        if prompt == "failure":
            self.send_error(400, "cancelled")
            return
        if prompt == "kill":
            worker = (lib / "uat-worker").resolve()
            children = Path(f"/proc/{child.pid}/task/{child.pid}/children").read_text().split()
            targets = []
            for pid in children:
                try:
                    if Path(f"/proc/{pid}/exe").resolve() == worker and f"Tgid:\t{pid}\n" in Path(
                        f"/proc/{pid}/status"
                    ).read_text():
                        targets.append(int(pid))
                except FileNotFoundError:
                    pass
            target, = targets
            os.kill(target, signal.SIGKILL)
            return
        if prompt == "session-fault":
            db = sqlite3.connect(data / "sessions.db")
            db.execute("""CREATE TRIGGER no_finish BEFORE INSERT ON events
                          WHEN NEW.kind='turn_finished' BEGIN SELECT RAISE(ABORT,'no finish'); END""")
            db.close()
            child.stdin.write(b"g")
            child.stdin.flush()
            self.connection.settimeout(10)
            assert self.connection.recv(1) == b""
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for part, reason in [({"role": "assistant", "content": f"answer-{prompt}\0ok"}, None), ({}, "stop")]:
            choice = {"index": 0, "delta": part, "finish_reason": reason}
            event = {"id": "chatcmpl-test", "model": "fixture", "choices": [choice]}
            self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")

    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        assert self.headers["Authorization"] == "Bearer offline-fixture"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["model"] == "fixture" and body["stream"]
        tools = [t["function"]["name"] for t in body.get("tools", [])]
        assert tools == (["read"] if mode == "read" else [])
        if mode.startswith("session"):
            self.handle_session(body)
            return
        last = body["messages"][-1]
        if step == 0:
            assert last["role"] == "user" and mode in str(last["content"])
        if mode == "fault":
            db = sqlite3.connect(data / "sessions.db")
            db.execute("""CREATE TRIGGER no_finish BEFORE INSERT ON events
                          WHEN NEW.kind='turn_finished' BEGIN SELECT RAISE(ABORT,'no finish'); END""")
            db.close()
        if mode == "move_assign" and step == 0:
            child.stdin.write(b"d")
            child.stdin.flush()
            self.connection.settimeout(10)
            assert self.connection.recv(1) == b""
            return
        if mode in ("cancel", "close", "fault", "destroy"):
            child.stdin.write(b"g")
            child.stdin.flush()
            self.connection.settimeout(10)
            assert self.connection.recv(1) == b""
            return
        if mode == "failure":
            self.send_error(400, "the turn was cancelled")
            return
        if mode == "move_assign":
            assert last["role"] == "user" and "move_assign-source" in str(last["content"])
            delta, reason = {"content": "done\0ok"}, "stop"
        elif step == 0:
            call = {"index": 0, "id": "read1", "type": "function", "function": {
                "name": "read", "arguments": json.dumps({"path": "proof.txt"})}}
            delta, reason = {"tool_calls": [call]}, "tool_calls"
        else:
            assert last["role"] == "tool" and last["tool_call_id"] == "read1"
            if mode == "disabled":
                assert evidence not in str(body) and "unknown model tool: read" in str(last["content"])
            else:
                assert evidence in str(last["content"])
            delta, reason = {"content": "done\0ok"}, "stop"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for part, finish in [({"role": "assistant", **delta}, None), ({}, reason)]:
            choice = {"index": 0, "delta": part, "finish_reason": finish}
            event = {"id": "chatcmpl-test", "model": "fixture", "choices": [choice]}
            self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")


class Server(HTTPServer):
    def handle_error(self, request, client_address):
        raise

    def handle_timeout(self):
        raise TimeoutError("missing provider request")


tests = Path(__file__).resolve().parent
sdk_cpp = tests.parent
cpp_include = Path(os.environ.get("UAT_CPP_INCLUDE_DIR", sdk_cpp / "include"))
ffi_include = Path(os.environ.get("UAT_FFI_INCLUDE_DIR", sdk_cpp.parent / "uat-ffi" / "include"))
lib = Path(os.environ.get("UAT_FFI_LIB_DIR", sdk_cpp.parent / "uat-ffi" / "target" / "debug")).resolve()
cxx = os.environ.get("CXX", "g++")

with tempfile.TemporaryDirectory() as tmp, Server(("127.0.0.1", 0), Provider) as server:
    server.timeout = 10
    exe = Path(tmp) / "consumer"
    subprocess.run([cxx, "-std=c++17", "-pthread", "-Wall", "-Wextra", "-Werror",
                    "-I", str(cpp_include), "-I", str(ffi_include),
                    str(tests / "consumer.cpp"), f"-L{lib}", f"-Wl,-rpath,{lib}",
                    "-luat_ffi", "-o", exe], check=True)
    endpoint = f"http://127.0.0.1:{server.server_port}/v1"
    home = Path(tmp) / "home"
    home.mkdir()
    env = {k: str(home) for k in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "UAT_CONFIG_DIR")}
    for mode in ("read", "disabled", "cancel", "close", "fault", "failure", "destroy", "move_assign", "early",
                 "session", "session_close", "session_fault", "session_destroy", "session_move_assign",
                 "session_unknown"):
        cwd, data = Path(tmp) / mode, Path(tmp) / (mode + "-data")
        cwd.mkdir()
        data.mkdir()
        data.chmod(0o755)
        probe_cwd = Path(tmp) / (mode + "-nul-cwd")
        probe_data = Path(tmp) / (mode + "-nul-data")
        probe_cwd.mkdir()
        probe_cwd.chmod(0o755)
        probe_data.mkdir()
        probe_data.chmod(0o755)
        data2 = Path(tmp) / (mode + "-data2")
        if mode in ("move_assign", "session_move_assign"):
            data2.mkdir()
            data2.chmod(0o755)
        evidence = os.urandom(12).hex()
        (cwd / "proof.txt").write_text(evidence)
        with subprocess.Popen([exe, endpoint, cwd, data, mode, probe_cwd, probe_data, data2],
                              env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
            try:
                requests = {
                    "read": 2, "disabled": 2, "early": 0, "move_assign": 2,
                    "session": 6, "session_close": 1, "session_fault": 1, "session_destroy": 1,
                    "session_move_assign": 2, "session_unknown": 1,
                }.get(mode, 1)
                for step in range(requests):
                    server.handle_request()
                assert select.select([child.stdout], [], [], 10)[0]
                assert child.stdout.readline() == b"closed\n"
                assert probe_cwd.stat().st_mode & 0o777 == 0o755 and not list(probe_cwd.iterdir())
                assert probe_data.stat().st_mode & 0o777 == 0o755 and not list(probe_data.iterdir())
                db = sqlite3.connect(f"file:{data}/sessions.db?mode=ro", uri=True)
                events = [r[0] for r in db.execute("SELECT kind FROM events ORDER BY sequence")]
                if mode == "session":
                    assert events[-1] == "turn_finished" and events.count("turn_finished") == 6, events
                    assert events.count("user") == 6, events
                    assert db.execute("SELECT count(*) FROM sessions").fetchone() == (1,)
                    assert not data2.exists()
                if mode == "session_unknown":
                    assert "user" in events and events.count("turn_finished") == 0, events
                    assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
                db.close()
                if mode in ("fault", "session_fault"):
                    assert "user" in events and "turn_finished" not in events and "error" not in events
                elif mode in ("session", "session_unknown"):
                    pass
                elif mode != "early" or "user" in events:
                    assert events[-1] == "turn_finished" and events.count("turn_finished") == 1, events
                if mode in ("read", "disabled"):
                    assert events.count("tool_call") == events.count("tool_result") == 1
                if mode in ("move_assign", "session_move_assign"):
                    db2 = sqlite3.connect(f"file:{data2}/sessions.db?mode=ro", uri=True)
                    events2 = [r[0] for r in db2.execute("SELECT kind FROM events ORDER BY sequence")]
                    db2.close()
                    assert events2[-1] == "turn_finished" and events2.count("turn_finished") == 1, events2
                    assert data2.stat().st_mode & 0o777 == 0o700 and (data2 / "sessions.key").is_file()
                assert data.stat().st_mode & 0o777 == 0o700 and (data / "sessions.key").is_file()
                assert not list(home.iterdir()) and not (data / "config").exists()
                assert child.communicate(b"q", timeout=5)[0] == b"" and child.returncode == 0
                print(mode, "passed:", events)
            finally:
                if child.poll() is None:
                    child.kill()
