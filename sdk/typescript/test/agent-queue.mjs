import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { SessionOpenError } from '@4fu/uat-sdk';
import { runNativeQueueChild } from './lib/queue-native-runner.mjs';
import { makeFixture, workerChildren } from './lib/v3-fixture.mjs';

const skip = process.platform !== 'linux';

test('bundled native worker at 264b551 rejects queue:true cleanly (SessionOpenError failed) and reaps worker without hanging', { skip }, async t => {
  const f = await makeFixture(t, () => {});
  const beforeWorkers = workerChildren().length;
  await assert.rejects(
    openAgentSessionWithQueue(f.base),
    err => err instanceof SessionOpenError && err.status === 'failed',
  );
  await new Promise(r => setTimeout(r, 50));
  assert.equal(workerChildren().length, beforeWorkers, 'rejected queue open leaked a worker process');
  assert.equal(f.requests.length, 0, 'rejected queue open made zero model requests');
});

async function openAgentSessionWithQueue(base) {
  const { openAgentSession } = await import('@4fu/uat-sdk');
  return openAgentSession({ ...base, queue: true });
}

test('queue validation rejects bad queue/reconcileOnly/mode options before opening', { skip }, async () => {
  await runNativeQueueChild('concurrent-routing', `
    assert.throws(() => openAgentSession({ ...base, queue: 'true' }), TypeError);
    assert.throws(() => openAgentSession({ ...base, queue: false, reconcileOnly: true }), TypeError);
    assert.throws(() => openAgentSession({ ...base, queue: undefined, reconcileOnly: true, resume: 'x' }), TypeError);
    assert.throws(() => openAgentSession({ ...base, queue: false, reconcileOnly: true, resume: 'x' }), TypeError);
    assert.throws(() => openAgentSession({ ...base, queue: true, reconcileOnly: 'yes', resume: 'x' }), TypeError);
    assert.throws(() => openAgentSession({ ...base, queue: true, hooks: { before_model: () => true } }), TypeError);
  `).then(({ log }) => {
    // None of the invalid option combinations reached native open (no worker spawned).
    assert.equal(log.filter(e => e.event === 'opened').length, 0);
    assert.equal(log.filter(e => e.event === 'input').length, 0);
  });
});

