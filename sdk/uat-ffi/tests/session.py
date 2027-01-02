"""Run from sdk/uat-ffi. One host loads the v2 ABI and its own SQLite."""
import ctypes as c
import json
import os
from pathlib import Path
import signal
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, HTTPServer


class Options(c.Structure):
    _fields_ = [(name, c.c_char_p) for name in ('model', 'endpoint', 'key', 'cwd', 'data', 'resume')] + [('tools', c.c_uint32)]


build = Path(os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug'
lib = c.CDLL(str(build / 'libuat_ffi.so'))
ptr, number = c.c_void_p, c.c_uint64
lib.uat_v2_open.argtypes = [c.POINTER(Options), c.POINTER(ptr), c.POINTER(c.c_char_p)]
lib.uat_v2_submit.argtypes = [ptr, c.c_char_p, c.POINTER(number)]
lib.uat_v2_wait.argtypes = [ptr, number, c.POINTER(ptr), c.POINTER(c.c_size_t)]
lib.uat_v2_cancel.argtypes = [ptr, number]
lib.uat_v2_close.argtypes = [ptr]
lib.uat_v2_free.argtypes = [ptr, c.c_size_t]
lib.uat_v2_free.restype = None
lib.uat_v3_free.argtypes = [ptr, c.c_size_t]
lib.uat_v3_free.restype = None
OK, INVALID, FAILED, CANCELLED, BUSY, UNKNOWN = range(6)


def archive_and_restore(sid):
    for op in ('archive', 'restore'):
        request = dict(cwd=str(cwd), data=str(data), command=dict(op=op, session_id=sid.decode()))
        buf, size = ptr(), c.c_size_t()
        assert lib.uat_v3_manage(json.dumps(request).encode(), c.byref(buf), c.byref(size)) == OK
        lib.uat_v3_free(buf, size)


def connect(resume=None, *, model=b'fixture', url=None, project=None, tools=0, fail=False):
    options = Options(model, url or endpoint, b'offline', bytes(project or cwd), bytes(data), resume, tools)
    h, name = ptr(), c.c_char_p()
    status = lib.uat_v2_open(options, h, name)
    if fail:
        assert status == FAILED and not h and not name.value, (status, name.value)
    else:
        assert status == OK and h and name.value and (not resume or name.value == resume), status
        return h, name.value


def submit(prompt):
    ident = number()
    return lib.uat_v2_submit(handle, prompt, ident), ident.value


def wait(ident):
    buf, size = ptr(), c.c_size_t()
    status = lib.uat_v2_wait(handle, ident, buf, size)
    if status != OK:
        assert not buf and not size.value
        return status, None
    owned.append((buf, size))
    return status, c.string_at(buf, size.value)


class Server(HTTPServer):
    def handle_error(self, request, address):
        raise

    def handle_timeout(self):
        raise TimeoutError('missing provider request')


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        messages = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages']
        assert prompt in str(messages[-1]['content']), messages[-1]
        if prompt != 'first':
            assert any(m['role'] == 'assistant' and 'answer-first' in str(m['content']) for m in messages)
        db = sqlite3.connect(f'file:{data}/sessions.db?mode=ro', uri=True)
        assert db.execute("SELECT count(*) FROM events WHERE kind='user'").fetchone() == (count,)
        db.close()
        if prompt == 'kill':
            children = Path(f'/proc/self/task/{os.getpid()}/children').read_text().split()
            pid, = [int(i) for i in children if Path(f'/proc/{i}/exe').resolve() == build / 'uat-worker'
                    and f'Tgid:\t{i}\n' in Path(f'/proc/{i}/status').read_text()]
            os.kill(pid, signal.SIGKILL)
            return
        if prompt == 'cancel':
            assert lib.uat_v2_cancel(handle, ident) == OK
            self.connection.settimeout(5)
            assert self.connection.recv(1) == b''
            return
        if prompt == 'failure':
            self.send_error(400, 'cancelled')
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for delta, finish in [({'role': 'assistant', 'content': 'answer-' + prompt}, None), ({}, 'stop')]:
            choice = {'index': 0, 'delta': delta, 'finish_reason': finish}
            event = {'id': 'test', 'model': 'fixture', 'choices': [choice]}
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


with tempfile.TemporaryDirectory() as tmp, Server(('127.0.0.1', 0), Provider) as server, ThreadPoolExecutor(2) as pool:
    server.timeout = 5
    endpoint = f'http://127.0.0.1:{server.server_port}/v1'.encode()
    cwd, data = Path(tmp) / 'cwd', Path(tmp) / 'data'
    cwd.mkdir()
    owned = []
    connect(b'missing', fail=True)
    assert not data.exists()
    handle, name = connect()
    connect(name, fail=True)
    connect(fail=True)
    assert submit(b'x' * (4 * 1024 * 1024)) == (INVALID, 0)
    barrier = threading.Barrier(2)

    def race(_):
        barrier.wait()
        return submit(b'first')

    assert sorted(pool.map(race, range(2))) == [(OK, 1), (BUSY, 0)]
    for count, prompt in enumerate(('first', 'second', 'cancel', 'next', 'failure', 'after'), 1):
        ident = count
        if count > 1:
            assert submit(prompt.encode()) == (OK, ident)
        assert lib.uat_v2_cancel(handle, ident - 1) == INVALID
        assert wait(ident + 1) == (INVALID, None)
        assert submit(b'competing') == (BUSY, 0)
        expected = {'cancel': (CANCELLED, None), 'failure': (FAILED, None)}.get(prompt, (OK, b'answer-' + prompt.encode()))
        if prompt == 'second':
            server.handle_request()
            db = sqlite3.connect(f'file:{data}/sessions.db?mode=ro', uri=True)
            deadline = time.monotonic() + 5
            while db.execute("SELECT count(*) FROM events WHERE kind='turn_finished'").fetchone() != (count,):
                assert time.monotonic() < deadline
                time.sleep(0.01)
            db.close()
            assert lib.uat_v2_cancel(handle, ident) == OK
            assert wait(ident) == expected
        else:
            waiters = [pool.submit(wait, ident) for _ in range(2)]
            server.handle_request()
            assert sorted(w.result(timeout=5) for w in waiters) == sorted([expected, (INVALID, None)])
        assert wait(ident) == (INVALID, None)
    assert lib.uat_v2_close(handle) == OK
    for invalid in (b'missing', b'latest'):
        connect(invalid, fail=True)
    for mismatch in (dict(model=b'other'), dict(url=endpoint + b'/other'), dict(project=Path(tmp)), dict(tools=1)):
        connect(name, fail=True, **mismatch)
    db = sqlite3.connect(data / 'sessions.db')
    assert db.execute('SELECT id FROM sessions').fetchall() == [(name.decode(),)]
    db.execute("INSERT INTO pending_inputs SELECT NULL,id,'prompt','unexpected','[]',1,created_at FROM sessions")
    db.commit()
    connect(name, fail=True)
    assert db.execute('SELECT text FROM pending_inputs').fetchall() == [('unexpected',)]
    db.execute('DELETE FROM pending_inputs')
    db.execute('UPDATE sessions SET archived=1')
    db.commit()
    connect(name, fail=True)
    db.execute('UPDATE sessions SET archived=0')
    db.commit()
    db.close()
    archive_and_restore(name)
    handle, _ = connect(name)
    count, prompt = 7, 'resume'
    assert submit(b'resume') == (OK, 1)
    server.handle_request()
    assert wait(1) == (OK, b'answer-resume')
    count, prompt = 8, 'kill'
    assert submit(b'kill') == (OK, 2)
    server.handle_request()
    assert wait(2) == (UNKNOWN, None)
    assert submit(b'retry') == (UNKNOWN, 0)
    assert lib.uat_v2_close(handle) == UNKNOWN
    connect(name, fail=True)
    archive_and_restore(name)
    connect(name, fail=True)
    db = sqlite3.connect(data / 'sessions.db')
    assert db.execute('PRAGMA integrity_check').fetchall() == [('ok',)]
    assert db.execute("SELECT count(*) FROM events WHERE kind='turn_finished'").fetchone() == (7,)
    db.close()
    assert c.string_at(owned[0][0], owned[0][1].value) == b'answer-first'
    for buf, length in owned:
        lib.uat_v2_free(buf, length)
    print('admission, history, cancellation, strict resume, live WAL, worker death and ownership passed')

    for mode in ('empty', 'previous', 'cleanup', 'stranded', 'early', 'head', 'finish', 'binding'):
        data = Path(tmp) / mode
        handle, name = connect()
        if mode != 'empty':
            count, prompt = 1, 'first'
            assert submit(b'first') == (OK, 1)
            server.handle_request()
            assert wait(1) == (OK, b'answer-first')
            lib.uat_v2_free(*owned.pop())
        assert lib.uat_v2_close(handle) == OK
        db = sqlite3.connect(data / 'sessions.db')
        before, = db.execute('SELECT head_sequence FROM sessions').fetchone()
        if mode in ('empty', 'previous', 'cleanup'):
            db.execute("CREATE TRIGGER deny BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT,'events fault'); END")
        if mode == 'cleanup':
            db.execute("CREATE TRIGGER nope BEFORE DELETE ON pending_inputs BEGIN SELECT RAISE(ABORT,'cleanup fault'); END")
        if mode == 'stranded':
            db.execute("""CREATE TRIGGER pending AFTER INSERT ON events WHEN NEW.kind='turn_finished' BEGIN
                INSERT INTO pending_inputs SELECT NULL,id,'prompt','unexpected','[]',1,created_at FROM sessions; END""")
        if mode == 'head':
            db.execute("""CREATE TRIGGER deny BEFORE UPDATE OF head_sequence ON sessions
                WHEN (SELECT kind FROM events ORDER BY sequence DESC LIMIT 1)='turn_finished'
                BEGIN SELECT RAISE(IGNORE); END""")
        if mode == 'finish':
            db.execute("CREATE TRIGGER deny BEFORE INSERT ON events WHEN NEW.kind='turn_finished' BEGIN SELECT RAISE(IGNORE); END")
        if mode == 'binding':
            db.execute('CREATE TRIGGER deny BEFORE INSERT ON session_private_records BEGIN SELECT RAISE(IGNORE); END')
            connect(fail=True)
            assert db.execute('SELECT count(*) FROM sessions').fetchone() == (1,)
            db.close()
            print('ignored binding rolled back')
            continue
        db.close()
        handle, _ = connect(name)
        assert submit(b'new') == (OK, 1)
        if mode in ('stranded', 'head', 'finish'):
            count, prompt = 2, 'new'
            server.handle_request()
        if mode == 'early':
            assert lib.uat_v2_cancel(handle, 1) == OK
            assert wait(1) == (CANCELLED, None)
            assert lib.uat_v2_close(handle) == OK
            handle, _ = connect(name)
            assert lib.uat_v2_close(handle) == OK
        else:
            assert wait(1) == (UNKNOWN, None), mode
            assert submit(b'retry') == (UNKNOWN, 0)
            assert lib.uat_v2_close(handle) == UNKNOWN
        db = sqlite3.connect(data / 'sessions.db')
        head, kind = db.execute('SELECT sequence,kind FROM events ORDER BY sequence DESC LIMIT 1').fetchone()
        assert db.execute('SELECT head_sequence FROM sessions').fetchone() == (head,)
        pending, = db.execute('SELECT count(*) FROM pending_inputs').fetchone()
        assert pending == int(mode in ('cleanup', 'stranded'))
        if mode == 'stranded':
            assert head > before and kind == 'turn_finished'
        elif mode in ('head', 'finish'):
            assert head > before and kind != 'turn_finished'
            connect(name, fail=True)
        elif mode == 'early':
            assert head > before and kind in ('turn_finished', 'error')
            if kind == 'error':
                db.execute("DELETE FROM session_private_records WHERE owner != 'uat-ffi/2'")
                db.commit()
                connect(name, fail=True)
        else:
            assert head == before
        db.close()
        if pending:
            connect(name, fail=True)
        print(mode, 'passed:', before, head, kind, pending)

for frame in (bytes(4), (4194305).to_bytes(4, 'big'), b'\0\0\0\1!'):
    host, peer = socket.socketpair()
    with host, peer, subprocess.Popen([build / 'uat-worker'], stdin=peer, stderr=subprocess.DEVNULL) as child:
        assert host.recv(6, socket.MSG_WAITALL) == b'UAT/2\n'
        host.sendall(frame)
        assert child.wait(timeout=3) != 0
print('empty, oversized and malformed frames rejected')
