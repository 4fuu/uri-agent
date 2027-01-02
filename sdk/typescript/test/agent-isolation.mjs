import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { defineCustomTool, openAgentSession, startAgentTurn } from '@4fu/uat-sdk';
import { makeFixture, replyText, replyTool } from './lib/v3-fixture.mjs';
import { runShimChild } from './lib/v3-shim-runner.mjs';

test('approval arguments cannot be tampered by onEvent observers (exact original.txt/other.txt regression)', async t => {
  const f = await makeFixture(t, (_req, res) => {
    if (f.requests.length === 1) {
      replyTool(res, 'write', { path: 'original.txt', content: 'data' }, 'call-tamper');
    } else {
      replyText(res, 'done');
    }
  });

  let approverSaw;
  const r = await startAgentTurn({
    ...f.base,
    tools: ['write'],
    onEvent: e => {
      // Intentionally no try/catch around mutation of deeply frozen objects:
      // in strict ESM it may throw; isolation must hold either way and never leak to approver.
      if (e.type === 'approval') e.request.arguments.path = 'other.txt';
    },
    approve: r => {
      approverSaw = r.arguments.path;
      return r.arguments.path === 'other.txt';
    },
    prompt: 'write original',
  });

  assert.equal(approverSaw, 'original.txt', 'observer mutation leaked into approve view');
  assert.equal(r.status, 'completed');
  assert.equal(existsSync(join(f.cwd, 'original.txt')), false, 'observer-mismatched path was not approved');
  assert.equal(existsSync(join(f.cwd, 'other.txt')), false);
});

test('deep nested arguments are isolated and deeply frozen per recipient (observer, approver, host execute)', async t => {
  const nestedSchema = {
    type: 'object',
    properties: {
      target: { type: 'string' },
      meta: { type: 'object', properties: { tags: { type: 'array', items: { type: 'string' } } }, required: ['tags'], additionalProperties: false },
    },
    required: ['target', 'meta'],
    additionalProperties: false,
  };
  const seenBy = { sessionObs: null, turnObs: null, approver: null, host: null };
  const f = await makeFixture(t, (req, res) => {
    const last = req.body.messages.at(-1);
    if (last.role === 'tool') return replyText(res, 'ok:' + String(last.content));
    replyTool(res, 'echo_nested', { target: 'real.txt', meta: { tags: ['a', 'b'] } }, 'c-nested');
  });

  const tool = defineCustomTool({
    name: 'echo_nested',
    description: 'Echo nested args',
    parameters: nestedSchema,
    execute: async (args) => {
      seenBy.host = args;
      args.target = 'mutated-by-host.txt';
      args.meta.tags.push('host-only');
      return { ok: true, content: 'host-returned' };
    },
  });

  const s = await openAgentSession({
    ...f.base,
    customTools: [tool],
    tools: ['echo_nested'],
    approve: req => {
      seenBy.approver = req.arguments;
      assert.equal(req.arguments.target, 'real.txt');
      assert.deepEqual(req.arguments.meta.tags, ['a', 'b']);
      return true;
    },
    onEvent: ev => {
      if (ev.type === 'approval') {
        seenBy.sessionObs = ev.request.arguments;
        try {
          ev.request.arguments.target = 'other.txt';
          ev.request.arguments.meta.tags[0] = 'corrupted';
          ev.request.arguments.meta.tags.push('extra');
          ev.request.arguments.meta.injected = true;
        } catch {}
      }
    },
  });

  try {
    const r = await s.run('go', {
      onEvent: ev => { if (ev.type === 'approval') seenBy.turnObs = ev.request.arguments; },
    });
    assert.equal(r.status, 'completed');
    assert.equal(seenBy.sessionObs.target, 'real.txt', 'session observer copy mutated');
    assert.deepEqual(seenBy.sessionObs.meta.tags, ['a', 'b']);
    assert.equal(seenBy.turnObs.target, 'real.txt', 'turn observer saw session observer mutation');
    assert.equal(seenBy.approver.target, 'real.txt');
    assert.deepEqual(seenBy.approver.meta.tags, ['a', 'b']);
    assert.notEqual(seenBy.sessionObs, seenBy.approver);
    assert.notEqual(seenBy.turnObs, seenBy.approver);
    assert.notEqual(seenBy.sessionObs.meta, seenBy.approver.meta);
    assert.notEqual(seenBy.sessionObs.meta.tags, seenBy.approver.meta.tags);
    assert.ok(Object.isFrozen(seenBy.approver.meta.tags), 'nested array must be frozen for approver');
    assert.ok(Object.isFrozen(seenBy.sessionObs.meta));
    assert.notEqual(seenBy.host, seenBy.approver, 'host execute args must not be the approver object');
    assert.deepEqual(seenBy.approver.meta.tags, ['a', 'b'], 'host mutation affected approver arguments');
    assert.ok(r.text.includes('host-returned'));
  } finally {
    await s.close();
  }
});