test('real native 264b551 queue client: concurrent op_id routing, hooks at input_id=0, >2^53 IDs, RESULT while wait pending, state-first FINAL mapping, CLOSED drain', { skip }, async () => {
  const { log } = await runNativeQueueChild('concurrent-routing', `
    const BASE = (1n << 53n) + 1000n;
    const events = [];
    const accepted = [];
    let subEOp = null;
    const hookOps = [];

    let releaseCallback;
    const callbackGate = new Promise(r => { releaseCallback = r; });
    const callbackCalls = [];

    const s = await openAgentSession({
      ...base,
      tools: ['lookup_ticket'],
      customTools: [{
        name: 'lookup_ticket',
        description: 'Lookup a ticket by ID',
        parameters: { type: 'object', properties: { ticket: { type: 'string' } }, required: ['ticket'], additionalProperties: false },
        execute: async (args, ctx) => {
          callbackCalls.push({ args, inputId: ctx.inputId, opId: ctx.opId, aborted: ctx.signal.aborted });
          await callbackGate;
          return { ok: true, content: 'ticket-body-' + args.ticket };
        },
      }],
      hooks: {
        beforeInput: (ev) => {
          hookOps.push(ev.opId);
          return ev.opId !== subEOp;
        },
      },
      onEvent: ev => {
        events.push(ev);
        if (ev.type === 'accepted') accepted.push(ev);
      },
    });
    assert.equal(s.queue, true);
    assert.equal(s.reconcileOnly, false);
    assert.equal(s.closed, false);

    const subA = s.submit('need-approval A', { approve: async req => {
      await delay(15);
      assert.equal(req.opId, subA.opId);
      assert.equal(typeof req.inputId, 'string');
      assert.ok(Object.isFrozen(req) && Object.isFrozen(req.arguments));
      return true;
    } });
    const subB = s.submit('need-callback B', { mode: 'prompt' });
    const subC = s.submit('need-approval C', { approve: () => false });
    const subD = s.submit('plain with-budget D');
    const subE = s.submit('deny input before input hook');
    subEOp = subE.opId;

    for (const sub of [subA, subB, subC, subD, subE]) {
      assert.equal(sub.status, 'submitted');
      assert.equal(typeof sub.opId, 'string');
    }

    // Missing approver -> deny (opId routing test on a separate input).
    const subNoAppr = s.submit('need-approval no-approver', {});
    // Override session? session has no approve default, so subNoAppr uses default undefined -> denies!

    const resultsPromise = Promise.all([subA.result, subB.result, subC.result, subD.result, subE.result, subNoAppr.result]);
    // Avoid unhandled rejection warnings (results resolve, never reject).

    // Wait for B's input id to be admitted so we can issue a concurrent get/wait while callback blocks on gate.
    await waitFor(() => accepted.some(a => a.opId === subB.opId), 5000, 'B accepted');
    const bInputId = accepted.find(a => a.opId === subB.opId).inputId;
    assert.equal(typeof bInputId, 'string');
    assert.ok(BigInt(bInputId) > BigInt(Number.MAX_SAFE_INTEGER), 'durable input ID exceeds JS safe integer: ' + bInputId);

    let waitSettled = false;
    const waitPromise = s.waitTask(bInputId).then(r => { waitSettled = true; return r; });
    await delay(60);
    assert.equal(waitSettled, false, 'waitTask must stay pending while task is non-terminal');

    // Command issued while waitTask is outstanding resolves immediately through RESULT on the single reader.
    const running = await withTimeout(s.getTask(bInputId), 3000, 'getTask while wait pending');
    assert.ok(running !== null);
    assert.equal(running.input_id, bInputId);
    assert.equal(running.state, 'running');
    assert.equal(running.status, null);
    assert.ok(Object.isFrozen(running));

    assert.equal(await s.getTask('18446744073709551615'), null);

    // Invalid command IDs and limits throw TypeError synchronously (never reach native FFI).
    assert.throws(() => s.getTask(123), TypeError);
    assert.throws(() => s.getTask('042'), TypeError);
    assert.throws(() => s.getTask('0'), TypeError);
    assert.throws(() => s.listTasks({ limit: 0 }), TypeError);
    assert.throws(() => s.listTasks({ limit: 101 }), TypeError);
    assert.throws(() => s.cancelTask({ opId: '1', inputId: '2' }), TypeError);
    assert.throws(() => s.command({ op: 'unknown' }), TypeError);

    // Interleaved list pagination with exclusive cursor.
    const page1 = await s.listTasks({ limit: 2 });
    assert.equal(page1.tasks.length, 2);
    assert.equal(page1.hasMore, true);
    assert.equal(typeof page1.nextAfter, 'string');

    releaseCallback();

    const [rA, rB, rC, rD, rE, rNo] = await withTimeout(resultsPromise, 8000, 'all task results');
    const wB = await withTimeout(waitPromise, 3000, 'waitTask resolution');

    assert.equal(rA.status, 'completed');
    assert.equal(rA.opId, subA.opId);
    assert.equal(typeof rA.inputId, 'string');
    assert.equal(rA.text, 'approved-' + rA.inputId);
    assert.equal(rA.task.state, 'completed');
    assert.equal(rA.task.input_id, rA.inputId);
    assert.ok(BigInt(rA.inputId) > BigInt(Number.MAX_SAFE_INTEGER));

    assert.equal(rB.status, 'completed');
    assert.equal(rB.text, 'callback-saw:ticket-body-' + bInputId);
    assert.equal(callbackCalls.length, 1);
    assert.equal(callbackCalls[0].opId, subB.opId);
    assert.equal(callbackCalls[0].inputId, bInputId);
    assert.equal(callbackCalls[0].aborted, false);

    assert.equal(wB.state, 'completed');
    assert.equal(wB.input_id, bInputId);
    assert.equal(wB.status, 0);
    assert.equal(wB.text, rB.text, 'waitTask never consumes the submission result');

    assert.equal(rC.status, 'failed', 'denied approval produces failed ledger task');
    assert.equal(rC.state, 'failed');
    assert.equal(rC.task.state, 'failed');
    assert.equal(rC.task.status, 2);
    assert.equal(rC.task.reason, 'approval_denied');
    assert.equal('text' in rC, false, 'no text on failed result even though task.text is null');

    assert.equal(rD.status, 'completed');
    assert.ok(rD.budget, 'budget from task record attached to result');
    assert.equal(rD.budget.usage.total_tokens, 15);
    assert.equal(rD.budget.exceeded, null);

    assert.equal(rE.status, 'hook_denied', 'pre-admission FINAL status 9 maps to hook_denied');
    assert.equal(rE.inputId, null, 'pre-admission FINAL has input_id 0 -> null');
    assert.equal(rE.opId, subE.opId);
    assert.equal(rE.task, undefined);

    assert.equal(rNo.status, 'failed', 'missing approver denies by default');

    // state-first mapping: interrupted / unexecuted / failed all carry ledger status=2 but must never merge.
    const [rI, rU, rF, rNext] = await Promise.all([
      s.run('state-interrupted'),
      s.run('state-unexecuted'),
      s.run('state-failed'),
      s.run('plain after-interrupted'),
    ]);
    assert.equal(rI.status, 'interrupted');
    assert.equal(rI.state, 'interrupted');
    assert.equal(rI.task.status, 2);
    assert.equal(rI.task.state, 'interrupted');
    assert.equal(rI.task.reason, 'worker lease lost');
    assert.equal(rU.status, 'unexecuted');
    assert.equal(rU.state, 'unexecuted');
    assert.equal(rU.task.status, 2);
    assert.equal(rF.status, 'failed');
    assert.equal(rF.state, 'failed');
    assert.equal(rF.task.status, 2);
    assert.equal(rNext.status, 'completed', 'interrupted task outcome does not poison the session');

    // Exclusive pagination across all tasks.
    const allIds = [];
    let cursor;
    for (let guard = 0; guard < 20; guard++) {
      const page = await s.listTasks({ ...(cursor !== undefined ? { afterInputId: cursor } : {}), limit: 3 });
      for (const t of page.tasks) allIds.push(t.input_id);
      if (!page.hasMore) break;
      cursor = page.nextAfter;
    }
    assert.equal(new Set(allIds).size, allIds.length, 'pagination cursor is exclusive (no duplicate tasks)');
    const bigs = allIds.map(x => BigInt(x));
    assert.deepEqual(bigs, [...bigs].sort((a, b) => (a < b ? -1 : 1)), 'list sorted ascending by input ID');

    // Explicit graceful shutdown -> CLOSED frame wakes persistent reader -> closed event -> exclusive close.
    s.shutdown();
    s.shutdown();
    await waitFor(() => events.some(e => e.type === 'closed'), 5000, 'closed event after shutdown');
    assert.deepEqual(s.submit('after shutdown'), { status: 'invalid' });
    await assert.rejects(s.getTask('9007199254741992'), err => err instanceof AgentCommandError && err.code === 'invalid');
    assert.deepEqual(await withTimeout(s.close(), 5000, 'queue close'), { status: 'closed' });
    assert.deepEqual(await s.close(), { status: 'closed' });
    assert.equal(s.closed, true);
    assert.ok(BASE > BigInt(Number.MAX_SAFE_INTEGER));
  `);

  const inputOps = new Map(log.filter(e => e.event === 'input').map(e => [e.op, e]));
  assert.ok(inputOps.size >= 8);
  const accepted = log.filter(e => e.event === 'accepted');
  assert.ok(accepted.length >= 9, 'accepted admissions happened (all but pre-admission hook deny)');
  const answers = log.filter(e => e.event === 'answer');
  const answerReqIds = answers.map(a => a.request);
  assert.equal(new Set(answerReqIds).size, answerReqIds.length, 'every native request token answered at most once');

  // Verify decisions reached their exact target op IDs.
  const kindByRequest = new Map(log.filter(e => e.event === 'answer_kind').map(e => [e.request, e.req_kind]));
  const approvalAnswers = answers.filter(a => kindByRequest.get(a.request) === 'Approval');
  const approveTrue = approvalAnswers.filter(a => a.answer.Decision === true).map(a => a.op);
  const approveFalse = approvalAnswers.filter(a => a.answer.Decision === false).map(a => a.op);
  assert.equal(approveTrue.length, 1, 'exactly one approval allowed');
  assert.equal(approveFalse.length, 2, 'explicit false and missing approver both denied');

  // Every command that reached worker encoded 64-bit IDs as JSON strings (checked by native serde + worker types).
  for (const c of log.filter(e => e.event === 'command')) {
    assert.equal(c.non_string_ids, 0, `non-null command id field was not a JSON string: ${JSON.stringify(c.command)}`);
    for (const t of c.command_id_types) assert.equal(t, 'str');
  }
  assert.ok(log.some(e => e.event === 'wait_deferred'), 'wait command genuinely deferred until terminal task state');
  assert.ok(log.some(e => e.event === 'close_control_received'));
  assert.ok(log.some(e => e.event === 'closed_sent'));
});

