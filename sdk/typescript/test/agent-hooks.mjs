import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { existsSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { openAgentSession, startAgentTurn } from '@4fu/uat-sdk';
import { makeFixture, replyText, replyTool, withTimeout, workerChildren } from './lib/v3-fixture.mjs';
import { runShimChild } from './lib/v3-shim-runner.mjs';

function userEventTexts(dataDir) {
  const script = `
    const { DatabaseSync } = require('node:sqlite');
    const db = new DatabaseSync(process.argv[1], { readOnly: true });
    const rows = db.prepare("SELECT payload_json FROM events WHERE kind='user' ORDER BY sequence").all().map(r => JSON.parse(r.payload_json).text);
    db.close();
    console.log(JSON.stringify(rows));
  `;
  return JSON.parse(execFileSync(process.execPath, ['-e', script, join(dataDir, 'sessions.db')], { encoding: 'utf8' }));
}

test('hook timeout_ms bounds and callback type validation', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'ok'));
  assert.throws(() => openAgentSession({ ...f.base, hooks: true }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, hooks: 'x' }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, hooks: [] }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, hooks: { beforeInput: true } }), TypeError);
  assert.throws(() => openAgentSession({ ...f.base, hooks: { beforeModel: 'fn' } }), TypeError);
  for (const timeoutMs of [0, -1, 600001, 1.5, NaN, Infinity, '100', null]) {
    assert.throws(() => openAgentSession({ ...f.base, hooks: { beforeInput: () => true, timeoutMs } }), TypeError);
  }
});

test('hooks reject unknown keys and non-plain records synchronously with TypeError before opening any session', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'SHOULD-NEVER-RUN'));
  const nonEnumUnknown = {};
  Object.defineProperty(nonEnumUnknown, 'beforeModle', { value: () => false, enumerable: false });
  const badHooks = [
    { before_model: () => false },
    { beforeModle: () => false },
    { before_input: () => true },
    { beforeModel: () => false, before_input: () => true },
    { beforeModel: () => false, extra: 1 },
    { beforeModel: () => false, extra: undefined },
    nonEnumUnknown,
    { timeout_ms: 500 },
    { TimeoutMs: 500 },
    new Date(),
    new Map([['beforeModel', () => false]]),
    new (class HookOpts { beforeModel() { return false; } })(),
    Object.create({ beforeModel: () => false }),
    /beforeModel/,
    new Number(1),
    () => false,
    '',
  ];
  const workersBefore = workerChildren().length;
  for (const hooks of badHooks) {
    assert.throws(() => openAgentSession({ ...f.base, hooks }), TypeError, `openAgentSession should throw TypeError for ${String(hooks && hooks.constructor && hooks.constructor.name)} ${JSON.stringify(Object.keys(hooks || {}))}`);
    await assert.rejects(
      startAgentTurn({ ...f.base, prompt: 'must not run', hooks }),
      TypeError,
    );
  }
  await delay(50);
  assert.equal(f.requests.length, 0, 'no provider HTTP request may run for rejected hooks options');
  assert.equal(existsSync(join(f.base.data, 'sessions.db')), false, 'no session database may be created before hooks validation');
  assert.equal(workerChildren().length, workersBefore, 'no worker process may be spawned before hooks validation');

  const s = await f.open({ hooks: { beforeModel: () => false } });
  const denied = await s.run('spelling checked');
  assert.equal(denied.status, 'hook_denied');
  assert.equal(f.requests.length, 0, 'correct beforeModel hook still denies with zero provider requests');
  await s.close();
});

test('before_input: only literal true permits, no history recorded on deny and model never called', async t => {
  const promptToken = 'SECRET-PROMPT-CANARY-991';
  const f = await makeFixture(t, (_req, res) => replyText(res, 'allowed answer'));
  const seenEvents = [];
  let mode = 'allow';
  const s = await f.open({
    hooks: {
      beforeInput: (ev, ctx) => {
        seenEvents.push({ ev, abortedDuring: ctx.signal.aborted, hasSignal: ctx.signal instanceof AbortSignal });
        if (mode === 'allow') return true;
        if (mode === 'false') return false;
        if (mode === 'truthy-string') return 'yes';
        if (mode === 'truthy-num') return 1;
        if (mode === 'undef') return undefined;
        if (mode === 'throw') throw new Error('hook crash must not reach model');
        if (mode === 'reject') return Promise.reject(new Error('async hook crash'));
      },
    },
    approve: () => true,
  });

  const ok = await s.run(promptToken);
  assert.equal(ok.status, 'completed');
  assert.equal(ok.text, 'allowed answer');
  assert.equal(f.requests.length, 1);
  assert.equal(seenEvents[0].ev.hook, 'before_input');
  assert.equal(seenEvents[0].ev.inputId, 1);
  assert.equal(seenEvents[0].ev.textBlocks, 1);
  assert.equal(seenEvents[0].ev.imageBlocks, 0);
  assert.equal(seenEvents[0].abortedDuring, false);
  assert.ok(seenEvents[0].hasSignal);
  assert.equal('arguments' in seenEvents[0].ev, false);
  assert.ok(!JSON.stringify(seenEvents[0].ev).includes(promptToken), 'hook frame payload contains counts only, not prompt text');

  for (const m of ['false', 'truthy-string', 'truthy-num', 'undef', 'throw', 'reject']) {
    mode = m;
    const reqsBefore = f.requests.length;
    const r = await s.run(`denied input ${m}`);
    assert.equal(r.status, 'hook_denied', `${m} should yield hook_denied (9), got ${JSON.stringify(r)}`);
    assert.equal(f.requests.length, reqsBefore, `${m} must not reach provider model endpoint`);
  }
  await s.close();
  assert.deepEqual(userEventTexts(f.base.data), [promptToken]);
});

