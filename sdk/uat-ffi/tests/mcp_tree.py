"""Unix: python3 tests/mcp_tree.py [target/debug] after building uat-ffi."""
import ctypes
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

from mcp import FIXTURE, bind_ffi, open_v3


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
        lib = bind_ffi(build / ('libuat_ffi.dylib' if sys.platform == 'darwin' else 'libuat_ffi.so'))
        for forced in (False, True):
            with tempfile.TemporaryDirectory() as tmp:
                check(lib, forced, Path(tmp))
