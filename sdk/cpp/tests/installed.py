"""Compile and run consumers using only the unpacked release archive."""

from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile


consumers = {
    'c': '''#include <uat.h>
int main(int argc, char **argv) {
    uat_v2_options options = {"fixture", "http://127.0.0.1:9/v1", "fixture", argv[1], argv[2], NULL, UAT_V2_NONE};
    uat_v2_session *session;
    const char *id;
    if (uat_v2_open(&options, &session, &id) != UAT_V2_OK || !id || !*id) return 1;
    return uat_v2_close(session);
}''',
    'cpp': '''#include <uat/uat.hpp>
int main(int argc, char **argv) {
    uat::session_options options{"fixture", "http://127.0.0.1:9/v1", "fixture", argv[1], argv[2]};
    auto opened = uat::session::open(options);
    if (!opened.ok() || opened.handle->id().empty()) return 1;
    return opened.handle->close() != uat::status::ok;
}''',
}

with tempfile.TemporaryDirectory() as temporary:
    root = Path(temporary).resolve()
    with tarfile.open(sys.argv[1]) as archive:
        archive.extractall(root, filter='data')
    prefix, = root.iterdir()
    for language, source in consumers.items():
        name = f'consumer.{language}'
        (prefix / name).write_text(source)
        exe = prefix / 'lib' / f'{language}-test.exe'
        if sys.platform == 'win32':
            flags = ['/std:c++17', '/EHsc'] if language == 'cpp' else ['/std:c11']
            command = ['cl', *flags, '/Iinclude', name, 'lib/uat_ffi.dll.lib', f'/Fe:{exe}']
        else:
            flags = ['c++', '-std=c++17'] if language == 'cpp' else ['cc', '-std=c11']
            command = [*flags, '-Iinclude', name, '-Llib', '-luat_ffi',
                       f'-Wl,-rpath,{prefix / "lib"}', '-o', exe]
        subprocess.run(command, cwd=prefix, check=True)
        subprocess.run([exe, root, root / language], cwd=root, check=True, timeout=30)
