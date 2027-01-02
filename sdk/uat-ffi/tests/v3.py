"""Linux: cargo build --locked && python3 tests/v3.py"""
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
        assert [tool['function']['name'] for tool in body.get('tools', [])] == opts.get('tools', [])
        last = body['messages'][-1]
        first = last['role'] == 'user'
        replay = mode == 'lag-live' and last.get('tool_call_id') == 'barrier'
        if mode == 'failure':
            self.send_error(400, 'request cancelled by provider')
            return
        if mode == 'image':
            assert self.headers['X-Client'] == 'fixture-client'
            assert 'fixture-system' in str(body['messages'][0]['content'])
            assert body.get('max_tokens', body.get('max_completion_tokens')) == 347
            before, image, after = last['content']
            assert before['text'] == 'image' and after['text'] == 'after'
            assert image['image_url']['url'] == 'data:image/png;base64,iVBORw0KGgo='
            delta, reason = {'content': mode}, 'stop'
        elif first or replay:
            assert not marker.exists()
            if replay:
                assert 'unknown model tool: edit' in str(last['content'])
                child.stdin.write('g')
                child.stdin.flush()
                end = time.monotonic() + 5
                while b'"gap"' not in os.pread(log.fileno(), 1000000, 0):
                    assert time.monotonic() < end
                    time.sleep(0.01)
            else:
                assert mode in str(last['content'])
            barrier = first and mode == 'lag-live'
            name = 'edit' if mode == 'unknown' or barrier else opts['tools'][0]
            args = {'path': marker.name, 'content': 'approved'}
            call = {'index': 0, 'id': 'barrier' if barrier else mode, 'type': 'function', 'function': {
                'name': name, 'arguments': json.dumps(args)}}
            delta, reason = {'tool_calls': [call]}, 'tool_calls'
            if mode == 'unread':
                delta['content'] = 'word ' * 60000
        else:
            assert last['role'] == 'tool' and last['tool_call_id'] == mode
            expected = {'deny': 'tool authorization denied: write', 'lag': 'tool authorization denied: write',
                        'lag-live': 'tool authorization denied: write', 'lag-host': 'recorded',
                        'allow': 'Wrote', 'unknown': 'unknown model tool: edit'}
            assert expected[mode] in str(last['content']), last
            assert marker.exists() == (mode == 'allow')
            delta, reason = {'content': mode}, 'stop'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        parts = [({'role': 'assistant', **delta}, None), ({}, reason)]
        if mode.startswith('lag') and first:
            parts = [({'content': 'word '}, None)] * (2048 if mode == 'lag-live' else 3072) + parts
        if replay:
            parts = [({'content': 'new '}, None)] * 1024 + parts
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
    exe = root / 'v3'
    subprocess.run(['cc', '-std=c11', '-Wall', '-Wextra', '-Werror', '-pthread', '-Iinclude',
                    'tests/v3.c', f'-L{lib}', f'-Wl,-rpath,{lib}', '-luat_ffi', '-o', exe], check=True)
    endpoint = f'http://127.0.0.1:{server.server_port}/v1'
    shutil.copy(lib / 'libuat_ffi.so', root)
    worker = root / 'uat-worker'
    worker.write_text(f'''#!/usr/bin/python3
import os, socket
peer = socket.socket(fileno=0)
peer.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 8192)
assert peer.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF) <= 16384
os.execl({str(lib / 'uat-worker')!r}, 'uat-worker')
''')
    worker.chmod(0o700)
    for case in ('image', 'queued', 'lag-live', 'lag-cancel', 'lag', 'lag-host', 'lag-close', 'sequence', 'unknown', 'close', 'unread'):
        cwd, data = root / case, root / (case + '-data')
        cwd.mkdir()
        marker = cwd / 'uat-approved.txt'
        modes = ['cancel', 'failure', 'deny', 'allow'] if case == 'sequence' else [case]
        opts = dict(model='fixture', endpoint=endpoint, key='offline', cwd=str(cwd), data=str(data), tools=['write'])
        if case == 'lag-host':
            opts['hooks'] = dict(before_model=True)
            opts.update(tools=['record'], custom_tools=[dict(name='record', description='Record a note', parameters={
                'type': 'object', 'properties': {'path': {'type': 'string'}, 'content': {'type': 'string'}},
                'required': ['path', 'content'], 'additionalProperties': False})])
        if case == 'sequence':
            for tools in (['code_exec'], ['mcp'], ['read', 'read']):
                subprocess.run([exe, json.dumps(dict(opts, tools=tools)), 'invalid'], check=True, timeout=5)
            assert not data.exists()
        if case == 'image':
            del opts['tools']
            opts.update(image_input=True, max_output_tokens=347, context_window=24000,
                        headers={'X-Client': 'fixture-client'}, system_prompt={'mode': 'replace', 'content': 'fixture-system'})
        with tempfile.TemporaryFile(mode='w+') as log, subprocess.Popen(
                [exe, json.dumps(opts), case], stdin=subprocess.PIPE, stdout=log, text=True,
                env={'LD_LIBRARY_PATH': tmp} if case.startswith('lag') else None) as child:
            try:
                for mode in modes:
                    server.handle_request()
                    if mode == 'lag-live':
                        server.handle_request()
                    if mode in ('deny', 'allow', 'unknown', 'lag-live'):
                        server.handle_request()
                if case in ('unread', 'lag', 'lag-host', 'lag-close', 'lag-cancel'):
                    db = sqlite3.connect(f'file:{data}/sessions.db?mode=ro', uri=True)
                    end = time.monotonic() + 5
                    while not db.execute("SELECT 1 FROM events WHERE kind='tool_call'").fetchone():
                        assert time.monotonic() < end
                        time.sleep(0.01)
                    db.close()
                    child.stdin.write('g')
                    child.stdin.flush()
                    if case in ('lag', 'lag-host'):
                        server.handle_request()
                child.wait(timeout=6)
                assert child.returncode == 0, child.returncode
                log.seek(0)
                output = log.read()
            finally:
                if child.poll() is None:
                    child.kill()
        assert sorted(cwd.iterdir()) == ([marker] if case == 'sequence' else [])
        if case == 'sequence':
            assert marker.read_text() == 'approved'
        events = []
        sequences = []
        gaps = 0
        durable_text = []
        for line in output.splitlines():
            if line.startswith('1 '):
                update = json.loads(line[2:])
                if update['update'] == 'persisted':
                    events.append(update['event']['kind'])
                    sequences.append(update['event']['sequence'])
                    if events[-1] == 'assistant_text':
                        durable_text.append(update['event']['text'])
                elif update['update'] == 'gap':
                    assert update['after'] == sequences[-1]
                    gaps += 1
                elif case.startswith('lag') and update['event']['kind'] == 'assistant_text' and durable_text:
                    remaining = ['new ', case] if case == 'lag-live' else [case]
                    assert update['event']['text'] in remaining[len(durable_text) - 1:], update
            elif line.startswith(('2 ', '3 ')):
                assert json.loads(line[2:]) == {'name': opts['tools'][0], 'arguments': {'path': marker.name, 'content': 'approved'}}
                events.append('approval' if line[0] == '2' else 'callback')
            elif line.startswith('4 '):
                hook = json.loads(line[2:])
                assert case == 'lag-host' and hook['hook'] == 'before_model'
                events.append('attempt' + str(hook['attempt']))
            else:
                assert events[-1] == 'turn_finished', events
                events.append(line)
        significant = [e for e in events if e in ('tool_call', 'approval', 'callback', 'tool_result', 'turn_finished', 'cancelled', 'failed') or e.startswith(('0 ', 'attempt'))]
        expected = []
        for mode in modes:
            if mode in ('unread', 'lag-close'):
                continue
            if mode == 'image':
                expected.extend(['turn_finished', '0 image'])
                continue
            if mode == 'failure':
                expected.extend(['turn_finished', 'failed'])
                continue
            if mode == 'lag-live':
                expected.extend(['tool_call', 'tool_result'])
            if mode == 'lag-host':
                expected.extend(['attempt1', 'tool_call', 'approval', 'callback', 'tool_result', 'attempt2', 'turn_finished', '0 lag-host'])
                continue
            expected.append('tool_call')
            if mode not in ('unknown', 'queued', 'lag-cancel'):
                expected.append('approval')
            if mode != 'close':
                cancelled = mode in ('cancel', 'queued', 'lag-cancel')
                expected.extend(['tool_result', 'turn_finished', 'cancelled' if cancelled else '0 ' + mode])
        assert significant == expected, significant
        if case == 'lag-live':
            assert [text.strip() for text in durable_text] == [('word ' * 2048).strip(), ('new ' * 1024).strip(), case]
        if case in ('lag', 'lag-host'):
            assert [text.strip() for text in durable_text] == [('word ' * 3072).strip(), case]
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
                send({'v3': dict(opts, data=str(data))})
                assert 'ReadyV3' in receive()
                send({'Input': {'id': 1, 'content': [{'type': 'text', 'text': 'unread'}]}})
                server.handle_request()
                if not paused:
                    while 'Request' not in (frame := receive()):
                        pass
                    assert frame['Request']['kind'] == 'Approval'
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

    worker.write_text('''#!/usr/bin/python3
import json, os, time
stream = os.fdopen(0, 'rb')
def receive():
    return json.loads(stream.read(int.from_bytes(stream.read(4), 'big')))
def send(frame):
    data = json.dumps(frame).encode()
    os.write(0, len(data).to_bytes(4, 'big') + data)
os.write(0, b'UAT/2\\n')
assert receive()['v3']
send({'ReadyV3':'fixture'})
assert receive()['Input']['id'] == 1
assert receive() == {'Cancel':1}
while True:
    send({'Update':{'id':1,'json':'{}'}})
    time.sleep(.05)
''')
    worker.chmod(0o700)
    start = time.monotonic()
    ticks = subprocess.check_output([exe, json.dumps(opts), 'flood'], timeout=6,
                                    env={'LD_LIBRARY_PATH': tmp}).count(b'tick')
    elapsed = time.monotonic() - start
    assert ticks >= 10 and 2.9 <= elapsed < 5, (ticks, elapsed)
    print(f'flood: {ticks} updates, UNKNOWN after {elapsed:.2f}s')
