import assert from 'node:assert/strict';
import { join } from 'node:path';
import test from 'node:test';
import { startAgentTurn } from '@4fu/uat-sdk';
import { makeFixture, replyText, replyTool, withTimeout } from './lib/v3-fixture.mjs';

const TICKET_SCHEMA = {
  type: 'object',
  properties: { open: { type: 'boolean' }, id: { type: 'integer' } },
  required: ['open', 'id'],
  additionalProperties: false,
};

function systemTexts(body) {
  const parts = [];
  if (typeof body.system === 'string') parts.push(body.system);
  for (const m of body.messages) {
    if (m.role !== 'system') continue;
    if (typeof m.content === 'string') parts.push(m.content);
    else if (Array.isArray(m.content)) for (const part of m.content) if (typeof part?.text === 'string') parts.push(part.text);
  }
  return parts.join('\n');
}

test('omitted or null outputSchema preserves plain text behavior and adds no schema instruction', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'plain text answer'));
  const s = await f.open();

  const r1 = await s.run('plain default');
  assert.deepEqual(r1, { id: 1, status: 'completed', text: 'plain text answer' });
  assert.equal('value' in r1, false);

  const r2 = await s.run('plain null', { outputSchema: null });
  assert.deepEqual(r2, { id: 2, status: 'completed', text: 'plain text answer' });
  assert.equal('value' in r2, false);

  for (const req of f.requests) {
    assert.ok(!systemTexts(req.body).includes('single JSON value matching'), 'no schema instruction for omitted/null schema');
  }
  await s.close();
});

test('ticket tool returning data with outputSchema returns validated parsed value plus exact original text on every tool-followup request', async t => {
  const rawJson = '{\n  "open": true,\n  "id": 42\n}';
  let httpCalls = 0;
  let toolRuns = 0;
  const schemaSeenInSystems = [];
  const f = await makeFixture(t, (req, res) => {
    httpCalls++;
    const sysText = systemTexts(req.body);
    if (httpCalls === 2) {
      schemaSeenInSystems.push(sysText.includes('single JSON value matching') && sysText.includes('"open"'));
    }
    if (!req.body.messages.some(m => m.role === 'tool')) {
      replyTool(res, 'lookup_ticket', { id: 42 }, 'ticket-call-1');
      return;
    }
    replyText(res, rawJson);
  });

  const ticket = {
    name: 'lookup_ticket',
    description: 'Look up ticket',
    parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
    execute: async args => { toolRuns++; return { ok: true, content: `Ticket ${args.id}: open` }; },
  };

  const s = await f.open({ customTools: [ticket], tools: ['lookup_ticket'], approve: () => true });
  const r = await withTimeout(s.run('check ticket 42', { outputSchema: TICKET_SCHEMA }), 10000, 'structured ticket turn');
  assert.equal(r.status, 'completed');
  assert.equal(r.text, rawJson, 'original UTF-8 text must be preserved byte-for-byte, not re-serialized');
  assert.deepEqual(r.value, { open: true, id: 42 });
  assert.equal(toolRuns, 1);
  assert.deepEqual(schemaSeenInSystems, [true], 'schema instruction must also be present on post-tool model request');

  // Next task without schema restores plain text and clears instruction.
  const r2 = await s.run('now ordinary answer', { outputSchema: null });
  assert.deepEqual(r2, { id: 2, status: 'completed', text: rawJson });
  assert.ok(!systemTexts(f.requests.at(-1).body).includes('single JSON value matching'), 'schema instruction must be cleared after structured turn');
  await s.close();
});

test('INVALID_SCHEMA (7) appears only on final result for external refs or invalid schemas, zero model calls, no retry, next task continues', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'recovered normal text'));
  let toolRuns = 0;
  const s = await f.open({
    tools: ['lookup_ticket'],
    customTools: [{
      name: 'lookup_ticket',
      description: 'Look up ticket',
      parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
      execute: async () => { toolRuns++; return { ok: true, content: 'x' }; },
    }],
  });

  const badSchemas = [
    { type: 'not-a-jsonschema-type' },
    { type: 'object', properties: { x: { $ref: 'https://example.invalid/x.json' } } },
    { $ref: 'file:///etc/passwd' },
  ];
  for (let i = 0; i < badSchemas.length; i++) {
    const beforeReqs = f.requests.length;
    // Submission itself succeeds; 7 only arrives on the final result.
    const sub = s.submit(`invalid schema case ${i}`, { outputSchema: badSchemas[i] });
    assert.equal(sub.status, 'submitted', 'submit call status is not INVALID_SCHEMA');
    assert.equal(typeof sub.id, 'number');
    const r = await withTimeout(sub.result, 8000, 'invalid_schema final');
    assert.deepEqual(r, { id: sub.id, status: 'invalid_schema' });
    assert.equal(f.requests.length, beforeReqs, 'invalid schema must not call model or retry');
    assert.equal(toolRuns, 0, 'invalid schema must not run tools');

    // Ordinary task immediately after 7 works with no poison and no schema leakage.
    const after = await s.run(`ordinary after 7 #${i}`);
    assert.equal(after.status, 'completed');
    assert.equal(after.text, 'recovered normal text');
    assert.equal('value' in after, false);
  }
  await s.close();
});

