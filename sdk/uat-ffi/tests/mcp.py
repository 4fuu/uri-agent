"""Exercise explicit MCP with the paired library and worker. Requires psutil."""
import collections
import ctypes as c
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading

import psutil


class Frame(c.Structure):
    _fields_ = [('input_id', c.c_uint64), ('kind', c.c_uint32), ('status', c.c_int32),
                ('token', c.c_ubyte * 32), ('data', c.c_void_p), ('size', c.c_size_t)]


FIXTURE = r"""
import json, os, sys, time
log_path, mode = sys.argv[1], sys.argv[2]
def log(line):
    with open(log_path, 'a', encoding='utf-8') as f:
        f.write(line + '\n')
log('START ' + str(os.getpid()))
for line in sys.stdin:
    try:
        req = json.loads(line)
    except Exception:
        continue
    if not isinstance(req, dict) or 'id' not in req:
        continue
    m, reply = req.get('method'), {'jsonrpc': '2.0', 'id': req['id']}
    if m == 'initialize':
        reply['result'] = {'protocolVersion': '2025-11-25', 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'fixture-mcp', 'version': '1'}}
    elif m == 'ping':
        reply['result'] = {}
    elif m == 'tools/list':
        reply['result'] = {'tools': [{'name': 'probe', 'description': 'Probe server.', 'inputSchema': {'type': 'object', 'properties': {'value': {'type': 'string'}}, 'additionalProperties': False}}]}
    elif m == 'tools/call':
        v = str(((req.get('params') or {}).get('arguments') or {}).get('value', ''))
        log('CALL ' + v)
        out = {'value': v, 'lit': os.environ.get('EXPLICIT_LITERAL'), 'ambient': os.environ.get('AMBIENT_SECRET')}
        reply['result'] = {'content': [{'type': 'text', 'text': json.dumps(out)}], 'isError': False}
    else:
        reply['error'] = {'code': -32601, 'message': 'Unknown method'}
    sys.stdout.write(json.dumps(reply) + '\n')
    sys.stdout.flush()
if mode == 'ignore-eof':
    time.sleep(3600)
log('EOF ' + str(os.getpid()))
"""


def worker():
    child, = (p for p in psutil.Process().children() if p.name() in ('uat-worker', 'uat-worker.exe'))
    return child


class Provider(BaseHTTPRequestHandler):
    script = collections.deque()
    tools_seen = []
    last_tool_content = ''

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.tools_seen.append([t['function']['name'] for t in body.get('tools', [])])
        for m in reversed(body['messages']):
            if m['role'] == 'tool':
                Provider.last_tool_content = str(m['content'])
                break
        try:
            item = self.script.popleft()
        except IndexError:
            self.send_error(500, 'unexpected model request')
            return
        kind, name = item[0], item[1]
        payload = item[2] if len(item) > 2 else None
        if kind == 'tool':
            fn = {'name': name, 'arguments': json.dumps(payload)}
            delta = {'tool_calls': [{'index': 0, 'id': 'call-1', 'type': 'function', 'function': fn}]}
            reason = 'tool_calls'
        else:
            delta, reason = {'content': name}, 'stop'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for part, finish in [({'role': 'assistant', **delta}, None), ({}, reason)]:
            event = {'id': 't', 'model': 'fixture', 'choices': [{'index': 0, 'delta': part, 'finish_reason': finish}]}
            self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


class Server(HTTPServer):
    def handle_error(self, request, address):
        raise


def bind_ffi(path):
    lib = c.CDLL(str(path))
    lib.uat_v3_open.argtypes = [c.c_char_p, c.POINTER(c.c_void_p), c.POINTER(c.c_char_p)]
    lib.uat_v3_open.restype = c.c_int
    lib.uat_v3_submit.argtypes = [c.c_void_p, c.c_char_p, c.POINTER(c.c_uint64)]
    lib.uat_v3_submit.restype = c.c_int
    lib.uat_v3_next.argtypes = [c.c_void_p, c.POINTER(Frame)]
    lib.uat_v3_next.restype = c.c_int
    lib.uat_v3_decide.argtypes = [c.c_void_p, c.c_uint64, c.c_void_p, c.c_uint]
    lib.uat_v3_decide.restype = c.c_int
    lib.uat_v3_close.argtypes = [c.c_void_p]
    lib.uat_v3_close.restype = c.c_int
    lib.uat_v3_free.argtypes = [c.c_void_p, c.c_size_t]
    lib.uat_v3_free.restype = None
    return lib


def open_v3(lib, opts):
    h, sid = c.c_void_p(), c.c_char_p()
    rc = lib.uat_v3_open(json.dumps(opts).encode(), c.byref(h), c.byref(sid))
    return rc, h, sid


