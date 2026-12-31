"""Linux worker failure tests. Run from sdk/uat-ffi after cargo build."""
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path('../python').resolve()))
from uat import _ffi


def start():
    return _ffi.start(b'fixture', endpoint, b'offline-fixture', bytes(cwd), bytes(data), b'test', 1)


def bounded_failure():
    before = time.monotonic()
    assert start() == (_ffi.Status.FAILED, None)
    assert time.monotonic() - before < 7


def stopped(waiting):
    status, handle = start()
    assert status == 0 and handle
    connection, _ = listener.accept()
    with connection:
        children = Path(f'/proc/self/task/{os.getpid()}/children').read_text().split()
        pid, = [int(i) for i in children if Path(f'/proc/{i}/exe').resolve() == worker
                and f'Tgid:\t{i}\n' in Path(f'/proc/{i}/status').read_text()]
        os.kill(pid, signal.SIGSTOP)
        assert os.WIFSTOPPED(os.waitpid(pid, os.WUNTRACED)[1])
        # Contain a regression without letting the rescue kill satisfy the deadline.
        rescue = threading.Timer(8, os.kill, (pid, signal.SIGKILL))
        rescue.start()
        try:
            result = []
            if waiting:
                waiter = threading.Thread(target=lambda: result.append(_ffi.wait(handle)))
                waiter.start()
                waiter.join(0.1)
                assert waiter.is_alive()
                assert _ffi.cancel(handle) == 0
            before = time.monotonic()
            if waiting:
                waiter.join(6)
                assert result == [(_ffi.Status.FAILED, None)]
                assert not Path(f'/proc/{pid}').exists()
            assert _ffi.close(handle) == _ffi.Status.FAILED
            elapsed = time.monotonic() - before
            assert elapsed < 6
            assert not Path(f'/proc/{pid}').exists()
            print(f'stopped worker reaped in {elapsed:.2f}s, active wait: {waiting}')
        finally:
            rescue.cancel()
            if Path(f'/proc/{pid}').exists():
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
    db = sqlite3.connect(data / 'sessions.db')
    assert db.execute('PRAGMA integrity_check').fetchall() == [('ok',)]
    assert db.execute("SELECT count(*) FROM events WHERE kind='turn_finished'").fetchone() == (0,)
    db.close()


with tempfile.TemporaryDirectory() as tmp, socket.socket() as listener:
    root = Path(tmp).resolve()
    cwd = root / 'cwd'
    cwd.mkdir()
    listener.bind(('127.0.0.1', 0))
    listener.listen()
    listener.settimeout(5)
    endpoint = f'http://127.0.0.1:{listener.getsockname()[1]}/v1'.encode()
    build = Path(os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug'
    worker = root / 'uat-worker'
    os.environ['UAT_FFI_LIBRARY'] = shutil.copy(build / 'libuat_ffi.so', root)
    data = root / 'unused'
    bounded_failure()
    marker = root / 'probe'
    for hello in (b'UAT/1\n', b'U', b'UAT/2\n'):
        worker.write_text(f'''#!/usr/bin/python3
import os, select, time
from pathlib import Path
received = bool(select.select([0], [], [], 0.15)[0] and os.read(0, 1))
marker = Path({str(marker)!r})
marker.write_text(f'{{os.getpid()}} {{received}}')
os.write(0, {hello!r})
if select.select([0], [], [], 1)[0] and os.read(0, 1):
    marker.write_text(f'{{os.getpid()}} True')
time.sleep(30)
''')
        worker.chmod(0o700)
        bounded_failure()
        pid, received = marker.read_text().split()
        assert received == str(hello == b'UAT/2\n') and not Path(f'/proc/{pid}').exists()
        marker.unlink()
    assert not data.exists()
    print('missing, incompatible, stalled hello and stalled ready passed')
    shutil.copy(build / 'uat-worker', worker)
    for alias in ('symlink', 'hardlink'):
        data = root / alias
        data.mkdir()
        real = data / 'actual.db'
        real.touch()
        path = data / 'sessions.db'
        if alias == 'symlink':
            path.symlink_to(real)
        else:
            os.link(real, path)
        bounded_failure()
        assert real.stat().st_size == 0 and set(data.iterdir()) == {path, real}
        print(alias, 'rejected before open')
    for waiting in (False, True):
        data = root / f'stop-{waiting}'
        stopped(waiting)
