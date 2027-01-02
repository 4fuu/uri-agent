"""Exercise offline management against the paired library and worker."""
import ctypes as c
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile


library = {'darwin': 'libuat_ffi.dylib', 'linux': 'libuat_ffi.so', 'win32': 'uat_ffi.dll'}[sys.platform]
lib = c.CDLL(str(Path(sys.argv[1]).resolve() / library))
lib.uat_v3_free.argtypes = [c.c_void_p, c.c_size_t]
lib.uat_v3_free.restype = None


def manage(op, expected=0, project=None, **fields):
    request = dict(cwd=str(project or cwd), data=str(data), command=dict(op=op, **fields))
    buf, size = c.c_void_p(1), c.c_size_t(1)
    rc = lib.uat_v3_manage(json.dumps(request).encode(), c.byref(buf), c.byref(size))
    assert rc == expected, (op, rc, expected)
    if rc:
        assert not buf.value and not size.value
        return
    try:
        return json.loads(c.string_at(buf, size.value))
    finally:
        lib.uat_v3_free(buf, size)


def session(queue, resume=None, archived=False):
    options = dict(model='fixture', key='offline', endpoint='http://127.0.0.1:1/v1',
                   cwd=str(cwd), data=str(data), queue=queue, resume=resume)
    handle, sid = c.c_void_p(), c.c_char_p()
    rc = lib.uat_v3_open(json.dumps(options).encode(), c.byref(handle), c.byref(sid))
    if archived:
        assert rc == 2 and not handle.value
        return
    assert rc == 0, rc
    try:
        manage('list', expected=2)
        return sid.value.decode()
    finally:
        assert lib.uat_v3_close(handle) == 0


with tempfile.TemporaryDirectory() as tmp:
    cwd, data, other = (Path(tmp) / name for name in ('project-\ufffd', 'data', 'other'))
    cwd.mkdir()
    other.mkdir()
    manage('list', expected=2)
    assert not data.exists()
    for bad in (dict(limit=0), dict(limit=101), dict(key='unexpected')):
        manage('list', expected=1, **bad)
    ids = [session(queue) for queue in (False, True)]
    first = manage('list', limit=1)
    assert first['has_more'] and first['next_after'] == first['sessions'][0]['id']
    last = manage('list', after=first['next_after'], limit=1)
    assert not last['has_more'] and last['next_after'] is None
    rows = first['sessions'] + last['sessions']
    assert {row['id'] for row in rows} == set(ids)
    assert {row['owner'] for row in rows} == {'uat-ffi/3', 'uat-ffi/3/queue'}
    assert manage('list', project=other)['sessions'] == []
    if sys.platform == 'linux':
        raw = os.fsencode(tmp) + b'/project-\xff'
        os.mkdir(raw)
        alias = Path(tmp) / 'alias'
        alias.symlink_to(raw)
        assert not alias.samefile(cwd)
        manage('list', project=alias, expected=2)
        manage('history', project=alias, session_id=ids[0], expected=2)
        manage('archive', project=alias, session_id=ids[0], expected=2)
    for queue, sid in enumerate(ids):
        manage('archive', expected=2, project=other, session_id=sid)
        manage('history', expected=2, session_id=sid[:8])
        name = manage('rename', session_id=sid, name='Review')['name']
        assert name == ('Review 2' if queue else 'Review')
        assert manage('archive', session_id=sid) == {'archived': True}
        session(bool(queue), sid, archived=True)
        assert manage('restore', session_id=sid) == {'archived': False}
        assert session(bool(queue), sid) == sid
        history = manage('history', session_id=sid)['events']
        assert [e['archived'] for e in history if e['kind'] == 'session_archived'] == [True, False]
        page = manage('history', session_id=sid, limit=1)
        assert page['has_more'] and page['next_after'] == str(history[0]['sequence'])
        assert manage('history', session_id=sid, after=page['next_after'])['events'] == history[1:]
    db = sqlite3.connect(data / 'sessions.db')
    with db:
        db.execute('CREATE TRIGGER ignore_rename BEFORE UPDATE ON collaboration_identities '
                   'BEGIN SELECT RAISE(IGNORE); END')
    manage('rename', session_id=ids[0], name='Ignored', expected=2)
    with db:
        db.execute('DROP TRIGGER ignore_rename')
    assert manage('archive', session_id=ids[0]) == {'archived': True}
    assert manage('rename', session_id=ids[1], name='Review') == {'name': 'Review'}
    assert manage('restore', session_id=ids[0]) == {'archived': False}
    assert {row['id']: row['name'] for row in manage('list')['sessions']} == {
        ids[0]: 'Review 2', ids[1]: 'Review'}
    with db:
        assert db.execute("UPDATE session_private_records SET owner='uat-ffi/30' WHERE owner='uat-ffi/3'").rowcount == 1
    db.close()
    assert [row['id'] for row in manage('list')['sessions']] == [ids[1]]
    manage('history', expected=2, session_id=ids[0])
    manage('archive', expected=2, session_id=ids[0])
    manage('rename', expected=2, session_id=ids[0], name='Wrong owner')
    manage('fork', expected=2, session_id=ids[0], through='1')
    manage('fork', expected=2, project=other, session_id=ids[1], through='1')
    manage('fork', expected=1, session_id=ids[1], through='01')
    manage('fork', expected=2, session_id=ids[1], through='2')
    assert len(manage('list')['sessions']) == 1
    branch = manage('fork', session_id=ids[1], through='1')['session_id']
    assert branch not in ids
    assert manage('history', session_id=branch)['events'] == history[:2]
    assert session(True, branch) == branch
    print('Offline lists, history, ownership, locking, rename, archive, restore and resume passed')
