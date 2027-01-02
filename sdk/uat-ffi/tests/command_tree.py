"""Run after cargo build with psutil installed. Exercise the native library and worker."""
import base64
import ctypes as c
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

import psutil


class Frame(c.Structure):
    _fields_ = [('input_id', c.c_uint64), ('kind', c.c_uint32), ('status', c.c_int32),
                ('token', c.c_ubyte * 32), ('data', c.c_void_p), ('size', c.c_size_t)]


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert [t['function']['name'] for t in body.get('tools', [])] == options['tools']
        last = body['messages'][-1]
        if last['role'] == 'tool':
            assert expected in str(last['content']), last
            if windows and mode == 'exit':
                assert last['content'].splitlines() == ['exit_code: 17', 'out'], last
                print('verified exit 17 and out')
            delta, reason = dict(content='done'), 'stop'
        else:
            fn = dict(name='bash', arguments=json.dumps(arguments))
            delta = dict(tool_calls=[dict(index=0, id='shell', type='function', function=fn)])
            reason = 'tool_calls'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for part, finish in [({'role': 'assistant', **delta}, None), ({}, reason)]:
            event = dict(id='test', model='fixture', choices=[dict(index=0, delta=part, finish_reason=finish)])
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


class Server(HTTPServer):
    def handle_error(self, request, address):
        raise

    def handle_timeout(self):
        raise TimeoutError(mode)


def read_frame(kind, status=0):
    frame = Frame()
    while True:
        rc = lib.uat_v3_next(handle, c.byref(frame))
        if rc:
            assert rc == kind == 5, rc
            return
        data = c.string_at(frame.data, frame.size) if frame.data else None
        lib.uat_v3_free(frame.data, c.c_size_t(frame.size))
        if frame.kind == 1:
            continue
        assert (frame.kind, frame.status) == (kind, status), (frame.kind, frame.status, data)
        if kind == 2:
            assert json.loads(data) == dict(name='bash', arguments=arguments)
            assert not (cwd / 'ready').exists()
            assert lib.uat_v3_decide(handle, op, frame.token, int(mode != 'deny')) == 0
        return


def check_direct_call():
    # Run the probe inside its own session so a regression cannot signal the test runner.
    subprocess.run([sys.executable, '-c', '''
import socket, subprocess, sys
parent, peer = socket.socketpair()
with parent, peer:
    parent.sendall((4).to_bytes(8, 'big') + b'true')
    p = subprocess.run([sys.argv[1], '--guard-bash'], stdin=peer, capture_output=True, timeout=5)
    assert p.returncode > 0 and b'isolated command session' in p.stderr, p
''', str(build / 'uat-worker')], start_new_session=True, check=True, timeout=8)
    for data in (b'', (8).to_bytes(8, 'big') + b'bad', (2**32).to_bytes(8, 'big'),
                 (4).to_bytes(8, 'big') + b'true'):
        parent, peer = socket.socketpair()
        with parent, peer:
            parent.sendall(data)
            parent.shutdown(socket.SHUT_WR)
            result = subprocess.run([build / 'uat-worker', '--guard-bash'], stdin=peer,
                                    env={**os.environ, 'PATH': '/nonexistent'},
                                    start_new_session=True, capture_output=True, timeout=5)
            assert result.returncode > 0
    print('direct invocation, malformed control and missing shell rejected without group signals')


def live(process):
    try:
        if windows:
            import _winapi
            try:
                handle = _winapi.OpenProcess(_winapi.SYNCHRONIZE, False, process.pid)
            except OSError as error:
                if error.winerror == 87:  # ERROR_INVALID_PARAMETER for a vanished PID
                    return False
                raise
            try:
                return _winapi.WaitForSingleObject(handle, 0) == _winapi.WAIT_TIMEOUT
            finally:
                _winapi.CloseHandle(handle)
        return process.is_running() and process.status() != psutil.STATUS_ZOMBIE
    except psutil.NoSuchProcess:
        return False


build = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug'
windows = sys.platform == 'win32'
modes = ('deny', 'unselected', 'exit', 'background', 'timeout', 'cancel', 'kill', 'stopped')
if not windows and len(sys.argv) < 3:
    check_direct_call()
if sys.platform == 'linux' and len(sys.argv) < 3:
    assert c.CDLL(None).prctl(36, 1, 0, 0, 0) == 0  # PR_SET_CHILD_SUBREAPER
    for mode in modes:
        subprocess.run([sys.executable, '-Bu', __file__, build, mode], check=True, timeout=20)
        adopted = []
        while True:
            try:
                pid, status = os.waitpid(-1, os.WNOHANG)
            except ChildProcessError:
                break
            assert pid, f'{mode} left a running orphan'
            adopted.append((pid, os.waitstatus_to_exitcode(status)))
        print(mode, 'reaped adopted children', adopted)
    sys.exit(0)
