import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { openAgentSession, AgentCommandError, SessionOpenError } from '@4fu/uat-sdk';
import { makeFixture, replyText, replyTool, withTimeout, workerChildren } from './lib/v3-fixture.mjs';

const skip = process.platform !== 'linux';
const CANONICAL_ID = /^[1-9][0-9]*$/;

async function trackOpen(f, options = {}) {
  const s = await openAgentSession({ ...f.base, ...options });
  f.sessions.add(s);
  return s;
}

async function pollUntil(asyncCond, timeoutMs, label) {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const value = await asyncCond();
    if (value) return value;
    if (Date.now() >= end) throw new Error(`poll timed out after ${timeoutMs}ms: ${label}`);
    await new Promise(r => setTimeout(r, 15));
  }
}

function lastUserText(body) {
  const users = body.messages.filter(m => m.role === 'user');
  const content = users.at(-1)?.content;
  return typeof content === 'string' ? content : JSON.stringify(content);
}

test('real worker queue: serial execution and queueing, string IDs, pagination, clean shutdown to CLOSED and clean resume without replay', { skip }, async t => {
  const f = await makeFixture(t, (req, res) => replyText(res, 'done:' + lastUserText(req.body)));
  const gateA = Promise.withResolvers();
  const modelGates = new Map();
  const seenModelHooks = [];
  const acceptedEvents = [];
  const closedEvents = [];

  const s = await trackOpen(f, {
    queue: true,
    hooks: {
      beforeModel: ev => {
        seenModelHooks.push(ev.opId);
        const g = modelGates.get(ev.opId);
        return g ? g.then(() => true) : true;
      },
    },
    onEvent: ev => {
      if (ev.type === 'accepted') acceptedEvents.push(ev);
      if (ev.type === 'closed') closedEvents.push(ev);
    },
  });
  assert.equal(s.queue, true);
  assert.equal(s.reconcileOnly, false);

  const a = s.submit('alpha serial task');
  modelGates.set(a.opId, gateA.promise);
  const b = s.submit('beta serial task');
  assert.equal(a.status, 'submitted');
  assert.equal(b.status, 'submitted');

  await pollUntil(
    () => seenModelHooks.includes(a.opId) && acceptedEvents.some(e => e.opId === b.opId),
    5000,
    'A at model hook and B admitted',
  );

  const aAcc = acceptedEvents.find(e => e.opId === a.opId);
  const bAcc = acceptedEvents.find(e => e.opId === b.opId);
  assert.equal(aAcc.kind, 'prompt');
  assert.ok(CANONICAL_ID.test(aAcc.inputId));
  assert.ok(CANONICAL_ID.test(bAcc.inputId));
  assert.notEqual(aAcc.inputId, bAcc.inputId);

  assert.equal((await s.getTask(bAcc.inputId)).state, 'queued');
  assert.equal(await s.getTask('9007199254740993'), null, 'missing in-range ID returns null per ABI');
  await assert.rejects(s.getTask('18446744073709551615'), err => err instanceof AgentCommandError && err.statusCode === 2);

  const page1 = await s.listTasks({ limit: 1 });
  assert.equal(page1.tasks.length, 1);
  assert.equal(page1.hasMore, true);
  assert.equal(typeof page1.nextAfter, 'string');
  const page2 = await s.listTasks({ afterInputId: page1.nextAfter, limit: 50 });
  assert.ok(page2.tasks.every(task => BigInt(task.input_id) > BigInt(page1.nextAfter)));

  assert.equal(f.requests.length, 0, 'A held at before_model hook so no HTTP model request made yet');
  gateA.resolve();

  const [ra, rb] = await withTimeout(Promise.all([a.result, b.result]), 10000, 'serial alpha beta completion');
  assert.equal(ra.status, 'completed');
  assert.equal(ra.text, 'done:alpha serial task');
  assert.equal(ra.inputId, aAcc.inputId);
  assert.equal(ra.opId, a.opId);
  assert.equal(rb.status, 'completed');
  assert.equal(rb.text, 'done:beta serial task');
  assert.equal(rb.inputId, bAcc.inputId);
  assert.equal(ra.task.state, 'completed');
  assert.equal(rb.task.state, 'completed');
  assert.equal(ra.task.input_id, ra.inputId);
  assert.ok(Object.isFrozen(ra.task));
  assert.equal(rb.task.start_sequence, ra.task.end_sequence + 1, 'tasks execute serially in contiguous sequence ranges');
  assert.equal(f.requests.length, 2, 'each queued task made exactly one model call');

  s.shutdown();
  s.shutdown();
  await pollUntil(() => (closedEvents.length > 0 ? true : null), 5000, 'closed event after shutdown');
  assert.equal(closedEvents.length, 1, 'exactly one CLOSED event after shutdown');
  assert.deepEqual(s.submit('after shutdown'), { status: 'invalid' });
  assert.deepEqual(await withTimeout(s.close(), 5000, 'clean queue close'), { status: 'closed' });
  assert.deepEqual(await s.close(), { status: 'closed' });

  const reopenEvents = [];
  const reqsBeforeReopen = f.requests.length;
  const r = await trackOpen(f, {
    queue: true,
    resume: s.id,
    onEvent: ev => reopenEvents.push(ev),
  });
  assert.equal(r.id, s.id);
  const waited = await withTimeout(r.waitTask(ra.inputId), 4000, 'waitTask completed on clean reopen');
  assert.equal(waited.state, 'completed');
  assert.equal(waited.text, ra.text);
  assert.equal(waited.input_id, ra.inputId);
  const got = await r.getTask(rb.inputId);
  assert.equal(got.state, 'completed');
  assert.equal(got.text, rb.text);
  await new Promise(res => setTimeout(res, 120));
  assert.equal(reopenEvents.filter(e => e.type === 'accepted' || e.type === 'final').length, 0, 'clean reopen emits no replayed accepted/final events');
  assert.equal(f.requests.length, reqsBeforeReopen, 'clean reopen makes zero model requests');
  assert.deepEqual(await r.close(), { status: 'closed' });
});