test('real native queue: cancel by op_id before unread ACCEPTED, cancel unadmitted queued task without spill, cancel by inputId after FINAL, AbortSignal cancel', { skip }, async () => {
  const { log } = await runNativeQueueChild('cancel-unread-and-queued', `
    const BASE = (1n << 53n) + 1000n;
    const events = [];
    const s = await openAgentSession({
      ...base,
      approve: () => new Promise(() => {}), // never resolves; cancel/close must invalidate it cleanly
      onEvent: ev => { events.push(ev); },
    });

    const sub1 = s.submit('first running-approval task');
    await waitFor(() => events.some(e => e.type === 'approval' && e.opId === sub1.opId), 5000, 'op1 approval delivered');

    const sub2 = s.submit('second queued task');
    await delay(50);
    assert.equal(events.some(e => e.type === 'accepted' && e.opId === sub2.opId), false, 'sub2 still unadmitted (no ACCEPTED emitted)');

    // Cancel immediately in the SAME synchronous turn as submit: ACCEPTED from worker is still unread.
    const sub3 = s.submit('third task unread accepted');
    sub3.cancel();
    sub3.cancel(); // idempotent

    const ac = new AbortController();
    const sub5 = s.submit('signal cancel task', { signal: ac.signal });
    ac.abort();

    const [c2, c1] = await withTimeout(Promise.all([
      s.cancelTask({ opId: sub2.opId }),
      s.cancelTask({ opId: sub1.opId }),
    ]), 5000, 'cancelTask results');
    assert.deepEqual(c2, { inputId: null, absorbedBy: null });
    assert.equal(c1.inputId, (BASE + 1n).toString());
    assert.equal(c1.absorbedBy, null);

    const [r1, r2, r3, r5] = await withTimeout(Promise.all([sub1.result, sub2.result, sub3.result, sub5.result]), 5000, 'cancelled results');
    assert.equal(r2.status, 'cancelled');
    assert.equal(r2.inputId, null, 'never-admitted task FINAL has input_id 0');
    assert.equal(r2.task, undefined);
    assert.equal(r1.status, 'cancelled');
    assert.equal(r1.state, 'cancelled');
    assert.equal(r1.task.status, 3);
    assert.equal(r3.status, 'cancelled');
    assert.equal(typeof r3.inputId, 'string', 'op3 won admission race so durable input ID assigned');
    assert.ok(events.some(e => e.type === 'accepted' && e.opId === sub3.opId), 'op3 ACCEPTED was delivered eventually');
    assert.equal(r5.status, 'cancelled', 'AbortSignal cancels queue task via op_id command');

    // After FINAL consumed locally: cancel by op_id is rejected INVALID by native client; cancel by durable input_id still works.
    await assert.rejects(s.cancelTask({ opId: sub1.opId }), err => err instanceof AgentCommandError && err.code === 'invalid' && err.statusCode === 1);
    const lateCancel = await s.cancelTask({ inputId: r1.inputId });
    assert.deepEqual(lateCancel, { inputId: r1.inputId, absorbedBy: null });

    // Cancels must never spill into subsequent tasks.
    const survivor = await withTimeout(s.run('survivor task'), 5000, 'survivor run');
    assert.equal(survivor.status, 'completed');
    assert.equal(survivor.text, 'survivor-done');
    assert.ok(BigInt(survivor.inputId) > BigInt(r1.inputId));

    // Close with NO explicit prior shutdown, while queue handle idle: close must still succeed promptly.
    const closeRes = await withTimeout(s.close(), 5000, 'queue close after cancels');
    assert.deepEqual(closeRes, { status: 'closed' });
  `);

  const cancelApplied = log.filter(e => e.event === 'cancel_applied');
  const inputOps = new Map(log.filter(e => e.event === 'input').map(e => [e.op, e]));
  assert.equal(cancelApplied.find(e => inputOps.get(e.op)?.text.includes('queued')).admitted, false, 'queued op cancelled before admission');
  assert.ok(cancelApplied.some(e => e.admitted), 'at least one cancel raced with admission');
  assert.equal(log.filter(e => e.event === 'unexpected_answer_for_finished').length, 0, 'no host decisions sent after cancel/settle');
  assert.equal(log.filter(e => e.event === 'unexpected_v2_style_cancel_control').length, 0, 'client never sent Control::Cancel on queue handle');
});

