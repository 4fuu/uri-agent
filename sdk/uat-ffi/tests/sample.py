"""Linux: cargo build --locked --features agent-sample && python3 tests/sample.py"""
import fcntl
import json
import os
from pathlib import Path
import select
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import termios
import time
from http.server import BaseHTTPRequestHandler, HTTPServer


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert [tool['function']['name'] for tool in body['tools']] == ['create_marker']
        last = body['messages'][-1]
        if last['role'] == 'user':
            assert mode in str(last['content']) and not marker.exists()
            name = 'write' if mode == 'unknown' else 'create_marker'
            args = {'path': 'other', 'content': 'bad'} if mode in ('unknown', 'invalid') else {}
            call = {'index': 0, 'id': mode, 'type': 'function', 'function': {
                'name': name, 'arguments': json.dumps(args)}}
            delta, reason = {'tool_calls': [call]}, 'tool_calls'
            if mode == 'unread':
                delta['content'] = 'word ' * 60000
        else:
            assert last['role'] == 'tool' and last['tool_call_id'] == mode
            expected = {'deny': 'denied by host', 'lag': 'denied by host', 'allow': 'marker created',
                        'unknown': 'unknown model tool: write', 'invalid': 'no arguments allowed'}
            assert expected[mode] in str(last['content']), last
            assert marker.exists() == (mode == 'allow')
            delta, reason = {'content': mode}, 'stop'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        parts = [({'role': 'assistant', **delta}, None), ({}, reason)]
        if mode.startswith('lag') and last['role'] == 'user':
            parts = [({'content': 'word '}, None)] * 3072 + parts
        for part, finish in parts:
            choice = {'index': 0, 'delta': part, 'finish_reason': finish}
            event = {'id': 'test', 'model': 'fixture', 'choices': [choice]}
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


class Server(HTTPServer):
    def handle_error(self, request, address):
        raise

    def handle_timeout(self):
        raise TimeoutError('missing model request')


