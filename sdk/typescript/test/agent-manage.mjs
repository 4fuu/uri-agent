import assert from 'node:assert/strict';
import test from 'node:test';
import { runManageShimChild } from './lib/manage-shim-runner.mjs';

const skip = process.platform !== 'linux';

test('manageSessions: all five command shapes send exactly {cwd,data,command} with string cursors and typed frozen results', { skip }, async () => {
  const { stats, requests } = await runManageShimChild('manage-ops', `
    const baseOpts = { cwd: '/tmp/work-proj', data: '/tmp/data-dir' };

    const l1 = await manageSessions({ ...baseOpts, command: { op: 'list' } });
    assert.deepEqual(l1, {
      sessions: [{ session_id: 's-1', name: 'alpha' }, { session_id: 's-2', name: 'beta' }],
      has_more: true,
      next_after: 'cur-1',
    });
    assert.ok(Object.isFrozen(l1) && Object.isFrozen(l1.sessions));

    const l2 = await manageSessions({ ...baseOpts, command: { op: 'list', after: l1.next_after, limit: 50 } });
    assert.equal(l2.has_more, false);
    assert.equal(l2.next_after, null);
    assert.deepEqual(l2.sessions, [{ session_id: 's-3', name: null }]);

    const h1 = await manageSessions({ ...baseOpts, command: { op: 'history', session_id: 'sess-paged', limit: 100 } });
    assert.equal(h1.events.length, 2);
    assert.equal(h1.has_more, true);
    assert.equal(typeof h1.next_after, 'string');
    assert.ok(Object.isFrozen(h1.events));

    const h2 = await manageSessions({ ...baseOpts, command: { op: 'history', session_id: 'sess-paged', after: 'ev-5' } });
    assert.equal(h2.has_more, false);
    assert.equal(h2.next_after, null);

    const rn = await manageSessions({ ...baseOpts, command: { op: 'rename', session_id: 's-1', name: 'renamed-ticket' } });
    assert.deepEqual(rn, { name: 'renamed-ticket' });
    const rnEmpty = await manageSessions({ ...baseOpts, command: { op: 'rename', session_id: 's-1', name: '' } });
    assert.deepEqual(rnEmpty, { name: '' });

    const ar = await manageSessions({ ...baseOpts, command: { op: 'archive', session_id: 's-2' } });
    assert.deepEqual(ar, { archived: true });
    const rs = await manageSessions({ ...baseOpts, command: { op: 'restore', session_id: 's-2' } });
    assert.deepEqual(rs, { archived: false });

    // Concurrent calls resolve independently with their own command responses.
    const many = await Promise.all([
      manageSessions({ ...baseOpts, command: { op: 'list' } }),
      manageSessions({ ...baseOpts, command: { op: 'archive', session_id: 's-9' } }),
      manageSessions({ ...baseOpts, command: { op: 'history', session_id: 'other' } }),
    ]);
    assert.equal(many[0].has_more, true);
    assert.deepEqual(many[1], { archived: true });
    assert.equal(many[2].events[0].text, 'hi');
  `);

  assert.equal(stats.manageCalls, 11);
  assert.equal(stats.allocs, 11);
  assert.equal(stats.frees, 11);
  assert.equal(requests.length, 11);
  for (const r of requests) {
    assert.deepEqual(Object.keys(r).sort(), ['command', 'cwd', 'data'], `request must have only cwd, data, command keys: ${JSON.stringify(r)}`);
    assert.equal(r.cwd, '/tmp/work-proj');
    assert.equal(r.data, '/tmp/data-dir');
  }
  assert.deepEqual(requests[0].command, { op: 'list' }, 'limit omitted by default so native default 50 applies');
  assert.deepEqual(requests[1].command, { op: 'list', after: 'cur-1', limit: 50 });
  assert.equal(typeof requests[1].command.after, 'string');
  assert.deepEqual(requests[2].command, { op: 'history', session_id: 'sess-paged', limit: 100 });
  assert.deepEqual(requests[3].command, { op: 'history', session_id: 'sess-paged', after: 'ev-5' });
  assert.deepEqual(requests[4].command, { op: 'rename', session_id: 's-1', name: 'renamed-ticket' });
  assert.deepEqual(requests[5].command, { op: 'rename', session_id: 's-1', name: '' });
  assert.deepEqual(requests[6].command, { op: 'archive', session_id: 's-2' });
  assert.deepEqual(requests[7].command, { op: 'restore', session_id: 's-2' });
});

