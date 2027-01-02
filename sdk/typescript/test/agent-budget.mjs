import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { join } from 'node:path';
import test from 'node:test';
import { startAgentTurn } from '@4fu/uat-sdk';
import { makeFixture, withTimeout } from './lib/v3-fixture.mjs';
import { runShimChild } from './lib/v3-shim-runner.mjs';

const RATES = { input: 20000, output: 80000, cache_read: 30000, cache_write: 40000 };

function sseUsage(res, contentOrTool, { withUsage = true, toolCall = false } = {}) {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  const delta = toolCall
    ? { role: 'assistant', tool_calls: [{ index: 0, id: 'btool-' + Math.random().toString(36).slice(2, 8), type: 'function', function: { name: contentOrTool.name, arguments: JSON.stringify(contentOrTool.args) } }] }
    : { role: 'assistant', content: contentOrTool };
  const reason = toolCall ? 'tool_calls' : 'stop';
  const first = { id: 'x', model: 'fixture', choices: [{ index: 0, delta, finish_reason: null }] };
  const last = { id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: reason }] };
  if (withUsage) last.usage = { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 };
  res.write(`data: ${JSON.stringify(first)}\n\n`);
  res.write(`data: ${JSON.stringify(last)}\n\n`);
  res.end('data: [DONE]\n\n');
}

test('zero call/token limits block first model request with status budget_exceeded (8), report attached and next task restores default', async t => {
  const f = await makeFixture(t, (req, res) => sseUsage(res, 'unlimited answer ' + f.requests.length));
  const s = await f.open();

  for (const [budget, expectedReason] of [
    [{ maxModelCalls: 0 }, 'model_calls'],
    [{ maxTokens: 0 }, 'tokens'],
    [{ maxCostUsd: 0, pricing: 'unknown' }, 'unknown_price'],
  ]) {
    const before = f.requests.length;
    const events = [];
    const r = await withTimeout(s.run('try zero limit', { budget }), 8000, 'zero limit turn');
    assert.equal(r.status, 'budget_exceeded');
    assert.ok(r.budget, 'budget report must be present on result');
    assert.equal(r.budget.exceeded, expectedReason);
    assert.equal(r.budget.usage.model_calls, 0);
    assert.equal(r.budget.usage.total_tokens, 0);
    assert.equal('text' in r, false);
    assert.equal(f.requests.length, before, 'zero limit must not contact provider');

  }
  await s.close();

  // Fresh session verifying event ordering and restore-default in same handle:
  const s2 = await f.open();
  const stream = s2.stream('zero via stream', { budget: { maxModelCalls: 0 } });
  const yielded = [];
  for await (const ev of stream) yielded.push(ev);
  const sr = await stream.result;
  assert.equal(sr.status, 'budget_exceeded');
  assert.equal(sr.budget.exceeded, 'model_calls');
  assert.equal(yielded.at(-1).type, 'final');
  const budgetIdx = yielded.findIndex(ev => ev.type === 'update' && ev.update.update === 'budget');
  assert.ok(budgetIdx >= 0 && budgetIdx < yielded.length - 1, 'budget update must be emitted before final');

  // Next task without budget (omitted and null) restores unlimited default behavior.
  const nextOmitted = await s2.run('next unlimited', { budget: undefined });
  assert.deepEqual(nextOmitted, { id: 2, status: 'completed', text: nextOmitted.text });
  assert.equal('budget' in nextOmitted, false, 'no budget report on unlimited turn');
  const nextNull = await s2.run('next null budget', { budget: null });
  assert.equal(nextNull.status, 'completed');
  assert.equal('budget' in nextNull, false);
  assert.deepEqual(await s2.close(), { status: 'closed' });
});

