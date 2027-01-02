import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { once } from 'node:events';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { SessionOpenError, defineCustomTool, openAgentSession, startAgentTurn } from '@4fu/uat-sdk';
import {
  isOpenFailure,
  makeFixture,
  replyText,
  replyTool,
  waitFor,
  withTimeout,
  workerChildren,
} from './lib/v3-fixture.mjs';

const PNG_BYTES = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
  'base64',
);
const PNG_B64 = PNG_BYTES.toString('base64');

function ticketTool(execute, overrides = {}) {
  return {
    name: 'lookup_ticket',
    description: 'Look up a ticket by ID',
    parameters: {
      type: 'object',
      properties: { id: { type: 'integer', minimum: 1 } },
      required: ['id'],
      additionalProperties: false,
    },
    execute,
    ...overrides,
  };
}

function contentText(content) {
  return typeof content === 'string' ? content : JSON.stringify(content);
}

function sequenceMock(steps, formatFinal) {
  let callSeq = 0;
  return (req, res) => {
    const msgs = req.body.messages;
    const lastPromptIdx = msgs.reduce((acc, m, i) => (
      m.role === 'user' && !JSON.stringify(m.content).includes('data:image') ? i : acc
    ), 0);
    const turnTools = msgs.slice(lastPromptIdx).filter(m => m.role === 'tool');
    if (turnTools.length < steps.length) {
      const [name, args] = steps[turnTools.length];
      replyTool(res, name, args, `call-${++callSeq}`);
    } else {
      const results = turnTools.map(m => contentText(m.content));
      replyText(res, formatFinal(results, req.body));
    }
  };
}

function baseHostOptions(t) {
  const root = mkdtempSync(join(tmpdir(), 'uat-host-opts-'));
  const cwd = join(root, 'w');
  mkdirSync(cwd);
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return { model: 'fixture', endpoint: 'http://127.0.0.1:9/v1', key: 'k', cwd, data: join(root, 'data') };
}

test('customTools declaration validation and declaration-does-not-enable rule', async t => {
  const baseOpts = baseHostOptions(t);
  const exec = () => ({ ok: true, content: 'ok' });
  const ok = ticketTool(exec);

  assert.throws(() => openAgentSession({ ...baseOpts, customTools: 'nope' }), TypeError);
  assert.throws(() => openAgentSession({ ...baseOpts, customTools: [ticketTool(undefined)] }), TypeError);
  assert.throws(() => openAgentSession({ ...baseOpts, customTools: [ticketTool(exec, { description: '   ' })] }), TypeError);
  assert.throws(() => openAgentSession({ ...baseOpts, customTools: [ticketTool(exec, { parameters: [] })] }), TypeError);
  for (const badName of ['bad-name', 'bad name', 'context_x', 'session_x', 'code_exec', 'write_binary', 'mcp', 'bash', '']) {
    assert.throws(() => openAgentSession({ ...baseOpts, customTools: [ticketTool(exec, { name: badName })] }), TypeError, badName);
  }
  assert.throws(() => openAgentSession({ ...baseOpts, customTools: [ok, { ...ok }] }), TypeError);
  assert.throws(() => openAgentSession({ ...baseOpts, tools: ['ghost_tool'] }), TypeError);
  const inherited = { ...baseOpts, tools: ['lookup_ticket'] };
  Object.setPrototypeOf(inherited, { customTools: [ok] });
  assert.throws(() => openAgentSession(inherited), TypeError, 'inherited customTools must not declare tools');

  // External references and invalid schemas fail worker startup with SessionOpenError('failed').
  for (const parameters of [
    { type: 'object', properties: { id: { $ref: 'https://example.invalid/schema.json' } }, required: ['id'], additionalProperties: false },
    { type: 'object', properties: { id: { $ref: 'file:///etc/passwd' } }, required: ['id'], additionalProperties: false },
    { type: 'object', properties: { id: { type: 'definitely-not-a-jsonschema-type' } }, required: ['id'], additionalProperties: false },
  ]) {
    await assert.rejects(
      openAgentSession({ ...baseOpts, data: join(baseOpts.data, 'ext'), customTools: [ticketTool(exec, { parameters })], tools: ['lookup_ticket'] }),
      isOpenFailure('failed'),
    );
  }

  // Declared but unselected: model never sees the tool and handler is never invoked.
  let calls = 0;
  const f = await makeFixture(t, (req, res) => {
    const last = req.body.messages.at(-1);
    if (last.role === 'tool') return replyText(res, contentText(last.content));
    replyTool(res, 'lookup_ticket', { id: 42 }, 'c-decl');
  });
  const s = await openAgentSession({
    ...f.base,
    customTools: [ticketTool(() => { calls++; return { ok: true, content: 'should not run' }; })],
    tools: [],
    approve: () => true,
  });
  assert.deepEqual(await s.run('try hidden tool'), { id: 1, status: 'completed', text: 'Error: unknown model tool: lookup_ticket' });
  assert.deepEqual(f.requests[0].body.tools ?? [], []);
  assert.equal(calls, 0);
  await s.close();
});

