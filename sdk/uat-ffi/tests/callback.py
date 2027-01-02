"""Linux: cargo build --locked && python3 tests/callback.py"""
import ctypes
import json
import os
import select
import sqlite3
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


def tool(name, field, schema):
    return dict(name=name, description='Host ' + name, parameters={
        'type': 'object', 'properties': {field: schema}, 'required': [field], 'additionalProperties': False})


ticket = tool('lookup_ticket', 'id', {'type': 'integer', 'minimum': 1})
ask = tool('ask_user', 'question', {'type': 'string'})
hidden = tool('unselected', 'id', {'type': 'integer'})
expected = {'ticket': 'Open #42', 'invalid': 'invalid arguments for lookup_ticket',
            'deny': 'tool authorization denied: lookup_ticket', 'error': 'Unknown ticket',
            'ask': 'staging', 'image': 'chart', 'hidden': 'unknown model tool: unselected'}
requests = {}
answers = {'valid': '{ "open": true }', 'wrong': '{"open":"yes"}', 'malformed': 'plain text'}
output_schema = {'title': 'TicketOutcome42', 'type': 'object', 'required': ['open'],
                 'properties': {'open': {'$ref': '#/$defs/flag'}}, '$defs': {'flag': {'type': 'boolean'}}}


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        tools = {t['function']['name']: t['function'] for t in body['tools']}
        assert sorted(tools) == ['ask_user', 'lookup_ticket']
        for item in (ticket, ask):
            desc = tools[item['name']]
            assert desc['description'] == item['description'] and desc['parameters'] == item['parameters']
        messages = body['messages']
        structured = mode in answers or mode in ('interrupt', 'failure', 'over-tokens')
        assert ('TicketOutcome42' in str(messages[0]['content'])) == structured
        assert 'TicketOutcome42' not in str(messages[1:])
        if structured:
            assert messages[0]['role'] == 'system' and 'JSON Schema' in str(messages[0]['content'])
        if mode == 'failure':
            self.send_error(400, 'fixture failure')
            return
        if mode == 'retry-hook':
            assert mode in str(messages[-1]['content'])
            self.send_error(503, 'temporary failure')
            return
        if mode.startswith('ordinary'):
            assert mode in str(messages[-1]['content'])
            delta, reason = {'content': mode}, 'stop'
        elif mode not in requests:
            assert mode in str(messages[-1]['content'])
            name = {'ask': 'ask_user', 'hidden': 'unselected'}.get(mode, 'lookup_ticket')
            args = {'question': 'Which environment?'} if mode == 'ask' else {'id': 0 if mode == 'invalid' else 42}
            requests[mode] = dict(name=name, arguments=args)
            call = dict(index=0, id=mode, type='function', function=dict(name=name, arguments=json.dumps(args)))
            delta, reason = {'tool_calls': [call]}, 'tool_calls'
        else:
            result = messages[-1]
            if mode == 'image':
                assert 'data:image/png;base64,iVBORw0KGgo=' in str(result['content'])
                result = messages[-2]
            assert result['tool_call_id'] == mode and expected.get(mode, 'Open #42') in str(result['content']), result
            delta, reason = {'content': answers.get(mode, mode)}, 'stop'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for part, finish in [({'role': 'assistant', **delta}, None), ({}, reason)]:
            event = dict(id='test', model='fixture', choices=[dict(index=0, delta=part, finish_reason=finish)])
            if finish and mode in budget_usage:
                event['usage'] = dict(prompt_tokens=10, completion_tokens=5, total_tokens=15)
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


class Server(HTTPServer):
    def handle_error(self, request, address):
        raise

    def handle_timeout(self):
        raise TimeoutError('missing model request: ' + mode)