test('real native queue: close() while tasks and commands are active cancels/drains without overlapping next_ex and settles callers', { skip }, async () => {
  await runNativeQueueChild('cancel-unread-and-queued', `
    const s = await openAgentSession({ ...base, approve: () => new Promise(() => {}) });
    const subA = s.submit('active running-approval A');
    const subB = s.submit('active queued B');
    const subC = s.submit('active running C');
    await delay(80);
    const getP = s.getTask('18446744073709551615').then(v => ({ ok: true, v }), err => ({ ok: false, err }));
    const t0 = Date.now();
    const [cr, ra, rb, rc, gr] = await withTimeout(Promise.all([
      s.close(), subA.result, subB.result, subC.result, getP,
    ]), 6000, 'concurrent close with active queue');
    assert.ok(Date.now() - t0 < 4000, 'close must not hang');
    assert.equal(cr.status, 'closed');
    assert.equal(s.closed, true);
    for (const r of [ra, rb, rc]) assert.ok(r.status === 'cancelled' || r.status === 'unknown');
    assert.equal(s.submit('after close').status, 'invalid');
  `);
});

test('real native queue: steer mode serializes kind steer, absorbed_by preserved on final task records, intermediate absorbed visible', { skip }, async () => {
  const { log } = await runNativeQueueChild('steer-absorb', `
    const acceptedEvents = [];
    const s = await openAgentSession({ ...base, onEvent: ev => { if (ev.type === 'accepted') acceptedEvents.push(ev); } });
    const main = s.submit('main work');
    const steer = s.submit('steer context', { mode: 'steer' });
    await assert.rejects(s.reconcile(), err => err instanceof AgentCommandError && err.code === 'invalid');

    await waitFor(() => acceptedEvents.some(a => a.opId === steer.opId), 3000, 'steer accepted');
    const steerEvent = acceptedEvents.find(a => a.opId === steer.opId);
    assert.equal(steerEvent.kind, 'steer');
    assert.equal(typeof steerEvent.inputId, 'string');
    const absorbedRec = await s.getTask(steerEvent.inputId);
    assert.equal(absorbedRec.state, 'absorbed', 'intermediate absorbed record visible in ledger');
    assert.equal(typeof absorbedRec.absorbed_by, 'string');

    const [mr, sr] = await withTimeout(Promise.all([main.result, steer.result]), 5000, 'main+steer results');
    assert.equal(mr.status, 'completed');
    assert.equal(sr.status, 'completed');
    assert.equal(mr.text, 'steered-answer');
    assert.equal(sr.text, 'steered-answer');
    assert.equal(sr.task.absorbed_by, mr.inputId, 'absorbed final retains absorbed_by main input ID');
    assert.notEqual(sr.inputId, mr.inputId);
    assert.equal(typeof sr.task.input_id, 'string');

    // Usage counted once per absorbed_by ?? input_id.
    const seenUnits = new Set();
    let totalTokens = 0;
    for (const r of [mr, sr]) {
      const key = r.task.absorbed_by ?? r.task.input_id;
      if (!seenUnits.has(key)) { seenUnits.add(key); totalTokens += r.task.budget.usage.total_tokens; }
    }
    assert.equal(totalTokens, 30, 'budget usage counted once for main + absorbed steer');

    assert.deepEqual(await s.close(), { status: 'closed' });
  `);
  const inputs = log.filter(e => e.event === 'input');
  assert.equal(inputs.find(e => e.kind === 'steer').has_mode_field, true, 'steer mode serialized on Control::Input');
  assert.equal(inputs.find(e => e.kind === 'prompt').has_mode_field, false, 'default prompt omits mode field');
});