test('hooks and tool approve never mix in either direction', async t => {
  let modelHookCalls = 0;
  const f = await makeFixture(t, (req, res) => {
    const last = req.body.messages.at(-1);
    if (last.role === 'tool') return replyText(res, 'tool outcome received');
    replyTool(res, 'write', { path: 'hook-should-not-write.txt', content: 'nope' }, 'w-hook-test');
  });
  const s = await f.open({
    tools: ['write'],
    hooks: { beforeModel: ev => { modelHookCalls++; assert.equal(ev.hook, 'before_model'); return true; } },
  });
  const r = await s.run('write via model');
  assert.equal(r.status, 'completed');
  assert.equal(existsSync(join(f.cwd, 'hook-should-not-write.txt')), false);
  assert.equal(modelHookCalls, 2);
  await s.close();

  let approveCalls = 0;
  const s2 = await f.open({
    data: join(f.root, 'hooks-not-tools-data'),
    tools: ['write'],
    hooks: { beforeInput: () => false },
    approve: () => { approveCalls++; return true; },
  });
  const r2 = await s2.run('blocked input with allow-all tools');
  assert.equal(r2.status, 'hook_denied');
  assert.equal(approveCalls, 0);
  await s2.close();
});

test('before_model sees attempts starting at 1 per turn (including after tools) and keeps history on denial', async t => {
  const f = await makeFixture(t, (req, res) => {
    const last = req.body.messages.at(-1);
    if (last.role === 'tool') return replyText(res, 'after-tool-answer');
    if (JSON.stringify(last.content).includes('use-tool')) return replyTool(res, 'read', { path: 'note.txt' }, 'read-1');
    replyText(res, 'plain-model-answer');
  });
  writeFileSync(join(f.cwd, 'note.txt'), 'hello-note');

  const attempts = [];
  let denyAttempt = null;
  const s = await f.open({
    tools: ['read'],
    hooks: {
      beforeModel: ev => {
        attempts.push({ attempt: ev.attempt, inputId: ev.inputId, ctx: ev.estimatedContext });
        if (denyAttempt !== null && ev.attempt === denyAttempt) return false;
        return true;
      },
    },
    approve: () => true,
  });

  const r1 = await s.run('use-tool please');
  assert.equal(r1.status, 'completed');
  assert.equal(r1.text, 'after-tool-answer');
  assert.deepEqual(attempts.map(a => a.attempt), [1, 2]);
  assert.ok(attempts.every(a => Number.isSafeInteger(a.ctx) && a.ctx >= 0));

  attempts.length = 0;
  denyAttempt = 1;
  const reqsBefore = f.requests.length;
  const r2 = await s.run('denied second turn');
  assert.deepEqual(r2, { id: 2, status: 'hook_denied' });
  assert.equal(f.requests.length, reqsBefore);
  assert.deepEqual(attempts.map(a => a.attempt), [1]);

  denyAttempt = null;
  attempts.length = 0;
  const r3 = await s.run('third turn allowed');
  assert.equal(r3.status, 'completed');
  assert.deepEqual(attempts.map(a => a.attempt), [1]);
  assert.ok(JSON.stringify(f.requests.at(-1).body.messages).includes('after-tool-answer'));
  await s.close();
});

test('unanswered before_input times out with hook_timeout (10), aborts context signal, adds no history, late reply ignored', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'model ok after timeout'));
  const lateDecision = Promise.withResolvers();
  let capturedSignal = null;
  let hang = true;
  const s = await f.open({
    hooks: {
      timeoutMs: 300,
      beforeInput: (_ev, ctx) => {
        capturedSignal = ctx.signal;
        if (hang) return lateDecision.promise;
        return true;
      },
    },
  });
  const r = await withTimeout(s.run('will time out'), 8000, 'before_input timeout');
  assert.deepEqual(r, { id: 1, status: 'hook_timeout' });
  assert.equal(f.requests.length, 0);
  assert.equal(capturedSignal.aborted, true);

  hang = false;
  lateDecision.resolve(true);
  await delay(120);
  const next = await s.run('allowed after timeout');
  assert.equal(next.status, 'completed');
  assert.equal(next.id, 2);
  await s.close();
  assert.deepEqual(userEventTexts(f.base.data), ['allowed after timeout']);
});