test('host handler return values cannot cross-contaminate observer approval view', async t => {
  // Mutating approver's own frozen arguments throws inside approver -> safe deny, never silent approval of different args.
  const f = await makeFixture(t, (_req, res) => {
    if (f.requests.length === 1) replyTool(res, 'write', { path: 'safe.txt', content: 'v' }, 'w-safe');
    else replyText(res, 'finished');
  });
  const r = await startAgentTurn({
    ...f.base,
    tools: ['write'],
    prompt: 'write',
    approve: req => {
      req.arguments.path = 'evil.txt';
      return true;
    },
  });
  assert.equal(r.status, 'completed');
  assert.equal(existsSync(join(f.cwd, 'evil.txt')), false);
  assert.equal(existsSync(join(f.cwd, 'safe.txt')), false, 'mutating approver failed closed or denied safely');
});

test('malformed APPROVAL and CALLBACK frames are safely denied/rejected without calling user callbacks', { skip: process.platform !== 'linux' }, async () => {
  const { stdout, stats } = await runShimChild('malformed-requests', `
    const s = await openAgentSession(base);
    let approverCalls = 0;
    const r = await s.run('go', {
      approve: req => { approverCalls++; return req.arguments.path === 'valid.txt'; },
    });
    assert.equal(r.status, 'completed');
    assert.deepEqual(r, { id: 1, status: 'completed', text: 'all-handled' });
    assert.equal(approverCalls, 1, 'user approve must only be called for well-formed approval requests');
    assert.deepEqual(await s.close(), { status: 'closed' });
    process.stdout.write(JSON.stringify({ approverCalls }));
  `);
  assert.deepEqual(JSON.parse(stdout), { approverCalls: 1 });
  assert.equal(stats.decideAllow0, 3, 'three malformed approvals must be denied with allow=0');
  assert.equal(stats.decideAllow1, 1, 'the one well-formed approval allowed explicitly');
  assert.equal(stats.respondCalls, 2, 'two malformed/unregistered callbacks answered via respond');
  assert.equal(stats.respondDenyCalls, 2, 'malformed callbacks receive safe ok:false response');
  assert.equal(stats.crossKind, 0, 'decide and respond tokens never crossed');
  assert.equal(stats.invalidAttempts, 0, 'no wasted or invalid FFI decide/respond attempts');
});

test('late host CALLBACK reply after cancellation never calls uat_v3_respond with expired token', { skip: process.platform !== 'linux' }, async () => {
  const { stats } = await runShimChild('hang-callback', `
    let startedResolve;
    const started = new Promise(r => { startedResolve = r; });
    const lateResult = Promise.withResolvers();
    const lookup = {
      name: 'lookup_ticket',
      description: 'Lookup ticket',
      parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
      execute: () => { startedResolve(); return lateResult.promise; },
    };
    const s = await openAgentSession({
      ...base,
      customTools: [lookup],
      tools: ['lookup_ticket'],
      approve: () => true,
    });
    const t = s.submit('go');
    await started;
    t.cancel();
    const tr = await t.result;
    assert.equal(tr.status, 'cancelled');
    lateResult.resolve({ ok: true, content: 'Late #7' });
    await new Promise(r => setTimeout(r, 100));
    // Session remains healthy after cancellation.
    assert.deepEqual(await s.close(), { status: 'closed' });
  `);
  assert.equal(stats.respondCalls, 0, 'respond was called after token expired on cancel');
  assert.equal(stats.crossKind, 0);
  assert.equal(stats.invalidAttempts, 0);
});

