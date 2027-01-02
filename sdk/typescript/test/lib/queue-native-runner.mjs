import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile);
const tsDir = resolve(fileURLToPath(new URL('../..', import.meta.url)));
const distUrl = `file://${join(tsDir, 'dist/index.js')}`;
const workerSrc = join(tsDir, 'test/lib/queue_worker.py');

export async function runNativeQueueChild(scenario, bodySource, { timeoutMs = 25000, sharedStatePath } = {}) {
  assert.equal(process.platform, 'linux', 'native queue worker runner requires Linux');
  const libDir = process.env.CARGO_TARGET_DIR
    ? resolve(process.env.CARGO_TARGET_DIR, 'debug')
    : resolve(tsDir, '../uat-ffi/target/debug');
  const libSrc = join(libDir, 'libuat_ffi.so');
  if (!existsSync(libSrc)) {
    throw new Error(`libuat_ffi.so not found at ${libSrc}; build sdk/uat-ffi with CARGO_TARGET_DIR first`);
  }

  const runDir = mkdtempSync(join(tmpdir(), 'uat-qnative-'));
  try {
    copyFileSync(libSrc, join(runDir, 'libuat_ffi.so'));
    copyFileSync(workerSrc, join(runDir, 'uat-worker'));
    chmodSync(join(runDir, 'uat-worker'), 0o755);
    const cwd = join(runDir, 'work');
    const data = join(runDir, 'private');
    mkdirSync(cwd);
    mkdirSync(data);
    const logPath = join(runDir, 'worker.jsonl');
    const statePath = sharedStatePath || join(runDir, 'ledger.json');
    writeFileSync(join(runDir, 'uat-worker-config.json'), JSON.stringify({ scenario, logPath, statePath }));

    const script = `
      import assert from 'node:assert/strict';
      import { openAgentSession, startAgentTurn, AgentCommandError, SessionOpenError } from ${JSON.stringify(distUrl)};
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
      const base = ${JSON.stringify({ model: 'fixture', endpoint: 'http://127.0.0.1:9/v1', key: 'k', cwd, data, queue: true })};
      ${bodySource}
    `;

    let stdout = '';
    let stderr = '';
    try {
      const out = await execFileAsync(process.execPath, ['--input-type=module', '-e', script], {
        timeout: timeoutMs,
        maxBuffer: 16 * 1024 * 1024,
        env: {
          ...process.env,
          LD_LIBRARY_PATH: runDir,
        },
      });
      stdout = out.stdout;
      stderr = out.stderr;
    } catch (err) {
      const workerErr = existsSync(logPath + '.err') ? readFileSync(logPath + '.err', 'utf8') : '';
      err.message += `\nchild stdout:\n${err.stdout || ''}\nchild stderr:\n${err.stderr || ''}\nworker log:\n${existsSync(logPath) ? readFileSync(logPath, 'utf8') : ''}\nworker errors:\n${workerErr}`;
      throw err;
    }

    assert.equal(stderr, '', `unexpected child stderr: ${stderr}`);
    const log = existsSync(logPath)
      ? readFileSync(logPath, 'utf8').trim().split('\n').filter(Boolean).map(l => JSON.parse(l))
      : [];
    const state = existsSync(statePath) ? JSON.parse(readFileSync(statePath, 'utf8')) : null;
    return { stdout, stderr, log, state };
  } finally {
    rmSync(runDir, { recursive: true, force: true });
  }
}