test('unknown pricing (explicit unknown and auto on unpriced model) blocks under dollar limit with unknown_price and no model request', async t => {
  const f = await makeFixture(t, (req, res) => sseUsage(res, 'priced text'));
  const s = await f.open();
  for (const pricing of ['unknown', 'auto']) {
    const before = f.requests.length;
    const r = await s.run('cost limit', { budget: { maxCostUsd: 1, pricing } });
    assert.equal(r.status, 'budget_exceeded');
    assert.equal(r.budget.exceeded, 'unknown_price');
    assert.equal(r.budget.usage.model_calls, 0);
    assert.equal(f.requests.length, before);
  }
  // Pricing only (no limits) emits no budget report.
  const r = await s.run('rates only', { budget: { pricing: RATES } });
  assert.equal(r.status, 'completed');
  assert.equal('budget' in r, false);
  await s.close();
});

test('token/cost limits exceed after full response and stop tools from executing; structured output still yields status 8', async t => {
  const f = await makeFixture(t, (req, res) => {
    const lastMsg = req.body.messages.at(-1);
    const wantTool = lastMsg.role !== 'tool' && JSON.stringify(lastMsg.content).includes('over tokens');
    if (wantTool) sseUsage(res, { name: 'lookup_ticket', args: { id: 42 } }, { toolCall: true });
    else sseUsage(res, 'plain answer', { toolCall: false });
  });
  let toolRuns = 0;
  const s = await f.open({
    customTools: [{
      name: 'lookup_ticket',
      description: 'Lookup ticket',
      parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
      execute: () => { toolRuns++; return { ok: true, content: 'ticket ran' }; },
    }],
    tools: ['lookup_ticket'],
    approve: () => true,
  });

  const overTokens = await s.run('over tokens', {
    budget: { maxTokens: 14 },
    outputSchema: { type: 'object', properties: { ok: { type: 'boolean' } } },
  });
  assert.equal(overTokens.status, 'budget_exceeded', '8 wins over structured output');
  assert.equal(overTokens.budget.exceeded, 'tokens');
  assert.equal(overTokens.budget.usage.total_tokens, 15);
  assert.equal(overTokens.budget.usage.model_calls, 1);
  assert.equal('value' in overTokens, false);
  assert.equal(toolRuns, 0, 'budget must stop tool execution after counting full response');

  const overCost = await s.run('over cost', { budget: { maxCostUsd: 0.59, pricing: RATES } });
  assert.equal(overCost.status, 'budget_exceeded');
  assert.equal(overCost.budget.exceeded, 'cost');
  assert.ok(Math.abs(overCost.budget.usage.cost_usd - 0.6) < 1e-9, `expected cost ~0.6, got ${overCost.budget.usage.cost_usd}`);

  const after = await s.run('ordinary next after budget exceeded');
  assert.equal(after.status, 'completed');
  assert.equal('budget' in after, false);

  // Reaching limits exactly permits final answer.
  const exact = await s.run('exact limits', { budget: { maxModelCalls: 5, maxTokens: 15, maxCostUsd: 0.6, pricing: RATES } });
  assert.equal(exact.status, 'completed');
  assert.equal(exact.budget.exceeded, null);
  assert.ok(Math.abs(exact.budget.usage.cost_usd - 0.6) < 1e-9);
  assert.equal(exact.budget.usage.total_tokens, 15);

  // Free explicit four zeros rates permit dollar limit despite usage.
  const free = await s.run('free rates', { budget: { maxCostUsd: 0.01, pricing: { input: 0, output: 0, cache_read: 0, cache_write: 0 } } });
  assert.equal(free.status, 'completed');
  assert.equal(free.budget.exceeded, null);
  assert.equal(free.budget.usage.cost_usd, 0);

  await s.close();
});

