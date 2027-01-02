"""Run with psutil installed against a built SDK pair."""
import json
import os
import select
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import psutil
from mcp import FIXTURE


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        messages = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages']
        assert ('QueueSchema' in str(messages[0])) == structured
        assert question in str(messages[-1]), messages[-1]
        if question == 'continue after rollover':
            assert 'host &lt;checkpoint&gt;' in str(messages) and 'context probe' not in str(messages)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        if answer is None:
            tool = dict(name='write', arguments=json.dumps(dict(path='queue.txt', content='approved')))
            delta = dict(role='assistant', tool_calls=[dict(index=0, id='call', type='function', function=tool)])
            reason = 'tool_calls'
        else:
            delta, reason = dict(role='assistant', content=answer), 'stop'
        parts = [(delta, None), ({}, reason)]
        if question == 'lag':
            parts = [(dict(content='word ' * 32), None)] * 3072 + parts
        for delta, finish in parts:
            event = dict(id='test', model='fixture', choices=[dict(index=0, delta=delta, finish_reason=finish)])
            if question == 'context probe' and finish:
                event['usage'] = dict(prompt_tokens=321, completion_tokens=7, total_tokens=328)
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


class Server(HTTPServer):
    def handle_error(self, request, address):
        raise

    def handle_timeout(self):
        raise TimeoutError('missing model request')


def call(line):
    child.stdin.write(line + '\n')
    child.stdin.flush()
    if os.name != 'nt':
        assert select.select([child.stdout], [], [], 12)[0], line[:3]
    result = child.stdout.readline()
    assert result, child.poll()
    return result.rstrip('\n')


@contextmanager
def session(close_status='0', **options):
    global child, events, gaps
    events = {}
    gaps = []
    with subprocess.Popen([exe], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding='utf-8') as child:
        try:
            rc, sid = call(json.dumps(dict(opts, **options))).split(' ')
            assert rc == '0' and sid
            yield sid
            assert call('x') == close_status
            assert child.wait(timeout=5) == 0
        finally:
            if child.poll() is None:
                child.kill()


def send(prefix, **data):
    rc, op = call(prefix + ' ' + json.dumps(data)).split()
    assert rc == '0' and int(op) > 0, (rc, op)
    return op


def submit(text, **data):
    return send('s', content=[dict(type='text', text=text)], **data)


def next_frame():
    while True:
        op, task, kind, status, body = call('n').split(' ', 4)
        value = json.loads(body) if body else None
        if kind != '1':
            return op, task, int(kind), int(status), value
        if value['update'] == 'persisted':
            event = value['event']
            events.setdefault((op, task), []).append((event['sequence'], event['kind']))
        if value['update'] == 'gap':
            gaps.append(value['after'])


def expect(op, kind, task='0', status=0):
    frame = next_frame()
    assert frame[:4] == (op, task, kind, status), frame
    return frame[-1]


def accepted(op, mode='prompt'):
    frame = next_frame()
    task = frame[1]
    assert task != '0' and frame == (op, task, 5, 0, dict(input_id=task, kind=mode)), frame
    return task


def command(name, **data):
    return expect(send('c', op=name, **data), 6)


def check_range(op, task, row):
    start, end = row['start_sequence'], row['end_sequence']
    if start is None:
        assert end is None and (op, task) not in events
    else:
        seq, kinds = zip(*events[op, task])
        assert start <= end and list(seq) == list(range(start, end + 1))
        assert kinds[-1] == 'turn_finished'
        if row['state'] == 'cancelled' and 'user' not in kinds:
            assert kinds == ('error', 'turn_finished')


def decide(op, index, allow=1):
    assert call(f'd {op} {index} {allow}') == '0'


def shutdown():
    assert call('q') == '0'
    assert expect('0', 7) is None


