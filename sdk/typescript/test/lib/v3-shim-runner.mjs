import assert from 'node:assert/strict';
import { execFileSync, execFile } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile);
const tsDir = resolve(fileURLToPath(new URL('../..', import.meta.url)));
const ffiInclude = resolve(tsDir, '../uat-ffi/include');
const shimSrc = join(tsDir, 'test/lib/v3_shim.c');
const distUrl = `file://${join(tsDir, 'dist/index.js')}`;

let cachedBuild = null;
process.once('exit', () => {
  if (cachedBuild !== null) {
    try { rmSync(cachedBuild.dir, { recursive: true, force: true }); } catch {}
  }
});

function getShim() {
  if (cachedBuild === null) {
    const dir = mkdtempSync(join(tmpdir(), 'uat-v3-shim-build-'));
    const so = join(dir, 'libv3shim.so');
    execFileSync(process.env.CC || 'cc', [
      '-std=c11', '-O2', '-Wall', '-Wextra', '-Werror', '-shared', '-fPIC', '-pthread',
      `-I${ffiInclude}`, shimSrc, '-o', so,
    ], { stdio: 'pipe' });
    cachedBuild = { dir, so };
  }
  return cachedBuild;
}

export async function runShimChild(scenario, bodySource, { extraEnv = {} } = {}) {
  const { so } = getShim();
  const dir = mkdtempSync(join(tmpdir(), 'uat-v3-shim-run-'));
  const statsPath = join(dir, 'stats.json');
  try {
    const script = `
      import assert from 'node:assert/strict';
      import { openAgentSession, startAgentTurn } from ${JSON.stringify(distUrl)};
      const base = { model: 'fixture', endpoint: 'http://127.0.0.1:9/v1', key: 'k', cwd: '/tmp', data: '/tmp' };
      ${bodySource}
    `;
    const { stdout, stderr } = await execFileAsync(process.execPath, ['--input-type=module', '-e', script], {
      timeout: 30000,
      env: {
        ...process.env,
        LD_PRELOAD: so,
        UAT_V3_SHIM_SCENARIO: scenario,
        UAT_V3_SHIM_STATS: statsPath,
        ...extraEnv,
      },
    });
    assert.equal(stderr, '', `unexpected stderr: ${stderr}`);
    const stats = JSON.parse(readFileSync(statsPath, 'utf8'));
    assert.equal(stats.closeOverlapNext, 0, `uat_v3_close overlapped uat_v3_next: ${JSON.stringify(stats)}`);
    assert.ok(stats.maxInNext <= 1, `concurrent uat_v3_next calls observed: ${JSON.stringify(stats)}`);
    assert.equal(stats.allocs, stats.frees, `buffer alloc/free mismatch: ${JSON.stringify(stats)}`);
    return { stdout, stats };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