with tempfile.TemporaryDirectory() as tmp, Server(('127.0.0.1', 0), Provider) as server:
    server.timeout = 8
    root = Path(tmp)
    lib = Path(os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug'
    exe = root / 'sample'
    subprocess.run(['cc', '-std=c11', '-Wall', '-Wextra', '-Werror', '-pthread', '-Iinclude',
                    'tests/sample.c', f'-L{lib}', f'-Wl,-rpath,{lib}', '-luat_ffi', '-o', exe], check=True)
    endpoint = f'http://127.0.0.1:{server.server_port}/v1'
    for case in ('queued', 'lag-cancel', 'lag', 'lag-close', 'sequence', 'unknown', 'invalid', 'close', 'unread'):
        cwd, data = root / case, root / (case + '-data')
        cwd.mkdir()
        marker = cwd / 'uat-approved.txt'
        modes = ['cancel', 'deny', 'allow'] if case == 'sequence' else [case]
        with tempfile.TemporaryFile(mode='w+') as log, subprocess.Popen(
                [exe, endpoint, cwd, data, case], stdin=subprocess.PIPE, stdout=log, text=True) as child:
            try:
                for mode in modes:
                    server.handle_request()
                    if mode not in ('close', 'cancel', 'unread', 'queued') and not mode.startswith('lag'):
                        server.handle_request()
                if case == 'unread' or case.startswith('lag'):
                    db = sqlite3.connect(f'file:{data}/sessions.db?mode=ro', uri=True)
                    end = time.monotonic() + 5
                    while not db.execute("SELECT 1 FROM events WHERE kind='tool_call'").fetchone():
                        assert time.monotonic() < end
                        time.sleep(0.01)
                    db.close()
                    child.stdin.write('g')
                    child.stdin.flush()
                    if case == 'lag':
                        server.handle_request()
                child.wait(timeout=6)
                assert child.returncode == 0, child.returncode
                log.seek(0)
                output = log.read()
            finally:
                if child.poll() is None:
                    child.kill()
        assert sorted(cwd.iterdir()) == ([marker] if case == 'sequence' else [])
        events = []
        sequences = []
        gaps = 0
        for line in output.splitlines():
            if line.startswith('1 '):
                update = json.loads(line[2:])
                if update['update'] == 'persisted':
                    events.append(update['event']['kind'])
                    sequences.append(update['event']['sequence'])
                elif update['update'] == 'gap':
                    assert update['after'] == sequences[-1]
                    gaps += 1
            elif line.startswith('2 '):
                assert json.loads(line[2:]) == {'tool': 'create_marker', 'arguments': {}, 'path': marker.name}
                events.append('approval')
            else:
                assert events[-1] == 'turn_finished', events
                events.append(line)
        significant = [e for e in events if e in ('tool_call', 'approval', 'tool_result', 'turn_finished', 'cancelled') or e.startswith('0 ')]
        expected = []
        for mode in modes:
            if mode in ('unread', 'lag-close'):
                continue
            expected.append('tool_call')
            if mode not in ('unknown', 'invalid', 'queued', 'lag-cancel'):
                expected.append('approval')
            if mode != 'close':
                cancelled = mode in ('cancel', 'queued', 'lag-cancel')
                expected.extend(['tool_result', 'turn_finished', 'cancelled' if cancelled else '0 ' + mode])
        assert significant == expected, significant
        if case.startswith('lag'):
            db = sqlite3.connect(f'file:{data}/sessions.db?mode=ro', uri=True)
            rows = db.execute('SELECT sequence,kind FROM events ORDER BY sequence').fetchall()
            db.close()
            assert rows[-1][1] == 'turn_finished' and sum(k == 'turn_finished' for _, k in rows) == 1
            if case != 'lag-close':
                assert gaps and sequences == [n for n, k in rows if k not in ('session_created', 'session_context')], (gaps, sequences, rows)
        print(case, significant, 'marker:', marker.exists(), 'gaps:', gaps)

    for paused in (False, True):
        mode = 'unread'
        data = root / f'pressure-{paused}'
        host, peer = socket.socketpair()
        peer.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 8192)
        capacity = peer.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)
        host.settimeout(5)
        with host, peer, subprocess.Popen([lib / 'uat-worker'], stdin=peer) as proc:
            stream = host.makefile('rb')

            def send(value):
                raw = json.dumps(value).encode()
                host.sendall(len(raw).to_bytes(4, 'big') + raw)

            def receive():
                return json.loads(stream.read(int.from_bytes(stream.read(4), 'big')))

            try:
                assert stream.read(6) == b'UAT/2\n'
                send(dict(model='fixture', endpoint=endpoint, key='offline', cwd=str(cwd), data=str(data),
                          resume=None, persistent=True, read=False, sample=True))
                assert 'ReadyV3' in receive()
                send({'Submit': {'id': 1, 'prompt': 'unread'}})
                server.handle_request()
                if not paused:
                    while 'Approval' not in receive():
                        pass
                else:
                    db = sqlite3.connect(f'file:{data}/sessions.db?mode=ro', uri=True)
                    end = time.monotonic() + 5
                    while not db.execute("SELECT 1 FROM events WHERE kind='tool_call'").fetchone():
                        assert time.monotonic() < end
                        time.sleep(0.01)
                    while select.select([], [peer], [], 0)[1]:
                        assert time.monotonic() < end
                        time.sleep(0.01)
                    queued = int.from_bytes(fcntl.ioctl(host, termios.FIONREAD, bytes(4)), sys.byteorder)
                    assert 1000 < queued <= capacity < 300000, (queued, capacity)
                send({'Cancel': 1})
                if paused:
                    end = time.monotonic() + 3
                    while not db.execute("SELECT 1 FROM events WHERE kind='turn_finished'").fetchone():
                        assert time.monotonic() < end
                        time.sleep(0.01)
                    db.close()
                    print(f'paused: {queued} bytes queued, capacity {capacity}, durable cancellation before read')
                while 'Settled' not in (reply := receive()):
                    pass
                assert reply['Settled']['result'] == {'Err': 3} and not marker.exists()
                send('Close')
                assert receive() == 'Closed' and proc.wait(timeout=3) == 0
            finally:
                stream.close()
                if proc.poll() is None:
                    proc.kill()

    shutil.copy(lib / 'libuat_ffi.so', root)
    worker = root / 'uat-worker'
    worker.write_text('''#!/usr/bin/python3
import json, os, time
stream = os.fdopen(0, 'rb')
def receive():
    return json.loads(stream.read(int.from_bytes(stream.read(4), 'big')))
def send(frame):
    data = json.dumps(frame).encode()
    os.write(0, len(data).to_bytes(4, 'big') + data)
os.write(0, b'UAT/2\\n')
assert receive()['sample']
send({'ReadyV3':'fixture'})
assert receive()['Submit']['id'] == 1
assert receive() == {'Cancel':1}
while True:
    send({'Update':{'id':1,'json':'{}'}})
    time.sleep(.05)
''')
    worker.chmod(0o700)
    start = time.monotonic()
    ticks = subprocess.check_output([exe, endpoint, cwd, data, 'flood'], timeout=6,
                                    env={'LD_LIBRARY_PATH': tmp}).count(b'tick')
    elapsed = time.monotonic() - start
    assert ticks >= 10 and 2.9 <= elapsed < 5, (ticks, elapsed)
    print(f'flood: {ticks} updates, UNKNOWN after {elapsed:.2f}s')