with tempfile.TemporaryDirectory() as tmp, Server(('127.0.0.1', 0), Provider) as server:
    server.timeout = 6
    root = Path(tmp)
    lib = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug'
    sdk = Path(__file__).resolve().parents[1]
    source = sdk / 'tests/queue.c'
    if os.name == 'nt':
        exe = root / 'queue.exe'
        os.environ['PATH'] = str(lib) + os.pathsep + os.environ['PATH']
        subprocess.run(['cl', '/std:c11', '/D_CRT_SECURE_NO_WARNINGS', f'/I{sdk / "include"}', source,
                        lib / 'uat_ffi.dll.lib', f'/Fe:{exe}'], cwd=root, check=True)
    else:
        exe = root / 'queue'
        subprocess.run(['cc', '-std=c11', '-Wall', '-Wextra', '-Werror', '-I', sdk / 'include', source,
                        f'-L{lib}', f'-Wl,-rpath,{lib}', '-luat_ffi', '-o', exe], check=True)
    cwd = root / 'cwd'
    cwd.mkdir()
    opts = dict(model='fixture', endpoint=f'http://127.0.0.1:{server.server_port}/v1', key='offline',
                cwd=str(cwd), data=str(root / 'data'), queue=True, hooks=dict(before_model=True))
    context_opts = dict(context_window=32768, system_prompt=dict(mode='replace', content='1234567'))
    with session(**context_opts) as context_sid:
        initial = command('context_status')
        assert (initial['tokens'], initial['accuracy'], initial['context_window']) == (2, 'estimated', 32768), initial
        first_window, = command('context_windows')['windows']
        assert first_window['start'] == 'r0' and first_window['records'] == 0 and first_window['current']
        question, answer, structured = 'context probe', 'context response', False
        op = submit(question)
        task = accepted(op)
        assert expect(op, 4, task)['hook'] == 'before_model'
        assert command('context_status')['tokens'] > initial['tokens']
        assert expect(send('c', op='context_rollover', handoff='unsafe'), 6, status=2) is None
        assert expect(send('c', op='notes_add', title='Busy', content='unsafe'), 6, status=2) is None
        decide(op, 0)
        server.handle_request()
        result = expect(op, 0, task)
        measured = command('context_status')
        assert (measured['tokens'], measured['accuracy'], measured['context_window']) == (328, 'api', 32768), measured
        windows = command('context_windows')
        active, = windows['windows']
        assert active['id'] == measured['window_id'] == windows['current_window'] == 1
        assert active['records'] == 2 and active['end_exclusive'] == f"r{result['end_sequence'] + 1}", active
        assert first_window['end_exclusive'] == f"r{result['start_sequence']}"
        shutdown()
    with session(resume=context_sid, **context_opts):
        assert command('context_status') == measured and command('context_windows') == windows
        page = command('context_history', limit=1)
        assistant, = page['records']
        user, = command('context_history', before=page['next_before'])['records']
        assert assistant['text'] == answer and user['text'] == question
        assert command('context_users')['records'] == [user]
        assert command('context_search', query='PROBE', types=['user'])['records'] == [user]
        assert command('context_around', record_id=user['ref'])['records'] == [user, assistant]
        part = command('context_record', record_id=assistant['ref'], offset=2, limit=3)
        assert part['text'] == answer[2:5] and part['next_offset'] == 5
        assert expect(send('c', op='context_record', record_id='r99999'), 6, status=2) is None
        assert command('notes_list') == {'notes': []}
        assert call('c ' + json.dumps(dict(op='notes_add', title='large', content='a' * 524289))) == '1 0'
        assert expect(send('c', op='notes_add', title='budget', content='x' * 30000), 6, status=2) is None
        note = command('notes_add', title='State', content='a你好bc')
        assert note['revision'] == 1 and note['anchor'] == f"r{result['end_sequence']}"
        assert command('notes_list')['notes'] == [note]
        assert command('context_status')['notes']['active'] == 1
        shutdown()
    with session(resume=context_sid, **context_opts):
        nid = note['id']
        part = command('notes_read', id=nid, offset=1, limit=2)
        assert part['content'] == '你好' and part['next_offset'] == 3
        assert command('notes_replace', id=nid, title='Next', content='retained')['revision'] == 2
        assert expect(send('c', op='context_rollover', handoff='&' * 5000), 6, status=2) is None
        assert command('context_rollover', handoff='host <checkpoint>') == {'window_id': 2}
        fresh = command('context_status')
        assert fresh['accuracy'] == 'estimated' and fresh['tokens'] > initial['tokens'], fresh
        shutdown()
    with session(resume=context_sid, **context_opts):
        assert command('context_status') == fresh
        old, new = command('context_windows')['windows']
        assert not old['current'] and new['current'] and new['records'] == 0
        assert command('context_history')['records'] == []
        assert command('context_history', window=1)['records'] == [user, assistant]
        assert command('context_search', query='probe')['records'] == [user]
        assert command('notes_read', id=nid)['content'] == 'retained'
        assert command('notes_delete', id=nid)['deleted']
        revisions = command('context_note_revisions', id=nid)['revisions']
        assert [r['revision'] for r in revisions] == [1, 2, 3]
        assert command('context_note_context', id=nid, revision=1)['context']['records'] == [user, assistant]
        shutdown()
    with session(resume=context_sid, **context_opts):
        assert command('notes_read', id=nid)['content'] is None
        assert command('context_status')['notes']['active'] == 0
        question, answer = 'continue after rollover', 'x' * 26000
        op = submit(question)
        task = accepted(op)
        expect(op, 4, task)
        decide(op, 0)
        server.handle_request()
        assert expect(op, 0, task)['text'] == answer
        page = command('context_history')
        newest, = page['records']
        assert newest['type'] == 'assistant' and newest['next_offset'] == 6000, newest['type']
        older = command('context_history', before=page['next_before'])
        assert [r['text'] for r in older['records']] == [question] and older['next_before'] is None
        shutdown()
    assert not select.select([server], [], [], 0)[0]
    print('context before/after/resume:', initial['tokens'], measured['tokens'], measured['accuracy'], active)
    db = sqlite3.connect(root / 'data/sessions.db')
    with db:
        head, at = db.execute('SELECT sequence, at FROM events WHERE session_id=? ORDER BY sequence DESC LIMIT 1',
                              (context_sid,)).fetchone()
        db.executemany('INSERT INTO events(session_id,sequence,at,kind,payload_json) VALUES(?,?,?,?,?)', (
            (context_sid, head+i, at, 'context_note', json.dumps(dict(kind='context_note', id='n002', revision=i,
             title='"' * 120, content='saved', window_id=2, context_sequence=head+i-1))) for i in range(1, 7001)))
    db.close()
    with session(resume=context_sid, **context_opts):
        assert expect(send('c', op='context_note_revisions', id='n002'), 6, status=2) is None
        assert command('notes_read', id='n002')['revision'] == 7000
        shutdown()
    print('history cursors, idle rollover, durable notes and oversized revision reply passed')
    with session() as pages:
        assert command('list') == dict(tasks=[], next_after=None, has_more=False)
        assert command('wait', input_id='21') is None
        shutdown()
    base = 2**53 + 1
    quoted = '"\\' * 300000
    assert len(json.dumps(quoted * 2)) < 2**22 < len(json.dumps(json.dumps(quoted * 2)))
    db = sqlite3.connect(root / 'data/sessions.db')
    with db:
        for i, (text, cause) in enumerate([(quoted, None), (quoted, None), (quoted * 2, None),
                                           (None, 'model_timeout'), (None, 'model_hook_timeout')]):
            db.execute("INSERT INTO task_records(session_id,input_id,kind,state,result_text,cause,updated_at) "
                       "VALUES(?,?,'prompt',?,?,?,'now')", (pages, base+i, 'failed' if cause else 'completed', text, cause))
    db.close()
    with session(resume=pages):
        page = command('list', limit=100)
        for i in range(2):
            assert page['has_more'] and page['next_after'] == str(base+i)
            assert len(page['tasks']) == 1 and page['tasks'][0]['text'] == quoted
            if not i:
                page = command('list', after_input_id=page['next_after'])
        assert expect(send('c', op='list', after_input_id=page['next_after']), 6, status=2) is None
        for name in ('get', 'wait'):
            assert expect(send('c', op=name, input_id=str(base+2)), 6, status=2) is None
        assert command('get', input_id=str(base+3))['status'] == 2
        assert command('wait', input_id=str(base+4))['status'] == 10
        shutdown()
    print('escaped IPC pages progress, oversized item fails without disconnect, timeout statuses 2/10 passed')

    schema = dict(type='integer', title='QueueSchema')
    with session(hooks=dict(before_input=True, before_model=True)) as sid:
        for bad in [dict(op='get', input_id=1), dict(op='wait', input_id='01'), dict(op='cancel'),
                    dict(op='list', limit=101), dict(op='reconcile')]:
            assert call('c ' + json.dumps(bad)) == '1 0'
        assert command('get', input_id='9007199254740993') is None
        assert expect(submit('invalid', output_schema=dict(type='bad')), 0, status=7) is None
        a = submit('first', mode='steer', budget=dict(max_model_calls=1), output_schema=schema)
        assert expect(a, 4)['hook'] == 'before_input'
        decide(a, 0)
        first = accepted(a)
        assert expect(a, 4, first)['hook'] == 'before_model'
        b = submit('second')
        assert expect(b, 4)['hook'] == 'before_input'
        assert call(f'd {a} 2 1') == '1'
        decide(b, 2)
        second = accepted(b)
        assert command('get', input_id=second)['state'] == 'queued'
        wait = send('c', op='wait', input_id=first)
        page = command('list', limit=1)
        assert page['has_more'] and page['next_after'] == first
        assert page['tasks'][0]['state'] == 'running'
        page = command('list', after_input_id=first)
        assert not page['has_more'] and [t['input_id'] for t in page['tasks']] == [second]
        decide(a, 1)
        question, answer, structured = 'first', '42', True
        server.handle_request()
        frames = {f[0]: f for f in (next_frame(), next_frame(), next_frame())}
        record = frames[a][-1]
        assert frames[a] == (a, first, 0, 0, record) and frames[wait] == (wait, '0', 6, 0, record)
        assert record['kind'] == 'prompt' and record['text'] == '42' and record['output_schema'] == schema
        assert record['budget']['usage']['model_calls'] == 1
        check_range(a, first, record)
        assert frames[b][:4] == (b, second, 4, 0) and frames[b][-1]['attempt'] == 1
        decide(b, 3)
        question, answer, structured = 'second', 'plain', False
        server.handle_request()
        other = expect(b, 0, second)
        assert other['text'] == 'plain' and other['budget'] is None and other['output_schema'] is None
        check_range(b, second, other)
        assert other['start_sequence'] == record['end_sequence'] + 1
        shutdown()
    print('concurrent gates, queued pagination, wait, task event bounds and per-input schema/budget passed')

    with session(resume=sid):
        assert command('wait', input_id=first) == record
        op = submit('cancel before reading accepted')
        cancel = send('c', op='cancel', op_id=op)
        task = accepted(op)
        frames = {f[0]: f for f in (next_frame(), next_frame())}
        assert frames[op][:4] == (op, task, 0, 3) and frames[cancel][-1]['input_id'] == task
        assert command('get', input_id=task)['state'] == 'cancelled'
        check_range(op, task, frames[op][-1])
        assert ('0', '0') not in events
        shutdown()
    print('persistent task identity and cancellation before reading ACCEPTED passed')

    with session(tools=['write']):
        question, answer, structured = 'write a file', None, True
        main = submit(question, budget=dict(max_model_calls=2), output_schema=schema)
        primary = accepted(main)
        expect(main, 4, primary)
        decide(main, 0)
        server.handle_request()
        assert expect(main, 2, primary)['name'] == 'write'
        steer = submit('adjust', mode='steer', budget=dict(max_model_calls=0))
        adjustment = accepted(steer, 'steer')
        assert not (cwd / 'queue.txt').exists()
        decide(main, 1)
        assert expect(main, 4, primary)['attempt'] == 2
        assert (cwd / 'queue.txt').read_text() == 'approved'
        assert command('get', input_id=adjustment)['state'] == 'absorbed'
        assert command('cancel', input_id=adjustment) == dict(input_id=adjustment, absorbed_by=primary)
        question, answer = 'adjust', '23'
        decide(main, 2)
        server.handle_request()
        finals = {f[0]: f for f in (next_frame(), next_frame())}
        assert finals[main][:4] == (main, primary, 0, 0)
        assert finals[steer][:4] == (steer, adjustment, 0, 0)
        assert finals[steer][-1]['absorbed_by'] == primary
        assert finals[steer][-1]['structured'] is True and finals[steer][-1]['output_schema'] is None
        assert command('get', input_id=adjustment) == finals[steer][-1]
        assert finals[steer][-1]['text'] == finals[main][-1]['text'] == '23'
        assert finals[steer][-1]['budget'] == finals[main][-1]['budget']
        shutdown()
    print('approved write and absorbed steer share main answer/budget, child cancel preserved parent')

    for code in (6, 8, 9, 10):
        with session(hooks=dict(before_model=True, timeout_ms=300 if code == 10 else 5000)):
            question, answer, structured = 'bad answer', 'false', True
            op = submit(question, budget=dict(max_model_calls=int(code != 8)), output_schema=schema)
            task = accepted(op)
            if code != 8:
                expect(op, 4, task)
                if code != 10:
                    decide(op, 0, int(code == 6))
                if code == 6:
                    server.handle_request()
            failure = expect(op, 0, task, code)
            assert failure['status'] == code and command('wait', input_id=task) == failure
            shutdown()
    print('durable invalid output, zero budget, model rejection and timeout statuses 6/8/9/10 passed')

    with session(hooks=dict(before_input=True, before_model=True)):
        pending = submit('stop before admission')
        expect(pending, 4)
        assert expect(send('c', op='notes_add', title='Busy', content='unsafe'), 6, status=2) is None
        cancel = send('c', op='cancel', op_id=pending)
        assert expect(pending, 0, status=3) is None and expect(cancel, 6)['input_id'] is None
        assert call(f'd {pending} 0 1') == '1'
        active = submit('stop during model gate')
        expect(active, 4)
        decide(active, 1)
        task = accepted(active)
        expect(active, 4, task)
        pending = submit('pending at close')
        expect(pending, 4)
        assert call('q') == '0'
        finals = {f[0]: f for f in (next_frame(), next_frame())}
        assert finals[active][:4] == (active, task, 0, 3)
        assert finals[pending] == (pending, '0', 0, 3, None)
        expect('0', 7)
    print('pre-admission cancel and simultaneous gate shutdown passed')

    with session(hooks={}) as lag_sid:
        question, answer, structured = 'lag', 'last', False
        a, b = submit(question), submit('after lag')
        first = accepted(a)
        second = accepted(b)
        server.handle_request()
        question, answer = 'after lag', 'done'
        server.handle_request()
        deadline = time.monotonic() + 5
        db = sqlite3.connect((root / 'data/sessions.db').as_uri() + '?mode=ro', uri=True)
        while db.execute("SELECT count(*) FROM task_records WHERE session_id=? AND state='completed'",
                         (lag_sid,)).fetchone()[0] != 2:
            assert time.monotonic() < deadline
            time.sleep(.01)
        db.close()
        finals = {f[0]: f for f in (next_frame(), next_frame())}
        assert gaps and ('0', '0') not in events
        for op, task in [(a, first), (b, second)]:
            assert finals[op][:4] == (op, task, 0, 0)
            check_range(op, task, finals[op][-1])
        shutdown()
    print('3072 deltas with a paused reader, two completed turns replayed within ledger ranges')

    for stop in ('cancel', 'reject'):
        with session():
            op = submit('stop here')
            task = accepted(op)
            expect(op, 4, task)
            following = submit('continue')
            queued = accepted(following)
            if stop == 'cancel':
                cancel = send('c', op='cancel', input_id=task)
                frames = {f[0]: f for f in (next_frame(), next_frame(), next_frame())}
                assert frames[cancel][-1]['input_id'] == task
                assert frames[op][:4] == (op, task, 0, 3)
                assert frames[following][:4] == (following, queued, 4, 0)
                assert call(f'd {op} 0 1') == '1'
                decide(following, 1)
                question, answer, structured = 'continue', 'completed', False
                server.handle_request()
                result = expect(following, 0, queued)
                assert result['text'] == answer
                assert result['start_sequence'] == frames[op][-1]['end_sequence'] + 1
            else:
                decide(op, 0, 0)
                frames = {f[0]: f for f in (next_frame(), next_frame())}
                assert frames[op][:4] == (op, task, 0, 9)
                assert frames[following][:4] == (following, queued, 0, 2)
                result = frames[following][-1]
                assert result['state'] == 'unexecuted'
            check_range(op, task, frames[op][-1])
            check_range(following, queued, result)
            shutdown()
    print('targeted cancellation continued the queue, rejection stopped it')

    fixture = root / 'server.py'
    fixture.write_text(FIXTURE)
    starts = root / 'starts.log'
    explicit = {'shared': dict(description='Recovery probe', transport='stdio', command=sys.executable,
                               args=[str(fixture), str(starts), 'normal'])}
    with session(tools=['write'], explicit_mcp=explicit, close_status='5') as crash_sid:
        assert starts.read_text().startswith('START ')
        question, answer, structured = 'running', None, False
        active = submit(question)
        running = accepted(active)
        expect(active, 4, running)
        decide(active, 0)
        server.handle_request()
        expect(active, 2, running)
        absorbed = accepted(submit('redirect', mode='steer'), 'steer')
        decide(active, 1, 0)
        assert expect(active, 4, running)['attempt'] == 2
        assert command('get', input_id=absorbed)['state'] == 'absorbed'
        dropped = submit('cancel queued')
        cancelled = accepted(dropped)
        cancel = send('c', op='cancel', input_id=cancelled)
        frames = {f[0]: f for f in (next_frame(), next_frame())}
        assert frames[cancel][-1]['input_id'] == cancelled and frames[dropped][:4] == (dropped, cancelled, 0, 3)
        assert frames[dropped][-1]['start_sequence'] is None
        check_range(dropped, cancelled, frames[dropped][-1])
        queued = accepted(submit('queued'))
        worker, = psutil.Process(child.pid).children()
        assert Path(worker.exe()).samefile(lib / ('uat-worker.exe' if os.name == 'nt' else 'uat-worker'))
        worker.kill()
    with session(resume=crash_sid, tools=['write'], explicit_mcp=explicit, reconcile_only=True):
        assert command('context_status')['window_id'] == command('context_windows')['current_window']
        assert command('context_users')['records']
        assert call('c ' + json.dumps(dict(op='context_rollover'))) == '1 0'
        assert call('c ' + json.dumps(dict(op='notes_add', title='X', content='Y'))) == '1 0'
        for task in (running, absorbed, queued):
            assert command('wait', input_id=task)['orphaned']
            assert call('c ' + json.dumps(dict(op='cancel', input_id=task))) == '1 0'
        assert command('reconcile') == dict(reconciled=True)
        for task, state in [(running, 'interrupted'), (absorbed, 'interrupted'),
                            (queued, 'unexecuted'), (cancelled, 'cancelled')]:
            assert command('get', input_id=task)['state'] == state
        shutdown()
    assert starts.read_text().count('START ') == 1, 'reconciliation must not start MCP servers'
    with session(resume=crash_sid, tools=['write'], explicit_mcp=explicit):
        assert starts.read_text().count('START ') == 2
        assert command('wait', input_id=running)['state'] == 'interrupted'
        shutdown()
    assert not select.select([server], [], [], 0)[0]
    print('orphan wait, explicit reconciliation and no replay passed')
