import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { existsSync, mkdtempSync, mkdirSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { once } from 'node:events';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { Worker } from 'node:worker_threads';
import { openAgentSession, startAgentTurn, startTurn } from '@4fu/uat-sdk';
import {
  isOpenFailure,
  makeFixture,
  openHandlesUnder,
  replyText,
  replyTool,
  waitFor,
  withTimeout,
  workerChildren,
} from './lib/v3-fixture.mjs';

const execFileAsync = promisify(execFile);
const databaseScript = fileURLToPath(new URL('./database.js', import.meta.url));

async function databaseSummary(data) {
  const { stdout } = await execFileAsync(process.execPath, [databaseScript, join(data, 'sessions.db'), 'summary'], { timeout: 10000 });
  return JSON.parse(stdout);
}

test('cancellation is scoped to input ID: late and stale cancels never touch later turns', async t => {
  const heldTwo = Promise.withResolvers();
  const heldThree = Promise.withResolvers();
  const releaseThree = Promise.withResolvers();
  let seq = 0;
  const f = await makeFixture(t, (req, res) => {
    const text = JSON.stringify(req.body.messages.at(-1).content);
    if (text.includes('cancel-two')) {
      heldTwo.resolve(res);
      return;
    }
    if (text.includes('hold-three')) {
      heldThree.resolve();
      releaseThree.promise.then(() => replyText(res, 'finished-three'));
      return;
    }
    seq++;
    replyText(res, 'ok-' + seq);
  });
  const s = await f.open();

  const t1 = s.submit('first');
  assert.deepEqual(await t1.result, { id: 1, status: 'completed', text: 'ok-1' });

  const t2 = s.submit('cancel-two');
  assert.equal(t2.id, 2);
  const res2 = await heldTwo.promise;
  const disconnected2 = once(res2, 'close');
  await delay(30);
  t2.cancel();
  t2.cancel();
  assert.deepEqual(await withTimeout(t2.result, 8000, 't2 cancel'), { id: 2, status: 'cancelled' });
  await disconnected2;

  const t3 = s.submit('hold-three');
  assert.equal(t3.id, 3);
  await heldThree.promise;
  // Stale cancels for settled/cancelled IDs 1 and 2 must never cancel active turn 3.
  t1.cancel();
  t2.cancel();
  t1.cancel();
  await delay(80);
  releaseThree.resolve();
  assert.deepEqual(await t3.result, { id: 3, status: 'completed', text: 'finished-three' });
  t3.cancel(); // late cancel after settle
  assert.deepEqual(await s.run('after all cancels'), { id: 4, status: 'completed', text: 'ok-2' });
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('AbortSignal cancels run by input ID, cleans up listener and pre-abort never submits', async t => {
  const received = Promise.withResolvers();
  const f = await makeFixture(t, (req, res) => {
    if (JSON.stringify(req.body.messages.at(-1).content).includes('abort-me')) {
      received.resolve(res);
      return;
    }
    replyText(res, 'fine');
  });
  const s = await f.open();
  const ac = new AbortController();
  const p = s.run('abort-me', { signal: ac.signal });
  const res = await received.promise;
  const closedEvt = once(res, 'close');
  ac.abort();
  assert.deepEqual(await withTimeout(p, 8000, 'signal abort'), { id: 1, status: 'cancelled' });
  await closedEvt;

  let added = 0, removed = 0;
  const tracked = { aborted: false, addEventListener() { added++; }, removeEventListener() { removed++; } };
  assert.deepEqual(await s.run('tracked', { signal: tracked }), { id: 2, status: 'completed', text: 'fine' });
  assert.equal(added, 1);
  assert.equal(removed, 1);

  const throwingRemove = { aborted: false, addEventListener() {}, removeEventListener() { throw new Error('remove boom'); } };
  assert.deepEqual(await s.run('throwing cleanup', { signal: throwingRemove }), { id: 3, status: 'completed', text: 'fine' });

  const pre = new AbortController();
  pre.abort();
  assert.deepEqual(await s.run('never', { signal: pre.signal }), { id: null, status: 'cancelled' });
  assert.deepEqual(await s.run('id 4'), { id: 4, status: 'completed', text: 'fine' });
  await s.close();
});

test('unanswered approval: cancel settles turn promptly, expires token against late approve reply', async t => {
  const lateDecision = Promise.withResolvers();
  let approveStarted = 0;
  let phase = 1;
  const f = await makeFixture(t, (req, res) => {
    const last = req.body.messages.at(-1);
    if (last.role === 'tool') {
      replyText(res, 'tool-done');
      return;
    }
    if (phase === 1) {
      replyTool(res, 'write', { path: 'never-written.txt', content: 'bad' }, 'w-cancel');
    } else {
      replyTool(res, 'write', { path: 'second-turn-ok.txt', content: 'good' }, 'w-ok');
    }
  });
  const s = await f.open({
    tools: ['write'],
    approve: req => {
      approveStarted++;
      if (req.arguments.path === 'never-written.txt') return lateDecision.promise;
      return true;
    },
  });

  const t1 = s.submit('try write');
  assert.equal(t1.status, 'submitted');
  await waitFor(() => approveStarted === 1, 5000, 'approval request reached approver');

  t1.cancel();
  assert.deepEqual(await withTimeout(t1.result, 8000, 'cancel during unanswered approval'), { id: 1, status: 'cancelled' });
  assert.equal(existsSync(join(f.cwd, 'never-written.txt')), false);

  // Late approval reply arrives AFTER cancellation: must never be sent or executed.
  lateDecision.resolve(true);
  await delay(80);
  assert.equal(existsSync(join(f.cwd, 'never-written.txt')), false, 'late approval after cancel executed tool');

  phase = 2;
  assert.deepEqual(await withTimeout(s.run('next turn'), 8000, 'next turn after approval cancel'), { id: 2, status: 'completed', text: 'tool-done' });
  assert.equal(existsSync(join(f.cwd, 'second-turn-ok.txt')), true, 'next turn write succeeded');
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('unanswered approval (never-settling promise): close cancels, settles turn and reaps worker without waiting for approver', async t => {
  const never = new Promise(() => {});
  const started = Promise.withResolvers();
  const f = await makeFixture(t, (_req, res) => {
    replyTool(res, 'write', { path: 'stuck.txt', content: 'stuck' }, 'w-stuck');
  });
  const s = await f.open({
    tools: ['write'],
    approve: () => { started.resolve(); return never; },
  });
  const t1 = s.submit('stuck write');
  await withTimeout(started.promise, 5000, 'approve called');

  const closePromise = s.close();
  assert.equal(s.closed, true);
  assert.equal(s.close(), closePromise);
  const [closeRes, turnRes] = await withTimeout(Promise.all([closePromise, t1.result]), 10000, 'close with hung approver');
  assert.deepEqual(closeRes, { status: 'closed' });
  assert.equal(turnRes.id, 1);
  assert.ok(['cancelled', 'unknown'].includes(turnRes.status), `unexpected turn status on close: ${JSON.stringify(turnRes)}`);
  assert.equal(existsSync(join(f.cwd, 'stuck.txt')), false);
  assert.deepEqual(workerChildren(), []);
  assert.deepEqual(workerChildren({ zombiesOnly: true }), []);
  assert.deepEqual(openHandlesUnder(f.root), []);
});

test('close inside onEvent callback does not deadlock and leaves loop responsive', async t => {
  const f = await makeFixture(t, (req, res) => {
    if (req.body.messages.at(-1).role === 'tool') replyText(res, 'done');
    else replyTool(res, 'write', { path: 'cb-close.txt', content: 'x' }, 'w-cb');
  });
  let closePromise;
  const s = await f.open({
    tools: ['write'],
    approve: () => true,
    onEvent: ev => {
      if (ev.type === 'update' && !closePromise) {
        closePromise = s.close();
      }
    },
  });
  const turn = s.submit('go');
  await waitFor(() => closePromise !== undefined, 5000, 'onEvent invoked close');
  assert.deepEqual(await withTimeout(closePromise, 10000, 'close from inside onEvent'), { status: 'closed' });
  const tr = await withTimeout(turn.result, 8000, 'turn result after close in onEvent');
  assert.equal(tr.id, 1);
  assert.equal(s.closed, true);
  assert.deepEqual(await s.close(), { status: 'closed' });
  assert.deepEqual(workerChildren(), []);
});

test('approve callback that awaits session.close() and then returns true never permits the tool', async () => {
  const tsUrl = new URL('../dist/index.js', import.meta.url).href;
  const script = `
    import assert from 'node:assert/strict';
    import { existsSync, mkdtempSync, mkdirSync } from 'node:fs';
    import { createServer } from 'node:http';
    import { tmpdir } from 'node:os';
    import { join } from 'node:path';
    import { once } from 'node:events';
    import { openAgentSession } from ${JSON.stringify(tsUrl)};

    const root = mkdtempSync(join(tmpdir(), 'uat-close-in-approve-'));
    const cwd = join(root, 'w');
    mkdirSync(cwd);
    const server = createServer(async (req, res) => {
      for await (const _ of req) {}
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      res.write('data: ' + JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: 'w1', type: 'function', function: { name: 'write', arguments: JSON.stringify({ path: 'never.txt', content: 'nope' }) } }] }, finish_reason: null }] }) + '\\n\\n');
      res.write('data: ' + JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] }) + '\\n\\n');
      res.end('data: [DONE]\\n\\n');
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const s = await openAgentSession({ model: 'fixture', endpoint: 'http://127.0.0.1:' + server.address().port + '/v1', key: 'k', cwd, data: join(root, 'd'), tools: ['write'] });
    const t = s.submit('go', {
      approve: async () => {
        const closed = await s.close();
        assert.deepEqual(closed, { status: 'closed' });
        return true; // late explicit consent after close: must be ignored
      },
    });
    let timer;
    const tr = await Promise.race([
      t.result,
      new Promise((_, rej) => { timer = setTimeout(() => rej(new Error('turn hung')), 10000); }),
    ]).finally(() => clearTimeout(timer));
    assert.equal(tr.id, 1);
    assert.ok(tr.status === 'cancelled' || tr.status === 'completed', JSON.stringify(tr));
    assert.equal(s.closed, true);
    await new Promise(r => setTimeout(r, 200));
    assert.equal(existsSync(join(cwd, 'never.txt')), false);
    assert.deepEqual(await s.close(), { status: 'closed' });
    server.close();
    server.closeAllConnections();
    process.stdout.write('CLOSE_IN_APPROVE_OK');
  `;
  const { stdout, stderr } = await execFileAsync(process.execPath, ['--unhandled-rejections=strict', '--input-type=module', '-e', script], { timeout: 20000 });
  assert.equal(stdout, 'CLOSE_IN_APPROVE_OK');
  assert.equal(stderr, '');
});

test('slow stream consumer never blocks tool approvals, results or session close', async t => {
  const f = await makeFixture(t, (req, res) => {
    const last = req.body.messages.at(-1);
    if (last.role === 'tool') {
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      for (const piece of ['final ', 'answer ', 'tail']) {
        res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content: piece }, finish_reason: null }] })}\n\n`);
      }
      res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] })}\n\n`);
      res.end('data: [DONE]\n\n');
      return;
    }
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    for (let i = 0; i < 15; i++) {
      res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content: `part-${i} ` }, finish_reason: null }] })}\n\n`);
    }
    res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { tool_calls: [{ index: 0, id: 'ws', type: 'function', function: { name: 'write', arguments: JSON.stringify({ path: 'slow-consumer.txt', content: 'written-despite-slow-consumer' }) } }] }, finish_reason: null }] })}\n\n`);
    res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] })}\n\n`);
    res.end('data: [DONE]\n\n');
  });

  const s = await f.open({ tools: ['write'] });
  const stream = s.stream('run slow consumer', { approve: () => true });
  let consumed = 0;
  const consumptionDone = (async () => {
    for await (const _ of stream) {
      consumed++;
      await delay(40); // ~40ms per event: very slow relative to native tool execution
    }
  })();

  // File must be written long before slow consumer drains all buffered events.
  await waitFor(() => existsSync(join(f.cwd, 'slow-consumer.txt')), 8000, 'tool wrote file while consumer slow');
  assert.ok(consumed < 25, `consumer drained too far before write? consumed=${consumed}`);
  const r = await withTimeout(stream.result, 5000, 'stream result under slow consumer');
  assert.equal(r.status, 'completed');
  assert.ok(r.text.length > 0);

  // Closing session must not wait for the slow consumer to finish its local queue.
  assert.deepEqual(await withTimeout(s.close(), 5000, 'close while slow consumer draining'), { status: 'closed' });
  await withTimeout(consumptionDone, 15000, 'slow consumer finishes local queue cleanly');
  assert.deepEqual(workerChildren(), []);
});

test('worker death mid-turn yields unknown, poisons further submits without provider calls, fails close as unknown and reaps', async t => {
  const f = await makeFixture(t, (_req, res) => {
    const workers = workerChildren();
    assert.equal(workers.length, 1, `expected one worker child, saw ${JSON.stringify(workers)}`);
    process.kill(workers[0].pid, 'SIGKILL');
    // Never respond; worker death must break native stream promptly.
  });
  const s = await f.open();
  const t1 = s.submit('kill worker now');
  assert.deepEqual(await withTimeout(t1.result, 10000, 'worker death result'), { id: 1, status: 'unknown' });

  assert.deepEqual(s.submit('must not submit'), { status: 'unknown' });
  assert.deepEqual(await s.run('must not run'), { id: null, status: 'unknown' });
  assert.equal(f.requests.length, 1, 'poisoned session contacted provider again');

  assert.deepEqual(await withTimeout(s.close(), 8000, 'close after worker death'), { status: 'unknown' });
  assert.deepEqual(await s.close(), { status: 'unknown' });
  await delay(100);
  assert.deepEqual(workerChildren(), []);
  assert.deepEqual(workerChildren({ zombiesOnly: true }), [], 'killed worker was not reaped');
  assert.deepEqual(openHandlesUnder(f.root), []);

  await assert.rejects(openAgentSession({ ...f.base, resume: s.id }), isOpenFailure('failed'));
});

test('idle worker killed before close reports non-closed close status and reaps worker', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'unused'));
  const s = await f.open();
  await s.run('seed idle turn'); // ensure clean turn boundary then worker killed while idle
  const workers = workerChildren();
  assert.equal(workers.length, 1);
  process.kill(workers[0].pid, 'SIGKILL');
  await delay(100);
  const closed = await withTimeout(s.close(), 8000, 'close after idle worker kill');
  assert.notEqual(closed.status, 'closed');
  assert.ok(['unknown', 'failed'].includes(closed.status));
  assert.deepEqual(workerChildren(), []);
  assert.deepEqual(workerChildren({ zombiesOnly: true }), []);
  assert.deepEqual(openHandlesUnder(f.root), []);
});

test('active turn close cancels promptly, is idempotent and keeps event loop responsive', async t => {
  const received = Promise.withResolvers();
  const f = await makeFixture(t, (_req, res) => { received.resolve(res); });
  const s = await f.open();
  const turn = s.submit('slow turn');
  const res = await withTimeout(received.promise, 5000, 'provider got request');
  const disconnected = once(res, 'close');

  assert.equal(await Promise.race([turn.result.then(() => 'settled'), delay(60).then(() => 'timer-fired')]), 'timer-fired');
  const t0 = performance.now();
  const closing = s.close();
  assert.ok(performance.now() - t0 < 50, 'close() blocked calling thread');
  assert.equal(s.close(), closing);
  const [cr, tr] = await withTimeout(Promise.all([closing, turn.result]), 10000, 'active close');
  assert.deepEqual(cr, { status: 'closed' });
  assert.equal(tr.id, 1);
  await disconnected;
  assert.deepEqual(workerChildren(), []);
});

test('v3 open, stream and close run on dedicated native threads independent of libuv pool (UV_THREADPOOL_SIZE=1)', async t => {
  const tsUrl = new URL('../dist/index.js', import.meta.url).href;
  const script = `
    import assert from 'node:assert/strict';
    import { mkdirSync, mkdtempSync } from 'node:fs';
    import { createServer } from 'node:http';
    import { tmpdir } from 'node:os';
    import { join } from 'node:path';
    import { once } from 'node:events';
    import { stat } from 'node:fs/promises';
    import { setTimeout as delay } from 'node:timers/promises';
    import { openAgentSession, startTurn } from ${JSON.stringify(tsUrl)};

    assert.equal(process.env.UV_THREADPOOL_SIZE, '1');
    const root = mkdtempSync(join(tmpdir(), 'uat-v3-pool-'));
    const cwd = join(root, 'w');
    mkdirSync(cwd);
    let releaseHeld;
    const heldGate = new Promise(r => { releaseHeld = r; });
    const server = createServer(async (req, res) => {
      let body = '';
      for await (const chunk of req) body += chunk;
      if (JSON.stringify(JSON.parse(body).messages.at(-1).content).includes('hold pool')) {
        await heldGate;
      } else {
        await delay(30);
      }
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      res.write('data: ' + JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content: 'pool-ok' }, finish_reason: null }] }) + '\\n\\n');
      res.write('data: ' + JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] }) + '\\n\\n');
      res.end('data: [DONE]\\n\\n');
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const opts = { model: 'fixture', endpoint: 'http://127.0.0.1:' + server.address().port + '/v1', key: 'k', cwd };
    const held = startTurn({ ...opts, data: join(root, 'v1-data'), prompt: 'hold pool' });
    await new Promise(r => setTimeout(r, 100));
    let statDone = false;
    const pendingStat = stat('.').then(() => { statDone = true; });
    const s = await openAgentSession({ ...opts, data: join(root, 'v3-data') });
    const r = await s.run('run on v3');
    assert.deepEqual(r, { id: 1, status: 'completed', text: 'pool-ok' });
    assert.deepEqual(await s.close(), { status: 'closed' });
    assert.equal(statDone, false, 'libuv pool must still be occupied by held v1 turn');
    releaseHeld();
    await held.close();
    await pendingStat;
    server.close();
    server.closeAllConnections();
    process.stdout.write('V3_POOL_OK');
  `;
  const { stdout } = await execFileAsync(process.execPath, ['--input-type=module', '-e', script], {
    cwd: fileURLToPath(new URL('..', import.meta.url)),
    env: { ...process.env, UV_THREADPOOL_SIZE: '1' },
    timeout: 25000,
  });
  assert.equal(stdout, 'V3_POOL_OK');
});

test('worker_threads Workers cannot open v3 sessions or start v3 turns', async t => {
  const root = mkdtempSync(join(tmpdir(), 'uat-v3-worker-boundary-'));
  mkdirSync(join(root, 'w'));
  try {
    const opts = { model: 'fixture', endpoint: 'http://127.0.0.1:9/v1', key: 'k', cwd: join(root, 'w'), data: join(root, 'd'), prompt: 'x' };
    for (const terminate of [false, true]) {
      const worker = new Worker(`
        const { parentPort, workerData } = require('node:worker_threads');
        import('@4fu/uat-sdk').then(({ openAgentSession, startAgentTurn }) => {
          (async () => {
            let syncThrew = false;
            try { openAgentSession(workerData.opts); } catch (e) { syncThrew = /main thread/.test(String(e)); }
            let asyncThrew = false;
            try { await startAgentTurn(workerData.opts); } catch (e) { asyncThrew = /main thread/.test(String(e)); }
            if (workerData.terminate) parentPort.on('message', () => {});
            parentPort.postMessage({ syncThrew, asyncThrew });
          })();
        });
      `, { eval: true, workerData: { opts, terminate } });
      const exit = once(worker, 'exit');
      assert.deepEqual(await once(worker, 'message'), [{ syncThrew: true, asyncThrew: true }]);
      if (terminate) await worker.terminate();
      const [code] = await exit;
      assert.equal(code, terminate ? 1 : 0);
    }
    assert.equal(existsSync(opts.data), false);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('terminating an unrelated Worker never disturbs an active main-thread v3 session', async t => {
  const gate = Promise.withResolvers();
  const f = await makeFixture(t, async (_req, res) => {
    await gate.promise;
    replyText(res, 'finished-v3');
  });
  const s = await f.open();
  const pending = s.run('busy while unrelated worker dies');
  const worker = new Worker(`import('@4fu/uat-sdk').then(() => { setInterval(() => {}, 1000); });`, { eval: true });
  await once(worker, 'online');
  await worker.terminate();
  gate.resolve();
  assert.deepEqual(await pending, { id: 1, status: 'completed', text: 'finished-v3' });
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('abandoned unclosed v3 session with active turn is reclaimed by finalizer dispose', async () => {
  const tsUrl = new URL('../dist/index.js', import.meta.url).href;
  const root = mkdtempSync(join(tmpdir(), 'uat-v3-gc-abandon-'));
  mkdirSync(join(root, 'w'));
  const server = createServer(async (req, res) => {
    for await (const _ of req) {}
    // Hold response open; only GC-triggered close cancels it.
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  try {
    const opts = { model: 'fixture', endpoint: `http://127.0.0.1:${server.address().port}/v1`, key: 'k', cwd: join(root, 'w'), data: join(root, 'data'), prompt: 'hold' };
    const { stdout } = await execFileAsync(process.execPath, ['--expose-gc', '--input-type=module', '-e', `
      import { openAgentSession } from ${JSON.stringify(tsUrl)};
      let s = await openAgentSession(JSON.parse(process.argv[1]));
      s.submit('hold forever');
      await new Promise(r => setTimeout(r, 150));
      s = null;
      for (let i = 0; i < 30; i++) {
        global.gc();
        new Array(50000).fill(i);
        await new Promise(r => setTimeout(r, 20));
      }
      process.stdout.write('DONE_GC');
    `, JSON.stringify(opts)], { timeout: 15000 });
    assert.equal(stdout, 'DONE_GC');
    server.closeAllConnections();
    await delay(200);
    assert.deepEqual(openHandlesUnder(root), []);
    const summary = await databaseSummary(opts.data);
    assert.equal(summary.integrity, 'ok');
    assert.equal(summary.sessions.length, 1);
  } finally {
    server.closeAllConnections();
    server.close();
    rmSync(root, { recursive: true, force: true });
  }
});

