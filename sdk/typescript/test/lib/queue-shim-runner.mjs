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
const shimSrc = join(tsDir, 'test/lib/queue_shim.c');
const distUrl = `file://${join(tsDir, 'dist/index.js')}`;

let cachedBuild = null;
process.once('exit', () => {
  if (cachedBuild !== null) {
    try { rmSync(cachedBuild.dir, { recursive: true, force: true }); } catch {}
  }
});

function getShim() {
  if (cachedBuild === null) {
    const dir = mkdtempSync(join(tmpdir(), 'uat-qshim-build-'));
    const so = join(dir, 'libqshim.so');
    execFileSync(process.env.CC || 'cc', [
      '-D_POSIX_C_SOURCE=200809L', '-std=c11', '-O2', '-Wall', '-Wextra', '-Werror',
      '-shared', '-fPIC', '-pthread', `-I${ffiInclude}`, shimSrc, '-o', so,
    ], { stdio: 'pipe' });
    cachedBuild = { dir, so };
  }
  return cachedBuild;
}

export async function runQueueShimChild(scenario, bodySource, { extraEnv = {} } = {}) {
  const { so } = getShim();
  const dir = mkdtempSync(join(tmpdir(), 'uat-qshim-run-'));
  const statsPath = join(dir, 'stats.json');
  const cmdLogPath = join(dir, 'cmds.json');
  try {
    const script = `
      import assert from 'node:assert/strict';
      import { openAgentSession, startAgentTurn, AgentCommandError } from ${JSON.stringify(distUrl)};
      const delay = ms => new Promise(r => setTimeout(r, ms));
      const withTimeout = async (p, ms, label) => {
        let t;
        return Promise.race([
          p,
          new Promise((_, rej) => { t = setTimeout(() => rej(new Error('timed out: ' + label)), ms); }),
        ]).finally(() => clearTimeout(t));
      };
      const waitFor = async (cond, ms, label) => {
        const end = Date.now() + ms;
        while (!cond()) {
          if (Date.now() >= end) throw new Error('condition timed out: ' + label);
          await delay(10);
        }
      };
      const base = { model: 'fixture', endpoint: 'http://127.0.0.1:9/v1', key: 'k', cwd: '/tmp', data: '/tmp', queue: true };
      ${bodySource}
    `;
    let stdout = '';
    let stderr = '';
    try {
      const out = await execFileAsync(process.execPath, ['--expose-gc', '--input-type=module', '-e', script], {
        timeout: 30000,
        maxBuffer: 16 * 1024 * 1024,
        env: {
          ...process.env,
          LD_PRELOAD: so,
          UAT_QSHIM_SCENARIO: scenario,
          UAT_V3_SHIM_STATS: statsPath,
          UAT_V3_SHIM_CMDLOG: cmdLogPath,
          ...extraEnv,
        },
      });
      stdout = out.stdout;
      stderr = out.stderr;
    } catch (err) {
      err.message += `\nchild stdout:\n${err.stdout || ''}\nchild stderr:\n${err.stderr || ''}`;
      throw err;
    }
    assert.equal(stderr, '', `unexpected stderr: ${stderr}`);
    assert.ok(existsSync(statsPath), 'shim stats file was not written (session close not called?)');
    const stats = JSON.parse(readFileSync(statsPath, 'utf8'));
    const commands = existsSync(cmdLogPath) ? JSON.parse(readFileSync(cmdLogPath, 'utf8')) : [];
    assert.equal(stats.closeOverlapNextEx, 0, `uat_v3_close overlapped uat_v3_next_ex: ${JSON.stringify(stats)}`);
    assert.ok(stats.maxInNextEx <= 1, `concurrent uat_v3_next_ex calls observed: ${JSON.stringify(stats)}`);
    assert.equal(stats.nextCalls, 0, `uat_v3_next called on queue handle: ${JSON.stringify(stats)}`);
    assert.equal(stats.cancelCalls, 0, `uat_v3_cancel called on queue handle: ${JSON.stringify(stats)}`);
    assert.equal(stats.allocs, stats.frees, `buffer alloc/free mismatch: ${JSON.stringify(stats)}`);
    assert.equal(stats.wrongOpOrToken, 0, `wrong op_id/token/kind passed to decide/respond: ${JSON.stringify(stats)}`);
    assert.equal(stats.decideAfterShutdown, 0, `decide/respond reached FFI after shutdown: ${JSON.stringify(stats)}`);
    return { stdout, stats, commands };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
