import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { SessionOpenError, openSession } from '@4fu/uat-sdk';

async function fixture(t, respond) {
  const root = mkdtempSync(join(tmpdir(), 'uat-node-session-'));
  const cwd = join(root, 'work');
  mkdirSync(cwd);
  const sessions = new Set();
  const server = createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    assert.equal(req.url, '/v1/chat/completions');
    const request = JSON.parse(body);
    assert.equal(request.model, 'fixture');
    respond(request, res);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(async () => {
    await Promise.allSettled([...sessions].map(s => s.close()));
    server.close();
    server.closeAllConnections();
    rmSync(root, { recursive: true, force: true });
  });
  const base = {
    model: 'fixture', endpoint: `http://127.0.0.1:${server.address().port}/v1`,
    key: 'fixture', cwd, data: join(root, 'private'),
  };
  return {
    root, cwd, base, sessions,
    async open(options = {}) {
      const s = await openSession({ ...base, ...options });
      sessions.add(s);
      return s;
    },
  };
}

function reply(res, delta) {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  const reason = delta.tool_calls ? 'tool_calls' : 'stop';
  for (const [part, finish_reason] of [[{ role: 'assistant', ...delta }, null], [{}, reason]]) {
    const event = { id: 'chatcmpl-test', model: 'fixture', choices: [{ index: 0, delta: part, finish_reason }] };
    res.write(`data: ${JSON.stringify(event)}\n\n`);
  }
  res.end('data: [DONE]\n\n');
}

async function database(options, action) {
  const { stdout } = await promisify(execFile)(process.execPath, ['test/database.js', join(options.data, 'sessions.db'), action], { timeout: 10000 });
  return JSON.parse(stdout);
}

function isOpenFailure(status) {
  return err => err instanceof SessionOpenError && err.status === status && err.name === 'SessionOpenError';
}

test('sequential multi-turn keeps history, assigns IDs and closes idempotently', async t => {
  let requests = 0;
  const f = await fixture(t, ({ messages, tools }, res) => {
    assert.deepEqual(tools ?? [], []);
    requests++;
    if (requests === 2) {
      assert.ok(messages.some(m => m.role === 'assistant' && JSON.stringify(m.content).includes('answer-1')));
    }
    const text = ['answer-1', 'answer-2', 'answer-3\0好'][requests - 1];
    reply(res, { content: text });
  });
  const s = await f.open();
  assert.equal(typeof s.id, 'string');
  assert.ok(s.id.length > 0);
  assert.equal(s.closed, false);

  const t1 = s.submit('first');
  assert.equal(t1.status, 'submitted');
  assert.equal(t1.id, 1);
  const r1 = await t1.result;
  assert.deepEqual(r1, { id: 1, status: 'completed', text: 'answer-1' });

  assert.deepEqual(await s.run('second'), { id: 2, status: 'completed', text: 'answer-2' });
  const third = s.submit('third');
  assert.deepEqual({ status: third.status, id: third.id }, { status: 'submitted', id: 3 });
  assert.deepEqual(await third.result, { id: 3, status: 'completed', text: 'answer-3\0好' });

  assert.equal(s.close(), s.close());
  assert.deepEqual(await s.close(), { status: 'closed' });
  assert.equal(s.closed, true);
  assert.equal(r1.text, 'answer-1');
  assert.deepEqual(s.submit('after close'), { status: 'invalid' });
  assert.deepEqual(await s.run('after close'), { id: null, status: 'invalid' });

  const summary = await database(f.base, 'summary');
  assert.equal(summary.integrity, 'ok');
  assert.equal(summary.finished, 3);
  assert.deepEqual(summary.sessions.map(row => row.id), [s.id]);
});