test('strict subprocess: late approval after close and callback exceptions never produce unhandled rejections', async () => {
  const tsUrl = new URL('../dist/index.js', import.meta.url).href;
  const script = `
    import assert from 'node:assert/strict';
    import { mkdirSync, mkdtempSync } from 'node:fs';
    import { createServer } from 'node:http';
    import { tmpdir } from 'node:os';
    import { join } from 'node:path';
    import { once } from 'node:events';
    import { openAgentSession } from ${JSON.stringify(tsUrl)};

    const root = mkdtempSync(join(tmpdir(), 'uat-v3-strict-late-'));
    const cwd = join(root, 'w');
    mkdirSync(cwd);
    let calls = 0;
    const server = createServer(async (req, res) => {
      for await (const _ of req) {}
      calls++;
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      const isTool = calls <= 2;
      const delta = isTool
        ? { role: 'assistant', tool_calls: [{ index: 0, id: 'w' + calls, type: 'function', function: { name: 'write', arguments: JSON.stringify({ path: 'f' + calls + '.txt', content: 'x' }) } }] }
        : { role: 'assistant', content: 'clean finish' };
      res.write('data: ' + JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta, finish_reason: null }] }) + '\\n\\n');
      res.write('data: ' + JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: isTool ? 'tool_calls' : 'stop' }] }) + '\\n\\n');
      res.end('data: [DONE]\\n\\n');
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const s = await openAgentSession({ model: 'fixture', endpoint: 'http://127.0.0.1:' + server.address().port + '/v1', key: 'k', cwd, data: join(root, 'd'), tools: ['write'] });

    let lateResolve;
    const t1 = s.submit('one', { approve: () => new Promise(r => { lateResolve = r; }) });
    await new Promise(r => setTimeout(r, 100));
    t1.cancel();
    await t1.result;
    lateResolve(true); // late allow after cancellation

    // Run turn 2 with throwing onEvent listeners
    await s.run('two', { approve: () => false, onEvent: () => { throw new Error('listener exception'); } });
    await s.close();
    lateResolve?.(true);
    await new Promise(r => setTimeout(r, 150));
    server.close();
    server.closeAllConnections();
    process.stdout.write('STRICT_LATE_OK');
  `;
  const { stdout, stderr } = await execFileAsync(process.execPath, ['--unhandled-rejections=strict', '--input-type=module', '-e', script], { timeout: 20000 });
  assert.equal(stdout, 'STRICT_LATE_OK');
  assert.equal(stderr, '');
});
