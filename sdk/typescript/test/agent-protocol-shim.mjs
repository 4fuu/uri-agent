import assert from 'node:assert/strict';
import { execFileSync, execFile } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import test from 'node:test';

const execFileAsync = promisify(execFile);
const tsDir = resolve(fileURLToPath(new URL('..', import.meta.url)));
const ffiInclude = resolve(tsDir, '../uat-ffi/include');
const shimSrc = join(tsDir, 'test/lib/v3_shim.c');
const distUrl = `file://${join(tsDir, 'dist/index.js')}`;

let cachedBuild = null;
test.after(() => {
  if (cachedBuild !== null) rmSync(cachedBuild.dir, { recursive: true, force: true });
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

async function runShimChild(scenario, bodySource) {
  const { so } = getShim();
  const dir = mkdtempSync(join(tmpdir(), 'uat-v3-shim-run-'));
  const statsPath = join(dir, 'stats.json');
  try {
    const script = `
      import assert from 'node:assert/strict';
      import { openAgentSession } from ${JSON.stringify(distUrl)};
      const base = { model: 'fixture', endpoint: 'http://127.0.0.1:9/v1', key: 'k', cwd: '/tmp', data: '/tmp' };
      ${bodySource}
    `;
    const { stdout, stderr } = await execFileAsync(process.execPath, ['--input-type=module', '-e', script], {
      timeout: 25000,
      env: {
        ...process.env,
        LD_PRELOAD: so,
        UAT_V3_SHIM_SCENARIO: scenario,
        UAT_V3_SHIM_STATS: statsPath,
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

const skip = process.platform !== 'linux';

test('native reader drains all 61 frames while main thread is blocked 300ms inside onEvent; buffers freed once', { skip }, async () => {
  const { stdout, stats } = await runShimChild('burst', `
    let unblockedAtMs = 0;
    let firstUpdateMs = 0;
    let updates = 0;
    let blockedFlag = false;
    const s = await openAgentSession({ ...base, onEvent: ev => {
      if (ev.type === 'update') {
        updates++;
        if (!blockedFlag) {
          blockedFlag = true;
          firstUpdateMs = Number(process.hrtime.bigint()) / 1e6;
          Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 300);
          unblockedAtMs = Number(process.hrtime.bigint()) / 1e6;
        }
      }
    } });
    const r = await s.run('go');
    assert.deepEqual(r, { id: 1, status: 'completed', text: 'burst-done' });
    assert.equal(updates, 60, 'expected exactly 60 update events');
    assert.deepEqual(await s.close(), { status: 'closed' });
    process.stdout.write(JSON.stringify({ unblockedAtMs, firstUpdateMs }));
  `);
  const times = JSON.parse(stdout);
  assert.ok(times.unblockedAtMs - times.firstUpdateMs >= 280, `expected >=280ms main-thread block, saw ${JSON.stringify(times)}`);
  assert.ok(stats.lastNextEndMs < times.unblockedAtMs,
    `native reader did not finish before main thread unblocked: lastNextEndMs=${stats.lastNextEndMs}, unblockedAtMs=${times.unblockedAtMs}`);
  assert.equal(stats.allocs, 61);
  assert.equal(stats.submitCalls, 1);
});

test('gap marker and persisted replay are delivered in order; replay never authorizes; fresh single-use token per input', { skip }, async () => {
  const { stats } = await runShimChild('gap', `
    const updates = [];
    const approvals = [];
    const s = await openAgentSession(base);
    const r1 = await s.run('first', {
      approve: req => { approvals.push(req); return true; },
      onEvent: ev => { if (ev.type === 'update') updates.push(ev.update); },
    });
    assert.deepEqual(r1, { id: 1, status: 'completed', text: 'final-after-decide' });
    assert.deepEqual(updates.map(u => u.update), ['transient', 'gap', 'persisted']);
    assert.equal(updates[1].after, 4);
    assert.equal(updates[2].event.sequence, 5);
    assert.equal(approvals.length, 1);
    assert.equal(approvals[0].name, 'write');
    assert.deepEqual(approvals[0].arguments, { path: 'x.txt', content: 'v' });

    // Second input gets a fresh token and passes allow=0 to decide.
    const r2 = await s.run('second', { approve: () => false });
    assert.deepEqual(r2, { id: 2, status: 'completed', text: 'final-after-decide' });
    assert.deepEqual(await s.close(), { status: 'closed' });
  `);
  assert.equal(stats.submitCalls, 2);
  assert.equal(stats.decideCalls, 2, 'both turns decided once with their own token');
  assert.equal(stats.lastAllow, 0, 'second turn denial sent allow=0 with fresh token');
  assert.equal(stats.allocs, 10);
});

test('uat_v3_next returning UNKNOWN yields unknown turn, poisons further submit and reports unknown close', { skip }, async () => {
  const { stats } = await runShimChild('unknown-next', `
    const s = await openAgentSession(base);
    const r1 = await s.run('first');
    assert.deepEqual(r1, { id: 1, status: 'unknown' });
    assert.deepEqual(s.submit('again'), { status: 'unknown' });
    assert.deepEqual(await s.run('again'), { id: null, status: 'unknown' });
    assert.deepEqual(await s.close(), { status: 'unknown' });
  `);
  assert.equal(stats.submitCalls, 1, 'poisoned session called uat_v3_submit again');
  assert.equal(stats.allocs, 1, 'only one UPDATE buffer allocated');
});

test('close while native uat_v3_next is blocked on an unanswered approval cancels first, joins reader, then closes exclusively', { skip }, async () => {
  const { stats } = await runShimChild('hang-approval', `
    const s = await openAgentSession({ ...base, approve: () => new Promise(() => {}) });
    const t = s.submit('hang');
    assert.equal(t.status, 'submitted');
    await new Promise(r => setTimeout(r, 100));
    const t0 = Date.now();
    const [cr, tr] = await Promise.all([s.close(), t.result]);
    const elapsed = Date.now() - t0;
    assert.deepEqual(cr, { status: 'closed' });
    assert.equal(tr.id, 1);
    assert.ok(elapsed < 2500, 'close waited for the 3s native timeout instead of cancelling the blocked reader');
    process.stdout.write(JSON.stringify({ elapsed }));
  `);
  assert.equal(stats.allocs, 1);
});
