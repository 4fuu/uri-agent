"""Run from sdk/uat-ffi. Python loads the ABI and inspects the same live WAL."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer

sys.path.insert(0, str(Path('../python').resolve()))
from uat import _ffi

os.environ.setdefault('UAT_FFI_LIBRARY', str(Path(os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug/libuat_ffi.so'))


def locked(path):
    # A different PID must be unable to take SQLite's dead-man switch exclusively.
    check = subprocess.run([sys.executable, '-c', '''
import fcntl, sys
with open(sys.argv[1], 'r+b') as f:
    try:
        fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, 1, 128)
    except BlockingIOError:
        sys.exit(10)
''', path])
    assert check.returncode in (0, 10)
    return check.returncode == 10


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        last = body['messages'][-1]
        if last['role'] == 'user':
            assert locked(shm)
            if mode == 'host':
                db = sqlite3.connect(f'file:{path}?mode=ro', uri=True)
                assert db.execute("SELECT count(*) FROM events WHERE kind='user'").fetchone() == (1,)
                db.close()
                assert locked(shm), 'host read dropped live WAL lock'
                target = 'normal'
            elif mode == 'absolute':
                target = str(path)
            elif mode == 'hardlink':
                target = 'linked'
                os.link(data / 'sessions.key', cwd / target)
            else:
                target = str(cwd / 'alias')
                (cwd / 'alias').symlink_to(shm)
            call = {'index': 0, 'id': 'r', 'type': 'function', 'function': {
                'name': 'read', 'arguments': json.dumps({'path': target})}}
            delta, reason = {'tool_calls': [call]}, 'tool_calls'
        else:
            assert last['role'] == 'tool'
            assert locked(shm), 'read tool dropped live WAL lock'
            assert ('proof' if mode == 'host' else 'private session file') in str(last['content'])
            delta, reason = {'content': 'done\0ok'}, 'stop'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for part, finish in [({'role': 'assistant', **delta}, None), ({}, reason)]:
            choice = {'index': 0, 'delta': part, 'finish_reason': finish}
            event = {'id': 'test', 'model': 'fixture', 'choices': [choice]}
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


class Server(HTTPServer):
    def handle_error(self, request, client_address):
        raise

    def handle_timeout(self):
        raise TimeoutError('missing provider request')


for mode in sys.argv[1:] or ('host', 'alias', 'absolute', 'hardlink'):
    with tempfile.TemporaryDirectory() as tmp, Server(('127.0.0.1', 0), Provider) as server:
        server.timeout = 10
        cwd, data = Path(tmp) / 'cwd', Path(tmp) / 'data'
        cwd.mkdir()
        (cwd / 'normal').write_text('proof')
        path, shm = data / 'sessions.db', data / 'sessions.db-shm'
        endpoint = f'http://127.0.0.1:{server.server_port}/v1'.encode()
        status, handle = _ffi.start(b'fixture', endpoint, b'offline-fixture', bytes(cwd), bytes(data), b'test', 1)
        assert status == 0 and handle
        try:
            server.handle_request()
            server.handle_request()
            assert _ffi.wait(handle) == (0, b'done\0ok')
            db = sqlite3.connect(f'file:{path}?mode=ro', uri=True)
            assert db.execute("SELECT count(*) FROM events WHERE kind='turn_finished'").fetchone() == (1,)
            db.close()
        finally:
            assert _ffi.close(handle) == 0
        db = sqlite3.connect(path)
        assert db.execute('PRAGMA integrity_check').fetchall() == [('ok',)]
        row, = db.execute("SELECT payload_json FROM events WHERE kind='assistant_text'")
        assert json.loads(row[0])['text'] == 'done\0ok'
        db.close()
        print(mode, 'passed')
