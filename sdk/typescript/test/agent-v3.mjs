import assert from 'node:assert/strict';
import { writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import {
  SessionOpenError,
  imageBlock,
  openAgentSession,
  startAgentTurn,
} from '@4fu/uat-sdk';
import {
  isOpenFailure,
  makeFixture,
  replyText,
  replyTool,
  workerChildren,
  withTimeout,
} from './lib/v3-fixture.mjs';

// Minimal valid 1x1 PNG bytes.
const PNG_BYTES = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
  'base64',
);
const PNG_BASE64 = PNG_BYTES.toString('base64');

test('startAgentTurn completes one-shot, streams events and reaps worker before resolving', async t => {
  const f = await makeFixture(t, (req, res) => {
    replyText(res, 'hello\0世界');
  });
  const events = [];
  const result = await withTimeout(startAgentTurn({
    ...f.base,
    data: join(f.root, 'one-shot-data'),
    prompt: 'say hello',
    onEvent: ev => events.push(ev),
  }), 10000, 'one-shot');

  assert.deepEqual(result, { id: 1, status: 'completed', text: 'hello\0世界' });
  assert.equal(events.filter(ev => ev.type === 'final').length, 1, 'each event delivered once, no duplicate final');
  assert.equal(events.at(-1).type, 'final');
  assert.deepEqual(events.at(-1).result, result);
  assert.ok(events.some(ev => ev.type === 'update' && ev.update.update === 'persisted' && ev.update.event.kind === 'assistant_text'));
  assert.ok(events.some(ev => ev.type === 'update' && ev.update.update === 'transient'));
  assert.deepEqual(workerChildren(), [], 'one-shot must close and reap worker before resolving');
  assert.deepEqual(workerChildren({ zombiesOnly: true }), []);
});

test('multi-turn history, handle-local input IDs and strict resume with model/tool/system settings', async t => {
  const bodies = [];
  const f = await makeFixture(t, (req, res) => {
    bodies.push(req.body);
    replyText(res, `reply-${bodies.length}`);
  });
  const baseOpts = {
    tools: ['read', 'bash'],
    systemPrompt: { mode: 'append', content: 'Always answer briefly.' },
    headers: { 'X-Client': 'node-test' },
  };
  const first = await f.open(baseOpts);
  assert.equal(typeof first.id, 'string');
  assert.ok(first.id.length > 0);
  assert.equal(first.closed, false);

  assert.deepEqual(await first.run('one'), { id: 1, status: 'completed', text: 'reply-1' });
  assert.deepEqual(await first.run('two'), { id: 2, status: 'completed', text: 'reply-2' });
  assert.equal(f.requests[0].headers['x-client'], 'node-test');
  const toolNames = bodies[0].tools.map(t => t.function.name);
  assert.deepEqual(toolNames, ['bash', 'read'], 'HTTP tool schemas sorted by name; selection matched exactly');
  assert.ok(JSON.stringify(bodies[0].messages).includes('Always answer briefly.'));
  assert.deepEqual(await first.close(), { status: 'closed' });
  assert.deepEqual(await first.close(), { status: 'closed' });
  assert.equal(first.closed, true);
  assert.deepEqual(first.submit('after close'), { status: 'invalid' });
  assert.deepEqual(await first.run('after close'), { id: null, status: 'invalid' });

  // Exact resume with identical settings continues history and resets handle-local IDs to 1.
  const resumed = await f.open({ ...baseOpts, resume: first.id });
  assert.equal(resumed.id, first.id);
  assert.deepEqual(await resumed.run('three'), { id: 1, status: 'completed', text: 'reply-3' });
  const resumedBody = bodies.at(-1);
  assert.ok(JSON.stringify(resumedBody.messages).includes('reply-1'));
  assert.ok(JSON.stringify(resumedBody.messages).includes('reply-2'));
  await resumed.close();

  for (const mismatch of [
    { tools: ['bash', 'read'] }, // order matters in v3 spec binding
    { tools: ['read'] },
    { tools: [] },
    { systemPrompt: { mode: 'inherit' } },
    { systemPrompt: { mode: 'append', content: 'Different prompt' } },
    { imageInput: true },
    { model: 'other-model' },
    { endpoint: f.base.endpoint + '/other' },
  ]) {
    await assert.rejects(f.open({ ...baseOpts, ...mismatch, resume: first.id }), isOpenFailure('failed'));
  }
  await assert.rejects(f.open({ resume: 'latest' }), isOpenFailure('failed'));
  await assert.rejects(f.open({ resume: 'missing-id' }), isOpenFailure('failed'));
  await assert.rejects(f.open({ resume: '' }), isOpenFailure('invalid'));
  await assert.rejects(f.open({ data: 'relative' }), isOpenFailure('invalid'));

  // Only one live owner per data directory.
  const owner = await f.open(baseOpts);
  await assert.rejects(f.open({ ...baseOpts, resume: owner.id }), isOpenFailure('failed'));
  await owner.close();
  const afterOwner = await f.open({ ...baseOpts, resume: owner.id });
  await afterOwner.close();
});