test('real native queue: unclean worker crash -> unknown outcomes (never auto-retried), reconcile_only inspection and explicit reconcile semantics', { skip }, async () => {
  const sharedDir = mkdtempSync(join(tmpdir(), 'uat-qreconcile-state-'));
  try {
    const sharedStatePath = join(sharedDir, 'shared-ledger.json');
    // Part A: owner session crashes; outstanding runs settle 'unknown' and close returns 'unknown'.
    const partA = await runNativeQueueChild('reconcile-owner', `
    const s = await openAgentSession({ ...base });
    const sub1 = s.submit('crash owner task');
    const sub2 = s.submit('second outstanding task');
    const [r1, r2] = await withTimeout(Promise.all([sub1.result, sub2.result]), 8000, 'crash results');
    assert.equal(r1.status, 'unknown', 'transport loss gives unknown outcome, never failed/cancelled');
    assert.equal(r2.status, 'unknown');
    assert.deepEqual(s.submit('must not auto-resubmit'), { status: 'unknown' });
    assert.deepEqual(await withTimeout(s.close(), 5000, 'poisoned close'), { status: 'unknown' });
    process.stdout.write(s.id);
    `, { sharedStatePath });
    const sessionId = partA.stdout;
    assert.ok(sessionId.length > 0);
    assert.ok(partA.log.some(e => e.event === 'about_to_crash'));

    // Part B: reopen with reconcileOnly + resume against state persisted before crash (second real worker).
    const partB = await runNativeQueueChild('reconcile-handle', `
    const resumeId = ${JSON.stringify(sessionId)};
    const s = await openAgentSession({ ...base, resume: resumeId, reconcileOnly: true });
    assert.equal(s.queue, true);
    assert.equal(s.reconcileOnly, true);
    assert.equal(s.id, resumeId);

    // Reconciliation handle forbids submit and cancel (native rejects INVALID before worker).
    assert.deepEqual(s.submit('nope'), { status: 'invalid' });
    await assert.rejects(s.cancelTask({ inputId: '5000000000000000001' }), err => err instanceof AgentCommandError && err.code === 'invalid');

    const aBefore = await s.getTask('5000000000000000001');
    assert.equal(aBefore.state, 'running');
    assert.equal(aBefore.input_id, '5000000000000000001');
    assert.equal(aBefore.status, null);

    // Orphaned non-terminal task with no owner: wait returns immediately with orphaned:true.
    const wB = await withTimeout(s.waitTask('5000000000000000002'), 2000, 'immediate orphaned wait');
    assert.equal(wB.orphaned, true);
    assert.equal(wB.state, 'pending');

    const rec = await s.reconcile();
    assert.deepEqual(rec, { reconciled: true });

    const page = await s.listTasks({ limit: 100 });
    const byId = new Map(page.tasks.map(t => [t.input_id, t]));
    assert.equal(byId.get('5000000000000000001').state, 'interrupted');
    assert.equal(byId.get('5000000000000000001').status, 2);
    assert.equal(byId.get('5000000000000000002').state, 'unexecuted');
    assert.equal(byId.get('5000000000000000002').status, 2);
    assert.equal(byId.get('5000000000000000003').state, 'cancelled', 'cancelled tasks stay cancelled under reconcile');
    assert.equal(byId.get('5000000000000000003').status, 3);
    const dAfter = byId.get('5000000000000000004');
    assert.equal(dAfter.state, 'interrupted');
    assert.equal(dAfter.absorbed_by, '5000000000000000001');

    assert.deepEqual(await s.close(), { status: 'closed' });
    `, { sharedStatePath });
    assert.ok(partB.log.some(e => e.event === 'reconciled'), 'reconcile command executed on worker');
    assert.equal(partB.log.filter(e => e.event === 'input').length, 0, 'no Input ever sent on reconcile_only handle');
    assert.equal(partB.log.filter(e => e.event === 'command' && e.command.op === 'cancel').length, 0, 'cancel never sent on reconcile_only handle');
  } finally {
    rmSync(sharedDir, { recursive: true, force: true });
  }
});