test('real worker queue: steer interjection absorbed at model boundary shares answer/budget and steer cancel preserves main task', { skip }, async t => {
  let sawSteerInModelMessages = false;
  let toolRequestSeen = false;
  const schema = { type: 'object', properties: { value: { type: 'number' } }, required: ['value'] };
  const f = await makeFixture(t, (req, res) => {
    const hasToolResult = req.body.messages.some(m => m.role === 'tool');
    if (!hasToolResult && !toolRequestSeen) {
      toolRequestSeen = true;
      replyTool(res, 'write', { path: 'steer-queue.txt', content: 'approved-content' }, 'call-steer-1');
    } else {
      if (JSON.stringify(req.body.messages).includes('STEER-MARK-42')) sawSteerInModelMessages = true;
      replyText(res, '{"value":23}');
    }
  });

  const approvalGate = Promise.withResolvers();
  const attempt2Gate = Promise.withResolvers();
  let mainAttempt2HookSignal = null;
  const attempt2HookEntered = Promise.withResolvers();
  const approvalDeferred = Promise.withResolvers();
  let approvalSeen = null;
  let approverCalls = 0;
  const acceptedEvents = [];

  const s = await trackOpen(f, {
    queue: true,
    tools: ['write'],
    hooks: {
      beforeModel: (ev, ctx) => {
        if (ev.attempt === 1) return true;
        mainAttempt2HookSignal = ctx.signal;
        attempt2HookEntered.resolve();
        return attempt2Gate.promise.then(() => true);
      },
    },
    approve: () => { approverCalls++; return approvalGate.promise; },
    onEvent: ev => {
      if (ev.type === 'accepted') acceptedEvents.push(ev);
      if (ev.type === 'approval' && approvalSeen === null) {
        approvalSeen = ev;
        approvalDeferred.resolve(ev);
      }
    },
  });

  const mainSub = s.submit('write a file please', { budget: { maxModelCalls: 3 }, outputSchema: schema });
  await withTimeout(approvalDeferred.promise, 5000, 'main tool approval frame');
  assert.equal(approvalSeen.opId, mainSub.opId);

  const steerSub = s.submit('adjust STEER-MARK-42', { mode: 'steer' });
  assert.equal(steerSub.status, 'submitted');
  const steerAcc = await pollUntil(
    () => acceptedEvents.find(e => e.opId === steerSub.opId),
    5000,
    'steer ACCEPTED',
  );
  assert.equal(steerAcc.kind, 'steer');
  assert.ok(CANONICAL_ID.test(steerAcc.inputId));
  const mainInputId = acceptedEvents.find(e => e.opId === mainSub.opId).inputId;
  assert.equal(typeof mainInputId, 'string');

  // Approve tool so main advances to the next model boundary where the queued steer is absorbed.
  approvalGate.resolve(true);
  await withTimeout(attempt2HookEntered.promise, 5000, 'main attempt 2 hook entered after steer submit');
  await pollUntil(() => (mainAttempt2HookSignal !== null ? true : null), 5000, 'attempt 2 hook signal captured');

  await pollUntil(async () => {
    const rec = await s.getTask(steerAcc.inputId);
    return rec && rec.state === 'absorbed' ? rec : null;
  }, 5000, 'steer absorbed in ledger');

  const cancelRes = await s.cancelTask({ inputId: steerAcc.inputId });
  assert.equal(cancelRes.inputId, steerAcc.inputId);
  assert.equal(cancelRes.absorbedBy, mainInputId);
  assert.equal(mainAttempt2HookSignal.aborted, false, 'main in-flight hook signal must not abort on steer cancel');
  assert.equal((await s.getTask(mainInputId)).state, 'running', 'main task stays running after steer cancel');

  attempt2Gate.resolve();
  const [mr, sr] = await withTimeout(Promise.all([mainSub.result, steerSub.result]), 10000, 'main + absorbed steer results');

  assert.equal(sawSteerInModelMessages, true, 'steer text reached provider model messages');
  assert.equal(approverCalls, 1);
  assert.equal(existsSync(join(f.cwd, 'steer-queue.txt')), true);
  assert.equal(readFileSync(join(f.cwd, 'steer-queue.txt'), 'utf8'), 'approved-content');

  assert.equal(mr.status, 'completed');
  assert.equal(mr.text, '{"value":23}');
  assert.deepEqual(mr.value, { value: 23 });
  assert.equal(mr.inputId, mainInputId);
  assert.ok(mr.budget && mr.budget.usage.model_calls === 2);

  assert.equal(sr.status, 'completed');
  assert.equal(sr.text, mr.text, 'absorbed steer shares main final answer');
  assert.equal(sr.inputId, steerAcc.inputId);
  assert.equal(sr.task.absorbed_by, mainInputId);
  assert.deepEqual(sr.task.budget, mr.task.budget, 'absorbed steer shares main budget report');
  const usageKeys = new Set([mr, sr].map(x => x.task.absorbed_by ?? x.task.input_id));
  assert.equal(usageKeys.size, 1, 'budget usage counted once for main + absorbed steer');

  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('real worker queue: targeted cancel of queued/running tasks continues queue; pre-admission cancel leaves no ledger row and ignores late hook allow', { skip }, async t => {
  const f = await makeFixture(t, (req, res) => replyText(res, 'model-reply:' + lastUserText(req.body)));
  const gateA = Promise.withResolvers();
  const modelGates = new Map();
  const modelHooksSeen = [];
  const acceptedEvents = [];
  const updatesSeen = [];

  const s = await trackOpen(f, {
    queue: true,
    hooks: {
      beforeModel: ev => {
        modelHooksSeen.push(ev.opId);
        const g = modelGates.get(ev.opId);
        return g ? g.then(() => true) : true;
      },
    },
    onEvent: ev => {
      if (ev.type === 'accepted') acceptedEvents.push(ev);
      if (ev.type === 'update') updatesSeen.push(ev);
    },
  });

  const a = s.submit('alpha running model task');
  modelGates.set(a.opId, gateA.promise);
  const b = s.submit('beta queued task');
  const c = s.submit('gamma survivor task');

  await pollUntil(() => acceptedEvents.some(e => e.opId === a.opId)
    && acceptedEvents.some(e => e.opId === b.opId)
    && acceptedEvents.some(e => e.opId === c.opId), 5000, 'A/B/C admitted');
  await pollUntil(() => modelHooksSeen.includes(a.opId), 5000, 'A before_model hook entered');

  const bId = acceptedEvents.find(e => e.opId === b.opId).inputId;
  assert.equal((await s.getTask(bId)).state, 'queued');
  assert.equal(f.requests.length, 0);

  const cb = await s.cancelTask({ inputId: bId });
  assert.deepEqual(cb, { inputId: bId, absorbedBy: null });
  const rb = await withTimeout(b.result, 5000, 'B cancelled result');
  assert.equal(rb.status, 'cancelled');
  assert.equal(rb.state, 'cancelled');
  assert.equal(rb.task.state, 'cancelled');
  assert.equal(rb.task.status, 3);
  assert.equal(rb.task.start_sequence, null);
  assert.equal(rb.task.end_sequence, null);
  assert.equal(updatesSeen.filter(e => e.opId === b.opId).length, 0, 'cancelled queued task emitted no task events');

  a.cancel();
  const ra = await withTimeout(a.result, 5000, 'A cancelled result');
  assert.equal(ra.status, 'cancelled');
  assert.equal(ra.task.state, 'cancelled');
  assert.equal(ra.inputId, acceptedEvents.find(e => e.opId === a.opId).inputId);

  const rc = await withTimeout(c.result, 8000, 'C runs after targeted cancels');
  assert.equal(rc.status, 'completed', 'targeted cancellation must let next queued task run');
  assert.equal(rc.text, 'model-reply:gamma survivor task');
  assert.equal(f.requests.length, 1, 'only survivor C reached provider HTTP; cancelled A and B never did');
  assert.ok(JSON.stringify(f.requests[0].body.messages).includes('gamma survivor task'));
  assert.ok(!JSON.stringify(f.requests[0].body.messages).includes('beta queued task'));
  assert.deepEqual(await s.close(), { status: 'closed' });

  const preGate = Promise.withResolvers();
  let preHookEntered = false;
  const preAccepted = [];
  const s2 = await trackOpen(f, {
    queue: true,
    hooks: {
      beforeInput: () => {
        preHookEntered = true;
        return preGate.promise;
      },
    },
    onEvent: ev => { if (ev.type === 'accepted') preAccepted.push(ev); },
  });
  const preSub = s2.submit('pre admission cancel target');
  await pollUntil(() => preHookEntered, 5000, 'before_input hook entered on worker');
  assert.equal(preAccepted.length, 0, 'no ACCEPTED before before_input gate resolves');

  const preCancel = await s2.cancelTask({ opId: preSub.opId });
  assert.deepEqual(preCancel, { inputId: null, absorbedBy: null });
  const preRes = await withTimeout(preSub.result, 5000, 'pre-admission cancel result');
  assert.equal(preRes.status, 'cancelled');
  assert.equal(preRes.inputId, null);
  assert.equal(preRes.task, undefined);

  preGate.resolve(true);
  await new Promise(r => setTimeout(r, 80));
  assert.equal(preAccepted.length, 0, 'late hook allow after pre-admission cancel produced no admission');
  assert.equal(f.requests.length, 1, 'pre-admission cancelled task never called model');
  const ledger = await s2.listTasks({ limit: 50 });
  assert.equal(ledger.tasks.length, 0, 'pre-admission cancel persisted no task ledger record');
  assert.deepEqual(await s2.close(), { status: 'closed' });
});

test('real worker queue: failure stop on hook rejection (9) marks queued unexecuted without hooks or model calls and keeps state distinct from failed', { skip }, async t => {
  let modelHookCalls = 0;
  const f = await makeFixture(t, (_req, res) => replyText(res, 'SHOULD-NOT-BE-REQUESTED'));
  const s = await trackOpen(f, {
    queue: true,
    hooks: {
      beforeModel: () => {
        modelHookCalls++;
        return false;
      },
    },
  });

  const a = s.submit('first rejected task');
  const b = s.submit('second skipped task');
  const c = s.submit('third skipped task');
  const [ra, rb, rc] = await withTimeout(Promise.all([a.result, b.result, c.result]), 10000, 'hook failure-stop results');

  assert.equal(ra.status, 'hook_denied');
  assert.equal(ra.state, 'failed');
  assert.equal(ra.task.status, 9);
  assert.equal(ra.task.state, 'failed');

  for (const res of [rb, rc]) {
    assert.equal(res.status, 'unexecuted', 'ledger FAILED(2) with state unexecuted maps to distinct JS unexecuted');
    assert.equal(res.state, 'unexecuted');
    assert.equal(res.task.state, 'unexecuted');
    assert.equal(res.task.status, 2);
    assert.equal(res.task.start_sequence, null);
    assert.equal(res.task.end_sequence, null);
    assert.equal(res.task.absorbed_by, null);
    assert.equal('text' in res, false);
    assert.equal('budget' in res, false, 'unexecuted task never ran or recorded budget');
    assert.equal(typeof res.task.reason, 'string');
    assert.ok(res.task.reason.includes(ra.inputId), 'unexecuted reason points at failed input_id');
  }

  assert.equal(modelHookCalls, 1, 'only failing task ran before_model hook; skipped tasks never entered hook');
  assert.equal(f.requests.length, 0, 'hook rejection and failure-stop made zero model HTTP calls');

  const w = await s.waitTask(rb.inputId);
  assert.equal(w.state, 'unexecuted');
  assert.equal(w.input_id, rb.inputId);
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('real worker queue: failure stop on invalid model output (6) leaves queued unexecuted, fresh submit independent and clean reopen runs nothing', { skip }, async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'not-json-at-all'));
  const schema = { type: 'object', properties: { ok: { type: 'boolean' } }, required: ['ok'] };
  const s = await trackOpen(f, { queue: true });

  const a = s.submit('structured invalid task', { outputSchema: schema });
  const b = s.submit('skipped behind invalid');
  const [ra, rb] = await withTimeout(Promise.all([a.result, b.result]), 10000, 'invalid-output failure-stop results');
  assert.equal(ra.status, 'invalid_output');
  assert.equal(ra.task.status, 6);
  assert.equal(rb.status, 'unexecuted');
  assert.equal(rb.task.status, 2);
  assert.equal(rb.task.state, 'unexecuted');
  assert.equal(rb.task.start_sequence, null);
  assert.equal(rb.task.end_sequence, null);
  assert.equal(f.requests.length, 1, 'only failing task called provider once (no retry, no skipped model call)');

  const r2 = await withTimeout(s.run('fresh plain task after failure'), 8000, 'independent next task');
  assert.equal(r2.status, 'completed');
  assert.equal(r2.text, 'not-json-at-all');
  assert.equal(f.requests.length, 2);
  assert.equal((await s.getTask(rb.inputId)).state, 'unexecuted', 'new independent task does not rewrite old unexecuted ledger row');

  await s.close();
  const reqsBefore = f.requests.length;
  const evs = [];
  const r = await trackOpen(f, { queue: true, resume: s.id, onEvent: ev => evs.push(ev) });
  await new Promise(res => setTimeout(res, 100));
  assert.equal(evs.filter(e => e.type === 'accepted' || e.type === 'final').length, 0);
  assert.equal(f.requests.length, reqsBefore, 'clean reopen does not re-run failed or unexecuted tasks');
  assert.equal((await r.getTask(rb.inputId)).state, 'unexecuted');
  assert.equal((await r.getTask(ra.inputId)).state, 'failed');
  assert.deepEqual(await r.close(), { status: 'closed' });
});

test('real worker queue: SIGKILL mid-flight -> unknown outcomes and reaped child, unclean resume rejected, reconcileOnly explicit reconcile states, reopen without replay', { skip }, async t => {
  const f = await makeFixture(t, (req, res) => {
    const lastMsg = req.body.messages.at(-1);
    const lastText = lastMsg ? (typeof lastMsg.content === 'string' ? lastMsg.content : JSON.stringify(lastMsg.content)) : '';
    const hasToolResult = req.body.messages.some(m => m.role === 'tool');
    if (lastMsg && lastMsg.role === 'user' && lastText.includes('fresh turn after explicit reconcile')) {
      replyText(res, 'fresh-reconciled-ok');
    } else if (!hasToolResult) {
      replyTool(res, 'write', { path: 'crash-queue.txt', content: 'approved' }, 'call-crash-1');
    } else {
      replyText(res, '{"unexpected":"attempt-2-http"}');
    }
  });

  const approvalGate = Promise.withResolvers();
  const attempt2HookGate = Promise.withResolvers();
  let approveCalls = 0;
  let attempt2HookEntered = false;
  const acceptedEvents = [];
  const baselineZombies = workerChildren({ zombiesOnly: true }).map(w => w.pid);
  const baselinePids = new Set(workerChildren().map(w => w.pid));

  const s1 = await trackOpen(f, {
    queue: true,
    tools: ['write'],
    approve: () => { approveCalls++; return approvalGate.promise; },
    hooks: {
      timeoutMs: 60000,
      beforeModel: ev => {
        if (ev.attempt === 1) return true;
        attempt2HookEntered = true;
        return attempt2HookGate.promise;
      },
    },
    onEvent: ev => { if (ev.type === 'accepted') acceptedEvents.push(ev); },
  });

  const mainSub = s1.submit('running task at attempt 2');
  await pollUntil(() => approveCalls === 1, 5000, 'write tool approval requested');

  // Submit steer before the model boundary (while tool approval is still pending), then approve tool.
  const steerSub = s1.submit('redirect steer', { mode: 'steer' });
  await pollUntil(() => acceptedEvents.some(e => e.opId === steerSub.opId), 5000, 'steer ACCEPTED');
  const steerId = acceptedEvents.find(e => e.opId === steerSub.opId).inputId;

  approvalGate.resolve(true);
  await pollUntil(() => attempt2HookEntered, 5000, 'main reached attempt 2 before_model hook');
  await pollUntil(async () => {
    const rec = await s1.getTask(steerId);
    return rec && rec.state === 'absorbed' ? true : null;
  }, 5000, 'steer absorbed before kill');

  const runningId = acceptedEvents.find(e => e.opId === mainSub.opId).inputId;
  assert.equal((await s1.getTask(runningId)).state, 'running');

  const dropSub = s1.submit('cancel queued task');
  await pollUntil(() => acceptedEvents.some(e => e.opId === dropSub.opId), 5000, 'drop ACCEPTED');
  const dropId = acceptedEvents.find(e => e.opId === dropSub.opId).inputId;
  await s1.cancelTask({ inputId: dropId });
  const dropRes = await withTimeout(dropSub.result, 5000, 'drop cancelled before kill');
  assert.equal(dropRes.status, 'cancelled');

  const queueSub = s1.submit('queued behind running');
  await pollUntil(() => acceptedEvents.some(e => e.opId === queueSub.opId), 5000, 'queued ACCEPTED');
  const queueId = acceptedEvents.find(e => e.opId === queueSub.opId).inputId;
  assert.equal((await s1.getTask(queueId)).state, 'queued');
  assert.equal(f.requests.length, 1, 'attempt 2 held at before_model hook so only 1 HTTP request reached provider');

  const sid = s1.id;
  const pids = workerChildren().map(w => w.pid).filter(pid => !baselinePids.has(pid));
  assert.equal(pids.length, 1, 'expected exactly one uat-worker child for this session, got ' + JSON.stringify(pids));
  process.kill(pids[0], 'SIGKILL');

  const [rRun, rSteer, rQ] = await withTimeout(Promise.all([mainSub.result, steerSub.result, queueSub.result]), 10000, 'crash turn outcomes');
  assert.equal(rRun.status, 'unknown');
  assert.equal(rSteer.status, 'unknown');
  assert.equal(rQ.status, 'unknown');
  assert.deepEqual(s1.submit('must not auto resubmit'), { status: 'unknown' });
  assert.equal(f.requests.length, 1, 'attempt 2 model request never went out and nothing was auto-resubmitted');
  assert.deepEqual(await withTimeout(s1.close(), 8000, 'poisoned close after SIGKILL'), { status: 'unknown' });
  assert.deepEqual(workerChildren({ zombiesOnly: true }).map(w => w.pid).sort(), baselineZombies.slice().sort(), 'SIGKILLed worker reaped on close (no zombies left)');

  await assert.rejects(
    openAgentSession({ ...f.base, queue: true, resume: sid, tools: ['write'] }),
    err => err instanceof SessionOpenError && err.status === 'failed',
  );
  assert.equal(f.requests.length, 1, 'failed unclean open made zero model requests');

  const recClosedEvents = [];
  const sRec = await trackOpen(f, {
    queue: true,
    reconcileOnly: true,
    resume: sid,
    tools: ['write'],
    onEvent: ev => { if (ev.type === 'closed') recClosedEvents.push(ev); },
  });
  assert.equal(sRec.id, sid);
  assert.equal(sRec.reconcileOnly, true);

  for (const [id, expectedState] of [[runningId, 'running'], [steerId, 'absorbed'], [queueId, 'queued']]) {
    const w = await withTimeout(sRec.waitTask(id), 3000, `immediate orphan wait for ${id}`);
    assert.equal(w.orphaned, true, `task ${id} reported orphaned before reconcile`);
    assert.equal(w.state, expectedState, 'orphaned wait returns pending state immediately, does not block for completion');
  }
  assert.deepEqual(sRec.submit('forbidden on reconcile'), { status: 'invalid' });
  await assert.rejects(
    sRec.cancelTask({ inputId: runningId }),
    err => err instanceof AgentCommandError && err.code === 'invalid',
  );
  assert.equal((await sRec.getTask(runningId)).state, 'running', 'rejected cancel did not change task state');

  assert.deepEqual(await sRec.reconcile(), { reconciled: true });

  const afterRun = await sRec.getTask(runningId);
  const afterSteer = await sRec.getTask(steerId);
  const afterQ = await sRec.getTask(queueId);
  const afterDrop = await sRec.getTask(dropId);
  assert.equal(afterRun.state, 'interrupted');
  assert.equal(afterRun.status, 2);
  assert.equal(afterSteer.state, 'interrupted');
  assert.equal(afterSteer.status, 2);
  assert.equal(afterSteer.absorbed_by, runningId);
  assert.equal(afterQ.state, 'unexecuted');
  assert.equal(afterQ.status, 2);
  assert.equal(afterDrop.state, 'cancelled', 'cancelled task stays cancelled after reconcile');
  assert.equal(afterDrop.status, 3);

  sRec.shutdown();
  await pollUntil(() => (recClosedEvents.length > 0 ? true : null), 5000, 'reconcile handle CLOSED event');
  assert.deepEqual(await sRec.close(), { status: 'closed' });

  const reopenEvents = [];
  const reqsBeforeReopen = f.requests.length;
  const s2 = await trackOpen(f, {
    queue: true,
    resume: sid,
    tools: ['write'],
    approve: () => true,
    onEvent: ev => reopenEvents.push(ev),
  });
  assert.equal(s2.id, sid);
  await new Promise(r => setTimeout(r, 150));
  assert.equal(reopenEvents.filter(e => e.type === 'accepted' || e.type === 'final').length, 0, 'reopen emitted no replayed task frames');
  assert.equal(f.requests.length, reqsBeforeReopen, 'reopen itself made zero model requests');

  const wRun = await withTimeout(s2.waitTask(runningId), 3000, 'interrupted task terminal on reopen');
  assert.equal(wRun.state, 'interrupted');
  assert.equal(wRun.status, 2);
  assert.equal((await s2.getTask(queueId)).state, 'unexecuted');
  assert.equal((await s2.getTask(dropId)).state, 'cancelled');
  const page = await s2.listTasks({ limit: 50 });
  assert.equal(page.tasks.length, 4, 'all four historical ledger rows persisted across reopen');
  assert.equal(f.requests.length, reqsBeforeReopen, 'reading ledger after reopen still made zero model calls');

  const fresh = await withTimeout(s2.run('fresh turn after explicit reconcile'), 10000, 'fresh turn on reopened queue');
  assert.equal(fresh.status, 'completed');
  assert.equal(fresh.text, 'fresh-reconciled-ok');
  assert.ok(CANONICAL_ID.test(fresh.inputId));
  assert.ok(![runningId, steerId, queueId, dropId].includes(fresh.inputId), 'fresh task got a new durable input_id');
  assert.equal(f.requests.length, reqsBeforeReopen + 1, 'exactly one new HTTP model request for fresh task');

  assert.deepEqual(await s2.close(), { status: 'closed' });
});
