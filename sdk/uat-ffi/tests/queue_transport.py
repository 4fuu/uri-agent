#!/usr/bin/python3
"""Linux C transport test, with deterministic worker frames and IDs above 2**53."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


def worker():
    with os.fdopen(0, 'r+b', buffering=0) as stream:
        def read():
            return json.loads(stream.read(int.from_bytes(stream.read(4), 'big')))

        def write(frame):
            data = json.dumps(frame).encode()
            stream.write(len(data).to_bytes(4, 'big') + data)

        stream.write(b'UAT/2\n')
        assert read()['v3']['queue']
        write(dict(ReadyV3='test'))
        for op in [1, 2, 3]:
            assert read()['Input']['id'] == op
            write(dict(Accepted=dict(id=op, input_id=2**53 + op, kind='prompt')))
            write(dict(Request=dict(id=op, request=op, kind='Approval', json='{}')))
        assert read()['Answer'] == dict(id=2, request=2, answer=dict(Decision=False))
        assert read()['Answer'] == dict(id=1, request=1, answer=dict(Decision=True))
        assert read()['Command'] == dict(id=4, command=dict(op='cancel', op_id='3', input_id=None))
        write(dict(Result=dict(id=4, result=dict(Ok='null'))))
        for op in [1, 2, 3]:
            write(dict(Task=dict(id=op, status=3, json='{}')))
        assert read() == 'Close'
        write('Closed')


if Path(__file__).name == 'uat-worker':
    worker()
else:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        lib = Path(os.getenv('CARGO_TARGET_DIR', 'target')).resolve() / 'debug'
        shutil.copy(lib / 'libuat_ffi.so', root)
        shutil.copy(__file__, root / 'uat-worker')
        (root / 'uat-worker').chmod(0o700)
        exe = root / 'queue'
        subprocess.run(['cc', '-std=c11', '-Wall', '-Wextra', '-Werror', '-Iinclude', 'tests/queue.c',
                        f'-L{root}', f'-Wl,-rpath,{root}', '-luat_ffi', '-o', exe], check=True)
        opts = dict(model='test', endpoint='offline', key='offline', cwd=tmp, data=tmp, queue=True)
        submit = 's ' + json.dumps(dict(content=[dict(type='text', text='test')]))
        lines = [json.dumps(opts), submit, submit, submit, 'n', 'n', 'n', 'n', 'd 1 1 0', 'd 2 1 0',
                 'd 1 0 1', 'c {"op":"cancel","op_id":"3"}', 'n', 'n', 'n', 'n', 'n', 'q', 'n', 'x']
        result = subprocess.check_output([exe], input='\n'.join(lines) + '\n', text=True, timeout=8).splitlines()
        assert result[:4] == ['0 test', '0 1', '0 2', '0 3'], result
        for i, op in [(4, 1), (6, 2), (12, 3)]:
            task = 2**53 + op
            assert result[i].startswith(f'{op} {task} 5 0 ')
            assert json.loads(result[i].split(' ', 4)[4]) == dict(input_id=str(task), kind='prompt')
            if op != 3:
                assert result[i + 1] == f'{op} {task} 2 0 {{}}'
        assert result[8:12] == ['1', '0', '0', '0 4']
        assert result[13] == '4 0 6 0 null'
        assert result[14:17] == [f'{op} {2**53 + op} 0 3 {{}}' for op in (1, 2, 3)]
        assert result[17:] == ['0', '0 0 7 0 ', '0']
        print('mock worker: large IDs, isolated tokens, unread ACCEPTED cancellation and CLOSED passed')