test('non-object outputSchema values are rejected with INVALID on submit without consuming input ID', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'ok plain'));
  const s = await f.open();
  for (const bad of ['string-schema', 123, true, []]) {
    const before = f.requests.length;
    assert.deepEqual(s.submit('non-object schema', { outputSchema: bad }), { status: 'invalid' });
    assert.deepEqual(await s.run('non-object run', { outputSchema: bad }), { id: null, status: 'invalid' });
    assert.equal(f.requests.length, before);
  }
  const ok = await s.run('first real input');
  assert.deepEqual(ok, { id: 1, status: 'completed', text: 'ok plain' });
  await s.close();
});

test('INVALID_OUTPUT (6) for type mismatch, markdown fences or malformed JSON does not auto-retry and next plain task continues', async t => {
  const outputs = [
    '{"open":"yes","id":"42"}', // wrong types for schema
    '```json\n{"open":true,"id":42}\n```', // markdown fences rejected
    'not json at all', // malformed JSON
  ];
  let scriptedAnswer = '';
  const f = await makeFixture(t, (req, res) => {
    const lastUser = req.body.messages.filter(m => m.role === 'user').at(-1);
    const text = typeof lastUser.content === 'string' ? lastUser.content : JSON.stringify(lastUser.content);
    if (text.includes('structured bad output')) replyText(res, scriptedAnswer);
    else replyText(res, 'plain recovery ' + text.slice(0, 8));
  });
  const s = await f.open();

  for (let i = 0; i < outputs.length; i++) {
    scriptedAnswer = outputs[i];
    const beforeReqs = f.requests.length;
    const r = await s.run(`structured bad output #${i}`, { outputSchema: TICKET_SCHEMA });
    assert.deepEqual(r, { id: i * 2 + 1, status: 'invalid_output' });
    assert.equal(f.requests.length - beforeReqs, 1, `expected exactly one model attempt, no auto-retry (case ${i})`);

    // Ordinary plain task on the SAME session immediately afterwards continues.
    const after = await s.run(`ordinary task after mismatch #${i}`);
    assert.equal(after.id, i * 2 + 2);
    assert.equal(after.status, 'completed');
    assert.equal(after.text.startsWith('plain recovery '), true, after.text);
    assert.equal('value' in after, false);
  }
  await s.close();
});

test('model failure and cancellation keep their statuses under outputSchema, distinct from 6/7', async t => {
  let mode = 'fail';
  const f = await makeFixture(t, (_req, res) => {
    if (mode === 'fail') {
      res.writeHead(400, { 'Content-Type': 'application/json' }).end('{"error":"bad request"}');
      return;
    }
    replyText(res, '{"open":false,"id":9}');
  });
  const s = await f.open();

  const failed = await s.run('fail structured', { outputSchema: TICKET_SCHEMA });
  assert.deepEqual(failed, { id: 1, status: 'failed' });

  mode = 'ok';
  const ok = await s.run('valid structured after failed', { outputSchema: TICKET_SCHEMA });
  assert.equal(ok.status, 'completed');
  assert.deepEqual(ok.value, { open: false, id: 9 });
  assert.equal(ok.text, '{"open":false,"id":9}');
  await s.close();

  // Cancellation under outputSchema still yields 'cancelled' and session continues.
  let receivedResolve;
  const received = new Promise(r => { receivedResolve = r; });
  let holdCancel = true;
  const f2 = await makeFixture(t, (_req, res) => {
    if (holdCancel) { receivedResolve(); return; }
    replyText(res, '{"open":false,"id":10}');
  });
  const s2 = await f2.open();
  const ac = new AbortController();
  const pending = s2.run('cancel me structured', { outputSchema: TICKET_SCHEMA, signal: ac.signal });
  await withTimeout(received, 5000, 'provider received cancel target');
  ac.abort();
  assert.deepEqual(await withTimeout(pending, 8000, 'structured turn cancelled'), { id: 1, status: 'cancelled' });
  holdCancel = false;
  const afterCancel = await withTimeout(s2.run('after cancel structured', { outputSchema: TICKET_SCHEMA }), 8000, 'next task after cancel');
  assert.equal(afterCancel.status, 'completed');
  assert.deepEqual(afterCancel.value, { open: false, id: 10 });
  assert.deepEqual(await s2.close(), { status: 'closed' });
});