test('ticket query executes async handler after approval and returns result to model', async t => {
  const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 42 }]], r => `final:${r.join('|')}`));
  const order = [];
  let handlerCtx = null;
  const s = await openAgentSession({
    ...f.base,
    customTools: [ticketTool(async (args, ctx) => {
      order.push(`execute:${args.id}`);
      handlerCtx = ctx;
      return { ok: true, content: `Ticket ${args.id} is open` };
    })],
    tools: ['lookup_ticket'],
    approve: req => { order.push(`approve:${req.name}`); return req.name === 'lookup_ticket'; },
  });
  const events = [];
  const r = await s.run('check ticket 42', { onEvent: ev => events.push(ev.type) });
  assert.deepEqual(order, ['approve:lookup_ticket', 'execute:42'], 'APPROVAL must precede CALLBACK execution');
  assert.equal(r.status, 'completed');
  assert.ok(r.text.includes('Ticket 42 is open'), r.text);
  assert.equal(handlerCtx.inputId, 1);
  assert.ok(handlerCtx.signal instanceof AbortSignal);
  assert.equal(handlerCtx.signal.aborted, false);
  assert.ok(events.includes('approval') && events.includes('callback') && events.at(-1) === 'final');

  const sentTool = f.requests[0].body.tools.find(t => t.function.name === 'lookup_ticket');
  assert.ok(sentTool, 'custom tool must appear in provider tools schema');
  assert.equal(sentTool.function.description, 'Look up a ticket by ID');
  assert.deepEqual(sentTool.function.parameters.required, ['id']);
  assert.equal(sentTool.function.parameters.additionalProperties, false);
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('refusal via approve denies custom tool without emitting CALLBACK or invoking execute', async t => {
  const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 42 }]], r => `denied-final:${r[0]}`));
  let execCalls = 0;
  let callbackEvents = 0;
  const s = await openAgentSession({
    ...f.base,
    customTools: [ticketTool(() => { execCalls++; return { ok: true, content: 'no' }; })],
    tools: ['lookup_ticket'],
    approve: () => false,
    onEvent: ev => { if (ev.type === 'callback') callbackEvents++; },
  });
  const r = await s.run('query denied');
  assert.equal(r.status, 'completed');
  assert.ok(r.text.includes('tool authorization denied: lookup_ticket'), r.text);
  assert.equal(execCalls, 0);
  assert.equal(callbackEvents, 0);
  await s.close();
});

test('invalid arguments rejected by schema after approval produce failed tool result without CALLBACK', async t => {
  const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 0 }]], r => `invalid-result:${r[0]}`));
  let execCalls = 0, approveCalls = 0, callbackEvents = 0;
  const s = await openAgentSession({
    ...f.base,
    customTools: [ticketTool(() => { execCalls++; return { ok: true, content: 'no' }; })],
    tools: ['lookup_ticket'],
    approve: () => { approveCalls++; return true; },
    onEvent: ev => { if (ev.type === 'callback') callbackEvents++; },
  });
  const r = await s.run('invalid args');
  assert.equal(r.status, 'completed');
  assert.ok(r.text.includes('invalid arguments for lookup_ticket'), r.text);
  assert.equal(approveCalls, 1);
  assert.equal(execCalls, 0, 'execute must not run on schema-invalid arguments');
  assert.equal(callbackEvents, 0);
  await s.close();
});