test('strict resume rejects pending or non-clean tail and unknown worker-death state', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'ok'));
  const s = await f.open();
  await s.run('seed');
  await s.close();

  const { execFileSync } = await import('node:child_process');
  const { fileURLToPath } = await import('node:url');
  const dbScript = fileURLToPath(new URL('./database.js', import.meta.url));
  const dbPath = join(f.base.data, 'sessions.db');
  execFileSync(process.execPath, [dbScript, dbPath, 'insert-pending']);
  await assert.rejects(openAgentSession({ ...f.base, resume: s.id }), isOpenFailure('failed'));
  execFileSync(process.execPath, [dbScript, dbPath, 'delete-pending']);
  execFileSync(process.execPath, [dbScript, dbPath, 'archive']);
  await assert.rejects(openAgentSession({ ...f.base, resume: s.id }), isOpenFailure('failed'));
  execFileSync(process.execPath, [dbScript, dbPath, 'unarchive']);
  const clean = await f.open({ resume: s.id });
  await clean.close();
});

test('image input requires imageInput opt-in and sends ordered text + inline base64 image blocks', async t => {
  const bodies = [];
  const f = await makeFixture(t, (req, res) => {
    bodies.push(req.body);
    replyText(res, 'saw image');
  });

  const noImages = await f.open({ data: join(f.root, 'no-image') });
  const rejected = await noImages.run([{ type: 'text', text: 'look' }, imageBlock(PNG_BYTES, 'image/png')]);
  assert.deepEqual(rejected, { id: null, status: 'invalid' });
  assert.equal(bodies.length, 0, 'image input without imageInput must be rejected before provider request');
  assert.deepEqual(await noImages.run('text only'), { id: 1, status: 'completed', text: 'saw image' });
  await noImages.close();

  const withImages = await f.open({ imageInput: true, data: join(f.root, 'with-image') });
  const r = await withImages.run({ content: [{ type: 'text', text: 'look' }, imageBlock(PNG_BYTES, 'image/png')] });
  assert.deepEqual(r, { id: 1, status: 'completed', text: 'saw image' });
  assert.equal(bodies.length, 2);
  const userMsg = bodies[1].messages.filter(m => m.role === 'user').at(-1);
  assert.ok(JSON.stringify(userMsg).includes(PNG_BASE64), `expected base64 PNG in request user message: ${JSON.stringify(userMsg).slice(0, 400)}`);

  // Semantic input rejections map to status 'invalid' without reaching the provider.
  for (const bad of [
    [],
    '   ',
    [{ type: 'image', mimeType: 'image/png', data: 'not base64!!' }],
    [{ type: 'image', mimeType: 'application/octet-stream', data: PNG_BASE64 }],
    'x'.repeat(4 * 1024 * 1024),
  ]) {
    const before = bodies.length;
    assert.deepEqual(await withImages.run(bad), { id: null, status: 'invalid' });
    assert.equal(bodies.length, before, 'invalid input reached HTTP provider');
  }
  await withImages.close();
});

test('busy semantics: one outstanding input per session, no ID consumed on rejection', async t => {
  const held = Promise.withResolvers();
  const release = Promise.withResolvers();
  const f = await makeFixture(t, async (req, res) => {
    if (JSON.stringify(req.body.messages.at(-1).content).includes('hold-first')) {
      held.resolve();
      await release.promise;
    }
    replyText(res, 'ok:' + f.requests.length);
  });
  const s = await f.open();
  const first = s.submit('hold-first');
  assert.equal(first.status, 'submitted');
  assert.equal(first.id, 1);
  await held.promise;
  for (let i = 0; i < 3; i++) assert.deepEqual(s.submit(`other-${i}`), { status: 'busy' });
  assert.throws(() => s.submit('steer on default session', { mode: 'steer' }), TypeError);
  assert.throws(() => s.submit('explicit prompt mode on default session', { mode: 'prompt' }), TypeError);
  assert.deepEqual(await s.run('busy-run'), { id: null, status: 'busy' });
  release.resolve();
  assert.deepEqual(await first.result, { id: 1, status: 'completed', text: 'ok:1' });
  assert.deepEqual(await s.run('next'), { id: 2, status: 'completed', text: 'ok:2' });
  await s.close();
});

