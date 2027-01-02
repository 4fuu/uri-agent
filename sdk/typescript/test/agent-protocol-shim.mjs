import assert from 'node:assert/strict';
import test from 'node:test';
import { runShimChild } from './lib/v3-shim-runner.mjs';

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