test('business errors reach model as failed tool result and turn continues', async t => {
  const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 555 }]], r => `model-saw:${r[0]}`));
  let calls = 0;
  const r = await startAgentTurn({
    ...f.base,
    customTools: [ticketTool(() => { calls++; return { ok: false, message: 'Ticket not found' }; })],
    tools: ['lookup_ticket'],
    approve: () => true,
    prompt: 'missing ticket',
  });
  assert.equal(calls, 1);
  assert.equal(r.status, 'completed');
  assert.ok(r.text.includes('Ticket not found') && r.text.includes('Error'), r.text);
  assert.ok(f.requests.length >= 2, 'turn continued for model final answer after business error');
});

test('host exceptions never leak messages, stacks or canaries to the model or event stream', async t => {
  const canaries = [
    'SECRET_LEAK_SYNC_CANARY_9f2a',
    'SECRET_LEAK_ASYNC_CANARY_7b3c',
    'NON_ERROR_STRING_CANARY_44',
  ];
  for (let i = 0; i < canaries.length; i++) {
    const canary = canaries[i];
    const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 1 }]], r => `safe:${r[0]}`));
    const observedToolOutputs = [];
    const r = await startAgentTurn({
      ...f.base,
      customTools: [ticketTool(() => {
        if (i === 0) throw new Error(`boom ${canary}\n    at secretInternal (/secret/internal.js:1:1)`);
        if (i === 1) return Promise.reject(new Error(`async boom ${canary}`));
        throw canary;
      })],
      tools: ['lookup_ticket'],
      approve: () => true,
      prompt: 'try failing tool',
      onEvent: ev => {
        if (ev.type === 'update' && ev.update.update === 'persisted' && ev.update.event.kind === 'tool_result') {
          observedToolOutputs.push(JSON.stringify(ev.update.event));
        }
      },
    });
    assert.equal(r.status, 'completed');
    assert.ok(r.text.includes('Host tool execution failed'), `expected generic failure, got ${r.text}`);
    assert.ok(!r.text.includes(canary), `canary leaked into model final text: ${r.text}`);
    for (const out of observedToolOutputs) assert.ok(!out.includes(canary), `canary leaked into tool_result event: ${out}`);
    for (const req of f.requests) {
      for (const m of req.body.messages) {
        if (m.role === 'tool') assert.ok(!contentText(m.content).includes(canary), `canary leaked to provider HTTP: ${contentText(m.content)}`);
      }
    }
  }
});

test('host tool images work with imageInput and degrade safely without hanging when disabled or invalid', async t => {
  const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 7 }]], r => `img-final:${r[0]}`));

  // 1. Enabled image result -> model receives base64 image data and content.
  const withImages = await f.open({ imageInput: true, customTools: [ticketTool(() => ({
    ok: true, content: 'chart', images: [{ mimeType: 'image/png', data: PNG_BYTES }],
  }))], tools: ['lookup_ticket'], approve: () => true });
  const r1 = await withImages.run('chart please');
  assert.equal(r1.status, 'completed');
  assert.ok(JSON.stringify(f.requests.at(-1).body.messages).includes(PNG_B64), 'model request missing returned PNG base64');
  await withImages.close();

  // 2. Images returned while imageInput=false -> safe failure, never INVALID hang.
  const f2 = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 7 }]], r => `no-img:${r[0]}`));
  const noImg = await f2.open({ customTools: [ticketTool(() => ({
    ok: true, content: 'chart', images: [{ mimeType: 'image/png', data: PNG_B64 }],
  }))], tools: ['lookup_ticket'], approve: () => true });
  const r2 = await withTimeout(noImg.run('chart without imageInput'), 10000, 'image disabled must not hang');
  assert.equal(r2.status, 'completed');
  assert.ok(r2.text.includes('imageInput'), r2.text);
  await noImg.close();

  // 3. Invalid image base64 / unsupported MIME -> safe failure, no hang.
  for (const images of [
    [{ mimeType: 'image/png', data: 'not@@base64' }],
    [{ mimeType: 'image/bmp', data: PNG_B64 }],
  ]) {
    const f3 = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 7 }]], r => `bad-img:${r[0]}`));
    const s3 = await f3.open({ imageInput: true, customTools: [ticketTool(() => ({ ok: true, content: 'x', images }))], tools: ['lookup_ticket'], approve: () => true });
    const r3 = await withTimeout(s3.run('bad image'), 10000, 'invalid image result must not hang');
    assert.equal(r3.status, 'completed');
    assert.ok(r3.text.startsWith('bad-img:Error:') || r3.text.includes('Error'), r3.text);
    await s3.close();
  }
});