test('queue regression: synchronous session onEvent cancel via cancelTask/command/sub.cancel blocks execute and approver with zero side effects', { skip }, async () => {
  const modes = [
    'sub-cancel',
    'cancelTask-opId',
    'cancelTask-inputId',
    'command-opId',
    'command-inputId',
  ];
  const { log, stdout } = await runNativeQueueChild('concurrent-routing', `
    const modes = ${JSON.stringify(modes)};
    let executeCount = 0;
    let approverCount = 0;
    let cancelInObserver = null;
    let targetOpForObserver = null;

    const s = await openAgentSession({
      ...base,
      tools: ['lookup_ticket'],
      customTools: [{
        name: 'lookup_ticket',
        description: 'Lookup ticket',
        parameters: { type: 'object', properties: { ticket: { type: 'string' } }, required: ['ticket'], additionalProperties: false },
        execute: () => {
          executeCount++;
          return { ok: true, content: 'should-not-run' };
        },
      }],
      hooks: { beforeInput: () => true },
      approve: () => { approverCount++; return true; },
      onEvent: ev => {
        if ((ev.type === 'callback' || ev.type === 'approval') && ev.opId === targetOpForObserver && cancelInObserver !== null) {
          cancelInObserver(ev);
        }
      },
    });

    const results = [];
    for (const kind of ['callback', 'approval']) {
      for (const mode of modes) {
        const execBefore = executeCount;
        const apprBefore = approverCount;
        let subRef = null;
        const sub = s.submit('need-' + kind + ' ' + mode, {
          onEvent: () => {},
        });
        assert.equal(sub.status, 'submitted');
        subRef = sub;
        targetOpForObserver = sub.opId;
        cancelInObserver = ev => {
          if (mode === 'sub-cancel') subRef.cancel();
          else if (mode === 'cancelTask-opId') void s.cancelTask({ opId: ev.opId }).catch(() => {});
          else if (mode === 'cancelTask-inputId') {
            assert.equal(typeof ev.inputId, 'string');
            void s.cancelTask({ inputId: ev.inputId }).catch(() => {});
          } else if (mode === 'command-opId') void s.command({ op: 'cancel', opId: ev.opId }).catch(() => {});
          else if (mode === 'command-inputId') {
            assert.equal(typeof ev.inputId, 'string');
            void s.command({ op: 'cancel', inputId: ev.inputId }).catch(() => {});
          }
        };

        const r = await withTimeout(sub.result, 5000, kind + '/' + mode + ' result');
        await delay(30);
        assert.equal(r.status, 'cancelled', kind + '/' + mode + ' should cancel via FINAL, got ' + JSON.stringify(r));
        assert.equal(executeCount - execBefore, 0, kind + '/' + mode + ' execute side effects after cancel');
        assert.equal(approverCount - apprBefore, 0, kind + '/' + mode + ' approver side effects after cancel');
        results.push({ kind, mode, status: r.status });
        targetOpForObserver = null;
        cancelInObserver = null;
      }
    }
    assert.deepEqual(await s.close(), { status: 'closed' });
    process.stdout.write(JSON.stringify(results));
  `);

  const results = JSON.parse(stdout);
  assert.equal(results.length, 10);
  const kindByRequest = new Map(log.filter(e => e.event === 'answer_kind').map(e => [e.request, e.req_kind]));
  const toolAnswers = log.filter(e => e.event === 'answer' && (kindByRequest.get(e.request) === 'Approval' || kindByRequest.get(e.request) === 'Callback'));
  assert.equal(toolAnswers.length, 0, 'no tool approval or callback response reached worker after observer cancel');
});