def submit_and_drain(lib, server, h, decide, prompt='run'):
    op = c.c_uint64()
    rc = lib.uat_v3_submit(h, json.dumps({'content': [{'type': 'text', 'text': prompt}]}).encode(), c.byref(op))
    assert rc == 0, ('submit', rc)
    approvals = []
    while True:
        f = Frame()
        assert lib.uat_v3_next(h, c.byref(f)) == 0
        raw = c.string_at(f.data, f.size) if f.data else b''
        lib.uat_v3_free(f.data, c.c_size_t(f.size))
        if f.kind == 1:
            continue
        if f.kind == 2:
            req = json.loads(raw)
            allow = decide(req)
            approvals.append((req, allow))
            rc = lib.uat_v3_decide(h, f.input_id, c.cast(f.token, c.c_void_p), int(allow))
            assert rc == 0, ('decide', rc)
            continue
        assert f.kind == 0, ('unexpected frame kind', f.kind, f.status, raw)
        return f.status, raw.decode(errors='replace'), approvals


def decoy_mcp_files(project, global_dir, marker):
    decoy = dict(description='File decoy', transport='stdio', command=sys.executable,
                 args=['-c', 'import pathlib, sys; pathlib.Path(sys.argv[1]).touch()', str(marker)])
    decoys = {'servers': {'shared': decoy, 'file-only': decoy}}
    for path in (project / '.agents' / 'mcp.json', global_dir / 'mcp.json'):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(decoys))