test('strict resume continues history and rejects mismatch, archived, pending and busy handles', async t => {
  let lastMessages = null;
  let seq = 0;
  const f = await fixture(t, ({ messages }, res) => {
    lastMessages = messages;
    seq++;
    reply(res, { content: `reply-${seq}` });
  });
  const first = await f.open();
  assert.deepEqual(await first.run('one'), { id: 1, status: 'completed', text: 'reply-1' });
  assert.deepEqual(await first.run('two'), { id: 2, status: 'completed', text: 'reply-2' });
  await first.close();

  for (const missing of ['missing', 'latest']) {
    await assert.rejects(openSession({ ...f.base, resume: missing }), isOpenFailure('failed'));
  }

  const resumed = await f.open({ resume: first.id });
  assert.equal(resumed.id, first.id);
  assert.deepEqual(await resumed.run('three'), { id: 1, status: 'completed', text: 'reply-3' });
  assert.ok(lastMessages.some(m => m.role === 'assistant' && JSON.stringify(m.content).includes('reply-1')));
  assert.ok(lastMessages.some(m => m.role === 'assistant' && JSON.stringify(m.content).includes('reply-2')));

  // A second handle on the same session/data directory while one is live is rejected.
  await assert.rejects(openSession({ ...f.base, resume: first.id }), isOpenFailure('failed'));
  assert.deepEqual(await resumed.run('still owner'), { id: 2, status: 'completed', text: 'reply-4' });
  await resumed.close();

  const otherCwd = join(f.root, 'other-work');
  mkdirSync(otherCwd);
  for (const mismatch of [
    { model: 'other' },
    { endpoint: f.base.endpoint + '/other' },
    { cwd: otherCwd },
    { tools: 'read' },
  ]) {
    await assert.rejects(openSession({ ...f.base, ...mismatch, resume: first.id }), isOpenFailure('failed'));
  }

  // Failed opens must not leak directory locks or block a later valid resume.
  const afterFailures = await f.open({ resume: first.id });
  assert.deepEqual(await afterFailures.run('after failures'), { id: 1, status: 'completed', text: 'reply-5' });
  await afterFailures.close();

  await database(f.base, 'insert-pending');
  await assert.rejects(openSession({ ...f.base, resume: first.id }), isOpenFailure('failed'));
  assert.deepEqual((await database(f.base, 'summary')).pending, ['unexpected']);

  await database(f.base, 'delete-pending');
  await database(f.base, 'archive');
  await assert.rejects(openSession({ ...f.base, resume: first.id }), isOpenFailure('failed'));
  await database(f.base, 'unarchive');

  const clean = await f.open({ resume: first.id });
  assert.deepEqual(await clean.close(), { status: 'closed' });
});

test('one outstanding turn: competing submit and run report busy without IDs', async t => {
  let requests = 0;
  const held = Promise.withResolvers();
  const release = Promise.withResolvers();
  const f = await fixture(t, async (_body, res) => {
    const n = ++requests;
    if (n === 1) {
      held.resolve();
      await release.promise;
    }
    reply(res, { content: `answer-${n}` });
  });
  const s = await f.open();
  const t1 = s.submit('first');
  assert.equal(t1.status, 'submitted');
  assert.equal(t1.id, 1);
  await held.promise;

  for (let i = 0; i < 5; i++) assert.deepEqual(s.submit(`competing-${i}`), { status: 'busy' });
  assert.deepEqual(await s.run('busy run'), { id: null, status: 'busy' });

  release.resolve();
  assert.deepEqual(await t1.result, { id: 1, status: 'completed', text: 'answer-1' });
  const t2 = s.submit('next');
  assert.equal(t2.status, 'submitted');
  assert.equal(t2.id, 2);
  assert.deepEqual(await t2.result, { id: 2, status: 'completed', text: 'answer-2' });
  assert.deepEqual(await s.close(), { status: 'closed' });
  assert.equal(requests, 2);
});