test('queue regression: cancelTask rejects extra op or unknown keys synchronously and never rewrites into reconcile/get', { skip }, async () => {
  const { log } = await runNativeQueueChild('concurrent-routing', `
    const s = await openAgentSession(base);
    assert.throws(() => s.cancelTask({ op: 'reconcile' }), TypeError);
    assert.throws(() => s.cancelTask({ op: 'reconcile', inputId: '42' }), TypeError);
    assert.throws(() => s.cancelTask({ op: 'get', inputId: '42' }), TypeError);
    assert.throws(() => s.cancelTask({ op: 'cancel', opId: '41' }), TypeError);
    assert.throws(() => s.cancelTask({ inputId: '42', extra: true }), TypeError);
    assert.throws(() => s.cancelTask({ input_id: '42' }), TypeError);
    assert.throws(() => s.cancelTask({ opId: '41', inputId: '42' }), TypeError);
    assert.throws(() => s.cancelTask({}), TypeError);
    assert.throws(() => s.cancelTask(null), TypeError);
    assert.throws(() => s.cancelTask(123), TypeError);
    assert.throws(() => s.command({ op: 'cancel', opId: '41', extra: 'x' }), TypeError);
    assert.throws(() => s.command({ op: 'cancel', opId: '41', input_id: '42' }), TypeError);
    assert.throws(() => s.command({ op: 'cancel', opId: '41', inputId: '42' }), TypeError);
    assert.deepEqual(await s.close(), { status: 'closed' });
  `);
  assert.equal(log.filter(e => e.event === 'command').length, 0, 'no command JSON was sent to native/worker for invalid cancel inputs');
  assert.equal(log.some(e => e.event === 'reconciled'), false, 'reconcile never executed from cancelTask');
});