test('malformed handler returns and extra stop_turn never hang worker or stop turn early', async t => {
  const cases = [
    { ret: undefined, expectError: true },
    { ret: null, expectError: true },
    { ret: 42, expectError: true },
    { ret: { ok: true }, expectError: true },
    { ret: { ok: false, message: '   ' }, expectError: true },
    { ret: { ok: true, content: 'clean-ok', stop_turn: true }, expectError: false, expectContent: 'clean-ok' },
    { ret: { ok: false, message: 'business-bad', stop_turn: true, extra: 1 }, expectError: true, expectContent: 'business-bad' },
  ];
  for (const c of cases) {
    const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 3 }]], r => `final-after-tool:${r[0]}`));
    const r = await withTimeout(startAgentTurn({
      ...f.base,
      customTools: [ticketTool(() => c.ret)],
      tools: ['lookup_ticket'],
      approve: () => true,
      prompt: 'run',
    }), 10000, 'malformed host return must not hang');
    assert.equal(r.status, 'completed');
    assert.ok(r.text.startsWith('final-after-tool:'), r.text);
    if (c.expectContent !== undefined) assert.ok(r.text.includes(c.expectContent), r.text);
  }
});

test('ask_user human question flow completes with user answer and AbortSignal context', async t => {
  const questions = [];
  const askHuman = async (question, signal) => {
    questions.push(question);
    await delay(20);
    assert.equal(signal.aborted, false);
    return 'staging';
  };
  const askDef = defineCustomTool({
    name: 'ask_user',
    description: 'Ask the user a question and return their answer',
    parameters: {
      type: 'object',
      properties: { question: { type: 'string' } },
      required: ['question'],
      additionalProperties: false,
    },
    execute: async (args, ctx) => ({ ok: true, content: await askHuman(args.question, ctx.signal) }),
  });
  const f = await makeFixture(t, sequenceMock([['ask_user', { question: 'Which environment?' }]], r => `Deploying to ${r[0]}`));
  const r = await startAgentTurn({
    ...f.base,
    customTools: [askDef],
    tools: ['ask_user'],
    approve: req => req.name === 'ask_user',
    prompt: 'deploy app',
  });
  assert.deepEqual(questions, ['Which environment?']);
  assert.equal(r.status, 'completed');
  assert.equal(r.text, 'Deploying to staging');
});

test('strict resume with custom_tools requires identical declarations (object key order ignored) and binds new handler', async t => {
  const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 42 }]], r => `res:${r.join(',')}`));
  const s1 = await f.open({
    customTools: [ticketTool(() => ({ ok: true, content: 'from-handler-A' }))],
    tools: ['lookup_ticket'],
    approve: () => true,
  });
  const r1 = await s1.run('first');
  assert.equal(r1.status, 'completed');
  const sid = s1.id;
  await s1.close();

  const reorderedParams = {
    additionalProperties: false,
    required: ['id'],
    properties: { id: { minimum: 1, type: 'integer' } },
    type: 'object',
  };
  // Reordered object keys hash identically; new registration's handler is invoked.
  const s2 = await openAgentSession({
    ...f.base,
    resume: sid,
    customTools: [ticketTool(() => ({ ok: true, content: 'from-handler-B' }), { parameters: reorderedParams })],
    tools: ['lookup_ticket'],
    approve: () => true,
  });
  const r2 = await s2.run('second after resume');
  assert.equal(r2.status, 'completed');
  assert.ok(r2.text.includes('from-handler-B'), r2.text);
  assert.ok(!r2.text.includes('from-handler-A') || r2.text.indexOf('from-handler-B') < r2.text.indexOf('from-handler-A'));
  await s2.close();

  await assert.rejects(openAgentSession({
    ...f.base,
    resume: sid,
    customTools: [ticketTool(() => ({ ok: true, content: 'x' }), { description: 'Changed description' })],
    tools: ['lookup_ticket'],
  }), isOpenFailure('failed'));

  await assert.rejects(openAgentSession({
    ...f.base,
    resume: sid,
    customTools: [ticketTool(() => ({ ok: true, content: 'x' }), {
      parameters: { type: 'object', properties: { id: { type: 'integer', minimum: 2 } }, required: ['id'], additionalProperties: false },
    })],
    tools: ['lookup_ticket'],
  }), isOpenFailure('failed'));
});