test('cancellation is ID-scoped: late and stale cancels never touch later turns', async t => {
  const received = Promise.withResolvers();
  const heldFour = Promise.withResolvers();
  const releaseFour = Promise.withResolvers();
  const heldFive = Promise.withResolvers();
  const releaseFive = Promise.withResolvers();
  let seq = 0;
  const f = await fixture(t, async ({ messages }, res) => {
    const prompt = JSON.stringify(messages.at(-1).content);
    if (prompt.includes('cancel-me')) {
      received.resolve(res);
      return;
    }
    if (prompt.includes('hold-four')) {
      heldFour.resolve();
      return; // never answered; turn 4 will be cancelled
    }
    if (prompt.includes('hold-five')) {
      heldFive.resolve();
      await releaseFive.promise;
    }
    seq++;
    reply(res, { content: 'ok:' + seq });
  });
  const s = await f.open();

  const t1 = s.submit('first');
  assert.deepEqual(await t1.result, { id: 1, status: 'completed', text: 'ok:1' });

  const t2 = s.submit('cancel-me');
  assert.equal(t2.id, 2);
  const res2 = await received.promise;
  const disconnected = once(res2, 'close');
  await delay(20);
  t2.cancel();
  t2.cancel();
  assert.deepEqual(await t2.result, { id: 2, status: 'cancelled' });
  t2.cancel(); // already settled: no-op
  await disconnected;
  assert.deepEqual(await s.run('after-cancel'), { id: 3, status: 'completed', text: 'ok:2' });

  // Cancel a held turn 4, then fire stale cancels for IDs 1..4 while turn 5 runs.
  const t4 = s.submit('hold-four');
  assert.equal(t4.id, 4);
  await heldFour.promise;
  t4.cancel();
  assert.deepEqual(await t4.result, { id: 4, status: 'cancelled' });

  const t5 = s.submit('hold-five');
  assert.equal(t5.id, 5);
  await heldFive.promise;
  t1.cancel();
  t2.cancel();
  t4.cancel();
  releaseFive.resolve();
  const r5 = await t5.result;
  assert.deepEqual(r5, { id: 5, status: 'completed', text: 'ok:3' });
  t5.cancel(); // late cancel after settle
  assert.deepEqual(await s.run('after-late-cancel'), { id: 6, status: 'completed', text: 'ok:4' });
  await s.close();
});

test('AbortSignal cancels run and a pre-aborted signal never starts a turn', async t => {
  const received = Promise.withResolvers();
  const f = await fixture(t, ({ messages }, res) => {
    if (JSON.stringify(messages.at(-1).content).includes('abort-me')) {
      received.resolve(res);
      return;
    }
    reply(res, { content: 'fine' });
  });
  const s = await f.open();

  const ac = new AbortController();
  const pending = s.run('abort-me', { signal: ac.signal });
  await received.promise;
  ac.abort();
  assert.deepEqual(await pending, { id: 1, status: 'cancelled' });

  const pre = new AbortController();
  pre.abort();
  assert.deepEqual(await s.run('never sent', { signal: pre.signal }), { id: null, status: 'cancelled' });
  assert.deepEqual(await s.run('still id 2'), { id: 2, status: 'completed', text: 'fine' });
  await s.close();
});