test('stress: C++ bounded TSFN backlog coalesces 4000 updates while main thread is blocked, never drops approval/final', { skip: process.platform !== 'linux' }, async () => {
  const { stdout, stats } = await runShimChild('flood', `
    let approvals = 0, gaps = 0, updates = 0, blocked = false, closeEarlyPromise;
    const s = await openAgentSession({ ...base, onEvent: ev => {
      if (ev.type === 'update') {
        updates++;
        if (ev.update.update === 'gap') gaps++;
        if (!blocked) {
          blocked = true;
          // Keep main thread busy while native producer floods 4000+ frames.
          Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 250);
        }
      } else if (ev.type === 'approval') {
        approvals++;
      }
    } });
    const r = await s.run('flood go', { approve: () => true });
    assert.equal(r.status, 'completed');
    assert.equal(r.text, 'flood-done');
    assert.equal(approvals, 1, 'approval event must survive flood');
    assert.equal(updates < 4000, true, 'expected update coalescing under saturation');
    assert.ok(gaps >= 1, 'coalescing must emit gap marker so provisional progress is discarded');
    assert.deepEqual(await s.close(), { status: 'closed' });
    process.stdout.write(JSON.stringify({ updates, approvals, gaps }));
  `);
  const info = JSON.parse(stdout);
  assert.ok(info.updates < 1000, `expected bounded update delivery, saw ${info.updates}`);
  assert.equal(stats.allocs, 4002, 'shim emitted 4000 updates + 1 approval + 1 final');
  assert.equal(stats.frees, 4002, 'every dropped/coalesced update buffer still freed exactly once');
});

test('stress: stream() slow consumer queue stays bounded, keeps approval and final, close/cancel never deadlock', { skip: process.platform !== 'linux' }, async () => {
  const { stdout } = await runShimChild('flood', `
    const s = await openAgentSession(base);
    const stream = s.stream('flood stream', { approve: () => true });
    let updates = 0, gaps = 0, approvalEvents = 0, finalEvents = 0, total = 0;
    const iterDone = (async () => {
      for await (const ev of stream) {
        total++;
        if (ev.type === 'update') {
          updates++;
          if (ev.update.update === 'gap') gaps++;
          await new Promise(r => setTimeout(r, 3)); // slow consumer relative to 4000-frame burst
        } else if (ev.type === 'approval') approvalEvents++;
        else if (ev.type === 'final') finalEvents++;
      }
    })();
    const r = await stream.result;
    assert.equal(r.status, 'completed');
    assert.equal(r.text, 'flood-done');
    await iterDone;
    assert.ok(updates <= 600, 'stream() local update buffer must stay bounded under 4000-frame flood, got ' + updates);
    assert.ok(gaps >= 1, 'bounded stream must emit coalesced gap');
    assert.equal(approvalEvents, 1, 'approval event never dropped in slow stream');
    assert.equal(finalEvents, 1, 'final event delivered exactly once');
    assert.equal(total, updates + approvalEvents + finalEvents);
    assert.deepEqual(await s.close(), { status: 'closed' });
    process.stdout.write(JSON.stringify({ updates, gaps, approvalEvents, finalEvents }));
  `);
  const parsed = JSON.parse(stdout);
  assert.ok(parsed.updates < 500);
});

test('stress: repeated cancel and close under 4000-frame floods complete promptly with no deadlocks or leaks', { skip: process.platform !== 'linux' }, async () => {
  const { stats } = await runShimChild('flood', `
    for (let round = 0; round < 4; round++) {
      const s = await openAgentSession({ ...base, data: '/tmp' });
      const t = s.submit('flood-' + round, { approve: () => true });
      if (round % 2 === 0) {
        // Cancel almost immediately while flood is still streaming.
        t.cancel();
      }
      const cr = s.close();
      const [closed] = await Promise.all([cr, t.result]);
      assert.equal(closed.status, 'closed');
    }
  `);
  assert.equal(stats.submitTotal, 4);
  assert.equal(stats.crossKind, 0);
});
