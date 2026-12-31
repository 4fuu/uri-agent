"""Combine the three tested npm archives on the Linux release runner."""

from pathlib import Path
import shutil
import subprocess
import sys
import tarfile


root = Path(sys.argv[1]).resolve()
package = root / 'package'
for target, platform in [('x86_64-unknown-linux-gnu', 'linux-x64'),
                         ('aarch64-apple-darwin', 'darwin-arm64'),
                         ('x86_64-pc-windows-msvc', 'win32-x64')]:
    archive, = (root / f'sdk-{target}').rglob('*.tgz')
    with tarfile.open(archive) as tar:
        tar.extractall(archive.parent, filter='data')
    source = archive.parent / 'package'
    if not package.exists():
        shutil.copytree(source, package, ignore=shutil.ignore_patterns('dist'))
        (package / 'dist').mkdir()
        for name in ('index.js', 'index.d.ts'):
            shutil.copyfile(source / 'dist' / name, package / 'dist' / name)
    native = package / 'dist' / platform
    native.mkdir()
    for file in source.rglob('*'):
        if not file.is_file():
            continue
        shared = package / file.relative_to(source)
        if shared.is_file():
            if shared.read_bytes() != file.read_bytes():
                raise ValueError(f'Inconsistent package input: {file}')
        elif file.parent == source / 'dist':
            shutil.copyfile(file, native / file.name)
            (native / file.name).chmod(0o755)
        else:
            raise ValueError(f'Unexpected package input: {file}')

subprocess.run(['npm', 'pack', '--offline', '--ignore-scripts', '--pack-destination', root],
               cwd=package, check=True)
archive, = root.glob('*.tgz')
verifier = Path(__file__).resolve().parents[2] / 'licenses/verify_sdk_licenses.py'
subprocess.run([sys.executable, verifier, archive, '--kind', 'npm-tarball',
                '--bundle', 'node-native'], check=True)