test('run validates signal methods and guards cleanup against unhandled rejections', async t => {
  let requests = 0;
  const f = await fixture(t, (_body, res) => { requests++; reply(res, { content: 'ok' }); });
  const s = await f.open();

  const fake = { aborted: false, addEventListener() {}, removeEventListener: undefined };
  await assert.rejects(s.run('hello', { signal: fake }), TypeError);
  await assert.rejects(s.run('hello', { signal: { aborted: false } }), TypeError);
  await assert.rejects(s.run('hello', { signal: null }), TypeError);
  assert.equal(requests, 0);

  let added = 0;
  let removed = 0;
  const tracked = {
    aborted: false,
    addEventListener() { added++; },
    removeEventListener() { removed++; },
  };
  assert.deepEqual(await s.run('tracked', { signal: tracked }), { id: 1, status: 'completed', text: 'ok' });
  assert.equal(added, 1);
  await delay(20);
  assert.equal(removed, 1);

  const throwingRemove = {
    aborted: false,
    addEventListener() {},
    removeEventListener() { throw new Error('remove failed'); },
  };
  assert.deepEqual(await s.run('throwing cleanup', { signal: throwingRemove }), { id: 2, status: 'completed', text: 'ok' });
  await delay(50);
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('run pre-aborted precedence: validation TypeError, then closed invalid, then cancelled', async t => {
  let requests = 0;
  const f = await fixture(t, (_body, res) => { requests++; reply(res, { content: 'ok' }); });
  const s = await f.open();
  const pre = () => ({ aborted: true, addEventListener() {}, removeEventListener() {} });
  const realPre = new AbortController();
  realPre.abort();

  // Argument validation wins over pre-abort on both open and closed sessions.
  await assert.rejects(s.run('bad\0prompt', { signal: pre() }), TypeError);
  await assert.rejects(s.run('\ud800', { signal: pre() }), TypeError);

  // Valid prompt on an open session: pre-abort cancels without submitting or consuming an ID.
  assert.deepEqual(await s.run('never sent', { signal: pre() }), { id: null, status: 'cancelled' });
  assert.deepEqual(await s.run('never sent either', { signal: realPre.signal }), { id: null, status: 'cancelled' });
  assert.equal(requests, 0);
  assert.deepEqual(await s.run('first real turn'), { id: 1, status: 'completed', text: 'ok' });

  // Closed/closing state wins over pre-abort, matching non-aborted run after close.
  const closing = s.close();
  assert.deepEqual(await s.run('while closing', { signal: pre() }), { id: null, status: 'invalid' });
  assert.deepEqual(await s.run('while closing plain'), { id: null, status: 'invalid' });
  await assert.rejects(s.run('bad\0prompt', { signal: pre() }), TypeError);
  assert.deepEqual(await closing, { status: 'closed' });
  assert.deepEqual(await s.run('after close', { signal: pre() }), { id: null, status: 'invalid' });
  assert.deepEqual(await s.run('after close', { signal: realPre.signal }), { id: null, status: 'invalid' });
  assert.deepEqual(await s.run('after close plain'), { id: null, status: 'invalid' });
  await assert.rejects(s.run('bad\0prompt', { signal: pre() }), TypeError);
  assert.equal(requests, 1);
  await s.close();
});

test('close during an active turn cancels it and keeps the event loop responsive', async t => {
  const received = Promise.withResolvers();
  const f = await fixture(t, (_body, res) => received.resolve(res));
  const s = await f.open();
  const turn = s.submit('slow');
  const res = await received.promise;
  const closedEvent = once(res, 'close');

  // While the provider holds the turn open, a timer still fires on the event loop.
  assert.equal(await Promise.race([turn.result.then(() => 'settled'), delay(50).then(() => 'timer-fired')]), 'timer-fired');
  assert.equal(res.destroyed, false);

  const startClose = performance.now();
  const closing = s.close();
  const syncCloseMs = performance.now() - startClose;
  assert.equal(s.closed, true);
  assert.equal(s.close(), closing);
  assert.ok(syncCloseMs < 50, `close() blocked the calling thread for ${syncCloseMs}ms`);

  const [closedResult, turnResult] = await Promise.race([
    Promise.all([closing, turn.result]),
    delay(5000).then(() => { throw new Error('close timed out'); }),
  ]);
  assert.deepEqual(closedResult, { status: 'closed' });
  assert.deepEqual(turnResult, { id: 1, status: 'cancelled' });
  await closedEvent;
  await s.close();
});

test('failures: HTTP 400 cancellation text is failed not cancelled, invalid is distinct, and turns continue', async t => {
  const f = await fixture(t, ({ messages }, res) => {
    if (JSON.stringify(messages.at(-1).content).includes('fail')) {
      res.writeHead(400).end('the turn was cancelled');
      return;
    }
    reply(res, { content: 'recovered' });
  });
  assert.throws(() => openSession({ ...f.base, key: 'bad\0key' }), TypeError);
  assert.throws(() => openSession({ ...f.base, tools: 'bash' }), TypeError);
  assert.throws(() => openSession({ ...f.base, model: '\ud800' }), TypeError);
  assert.throws(() => openSession({ ...f.base, resume: 'bad\0id' }), TypeError);
  await assert.rejects(openSession({ ...f.base, cwd: '.' }), isOpenFailure('invalid'));
  await assert.rejects(openSession({ ...f.base, data: 'relative' }), isOpenFailure('invalid'));
  await assert.rejects(openSession({ ...f.base, resume: '' }), isOpenFailure('invalid'));

  const s = await f.open();
  assert.throws(() => s.submit('bad\0prompt'), TypeError);
  assert.throws(() => s.submit('\udfff'), TypeError);
  assert.deepEqual(s.submit('   '), { status: 'invalid' });
  assert.deepEqual(s.submit('x'.repeat(4 * 1024 * 1024)), { status: 'invalid' });

  assert.deepEqual(await s.run('please fail'), { id: 1, status: 'failed' });
  assert.deepEqual(await s.run('recover now'), { id: 2, status: 'completed', text: 'recovered' });
  assert.deepEqual(await s.run('fail again'), { id: 3, status: 'failed' });
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('tool opt-in: read works across turns, defaults to none, and ignores inherited tools', async t => {
  const proof = randomUUID();
  const bodies = [];
  const f = await fixture(t, (body, res) => {
    bodies.push(body);
    const last = body.messages.at(-1);
    if (last.role !== 'tool') {
      reply(res, { tool_calls: [{ index: 0, id: 'read1', type: 'function', function: { name: 'read', arguments: JSON.stringify({ path: 'proof.txt' }) } }] });
    } else {
      assert.ok(JSON.stringify(last.content).includes(proof));
      reply(res, { content: 'read done' });
    }
  });
  writeFileSync(join(f.cwd, 'proof.txt'), proof);

  const withRead = await f.open({ tools: 'read' });
  assert.deepEqual(await withRead.run('check proof'), { id: 1, status: 'completed', text: 'read done' });
  assert.deepEqual(await withRead.run('second read turn'), { id: 2, status: 'completed', text: 'read done' });
  assert.equal(bodies.length, 4);
  for (const body of bodies) assert.deepEqual(body.tools.map(tool => tool.function.name), ['read']);
  await withRead.close();

  // Resuming with a different tool selection is rejected; matching 'read' resumes.
  await assert.rejects(openSession({ ...f.base, resume: withRead.id }), isOpenFailure('failed'));
  const reRead = await f.open({ tools: 'read', resume: withRead.id });
  assert.equal(reRead.id, withRead.id);
  await reRead.close();

  const f2 = await fixture(t, (body, res) => {
    assert.deepEqual(body.tools ?? [], []);
    reply(res, { content: 'no tools' });
  });
  // Pass prototype-bearing objects directly to openSession: fixture spread would drop them.
  const inheritedRead = { ...f2.base };
  Object.setPrototypeOf(inheritedRead, { tools: 'read' });
  assert.equal(Object.hasOwn(inheritedRead, 'tools'), false);
  assert.equal('tools' in inheritedRead, true);
  const plain = await openSession(inheritedRead);
  f2.sessions.add(plain);
  assert.deepEqual(await plain.run('no tools please'), { id: 1, status: 'completed', text: 'no tools' });
  await plain.close();

  const inheritedInvalid = { ...f2.base };
  Object.setPrototypeOf(inheritedInvalid, { tools: 'bash' });
  assert.equal(Object.hasOwn(inheritedInvalid, 'tools'), false);
  const plain2 = await openSession(inheritedInvalid);
  f2.sessions.add(plain2);
  assert.deepEqual(await plain2.run('still no tools'), { id: 1, status: 'completed', text: 'no tools' });
  await plain2.close();
});

test('parallel sessions in separate data directories stay isolated', async t => {
  const userLog = [];
  const f = await fixture(t, ({ messages }, res) => {
    userLog.push(messages.filter(m => m.role === 'user').map(m => JSON.stringify(m.content)));
    reply(res, { content: 'answered' });
  });
  const sessions = await Promise.all([
    f.open({ data: join(f.root, 'd1') }),
    f.open({ data: join(f.root, 'd2') }),
    f.open({ data: join(f.root, 'd3') }),
  ]);
  assert.equal(new Set(sessions.map(s => s.id)).size, 3);
  userLog.length = 0;
  const results = await Promise.all(sessions.map(async (s, i) => {
    const r1 = await s.run(`session-${i}-turn-a`);
    const r2 = await s.run(`session-${i}-turn-b`);
    return [s.id, r1, r2, await s.close()];
  }));
  assert.equal(userLog.length, 6);
  for (let i = 0; i < 3; i++) {
    assert.equal(results[i][1].id, 1);
    assert.equal(results[i][2].id, 2);
    assert.deepEqual(results[i][3], { status: 'closed' });
  }
  for (const users of userLog) {
    const sessionTags = [0, 1, 2].filter(i => users.some(u => u.includes(`session-${i}-`)));
    assert.equal(sessionTags.length, 1, `cross-session history leak in ${JSON.stringify(users)}`);
    assert.ok(users.length <= 2);
  }
});