library = {'darwin': 'libuat_ffi.dylib', 'linux': 'libuat_ffi.so', 'win32': 'uat_ffi.dll'}[sys.platform]
lib = c.CDLL(str(build / library))
lib.uat_v3_free.argtypes = [c.c_void_p, c.c_size_t]
lib.uat_v3_free.restype = None
with tempfile.TemporaryDirectory() as tmp, Server(('127.0.0.1', 0), Provider) as server:
    server.timeout = 20 if windows else 8
    for mode in sys.argv[2:] or modes:
        cwd = Path(tmp) / mode
        cwd.mkdir()
        options = dict(model='fixture', key='offline', endpoint=f'http://127.0.0.1:{server.server_port}/v1',
                       data=str(cwd) + '-data', cwd=str(cwd), tools=[] if mode == 'unselected' else ['bash'])
        delay = 5 if mode == 'stopped' else 2
        if windows:
            if mode == 'timeout':
                delay = 8
            child_script = (r'Import-Module "$PSHOME\Modules\Microsoft.PowerShell.Management\Microsoft.PowerShell.Management.psd1" -ErrorAction Stop; '
                            r'Import-Module "$PSHOME\Modules\Microsoft.PowerShell.Utility\Microsoft.PowerShell.Utility.psd1" -ErrorAction Stop; '
                            'Set-Content child_pid $PID; Move-Item child_pid started; '
                            f'Start-Sleep {delay}; Set-Content continued_child yes')
            encoded = base64.b64encode(child_script.encode('utf-16le')).decode('ascii')
            script = ("$ErrorActionPreference = 'Stop'; Set-Content invoked yes; "
                      "$p = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') "
                      "-WorkingDirectory $PWD.Path -PassThru -ArgumentList '-NoProfile -NonInteractive "
                      f"-EncodedCommand {encoded}'; "
                      "while (!(Test-Path started)) { if ($p.HasExited) { exit 1 }; Start-Sleep -Milliseconds 10 }; "
                      "if ([int](Get-Content started) -ne $p.Id) { exit 2 }; "
                      "Move-Item started ready; ")
            script += 'exit 0' if mode == 'background' else f'Start-Sleep {delay}; Set-Content continued yes'
        else:
            script = (f'(sleep {delay}; echo yes > continued_child) & echo $! > ready; '
                      f'sleep {delay}; echo yes > continued; wait')
        expected = {'deny': 'tool authorization denied: bash', 'unselected': 'unknown model tool: bash',
                    'timeout': 'bash command timed out', 'background': 'exit_code: 0', 'exit': 'exit_code: 17'}.get(mode)
        if mode == 'exit':
            script = 'Write-Output out; exit 17' if windows else 'echo out; echo err >&2; exit 17'
            if not windows:
                expected += '\nout\n[stderr]\nerr'
        if mode == 'background' and not windows:
            script = script.split('; sleep ')[0] + '; exit 0'
        timeout_ms = 6000 if windows else 1200
        arguments = dict(command=script, timeout_ms=timeout_ms if mode == 'timeout' else 15000)
        handle, sid, op = c.c_void_p(), c.c_char_p(), c.c_uint64()
        assert lib.uat_v3_open(json.dumps(options).encode(), c.byref(handle), c.byref(sid)) == 0
        worker, = [p for p in psutil.Process().children() if p.name() in ('uat-worker', 'uat-worker.exe')]
        try:
            baseline = worker.children() if windows else []
            assert lib.uat_v3_submit(handle, b'{"content":[{"type":"text","text":"run"}]}', c.byref(op)) == 0
            server.handle_request()
            if mode != 'unselected':
                read_frame(2)
            descendants = []
            if mode in ('timeout', 'cancel', 'kill', 'stopped'):
                deadline = time.monotonic() + (12 if windows else 5)
                while not (cwd / 'ready').exists() or not (cwd / 'ready').stat().st_size:
                    assert time.monotonic() < deadline, mode
                    time.sleep(.01)
                descendants = [p for p in worker.children(recursive=True) if p not in baseline and live(p)]
                pid = int((cwd / 'ready').read_text().strip())
                assert pid in [p.pid for p in descendants], (mode, pid, descendants)
                if windows:
                    shell = psutil.Process(pid)
                    system = c.create_unicode_buffer(32768)
                    assert 0 < c.windll.kernel32.GetSystemDirectoryW(system, len(system)) < len(system)
                    expected_exe = Path(system.value) / 'WindowsPowerShell/v1.0/powershell.exe'
                    assert Path(shell.exe()).samefile(expected_exe)
                    assert Path(shell.parent().exe()).samefile(expected_exe)
                print(mode, 'started child', pid, 'live descendants', len(descendants))
                assert len(descendants) >= 2
                if mode == 'kill':
                    worker.kill()
                if mode == 'stopped':
                    worker.suspend()
                if mode in ('cancel', 'stopped'):
                    assert lib.uat_v3_cancel(handle, op) == 0
            if expected:
                server.handle_request()
            read_frame(5 if mode in ('kill', 'stopped') else 0, 3 if mode == 'cancel' else 0)
            if mode not in ('kill', 'stopped'):
                deadline = time.monotonic() + 1
                while remaining := [p for p in worker.children() if p not in baseline and (not windows or live(p))]:
                    assert time.monotonic() < deadline, (mode, remaining)
                    time.sleep(.01)
                assert live(worker)
                print(mode, 'live worker has no remaining command children')
        finally:
            rc = lib.uat_v3_close(handle)
        assert not (live(worker) if windows else worker.is_running())
        assert rc == (5 if mode in ('kill', 'stopped') else 0), rc
        if mode in ('deny', 'unselected'):
            assert not (cwd / 'ready').exists()
            assert not (cwd / 'invoked').exists()
        if mode in ('background', 'timeout', 'cancel', 'kill', 'stopped'):
            pid = int((cwd / 'ready').read_text().strip())
            assert pid > 0
            if windows and mode == 'background':
                try:
                    descendants.append(psutil.Process(pid))
                except psutil.NoSuchProcess:
                    pass
            time.sleep(delay + .35 if windows else max(.1, (cwd / 'ready').stat().st_mtime + delay + .35 - time.time()))
            assert not (cwd / 'continued').exists() and not (cwd / 'continued_child').exists(), mode
            assert not any(map(live, descendants)), mode
        print(mode, 'close', rc, 'live descendants', sum(map(live, descendants)),
              'awaiting OS reaping', sum(p.is_running() for p in descendants))