test('explicit pricing without limits prices persisted usage events in DB without emitting budget report', async t => {
  const f = await makeFixture(t, (_req, res) => sseUsage(res, 'pure text answer', { toolCall: false }));
  const s = await f.open();
  const r = await s.run('rates only turn', { budget: { pricing: RATES } });
  assert.equal(r.status, 'completed');
  assert.equal(r.text, 'pure text answer');
  assert.equal('budget' in r, false);
  await s.close();

  const script = `
    const { DatabaseSync } = require('node:sqlite');
    const db = new DatabaseSync(process.argv[1], { readOnly: true });
    const rows = db.prepare("SELECT kind, payload_json FROM events ORDER BY sequence").all().map(r => [r.kind, r.payload_json]);
    db.close();
    console.log(JSON.stringify(rows));
  `;
  const rows = JSON.parse(execFileSync(process.execPath, ['-e', script, join(f.base.data, 'sessions.db')], { encoding: 'utf8' }));
  assert.ok(!rows.some(([kind]) => kind === 'budget'), 'budget report is nonpersistent');
  const costs = rows.filter(([k]) => k === 'usage').map(([, p]) => JSON.parse(p).cost);
  assert.deepEqual(costs, [0.6]);
});

test('non-finite, unsafe integer and malformed budgets return INVALID on submit without consuming ID or opening limits', async t => {
  const f = await makeFixture(t, (_req, res) => sseUsage(res, 'should never be unlimited'));
  const s = await f.open();
  const invalidBudgets = [
    { maxModelCalls: NaN },
    { maxModelCalls: Infinity },
    { maxModelCalls: -Infinity },
    { maxModelCalls: -1 },
    { maxModelCalls: 1.5 },
    { maxModelCalls: Number.MAX_SAFE_INTEGER + 1 },
    { maxModelCalls: null },
    { maxTokens: NaN },
    { maxTokens: Infinity },
    { maxTokens: '10' },
    { maxCostUsd: NaN },
    { maxCostUsd: Infinity },
    { maxCostUsd: -Infinity },
    { maxCostUsd: -0.01 },
    { maxCostUsd: null },
    { pricing: 'free' },
    { pricing: { input: 1 } },
    { pricing: { input: 1, output: 2, cache_read: 3, cache_write: NaN } },
    { pricing: { input: 1, output: 2, cache_read: 3, cache_write: Infinity } },
    { pricing: { input: -1, output: 2, cache_read: 3, cache_write: 4 } },
    { max_token: 5 }, // typo must not be silently ignored
    { max_model_calls: NaN }, // snake_case alias also validated
    { max_model_calls: 1, maxModelCalls: 1 }, // conflicting duplicate aliases
  ];
  for (const bad of invalidBudgets) {
    const before = f.requests.length;
    assert.deepEqual(s.submit('bad budget', { budget: bad }), { status: 'invalid' }, JSON.stringify(bad));
    assert.deepEqual(await s.run('bad budget run', { budget: bad }), { id: null, status: 'invalid' });
    assert.equal(f.requests.length, before, `invalid budget reached provider: ${JSON.stringify(bad)}`);
  }
  assert.deepEqual(s.submit('bad string budget', { budget: 'unknown' }), { status: 'invalid' });
  assert.deepEqual(s.submit('bad array budget', { budget: [1, 2, 3] }), { status: 'invalid' });
  assert.deepEqual(await s.run('bad cost budget', { budget: [1, 2, 3] }), { id: null, status: 'invalid' });
  assert.equal(f.requests.length, 0);

  // Next valid input still gets ID 1 -> none of the invalid budgets consumed an ID or ran unlimited.
  const good = await s.run('good limited run', { budget: { maxModelCalls: 2 } });
  assert.equal(good.id, 1);
  assert.equal(good.status, 'completed');
  assert.equal(good.budget.exceeded, null);
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('startAgentTurn accepts valid budget, returns report on result, and maps budget exceeded to status', async t => {
  const f = await makeFixture(t, (req, res) => sseUsage(res, 'one-shot answer'));
  const ok = await startAgentTurn({
    ...f.base,
    prompt: 'hello',
    budget: { maxModelCalls: 2, maxTokens: 100 },
  });
  assert.equal(ok.status, 'completed');
  assert.equal(ok.budget.exceeded, null);
  assert.equal(ok.budget.usage.model_calls, 1);

  const blocked = await startAgentTurn({
    ...f.base,
    prompt: 'blocked',
    budget: { maxModelCalls: 0 },
  });
  assert.equal(blocked.status, 'budget_exceeded');
  assert.equal(blocked.budget.exceeded, 'model_calls');

  const bad = await startAgentTurn({
    ...f.base,
    prompt: 'invalid',
    budget: { maxModelCalls: Infinity },
  });
  assert.deepEqual(bad, { id: null, status: 'invalid' });
});

test('slow-reader stress: budget report and FINAL.status 8 are preserved through update floods in stream queue and result', { skip: process.platform !== 'linux' }, async () => {
  const { stats } = await runShimChild('budget-slow-flood', `
    const s = await openAgentSession(base);
    const stream = s.stream('budget flood', { approve: () => true });
    // Do not iterate until after producer finished pushing to local bounded queue.
    const r = await stream.result;
    const events = [];
    for await (const ev of stream) events.push(ev);
    assert.equal(r.status, 'budget_exceeded');
    assert.ok(r.budget);
    assert.equal(r.budget.exceeded, 'model_calls');
    assert.equal(r.budget.usage.total_tokens, 15);
    assert.ok(Object.isFrozen(r.budget));
    assert.equal(events.at(-1).type, 'final');
    assert.equal(events.at(-1).result.status, 'budget_exceeded');
    assert.ok(events.at(-1).result.budget);
    const budgetIndices = events.map((ev, i) => (ev.type === 'update' && ev.update.update === 'budget') ? i : -1).filter(i => i >= 0);
    assert.equal(budgetIndices.length, 1, 'exactly one budget report yielded, never coalesced/dropped');
    assert.ok(budgetIndices[0] < events.length - 1, 'budget report yielded before final');
    assert.deepEqual(await s.close(), { status: 'closed' });
  `);
  assert.equal(stats.allocs, 3001, '3000 updates + 1 budget report UPDATE buffer; FINAL 8 has no bytes');
  assert.equal(stats.frees, 3001);
});

test('nested {update:"budget"} payloads do not bypass coalescing while real budget reports (any key order) survive flood', { skip: process.platform !== 'linux' }, async () => {
  const { stdout, stats } = await runShimChild('budget-lookalike-flood', `
    let nonBudgetUpdates = 0;
    let gapEvents = 0;
    const budgets = [];
    let blocked = false;
    const s = await openAgentSession({
      ...base,
      onEvent: ev => {
        if (ev.type !== 'update') return;
        if (!blocked) {
          blocked = true;
          Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 400);
        }
        if (ev.update.update === 'budget') budgets.push(ev.update);
        else if (ev.update.update === 'gap') gapEvents++;
        else nonBudgetUpdates++;
      },
    });
    const r = await s.run('nested lookalike flood');
    assert.equal(r.status, 'budget_exceeded');
    assert.ok(r.budget, 'budget report attached to result');
    assert.equal(r.budget.exceeded, 'model_calls');
    assert.equal(r.budget.usage.model_calls, 1);
    assert.equal(r.budget.usage.total_tokens, 15);
    assert.equal(budgets.length, 2, 'both real top-level budget reports delivered, never coalesced');
    assert.equal(budgets[0].exceeded, null);
    assert.equal(budgets[1].exceeded, 'model_calls');
    assert.deepEqual(await s.close(), { status: 'closed' });
    process.stdout.write(JSON.stringify({ nonBudgetUpdates, gapEvents }));
  `);
  const summary = JSON.parse(stdout);
  assert.ok(summary.nonBudgetUpdates < 2400, `nested update:budget lookalikes must be coalesced, got ${summary.nonBudgetUpdates}`);
  assert.ok(summary.gapEvents >= 1, `coalescing must emit gap markers, got ${summary.gapEvents}`);
  assert.equal(stats.allocs, 2402, '2402 UPDATE buffers allocated, FINAL 8 has no bytes');
  assert.equal(stats.frees, 2402);
});
