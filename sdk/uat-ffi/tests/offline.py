"""Linux C ABI smoke test. Run after cargo build from the package directory."""
import json
import os
from pathlib import Path
import select
import sqlite3
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        assert self.headers["Authorization"] == "Bearer offline-fixture"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["model"] == "fixture" and body["stream"]
        tools = [t["function"]["name"] for t in body.get("tools", [])]
        assert tools == (["read"] if mode == "read" else [])
        last = body["messages"][-1]
        if step == 0:
            assert last["role"] == "user" and mode in str(last["content"])
        if mode == "fault":
            db = sqlite3.connect(data / "sessions.db")
            db.execute("""CREATE TRIGGER no_finish BEFORE INSERT ON events
                          WHEN NEW.kind='turn_finished' BEGIN SELECT RAISE(ABORT,'no finish'); END""")
            db.close()
        if mode in ("cancel", "close", "fault"):
            child.stdin.write(b"g")
            child.stdin.flush()
            self.connection.settimeout(10)
            assert self.connection.recv(1) == b""
            return
        if mode == "failure":
            self.send_error(400, "the turn was cancelled")
            return
        if step == 0:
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


with tempfile.TemporaryDirectory() as tmp, Server(("127.0.0.1", 0), Provider) as server:
    server.timeout = 10
    lib = Path(os.environ.get("CARGO_TARGET_DIR", "target")).resolve() / "debug"
    exe = Path(tmp) / "consumer"
    subprocess.run(["cc", "-std=c11", "-pthread", "-Wall", "-Wextra", "-Werror", "-Iinclude",
                    "tests/consumer.c", f"-L{lib}", f"-Wl,-rpath,{lib}", "-luat_ffi", "-o", exe], check=True)
    endpoint = f"http://127.0.0.1:{server.server_port}/v1"
    home = Path(tmp) / "home"
    home.mkdir()
    env = {k: str(home) for k in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "UAT_CONFIG_DIR")}
    for mode in ("read", "disabled", "cancel", "close", "fault", "failure", "early"):
        cwd, data = Path(tmp) / mode, Path(tmp) / (mode + "-data")
        cwd.mkdir()
        data.mkdir()
        data.chmod(0o755)
        evidence = os.urandom(12).hex()
        (cwd / "proof.txt").write_text(evidence)
        with subprocess.Popen([exe, endpoint, cwd, data, mode], env=env,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
            try:
                requests = {"read": 2, "disabled": 2, "early": 0}.get(mode, 1)
                for step in range(requests):
                    server.handle_request()
                assert select.select([child.stdout], [], [], 10)[0]
                assert child.stdout.readline() == b"closed\n"
                db = sqlite3.connect(f"file:{data}/sessions.db?mode=ro", uri=True)
                events = [r[0] for r in db.execute("SELECT kind FROM events ORDER BY sequence")]
                db.close()
                if mode == "fault":
                    assert "user" in events and "turn_finished" not in events and "error" not in events
                elif mode != "early" or "user" in events:
                    assert events[-1] == "turn_finished" and events.count("turn_finished") == 1, events
                if mode in ("read", "disabled"):
                    assert events.count("tool_call") == events.count("tool_result") == 1
                assert data.stat().st_mode & 0o777 == 0o700 and (data / "sessions.key").is_file()
                assert not list(home.iterdir()) and not (data / "config").exists()
                assert child.communicate(b"q", timeout=5)[0] == b"" and child.returncode == 0
                print(mode, "passed:", events)
            finally:
                if child.poll() is None:
                    child.kill()
