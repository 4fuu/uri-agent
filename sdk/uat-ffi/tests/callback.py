"""Linux: cargo build --locked && python3 tests/callback.py"""
import ctypes
import json
import os
import select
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


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        tools = {t['function']['name']: t['function'] for t in body['tools']}
        assert sorted(tools) == ['ask_user', 'lookup_ticket']
        for item in (ticket, ask):
            desc = tools[item['name']]
            assert desc['description'] == item['description'] and desc['parameters'] == item['parameters']
        messages = body['messages']
        if mode not in requests:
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
            assert result['tool_call_id'] == mode and expected[mode] in str(result['content']), result
            delta, reason = {'content': mode}, 'stop'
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
        raise TimeoutError('missing model request: ' + mode)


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
