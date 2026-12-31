import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, readFileSync, readlinkSync, rmSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { openSession } from '@4fu/uat-sdk';

for (const name of ['LD_LIBRARY_PATH', 'LD_PRELOAD', 'NODE_PATH', 'NODE_OPTIONS']) {
  assert.equal(process.env[name], undefined);
}
const entry = dirname(fileURLToPath(import.meta.resolve('@4fu/uat-sdk')));
assert.ok(entry.endsWith(join('node_modules', '@4fu/uat-sdk', 'dist')));
const dist = dirname(Object.keys(createRequire(import.meta.url).cache).find(file => file.endsWith('uat.node')));
assert.ok(dist === entry || dist === join(entry, `${process.platform}-${process.arch}`));
if (process.platform === 'linux') assert.ok(readFileSync('/proc/self/maps', 'utf8').split('\n').some(
  line => line.endsWith(` ${join(dist, 'libuat_ffi.so')}`)), 'library mapped from installed sibling');
const root = mkdtempSync(join(tmpdir(), 'uat-installed-loader-'));
mkdirSync(join(root, 'work'));
try {
  const session = await openSession({
    model: 'fixture', endpoint: 'http://127.0.0.1:9/v1', key: 'fixture',
    cwd: join(root, 'work'), data: join(root, 'private'),
  });
  try {
    assert.ok(session.id.length > 0);
    if (process.platform === 'linux') {
      const children = readFileSync(`/proc/self/task/${process.pid}/children`, 'utf8').trim().split(/\s+/).filter(Boolean);
      const executables = children.map(pid => readlinkSync(`/proc/${pid}/exe`));
      assert.ok(executables.includes(join(dist, 'uat-worker')), 'worker spawned from installed sibling');
    }
  } finally {
    assert.deepEqual(await session.close(), { status: 'closed' });
  }
} finally {
  rmSync(root, { recursive: true, force: true });
}
console.log('PASS: actual library mapping and worker executable are installed adjacent binaries');