test('before_model timeout, deny and cancel under budget maxModelCalls=1 preserve hook_timeout(10), hook_denied(9), cancelled(3) not 8', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'model reached'));
  for (const mode of ['timeout', 'deny', 'cancel']) {
    for (const useBudget of [false, true]) {
      const s = await f.open({
        data: `${f.base.data}-${mode}-${useBudget ? 'b' : 'u'}`,
        hooks: {
          timeoutMs: 200,
          beforeModel: (_ev, ctx) => {
            if (mode === 'deny') return false;
            return new Promise(() => {}); // timeout or cancel path: pending promise never resolves itself
          },
        },
      });
      const ac = new AbortController();
      const p = s.run('go', { budget: useBudget ? { maxModelCalls: 1 } : undefined, signal: ac.signal });
      if (mode === 'cancel') {
        await delay(80);
        ac.abort();
      }
      const r = await withTimeout(p, 8000, `${mode} model hook with budget=${useBudget}`);
      const expected = mode === 'timeout' ? 'hook_timeout' : (mode === 'deny' ? 'hook_denied' : 'cancelled');
      assert.equal(r.status, expected, `mode=${mode} budget=${useBudget} -> ${JSON.stringify(r)}`);
      await s.close();
    }
  }
  assert.equal(f.requests.length, 0, 'no blocked model hook attempt reached provider');
});

test('cancellation while before_input pending yields CANCELLED (3) and aborts hook context signal', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'after cancel ok'));
  let startedResolve;
  const started = new Promise(r => { startedResolve = r; });
  let sig = null;
  const late = Promise.withResolvers();
  let first = true;
  const s = await f.open({
    hooks: {
      beforeInput: (_ev, ctx) => {
        sig = ctx.signal;
        if (first) { startedResolve(); return late.promise; }
        return true;
      },
    },
  });
  const sub = s.submit('cancel during hook');
  await started;
  sub.cancel();
  const r = await withTimeout(sub.result, 8000, 'cancel during before_input');
  assert.deepEqual(r, { id: 1, status: 'cancelled' });
  assert.equal(sig.aborted, true);
  first = false;
  late.resolve(true); // late allow after cancel: ignored
  await delay(80);
  const next = await s.run('after cancel');
  assert.equal(next.status, 'completed');
  await s.close();
});

test('close during pending hook does not wait for hook promise and reaps worker', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'unused'));
  const started = Promise.withResolvers();
  const s = await f.open({
    hooks: { beforeInput: () => { started.resolve(); return new Promise(() => {}); }, timeoutMs: 30000 },
  });
  const sub = s.submit('hang hook');
  await started.promise;
  assert.deepEqual(await withTimeout(s.close(), 8000, 'close during hook'), { status: 'closed' });
  await withTimeout(sub.result, 5000, 'turn settled at close');
  assert.deepEqual(workerChildren(), []);
});

test('reopen/resume never replays or restores hook gates without explicit config; explicit hooks on resume apply to new input only', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'ok'));
  let calls1 = 0;
  const s1 = await f.open({ hooks: { beforeInput: () => { calls1++; return true; } } });
  await s1.run('first input');
  assert.equal(calls1, 1);
  await s1.close();

  // Resume WITHOUT hooks: previous handle's gate not restored; no replay.
  const s2 = await f.open({ resume: s1.id });
  assert.equal(calls1, 1, 'reopening must not invoke old hook for history');
  const r2 = await s2.run('second input without hooks');
  assert.equal(r2.status, 'completed');
  assert.equal(calls1, 1);
  await s2.close();

  // Resume WITH explicit hooks: open replays nothing; new run triggers hook once.
  let calls3 = 0;
  const s3 = await f.open({ resume: s1.id, hooks: { beforeInput: () => { calls3++; return true; } } });
  assert.equal(calls3, 0, 'explicit hooks on resume do not replay prior inputs on open');
  const r3 = await s3.run('third input with explicit hooks');
  assert.equal(r3.status, 'completed');
  assert.equal(calls3, 1);
  await s3.close();
});

test('shim proof: late hook decision after native HOOK_TIMEOUT never calls uat_v3_decide and uses decide not respond', { skip: process.platform !== 'linux' }, async () => {
  const { stats } = await runShimChild('hook-timeout-late', `
    const late = Promise.withResolvers();
    let hookSeen = 0, approveCalls = 0;
    const s = await openAgentSession({
      ...base,
      hooks: { timeoutMs: 250, beforeInput: () => { hookSeen++; return late.promise; } },
      approve: () => { approveCalls++; return true; },
    });
    const r = await s.run('go');
    assert.equal(r.status, 'hook_timeout');
    assert.equal(hookSeen, 1);
    assert.equal(approveCalls, 0, 'tool approve must never be called for HOOK frames');
    late.resolve(true); // late allow after timeout
    await new Promise(r => setTimeout(r, 100));
    assert.deepEqual(await s.close(), { status: 'closed' });
  `);
  assert.equal(stats.decideCalls, 0, 'late hook decision must not reach FFI uat_v3_decide after timeout');
  assert.equal(stats.respondCalls, 0, 'hook tokens must never be answered via uat_v3_respond');
  assert.equal(stats.crossKind, 0);
  assert.equal(stats.invalidAttempts, 0);
});