budget_usage = {'over-tokens', 'over-cost', 'ordinary-exact', 'ordinary-free', 'ordinary-rates', 'ordinary-default'}
with tempfile.TemporaryDirectory() as tmp, Server(('127.0.0.1', 0), Provider) as server:
    server.timeout = 6
    root = Path(tmp)
    lib = Path(os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug'
    exe = root / 'callback'
    subprocess.run(['cc', '-std=c11', '-Wall', '-Wextra', '-Werror', '-Iinclude', 'tests/callback.c',
                    f'-L{lib}', f'-Wl,-rpath,{lib}', '-luat_ffi', '-o', exe], check=True)
    cwd = root / 'cwd'
    cwd.mkdir()
    endpoint = f'http://127.0.0.1:{server.server_port}/v1'
    opts = dict(model='fixture', endpoint=endpoint, key='offline', cwd=str(cwd), data=str(root / 'data'),
                image_input=True, custom_tools=[ticket, ask, hidden], tools=['lookup_ticket', 'ask_user'])

    def check(action, options):
        return subprocess.check_output([exe, action], input=json.dumps(options, sort_keys=True), text=True, timeout=5)

    schema = root / 'schema.json'
    schema.write_text('{"type":"integer"}')
    libc = ctypes.CDLL(None)
    watch = libc.inotify_init1(os.O_NONBLOCK)
    assert watch >= 0 and libc.inotify_add_watch(watch, os.fsencode(schema), 0x20) >= 0  # IN_OPEN
    try:
        for uri in (schema.as_uri(), endpoint + '/schema.json'):
            external = tool('lookup_ticket', 'id', {'$ref': uri})
            check('reject', dict(opts, custom_tools=[external, ask]))
        assert not select.select([watch, server], [], [], 0)[0]
    finally:
        os.close(watch)
    print('external references rejected without file opens or network connections')

    with tempfile.TemporaryFile(mode='w+') as log, subprocess.Popen(
            [exe, 'run'], stdin=subprocess.PIPE, stdout=log, text=True) as child:
        try:
            child.stdin.write(json.dumps(opts) + '\n')
            child.stdin.flush()
            for mode in ('cancel', *expected, 'close'):
                server.handle_request()
                if mode in expected:
                    server.handle_request()
            assert child.wait(timeout=5) == 0
            log.seek(0)
            sid = log.readline().split()[1]
            frames = {case: [] for case in requests}
            for line in log:
                case, kind, raw = line.split(' ', 2)
                value = json.loads(raw)
                if kind != '1':
                    assert value == requests[case]
                    frames[case].append(kind)
                elif value['update'] == 'persisted' and value['event']['kind'] == 'tool_result':
                    assert value['event']['failed'] == (case in ('cancel', 'invalid', 'deny', 'error', 'hidden'))
                    frames[case].append('result')
        finally:
            if child.poll() is None:
                child.kill()
    for case, stream in frames.items():
        sequence = [] if case == 'hidden' else ['2']
        if case not in ('hidden', 'invalid', 'deny'):
            sequence.append('3')
        if case != 'close':
            sequence.append('result')
        assert stream == sequence, (case, stream)
    print(frames)
    resume = dict(opts, resume=sid)
    for modified in (dict(ticket, description='Changed'), tool('lookup_ticket', 'id', {'type': 'string'})):
        check('reject', dict(resume, custom_tools=[modified, ask, hidden]))
    assert check('resume', resume).strip() == 'session ' + sid
    print('resume accepted reordered object keys, rejected changed description and schema')

    deep = {}
    for _ in range(125):
        deep = {'extra': deep}
    deep['type'] = 'unknown'
    cases = [('deep', deep, 7), ('bad-schema', {'type': 'unknown'}, 7), ('file', {'$ref': schema.as_uri()}, 7),
             ('network', {'$ref': endpoint + '/schema.json'}, 7), ('ordinary0', None, 0)]
    for index, (name, status) in enumerate([('valid', 0), ('wrong', 6), ('malformed', 6),
                                            ('interrupt', 3), ('failure', 2)], 1):
        cases.extend([(name, output_schema, status), ('ordinary' + str(index), None, 0)])
    watch = libc.inotify_init1(os.O_NONBLOCK)
    assert watch >= 0 and libc.inotify_add_watch(watch, os.fsencode(schema), 0x20) >= 0
    with subprocess.Popen([exe, 'structured'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as child:
        try:
            child.stdin.write(json.dumps(opts) + '\n')
            for mode, shape, status in cases:
                value = dict(content=[dict(type='text', text=mode)], output_schema=shape)
                child.stdin.write(f'{status} {json.dumps(value)}\n')
                child.stdin.flush()
                if status != 7:
                    server.handle_request()
                if mode in answers:
                    server.handle_request()
            child.stdin.close()
            assert child.wait(timeout=5) == 0
            sid = child.stdout.readline().split()[1]
            for mode, shape, status in cases:
                calls = int(mode in answers or mode == 'interrupt')
                text = answers.get(mode, mode) if not status else ''
                assert child.stdout.readline() == f'{status} {calls} {text}\n', mode
            assert not select.select([watch, server], [], [], 0)[0]
        finally:
            os.close(watch)
            if child.poll() is None:
                child.kill()
    with sqlite3.connect(f"file:{opts['data']}/sessions.db?mode=ro", uri=True) as db:
        rows = db.execute('SELECT kind, payload_json FROM events WHERE session_id=? ORDER BY sequence', (sid,)).fetchall()
        assert 'TicketOutcome42' not in str(rows)
        assert [json.loads(p)['text'] for k, p in rows if k == 'user'] == [n for n, _, s in cases if s != 7]
        assert [json.loads(p)['text'] for k, p in rows if k == 'assistant_text'] == [
            answers.get(n, n) for n, _, s in cases if s in (0, 6)]
    print('structured FINAL statuses:', [(n, s) for n, _, s in cases])

    rates = dict(input=20000, output=80000, cache_read=30000, cache_write=40000)
    cases = [
        ('zero', dict(max_model_calls=0), 'model_calls'),
        ('unknown', dict(max_cost_usd=1, pricing='unknown'), 'unknown_price'),
        ('auto', dict(max_cost_usd=1, pricing='auto'), 'unknown_price'),
        ('over-tokens', dict(max_tokens=14), 'tokens'),
        ('over-cost', dict(max_cost_usd=0.59, pricing=rates), 'cost'),
        ('ordinary-exact', dict(max_model_calls=1, max_tokens=15, max_cost_usd=0.6, pricing=rates), None),
        ('ordinary-free', dict(max_cost_usd=0.01, pricing=dict.fromkeys(rates, 0)), None),
        ('ordinary-missing', dict(max_model_calls=1), None),
        ('ordinary-rates', dict(pricing=rates), None),
        ('ordinary-default', None, None),
    ]
    with tempfile.TemporaryFile(mode='w+') as log, subprocess.Popen(
            [exe, 'budget'], stdin=subprocess.PIPE, stdout=log, text=True) as child:
        try:
            child.stdin.write(json.dumps(opts) + '\n')
            for bad in ([1, 2, 3, 'auto'], dict(max_tokens=-1), dict(max_model_calls=1.5), dict(max_cost_usd=-1),
                        dict(pricing={'unknown': None}), dict(pricing=[0, 0, 0, 0]), dict(pricing='free'),
                        dict(pricing=dict(input=0)), dict(pricing=dict(rates, cache_write=-1)), dict(max_token=5)):
                child.stdin.write('1 ' + json.dumps(dict(content=[dict(type='text', text='bad')], budget=bad)) + '\n')
            for mode, budget, exceeded in cases:
                value = dict(content=[dict(type='text', text=mode)])
                if budget:
                    value['budget'] = budget
                if mode == 'over-tokens':
                    value['output_schema'] = output_schema
                child.stdin.write(f'{8 if exceeded else 0} {json.dumps(value)}\n')
                child.stdin.flush()
                if exceeded not in ('model_calls', 'unknown_price'):
                    server.handle_request()
            child.stdin.close()
            assert child.wait(timeout=5) == 0 and not select.select([server], [], [], 0)[0]
        finally:
            if child.poll() is None:
                child.kill()
        log.seek(0)
        sid = log.readline().split()[1]
        for mode, budget, exceeded in cases:
            updates = []
            for line in log:
                if not line.startswith('{'):
                    break
                updates.append(json.loads(line))
            assert line == ('8 0 \n' if exceeded else f'0 0 {mode}\n'), (mode, line)
            reports = [u for u in updates if u['update'] == 'budget']
            if not budget or budget.keys() == {'pricing'}:
                assert not reports
                continue
            assert reports == [updates[-1]] and reports[0]['exceeded'] == exceeded, (mode, reports)
            usage = reports[0]['usage']
            assert usage['model_calls'] == int(exceeded not in ('model_calls', 'unknown_price'))
            assert usage['usage_reports'] == int(mode in budget_usage)
            assert usage['unreported_calls'] == int(mode == 'ordinary-missing')
            assert usage['unpriced_reports'] == int(mode == 'over-tokens')
            assert usage['total_tokens'] == (15 if mode in budget_usage else 0)
            assert usage['cost_usd'] == (0.6 if budget.get('pricing') == rates else 0)
            print(mode, exceeded, usage['model_calls'], usage['total_tokens'], usage['cost_usd'])
    with sqlite3.connect(f"file:{opts['data']}/sessions.db?mode=ro", uri=True) as db:
        rows = db.execute('SELECT kind, payload_json FROM events WHERE session_id=? ORDER BY sequence', (sid,)).fetchall()
        assert [json.loads(p)['cost'] for k, p in rows if k == 'usage'] == [0, 0.6, 0.6, 0, 0.6, 0]
        results = [json.loads(p) for k, p in rows if k == 'tool_result']
        assert [r['failed'] for r in results] == [True, True]
        assert not any(k == 'budget' for k, _ in rows)
        print('blocked tools:', [r['output'] for r in results])

    for invalid in ([True, True], dict(timeout_ms=None), dict(timeout_ms=0), dict(timeout_ms=600001),
                    dict(before_model='yes'), dict(unknown=True)):
        check('invalid', dict(opts, hooks=invalid))
    gated = dict(opts, hooks=dict(before_input=True, before_model=True, timeout_ms=350),
                 headers={'X-Client': 'fixture-client'}, system_prompt={'mode': 'replace', 'content': 'fixture-system'})
    cases = [('bad-preflight', '', 7), ('input-denied', 'd', 9), ('ordinary-after-deny', 'aa', 0),
             ('input-cancel', 'c', 3), ('input-timeout', 't', 10), ('input-late', 'l', 10),
             ('ordinary-after-timeout', 'aa', 0), ('zero-limit', 'a', 8), ('model-cancel', 'ac', 3),
             ('model-denied', 'ad', 9), ('model-timeout', 'at', 10), ('model-late', 'al', 10),
             ('retry-hook', 'aad', 9), ('ordinary-last', 'aa', 0)]
    with tempfile.TemporaryFile(mode='w+') as log, subprocess.Popen(
            [exe, 'hooks'], stdin=subprocess.PIPE, stdout=log, text=True) as child:
        try:
            child.stdin.write(json.dumps(gated) + '\n')
            for mode, actions, status in cases:
                limit = 0 if mode == 'zero-limit' else 2 if mode == 'retry-hook' else 1
                value = dict(content=[dict(type='text', text=mode)], budget=dict(max_model_calls=limit))
                if mode.startswith('input-'):
                    value['output_schema'] = output_schema
                    value['content'].append(dict(type='image', mimeType='image/png', data='iVBORw0KGgo='))
                if status == 7:
                    value['output_schema'] = {'type': 'unknown'}
                child.stdin.write(f'{actions} {json.dumps(value)}\n')
                child.stdin.flush()
                if status == 0 or mode == 'retry-hook':
                    server.handle_request()
            child.stdin.close()
            assert child.wait(timeout=6) == 0 and not select.select([server], [], [], 0)[0]
        finally:
            if child.poll() is None:
                child.kill()
        log.seek(0)
        sid = log.readline().split()[1]
        for mode, actions, status in cases:
            hooks, updates = [], []
            for line in log:
                kind, raw = line.split(' ', 1)
                if kind == 'final':
                    break
                (hooks if kind == '4' else updates).append(json.loads(raw))
            assert kind == 'final' and int(raw) == status, (mode, raw, updates[-1:])
            assert len(hooks) == len(actions)
            if hooks:
                assert hooks[0] == dict(hook='before_input', text_blocks=1, image_blocks=int(mode.startswith('input-')))
            for attempt, hook in enumerate(hooks[1:], 1):
                assert hook.pop('estimated_context') > 0 and hook == dict(hook='before_model', attempt=attempt)
            if not actions.startswith('a'):
                assert not updates
            else:
                report = updates[-1]
                assert report['update'] == 'budget' and report['exceeded'] == ('model_calls' if status == 8 else None)
                assert report['usage']['model_calls'] == report['usage']['unreported_calls'] == len(actions) - 1
                assert report['usage']['total_tokens'] == report['usage']['cost_usd'] == 0
            print(mode, 'hooks', len(hooks), 'FINAL', status)
    with sqlite3.connect(f"file:{opts['data']}/sessions.db?mode=ro", uri=True) as db:
        rows = db.execute('SELECT kind, payload_json FROM events WHERE session_id=? ORDER BY sequence', (sid,)).fetchall()
        assert [json.loads(p)['text'] for k, p in rows if k == 'user'] == [n for n, a, _ in cases if a.startswith('a')]
        assert not any(k == 'hook' for k, _ in rows) and 'TicketOutcome42' not in str(rows)
    for actions in ('x', 'ax'):
        value = dict(content=[dict(type='text', text='close-hook')])
        subprocess.run([exe, 'hooks'], input=json.dumps(gated) + '\n' + actions + ' ' + json.dumps(value) + '\n',
                       text=True, stdout=subprocess.PIPE, timeout=5, check=True)
    reopened = dict(gated, resume=sid)
    del reopened['hooks']
    value = dict(content=[dict(type='text', text='resume-no-hooks')], budget=dict(max_model_calls=0))
    result = subprocess.check_output([exe, 'hooks'], input=json.dumps(reopened) + '\n ' + json.dumps(value) + '\n',
                                     text=True, timeout=5)
    assert result.endswith('final 8\n') and not select.select([server], [], [], 0)[0]
