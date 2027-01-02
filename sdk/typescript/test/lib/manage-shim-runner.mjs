import assert from 'node:assert/strict';
import { execFile, execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile);
const tsDir = resolve(fileURLToPath(new URL('../..', import.meta.url)));
const ffiInclude = resolve(tsDir, '../uat-ffi/include');
const shimSrc = join(tsDir, 'test/lib/v3_manage_shim.c');
const distUrl = `file://${join(tsDir, 'dist/index.js')}`;

let cachedBuild = null;
process.once('exit', () => {
  if (cachedBuild !== null) {
    try { rmSync(cachedBuild.dir, { recursive: true, force: true }); } catch {}
  }
});

function getShim() {
  if (cachedBuild === null) {
    const dir = mkdtempSync(join(tmpdir(), 'uat-mng-shim-build-'));
    const so = join(dir, 'libmngshim.so');
    execFileSync(process.env.CC || 'cc', [
      '-D_GNU_SOURCE', '-std=c11', '-O2', '-Wall', '-Wextra', '-Werror',
      '-shared', '-fPIC', '-pthread', `-I${ffiInclude}`, shimSrc, '-o', so,
    ], { stdio: 'pipe' });
    cachedBuild = { dir, so };
  }
  return cachedBuild;
}

export async function runManageShimChild(scenario, bodySource, { extraEnv = {} } = {}) {
  const { so } = getShim();
  const dir = mkdtempSync(join(tmpdir(), 'uat-mng-shim-run-'));
  const statsPath = join(dir, 'stats.json');
  const logPath = join(dir, 'requests.jsonl');
  try {
    const script = `
      import assert from 'node:assert/strict';
      import { manageSessions, ManageError } from ${JSON.stringify(distUrl)};
      const delay = ms => new Promise(r => setTimeout(r, ms));
      const withTimeout = async (p, ms, label) => {
        let t;
        return Promise.race([
          p,
          new Promise((_, rej) => { t = setTimeout(() => rej(new Error('timed out: ' + label)), ms); }),
        ]).finally(() => clearTimeout(t));
      };
      ${bodySource}
    `;
    let stdout = '';
    let stderr = '';
    try {
      const out = await execFileAsync(process.execPath, ['--input-type=module', '-e', script], {
        timeout: 30000,
        maxBuffer: 16 * 1024 * 1024,
        env: {
          ...process.env,
          LD_PRELOAD: so,
          UAT_MANAGE_SHIM_SCENARIO: scenario,
          UAT_MANAGE_SHIM_STATS: statsPath,
          UAT_MANAGE_SHIM_LOG: logPath,
          ...extraEnv,
        },
      });
      stdout = out.stdout;
      stderr = out.stderr;
    } catch (err) {
      err.message += `\nchild stdout:\n${err.stdout || ''}\nchild stderr:\n${err.stderr || ''}`;
      throw err;
    }
    assert.equal(stderr, '', `unexpected child stderr: ${stderr}`);
    const stats = JSON.parse(readFileSync(statsPath, 'utf8'));
    const requests = existsSync(logPath)
      ? readFileSync(logPath, 'utf8').trim().split('\n').filter(Boolean).map(l => JSON.parse(l))
      : [];
    assert.equal(stats.mainThreadCalls, 0, `uat_v3_manage called on main thread: ${JSON.stringify(stats)}`);
    assert.equal(stats.allocs, stats.frees, `uat_v3_manage buffer alloc/free mismatch: ${JSON.stringify(stats)}`);
    return { stdout, stats, requests };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