test('host tool AbortSignal cancels real fetch on turn cancel; next task continues cleanly', async t => {
  let slowReqClosed = false;
  let slowHit = false;
  const slowServer = createServer((req, res) => {
    slowHit = true;
    res.on('close', () => { slowReqClosed = true; });
    // Never respond; fetch must be aborted via signal.
  });
  slowServer.listen(0, '127.0.0.1');
  await once(slowServer, 'listening');
  t.after(() => { slowServer.close(); slowServer.closeAllConnections(); });
  const slowUrl = `http://127.0.0.1:${slowServer.address().port}`;

  let turnMode = 'slow';
  const f = await makeFixture(t, (req, res) => {
    if (req.body.messages.at(-1).role === 'tool') return replyText(res, 'fast tool ok');
    if (turnMode === 'slow') return replyTool(res, 'lookup_ticket', { id: 99 }, 'c-slow');
    replyText(res, 'plain next turn ok');
  });

  let sawSignalAborted = false;
  const s = await openAgentSession({
    ...f.base,
    customTools: [ticketTool(async (_args, ctx) => {
      try {
        const resp = await fetch(`${slowUrl}/ticket/99`, { signal: ctx.signal });
        return { ok: true, content: await resp.text() };
      } catch (err) {
        sawSignalAborted = ctx.signal.aborted;
        throw err;
      }
    })],
    tools: ['lookup_ticket'],
    approve: () => true,
  });

  const t1 = s.submit('lookup 99');
  await waitFor(() => slowHit, 5000, 'host fetch started');
  await delay(30);
  t1.cancel();
  const r1 = await withTimeout(t1.result, 8000, 'turn cancelled during host fetch');
  assert.equal(r1.status, 'cancelled');
  await waitFor(() => sawSignalAborted, 3000, 'context.signal aborted host handler');
  await waitFor(() => slowReqClosed, 3000, 'aborted fetch closed upstream connection');

  turnMode = 'plain';
  const r2 = await withTimeout(s.run('next turn'), 8000, 'next turn after host abort');
  assert.equal(r2.status, 'completed');
  assert.deepEqual(await s.close(), { status: 'closed' });
  assert.deepEqual(workerChildren(), []);
});

test('host async execution keeps main thread responsive and close never waits for hung execute', async t => {
  const f = await makeFixture(t, sequenceMock([['lookup_ticket', { id: 1 }]], r => `done:${r[0]}`));
  let ticks = 0;
  const s = await openAgentSession({
    ...f.base,
    customTools: [ticketTool(async () => {
      for (let i = 0; i < 8; i++) await delay(25);
      return { ok: true, content: 'tick-ok' };
    })],
    tools: ['lookup_ticket'],
    approve: () => true,
  });
  const interval = setInterval(() => { ticks++; }, 15);
  try {
    const r = await withTimeout(s.run('slow async handler'), 8000, 'async handler');
    assert.equal(r.status, 'completed');
    assert.ok(r.text.includes('tick-ok'));
    assert.ok(ticks >= 6, `main thread timers did not run during async host callback (ticks=${ticks})`);
  } finally {
    clearInterval(interval);
    await s.close();
  }

  const f2 = await makeFixture(t, (_req, res) => replyTool(res, 'lookup_ticket', { id: 2 }, 'c-hang'));
  const s2 = await f2.open({
    customTools: [ticketTool(() => new Promise(() => {}))],
    tools: ['lookup_ticket'],
    approve: () => true,
  });
  const t2 = s2.submit('hang forever');
  await delay(150);
  const cr = await withTimeout(s2.close(), 8000, 'close must not wait for hung host callback');
  assert.deepEqual(cr, { status: 'closed' });
  await withTimeout(t2.result, 5000, 'hung turn settled at close');
  assert.deepEqual(workerChildren(), []);
});