test('manageSessions: invalid arguments throw TypeError synchronously before any native/FFI call', { skip }, async () => {
  const { stats, requests } = await runManageShimChild('manage-ops', `
    const okBase = { cwd: '/tmp/w', data: '/tmp/d' };
    const bad = [
      null,
      123,
      {},
      { ...okBase },
      { cwd: '', data: '/tmp/d', command: { op: 'list' } },
      { cwd: '   ', data: '/tmp/d', command: { op: 'list' } },
      { cwd: 123, data: '/tmp/d', command: { op: 'list' } },
      { cwd: 'a\\0b', data: '/tmp/d', command: { op: 'list' } },
      { ...okBase, command: null },
      { ...okBase, command: [] },
      { ...okBase, command: {} },
      { ...okBase, command: { op: 'unknown' } },
      { ...okBase, command: { op: 'list', after: 123 } },
      { ...okBase, command: { op: 'list', after: null } },
      { ...okBase, command: { op: 'list', extra: 1 } },
      { ...okBase, command: { op: 'list', session_id: 's-1' } },
      { ...okBase, command: { op: 'history', sessionId: 's-1' } },
      { ...okBase, command: { op: 'history', session_id: 123 } },
      { ...okBase, command: { op: 'history', session_id: '' } },
      { ...okBase, command: { op: 'history', session_id: 's-1', name: 'x' } },
      { ...okBase, command: { op: 'rename', session_id: 's-1' } },
      { ...okBase, command: { op: 'rename', session_id: 's-1', name: 42 } },
      { ...okBase, command: { op: 'rename', session_id: 's-1', name: 'x', after: 'a' } },
      { ...okBase, command: { op: 'archive', session_id: 's-1', limit: 10 } },
      { ...okBase, command: { op: 'restore', session_id: 's-1', name: 'x' } },
    ];
    for (const limit of [0, 101, -1, 1.5, '50', NaN, Infinity, null]) {
      bad.push({ ...okBase, command: { op: 'list', limit } });
      bad.push({ ...okBase, command: { op: 'history', session_id: 's-1', limit } });
    }
    for (const arg of bad) {
      assert.throws(() => manageSessions(arg), TypeError, 'expected synchronous TypeError for ' + JSON.stringify(arg));
    }
    await delay(30);
    // One valid call after all rejections works and is the ONLY request to reach native shim.
    const ok = await manageSessions({ ...okBase, command: { op: 'list', limit: 1, after: '9' } });
    assert.equal(ok.has_more, true);
  `);
  assert.equal(stats.manageCalls, 1, `only 1 valid request reached FFI out of all inputs, got ${stats.manageCalls}`);
  assert.equal(requests.length, 1);
  assert.deepEqual(requests[0].command, { op: 'list', after: '9', limit: 1 });
});

test('manageSessions: blocking C call runs on background thread while main thread is blocked 600ms in Atomics.wait', { skip }, async () => {
  const { stats, stdout } = await runManageShimChild('manage-blocking', `
    const t0 = Number(process.hrtime.bigint()) / 1e6;
    const p = manageSessions({ cwd: '/tmp/w', data: '/tmp/d', command: { op: 'list' } });
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 600);
    const unblockMs = Number(process.hrtime.bigint()) / 1e6;
    const r = await withTimeout(p, 5000, 'manage after main thread unblock');
    assert.deepEqual(r, { sessions: [], has_more: false, next_after: null });
    process.stdout.write(JSON.stringify({ t0, unblockMs }));
  `);
  const { t0, unblockMs } = JSON.parse(stdout);
  assert.ok(stats.firstStartMs >= t0 && stats.firstStartMs < t0 + 200, `background call started during block: ${JSON.stringify({ t0, stats, unblockMs })}`);
  assert.ok(unblockMs - stats.lastEndMs >= 200, `C call must finish while main thread still blocked (end=${stats.lastEndMs}, unblock=${unblockMs})`);
  assert.ok(stats.lastEndMs - stats.firstStartMs >= 200, 'shim sleep of 250ms actually ran');
});

test('manageSessions: completes while sole libuv threadpool worker is busy (does not use libuv pool for blocking call)', { skip }, async () => {
  const { stats } = await runManageShimChild('manage-ops', `
    import { pbkdf2 } from 'node:crypto';
    let pbkdf2Done = false;
    const slowPool = new Promise((resolve, reject) => {
      pbkdf2('pw', 'salt', 5000000, 32, 'sha512', (err, key) => {
        pbkdf2Done = true;
        if (err) reject(err); else resolve(key);
      });
    });
    await new Promise(r => setTimeout(r, 50));
    assert.equal(pbkdf2Done, false, 'pool job should still be running when manage starts');
    const r = await withTimeout(manageSessions({ cwd: '/tmp/w', data: '/tmp/d', command: { op: 'list' } }), 3000, 'manage with busy pool');
    assert.equal(r.has_more, true);
    assert.equal(pbkdf2Done, false, 'manage resolved while libuv pool was still occupied by pbkdf2');
    await slowPool;
  `, { extraEnv: { UV_THREADPOOL_SIZE: '1' } });
  assert.equal(stats.manageCalls, 1);
});

test('manageSessions: C status codes map to ManageError without auto-retry; malformed OK payloads rejected and buffers freed', { skip }, async () => {
  const { stats, requests } = await runManageShimChild('manage-errors', `
    const base = { cwd: '/tmp/w', data: '/tmp/d' };
    const cases = [
      ['sess-invalid', 'invalid', 1],
      ['sess-busy', 'busy', 4],
      ['sess-unknown', 'unknown', 5],
      ['sess-cancelled', 'cancelled', 3],
      ['sess-code-42', 'failed', 42],
      ['sess-badjson', 'unknown', 5],
      ['sess-badenvelope', 'unknown', 5],
    ];
    for (const [session_id, expectedCode, expectedStatus] of cases) {
      await assert.rejects(
        manageSessions({ ...base, command: { op: 'archive', session_id } }),
        err => err instanceof ManageError
          && err.name === 'ManageError'
          && err.code === expectedCode
          && err.statusCode === expectedStatus,
      );
    }
  `);
  assert.equal(stats.manageCalls, 7, 'no automatic retries on error codes');
  assert.equal(requests.length, 7);
  assert.equal(stats.allocs, 2, 'two OK-with-bytes error cases allocated buffers');
  assert.equal(stats.frees, 2);
});