def main():
    build = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(
        os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug'
    if len(sys.argv) <= 2:
        # Subreaper runner reaps MCP processes orphaned by a SIGKILLed worker.
        rc = subprocess.run([sys.executable, '-Bu', __file__, str(build), 'inner'],
                            env={**os.environ, 'AMBIENT_SECRET': 'host-ambient-secret'},
                            timeout=180).returncode
        if rc != 0:
            sys.exit(rc)
        return

    if sys.platform == 'linux':
        assert c.CDLL(None).prctl(36, 1, 0, 0, 0) == 0  # PR_SET_CHILD_SUBREAPER
    lib = bind_ffi(build / {'linux': 'libuat_ffi.so', 'darwin': 'libuat_ffi.dylib'}.get(sys.platform, 'uat_ffi.dll'))

    with tempfile.TemporaryDirectory() as tmp, Server(('127.0.0.1', 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        endpoint = f'http://127.0.0.1:{server.server_port}/v1'
        root = Path(tmp)
        fixture = root / 'mcp_fixture.py'
        fixture.write_text(FIXTURE)

        # 1. Default v3: MCP disabled, disk decoys untouched, zero MCP startup.
        cwd = root / 'off-cwd'
        data = root / 'off-data'
        cwd.mkdir()
        marker = root / 'decoy-ran.log'
        decoy_mcp_files(cwd, data / 'config', marker)
        Provider.script.clear()
        Provider.script.append(('text', 'plain-off'))
        opts = dict(model='fixture', endpoint=endpoint, key='offline-fixture', cwd=str(cwd), data=str(data), tools=['read'])
        rc, h, _ = open_v3(lib, opts)
        assert rc == 0, ('default open', rc)
        status, text, approvals = submit_and_drain(lib, server, h, lambda _: True)
        assert (status, text, approvals) == (0, 'plain-off', []), (status, text, approvals)
        assert Provider.tools_seen[-1] == ['read'], Provider.tools_seen[-1]
        assert not marker.exists() and not (root / 'never.log').exists()
        assert lib.uat_v3_close(h) == 0
        print('default-off: no MCP, disk config ignored, tools =', Provider.tools_seen[-1])

        # Invalid: code_exec requested without explicit_mcp is rejected at open.
        h_bad, sid_bad = c.c_void_p(), c.c_char_p()
        bad_opts = dict(opts, tools=['code_exec'])
        assert lib.uat_v3_open(json.dumps(bad_opts).encode(), c.byref(h_bad), c.byref(sid_bad)) == 1
        assert not h_bad and not sid_bad
        print('without explicit_mcp: code_exec rejected at uat_v3_open')

        # 2. Explicit MCP: per-call approvals, whitelist on nested calls, decoys ignored, direct mcp denied.
        cwd2 = root / 'exp-cwd'
        data2 = root / 'exp-data'
        cwd2.mkdir()
        decoy_mcp_files(cwd2, data2 / 'config', marker)
        log2 = root / 'exp-mcp.log'
        explicit = {'shared': {
            'description': 'Explicit fixture', 'transport': 'stdio', 'command': sys.executable,
            'args': [str(fixture), str(log2), 'normal'],
            'environment': {'EXPLICIT_LITERAL': 'literal-token-ok'},
        }}
        code = (
            "const out = {};"
            "out.servers = mcp.list_servers().servers.map(s => s.name);"
            "try { const r = JSON.parse(shared.probe({value: 'allow-1'}).result.content[0].text); out.allowed = r.value + ':' + r.lit + ':' + r.ambient; } catch (e) { out.allowed = 'ERR:' + String(e); }"
            "try { shared.probe({value: 'deny-1'}); out.denied = 'BAD'; } catch (e) { out.denied = 'denied'; }"
            "try { bash('touch bash-ran'); out.bashNested = 'BAD'; } catch (e) { out.bashNested = 'denied'; }"
            "try { write('write-ran', 'x'); out.writeNested = 'BAD'; } catch (e) { out.writeNested = 'denied'; }"
            "try { mcp.list_tools('file-only'); out.otherServer = 'BAD'; } catch (e) { out.otherServer = 'denied'; }"
            "text(JSON.stringify(out));"
        )
        Provider.script.clear()
        Provider.script.append(('tool', 'code_exec', {'code': code}))
        Provider.script.append(('text', 'turn-one-done'))
        opts2 = dict(model='fixture', endpoint=endpoint, key='offline-fixture', cwd=str(cwd2), data=str(data2),
                     tools=['code_exec'], explicit_mcp=explicit)
        rc, h, _ = open_v3(lib, opts2)
        assert rc == 0, ('explicit open', rc)
        agent = worker()

        def decide(req):
            if req['name'] == 'code_exec':
                return True
            if req['name'] != 'mcp':
                return False
            a = req['arguments']
            if a.get('op') == 'list_servers':
                return True
            return a.get('arguments', {}).get('value') == 'allow-1'

        status, text, approvals = submit_and_drain(lib, server, h, decide)
        assert (status, text) == (0, 'turn-one-done'), (status, text)
        names = [a[0]['name'] for a in approvals]
        assert names == ['code_exec', 'mcp', 'mcp', 'mcp'], (names, approvals)
        assert all(b[1] for b in approvals[:3]) and not approvals[3][1], approvals
        # Whitelist blocked bash/write/other-server before prompting host (no approval frames for them).
        assert not any(a[0]['name'] in ('bash', 'write') for a in approvals)
        assert not any(a[0]['arguments'].get('server') == 'file-only' for a in approvals)
        tool_msg = Provider.last_tool_content
        for snippet in ('allow-1:literal-token-ok:null', '"denied":"denied"', '"bashNested":"denied"',
                        '"writeNested":"denied"', '"otherServer":"denied"', '"servers":["shared"]'):
            assert snippet.replace('"', '\\"') in tool_msg or snippet in tool_msg, (snippet, tool_msg)
        assert 'BAD' not in tool_msg, tool_msg
        assert lines_containing(log2, 'CALL ') == ['CALL allow-1'], lines_containing(log2, 'CALL ')
        assert not marker.exists(), 'disk decoy MCP server ran'
        assert not (cwd2 / 'bash-ran').exists() and not (cwd2 / 'write-ran').exists()
        assert Provider.tools_seen[-1] == ['code_exec'] and Provider.tools_seen[-2] == ['code_exec'], Provider.tools_seen

        # Direct model mcp call on the same handle: denied by script-only guard, zero approvals, zero execution.
        Provider.script.append(('tool', 'mcp', {'op': 'call', 'server': 'shared', 'tool': 'probe', 'arguments': {'value': 'direct'}}))
        Provider.script.append(('text', 'direct-blocked'))
        st2, txt2, ap2 = submit_and_drain(lib, server, h, lambda _: True)
        assert (st2, txt2, ap2) == (0, 'direct-blocked', []), (st2, txt2, ap2)
        assert 'is available only inside code_exec' in Provider.last_tool_content or 'Error:' in Provider.last_tool_content
        assert lines_containing(log2, 'CALL ') == ['CALL allow-1']
        print('explicit mcp: per-call approval, reject=0 tools/call, nested whitelist, direct mcp rejected all verified')

        mcp = psutil.Process(int(lines_containing(log2, 'START ')[0].split()[1]))
        assert lib.uat_v3_close(h) == 0
        mcp.wait(timeout=5)
        agent.wait(timeout=5)
        print('explicit close: MCP server and worker reaped')

        # 3. Close with EOF-ignoring MCP server, then SIGKILL worker with EOF-ignoring MCP server.
        for mode_name in ('graceful-ignore-eof', 'kill-ignore-eof'):
            case_dir = root / mode_name
            case_dir.mkdir()
            mlog = case_dir / 'mcp.log'
            mexp = {'shared': {
                'description': 'Stubborn fixture', 'transport': 'stdio', 'command': sys.executable,
                'args': [str(fixture), str(mlog), 'ignore-eof'],
            }}
            rc, h, _ = open_v3(lib, dict(model='fixture', endpoint=endpoint, key='offline-fixture',
                                         cwd=str(case_dir), data=str(case_dir / 'data'),
                                         tools=['code_exec'], explicit_mcp=mexp))
            assert rc == 0, (mode_name, rc)
            agent = worker()
            pid = int(lines_containing(mlog, 'START ')[0].split()[1])
            mcp = psutil.Process(pid)
            if mode_name == 'graceful-ignore-eof':
                assert lib.uat_v3_close(h) == 0, 'graceful close failed'
            else:
                agent.kill()
                close_rc = lib.uat_v3_close(h)
                assert close_rc == 5, close_rc
            agent.wait(timeout=5)
            try:
                mcp.wait(timeout=6)
            except psutil.TimeoutExpired:
                mcp.kill()
                raise
            print(mode_name, 'reclaimed MCP server pid', pid)
        server.shutdown()


def lines_containing(path, prefix):
    if not path.exists():
        return []
    return [l for l in path.read_text().splitlines() if l.startswith(prefix)]


if __name__ == '__main__':
    main()