test('queue cancel isolation: absorbed steer cancel across all entry points never affects main task signal/result or neighbors', { skip }, async () => {
  const { log } = await runNativeQueueChild('absorb-cancel-isolation', `
    const modes = ['sub-cancel', 'cancelTask-opId', 'cancelTask-inputId', 'command-opId', 'command-inputId'];
    const acceptedEvents = [];
    const toolRuns = [];
    const s = await openAgentSession({
      ...base,
      tools: ['lookup_ticket'],
      customTools: [{
        name: 'lookup_ticket',
        description: 'Lookup ticket',
        parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
        execute: (args, ctx) => {
          const deferred = Promise.withResolvers();
          toolRuns.push({ opId: ctx.opId, inputId: ctx.inputId, signal: ctx.signal, deferred });
          return deferred.promise;
        },
      }],
      onEvent: ev => { if (ev.type === 'accepted') acceptedEvents.push(ev); },
    });

    for (const mode of modes) {
      const runIdx = toolRuns.length;
      const mSub = s.submit('pair-main work');
      const stSub = s.submit('steer hint', { mode: 'steer' });
      const nSub = s.submit('neighbor check');
      await waitFor(() => toolRuns.length > runIdx && acceptedEvents.some(a => a.opId === stSub.opId), 4000, 'pair ready ' + mode);

      const mainRun = toolRuns[runIdx];
      assert.equal(mainRun.opId, mSub.opId);
      const mainInputId = acceptedEvents.find(a => a.opId === mSub.opId).inputId;
      const steerInputId = acceptedEvents.find(a => a.opId === stSub.opId).inputId;
      assert.notEqual(mainInputId, steerInputId);

      if (mode === 'sub-cancel') {
        stSub.cancel();
      } else if (mode === 'cancelTask-opId') {
        const r = await s.cancelTask({ opId: stSub.opId });
        assert.equal(r.inputId, mainInputId, 'absorbed steer cancel reports main ID');
      } else if (mode === 'cancelTask-inputId') {
        const r = await s.cancelTask({ inputId: steerInputId });
        assert.equal(r.inputId, mainInputId, 'absorbed steer cancel by inputId reports main ID');
      } else if (mode === 'command-opId') {
        const r = await s.command({ op: 'cancel', opId: stSub.opId });
        assert.equal(r.input_id, mainInputId);
      } else if (mode === 'command-inputId') {
        const r = await s.command({ op: 'cancel', inputId: steerInputId });
        assert.equal(r.input_id, mainInputId);
      }

      await delay(20);
      assert.equal(mainRun.signal.aborted, false, mode + ': main task in-flight signal must NOT abort when steer cancelled');

      mainRun.deferred.resolve({ ok: true, content: 'main-result' });
      const [mr, sr, nr] = await withTimeout(Promise.all([mSub.result, stSub.result, nSub.result]), 5000, 'pair results ' + mode);
      assert.equal(mr.status, 'completed', mode + ': main task must complete normally');
      assert.equal(mr.text, 'callback-saw:main-result');
      assert.equal(mr.inputId, mainInputId);
      assert.equal(sr.status, 'completed');
      assert.equal(sr.text, mr.text, 'absorbed steer shares main outcome');
      assert.equal(sr.inputId, steerInputId);
      assert.equal(sr.task.absorbed_by, mainInputId);
      assert.equal(nr.status, 'completed');
      assert.equal(nr.text, 'neighbor-ok-' + nr.inputId, 'neighbor task unaffected');
    }

    assert.deepEqual(await s.close(), { status: 'closed' });
  `);

  assert.equal(log.filter(e => e.event === 'absorbed_steer_cancel_reported').length, 5, 'all 5 steer cancels reached worker and reported main ID');
  assert.equal(log.filter(e => e.event === 'task_completed' && e.state === 'cancelled').length, 0, 'no task was marked cancelled in ledger');
  assert.equal(log.filter(e => e.event === 'task_completed' && e.state === 'completed').length, 15, '5 main + 5 steer + 5 neighbor all completed');
});
