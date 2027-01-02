"""Unix: python3 tests/mcp_tree.py [target/debug] after building uat-ffi."""
import ctypes
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time

from mcp import FIXTURE, bind_ffi, open_v3


def guard_startup(worker):
    payload = json.dumps(['/bin/sleep', ['30'], {}]).encode()
    frame = len(payload).to_bytes(4, 'big') + payload
    adopted = {}
    closed_cleanly = 0
    for mode in ('truncated', 'eof', 'close', 'live'):
        count = 0
        for _ in range(10):
            control, peer = socket.socketpair()
            with subprocess.Popen([worker, '--guard-mcp'], stderr=peer,
                                  start_new_session=True) as guard, peer, control:
                peer.close()
                guard.send_signal(signal.SIGSTOP)
                assert os.WIFSTOPPED(os.waitpid(guard.pid, os.WUNTRACED)[1])
                control.sendall(frame[:-1] if mode == 'truncated' else frame)
                if mode == 'close':
                    control.sendall(b'\x01')
                elif mode != 'live':
                    control.close()
                guard.send_signal(signal.SIGCONT)
                if mode == 'live':
                    children = Path(f'/proc/{guard.pid}/task/{guard.pid}/children')
                    deadline = time.monotonic() + 5
                    while not children.read_text().strip():
                        assert time.monotonic() < deadline
                        time.sleep(0.01)
                    control.close()
                guard.wait(timeout=5)
                if mode == 'close':
                    assert control.recv(1) == b'\x01'
                    closed_cleanly += guard.returncode == 0
                try:
                    _, status = os.wait()
                    assert os.waitstatus_to_exitcode(status) == -signal.SIGKILL
                    count += 1
                except ChildProcessError:
                    pass
        adopted[mode] = count
    print('guard startup adopted children per 10 trials', adopted, 'clean close', closed_cleanly, flush=True)
    assert adopted == dict(truncated=0, eof=0, close=0, live=10)
    assert closed_cleanly == 10


def descendant(depth):
    if depth:
        subprocess.Popen([sys.executable, '-B', __file__, 'child', str(depth - 1)],
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    Path(str(depth)).write_text(str(os.getpid()))
    if depth == 2:
        os.execl(sys.executable, sys.executable, '-c', FIXTURE, 'server.log', 'ignore-eof')
    while True:
        with open('heartbeat', 'ab') as stream:
            stream.write(b'x')
        time.sleep(0.03)


def alive(pid):
    result = subprocess.run(['ps', '-o', 'stat=', '-p', str(pid)], capture_output=True, text=True)
    return result.stdout.strip()[:1] not in ('', 'Z', 'X')


def check(lib, forced, cwd):
    opts = dict(model='fixture', endpoint='http://127.0.0.1:1/v1', key='offline',
                cwd=str(cwd), data=str(cwd / 'data'), tools=['code_exec'],
                explicit_mcp={'tree': dict(description='Tree', transport='stdio',
                                           command=sys.executable,
                                           args=['-B', str(Path(__file__).resolve()), 'child', '2'])})
    rc, handle, _ = open_v3(lib, opts)
    assert rc == 0, rc
    pids = []
    try:
        worker, = map(int, subprocess.check_output(['pgrep', '-P', str(os.getpid()), '-x', 'uat-worker']).split())
        heartbeat = cwd / 'heartbeat'
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if (cwd / '0').exists() and heartbeat.exists() and heartbeat.stat().st_size >= 4:
                break
            time.sleep(0.02)
        assert heartbeat.stat().st_size >= 4
        pids = [int((cwd / str(i)).read_text()) for i in (2, 1, 0)]
        assert len({os.getpgid(pid) for pid in pids}) == 1 and all(map(alive, pids))
        if forced:
            os.kill(worker, signal.SIGKILL)
        rc = lib.uat_v3_close(handle)
        handle = None
        assert rc == (5 if forced else 0), rc
        deadline = time.monotonic() + 3
        while any(map(alive, pids)) and time.monotonic() < deadline:
            time.sleep(0.05)
        size = heartbeat.stat().st_size
        time.sleep(0.25)
        delta = heartbeat.stat().st_size - size
        live = [pid for pid in pids if alive(pid)]
        print('SIGKILL' if forced else 'close', 'server/child/grandchild', pids,
              'survivors', live, 'new bytes', delta, flush=True)
        assert not live and not delta
        if sys.platform == 'linux' and not forced:
            assert not Path(f'/proc/{pids[0]}').exists(), 'server was not reaped by supervisor'
    finally:
        if handle:
            lib.uat_v3_close(handle)
        for pid in pids:
            if alive(pid):
                os.kill(pid, signal.SIGKILL)
        if sys.platform == 'linux':
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                try:
                    if os.waitpid(-1, os.WNOHANG)[0] == 0:
                        time.sleep(0.02)
                except ChildProcessError:
                    break
            else:
                raise AssertionError('orphan processes still running')


if __name__ == '__main__':
    if sys.argv[1:2] == ['child']:
        descendant(int(sys.argv[2]))
    else:
        if sys.platform == 'linux':
            assert ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) == 0  # Test-only subreaper.
        build = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug').resolve()
        if sys.platform == 'linux':
            guard_startup(build / 'uat-worker')
        lib = bind_ffi(build / ('libuat_ffi.dylib' if sys.platform == 'darwin' else 'libuat_ffi.so'))
        for forced in (False, True):
            with tempfile.TemporaryDirectory() as tmp:
                check(lib, forced, Path(tmp))