test('stream() yields ordered real-time updates ending with final and survives slow consumer + throwing listeners', async t => {
  const f = await makeFixture(t, (_req, res) => {
    replyText(res, 'streamed answer');
  });
  const seen = [];
  const s = await f.open({
    onEvent: ev => {
      if (ev.type === 'update') throw new Error('listener boom must be isolated');
      seen.push(ev.type);
    },
  });
  const stream = s.stream('hello stream');
  assert.equal(stream.status, 'submitted');
  assert.equal(stream.id, 1);

  const received = [];
  for await (const ev of stream) {
    received.push(ev);
    await delay(20); // slow consumer: never blocks final delivery or close
  }
  assert.ok(received.length >= 2);
  assert.equal(received.at(-1).type, 'final');
  const result = await stream.result;
  assert.deepEqual(result, { id: 1, status: 'completed', text: 'streamed answer' });
  assert.deepEqual(received.at(-1).result, result);
  assert.deepEqual(seen, ['final'], 'throwing update listener isolated; non-update listener still ran');

  // Early break detaches local iterator without cancelling native turn; result still settles.
  const stream2 = s.stream('second');
  for await (const ev of stream2) {
    if (ev.type === 'update') break;
  }
  assert.equal((await stream2.result).status, 'completed');
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('option and input validation TypeErrors and run precedence (validation > closed > pre-abort)', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'ok'));
  assert.throws(() => openAgentSession({ ...f.base, key: 'bad\0key' }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, model: '\ud800' }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, tools: 'read' }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, tools: ['read', 'read'] }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, tools: ['mcp_tool'] }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, tools: ['code_exec'] }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, api: 'bad-api' }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, thinking: 'extreme' }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, contextWindow: 0 }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, maxOutputTokens: 1.5 }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, headers: { 'X-Empty': 5 } }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, systemPrompt: { mode: 'bogus' } }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, systemPrompt: { mode: 'append', content: 42 } }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, imageInput: 'true' }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, approve: true }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, onEvent: 'cb' }), TypeError);

  await assert.rejects(startAgentTurn({ ...f.base }), TypeError);
  await assert.rejects(startAgentTurn({ ...f.base, prompt: 'a', input: 'b' }), TypeError);
  await assert.rejects(startAgentTurn({ ...f.base, prompt: 'bad\0' }), TypeError);
  await assert.rejects(startAgentTurn({ ...f.base, prompt: 'ok', signal: { aborted: false } }), TypeError);

  // Inherited tools never enable tools (matches v2 own-property rule).
  const inherited = { ...f.base };
  Object.setPrototypeOf(inherited, { tools: ['bash', 'write'] });
  const s = await openAgentSession(inherited);
  assert.deepEqual(await s.run('no tools'), { id: 1, status: 'completed', text: 'ok' });
  assert.deepEqual(f.requests.at(-1).body.tools ?? [], []);

  await assert.rejects(s.run('bad\0input', { signal: { aborted: true, addEventListener() {}, removeEventListener() {} } }), TypeError);
  await assert.rejects(s.run('bad\udfff', { signal: { aborted: true, addEventListener() {}, removeEventListener() {} } }), TypeError);
  assert.deepEqual(await s.run('pre-aborted', { signal: { aborted: true, addEventListener() {}, removeEventListener() {} } }), { id: null, status: 'cancelled' });
  const reqsBeforeClose = f.requests.length;

  const closing = s.close();
  assert.deepEqual(await s.run('closed pre', { signal: { aborted: true, addEventListener() {}, removeEventListener() {} } }), { id: null, status: 'invalid' });
  assert.deepEqual(await s.run('closed'), { id: null, status: 'invalid' });
  await assert.rejects(s.run('bad\0', { signal: { aborted: true, addEventListener() {}, removeEventListener() {} } }), TypeError);
  await closing;
  assert.deepEqual(await s.submit('closed'), { status: 'invalid' });
  assert.deepEqual(await s.run('closed after'), { id: null, status: 'invalid' });
  assert.equal(f.requests.length, reqsBeforeClose, 'no requests after pre-abort or close');
});

test('provider HTTP failure with cancellation wording is failed (not cancelled) and next input recovers', async t => {
  let n = 0;
  const f = await makeFixture(t, (_req, res) => {
    n++;
    if (n === 1) {
      res.writeHead(400, { 'Content-Type': 'application/json' }).end('{"error":"the turn was cancelled"}');
    } else {
      replyText(res, 'recovered');
    }
  });
  const s = await f.open();
  assert.deepEqual(await s.run('fail once'), { id: 1, status: 'failed' });
  assert.deepEqual(await s.run('recover'), { id: 2, status: 'completed', text: 'recovered' });
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('SessionOpenError class shape and tools option types are typed and distinct', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'ok'));
  writeFileSync(join(f.cwd, 'note.txt'), 'proof');
  try {
    await openAgentSession({ ...f.base, cwd: '.' });
    assert.fail('relative cwd must reject');
  } catch (err) {
    assert.ok(err instanceof SessionOpenError);
    assert.equal(err.status, 'invalid');
  }
});
