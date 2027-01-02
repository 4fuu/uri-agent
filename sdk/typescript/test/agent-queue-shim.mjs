import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import test from 'node:test';
import { runQueueShimChild } from './lib/queue-shim-runner.mjs';

const skip = process.platform !== 'linux';

test('queue shim: op_id, input_id and command RESULT IDs above 2^53 (up to near uint64 max) never round and route by op_id across overlapping hooks', { skip }, async () => {
  const { stats, commands } = await runQueueShimChild('huge-op-and-input-ids', `
    const OP_A = '9007199254740993';
    const OP_B = '9007199254740994';
    const IN_A = '18446744073709551000';
    const IN_B = '18446744073709551001';
    const hookSeen = [];
    let s;

    s = await openAgentSession({
      ...base,
      tools: ['lookup_ticket'],
      customTools: [{
        name: 'lookup_ticket',
        description: 'Lookup ticket',
        parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
        execute: async (args, ctx) => {
          assert.equal(ctx.opId, OP_B);
          assert.equal(ctx.inputId, IN_B);
          await delay(15);
          return { ok: true, content: 'cb-ok' };
        },
      }],
      hooks: {
        beforeInput: async (ev, ctx) => {
          hookSeen.push(['before_input', ev.opId, ev.inputId]);
          assert.equal(ev.inputId, null, 'before_input hook has input_id=0 (null) before admission');
          assert.equal(ctx.signal.aborted, false);
          if (ev.opId === OP_A) await delay(40);
          else await delay(2);
          return true;
        },
        beforeModel: async (ev) => {
          hookSeen.push(['before_model', ev.opId, ev.inputId]);
          assert.equal(ev.opId, OP_B);
          assert.equal(ev.inputId, IN_B);
          return true;
        },
      },
    });

    const subA = s.submit('A', {
      approve: async req => {
        await delay(20);
        assert.equal(req.opId, OP_A);
        assert.equal(req.inputId, IN_A);
        assert.equal(req.name, 'write');
        return true;
      },
    });
    const subB = s.submit('B');
    assert.equal(subA.opId, OP_A);
    assert.equal(subB.opId, OP_B);

    const getP = s.getTask(IN_A);
    const [rA, rB, g] = await withTimeout(Promise.all([subA.result, subB.result, getP]), 8000, 'huge-id results');
    assert.equal(rA.status, 'completed');
    assert.equal(rA.opId, OP_A);
    assert.equal(rA.inputId, IN_A);
    assert.equal(rA.text, 'final-A');
    assert.equal(rA.task.input_id, IN_A);
    assert.equal(rB.status, 'completed');
    assert.equal(rB.opId, OP_B);
    assert.equal(rB.inputId, IN_B);
    assert.equal(rB.text, 'final-B');
    assert.equal(g.input_id, '9007199254740999', 'RESULT routed by exact >2^53 command op_id');

    assert.deepEqual(hookSeen, [
      ['before_input', OP_A, null],
      ['before_input', OP_B, null],
      ['before_model', OP_B, IN_B],
    ]);

    // Cancel command JSON carries exact decimal string op_id even above 2^53.
    const cr = await s.cancelTask({ opId: OP_B });
    assert.deepEqual(cr, { inputId: null, absorbedBy: null });
    assert.deepEqual(await s.close(), { status: 'closed' });
  `);

  assert.equal(stats.decideCalls, 4, '2 before_input + 1 approval + 1 before_model decided via decide');
  assert.equal(stats.respondCalls, 1, '1 CALLBACK answered via respond');
  assert.ok(commands.includes('{"op":"cancel","op_id":"9007199254740994"}'), `cancel command used exact string op_id: ${JSON.stringify(commands)}`);
});

test('queue shim: uat_v3_command UNKNOWN poisons handle locally; later command/submit refused before FFI and close reports unknown', { skip }, async () => {
  const { stats } = await runQueueShimChild('command-unknown-poisons', `
    const s = await openAgentSession(base);
    await assert.rejects(s.getTask('42'), err => err instanceof AgentCommandError && err.code === 'unknown' && err.statusCode === 5);
    assert.deepEqual(s.submit('x'), { status: 'unknown' });
    await assert.rejects(s.listTasks(), err => err instanceof AgentCommandError && err.code === 'unknown');
    await assert.rejects(s.command({ op: 'reconcile' }), err => err instanceof AgentCommandError && err.code === 'unknown');
    assert.deepEqual(await s.close(), { status: 'unknown' });
  `);
  assert.equal(stats.commandCalls, 1, 'only the first command reached uat_v3_command after UNKNOWN poison');
  assert.equal(stats.submitCalls, 0, 'no uat_v3_submit after poison');
  assert.equal(stats.allocs, 0);
  assert.equal(stats.frees, 0);
});

test('queue shim: idle persistent next_ex transport loss poisons session-wide, preserves session-wide update, never auto-resubmits, close unknown', { skip }, async () => {
  const { stats } = await runQueueShimChild('next-ex-unknown-idle', `
    const events = [];
    const s = await openAgentSession({ ...base, onEvent: ev => events.push(ev) });
    await delay(250);
    assert.ok(events.some(e => e.type === 'update' && e.opId === null && e.inputId === null && e.update.update === 'transient'),
      'session-wide UPDATE with zero IDs delivered as null IDs');
    assert.deepEqual(s.submit('after transport loss'), { status: 'unknown' });
    await assert.rejects(s.getTask('42'), err => err instanceof AgentCommandError && err.code === 'unknown');
    assert.deepEqual(await s.close(), { status: 'unknown' });
  `);
  assert.equal(stats.submitCalls, 0, 'submit refused locally on poisoned session');
  assert.equal(stats.commandCalls, 0, 'command refused locally on poisoned session');
  assert.equal(stats.allocs, 1);
  assert.equal(stats.frees, 1);
});

test('queue shim: active next_ex UNKNOWN settles outstanding runs as unknown (not failed), rejects pending command unknown, blocks late approval, close unknown', { skip }, async () => {
  const { stats } = await runQueueShimChild('next-ex-unknown-active', `
    const gate = Promise.withResolvers();
    let approverStarted = false;
    const s = await openAgentSession({ ...base, approve: () => { approverStarted = true; return gate.promise; } });
    const s1 = s.submit('first');
    const s2 = s.submit('second');
    assert.equal(s1.opId, '41');
    assert.equal(s2.opId, '42');
    await waitFor(() => approverStarted, 3000, 'approval started');
    const gp = s.getTask('777').then(() => 'unexpected-resolve', err => err);
    const [r1, r2, gOut] = await withTimeout(Promise.all([s1.result, s2.result, gp]), 5000, 'unknown outcomes');
    assert.equal(r1.status, 'unknown');
    assert.equal(r1.inputId, '777');
    assert.equal(r1.opId, '41');
    assert.equal(r2.status, 'unknown');
    assert.equal(r2.inputId, null);
    assert.ok(gOut instanceof AgentCommandError && gOut.code === 'unknown');

    gate.resolve(true);
    await delay(80);
    assert.deepEqual(s.submit('must not resubmit'), { status: 'unknown' });
    assert.deepEqual(await s.close(), { status: 'unknown' });
  `);
  assert.equal(stats.decideCalls, 0, 'late approver allow after unknown transport loss never reaches uat_v3_decide');
  assert.equal(stats.submitCalls, 2, 'no resubmission after transport loss');
  assert.equal(stats.allocs, 2);
  assert.equal(stats.frees, 2);
});

test('queue shim: close() on idle queue handle wakes blocked next_ex via uat_v3_shutdown, joins reader and closes exclusively well under 3s grace', { skip }, async () => {
  const { stats } = await runQueueShimChild('close-wakes-idle-reader', `
    const s = await openAgentSession(base);
    await delay(80);
    const t0 = Date.now();
    const cr = await withTimeout(s.close(), 4000, 'idle close');
    const elapsed = Date.now() - t0;
    assert.deepEqual(cr, { status: 'closed' });
    assert.ok(elapsed < 1500, 'close woke idle reader via shutdown, elapsed=' + elapsed);
  `);
  assert.equal(stats.shutdownCalls, 1);
  assert.equal(stats.closeCalls, 1);
  assert.ok(stats.nextExCalls >= 1);
  assert.equal(stats.allocs, 0);
});

test('queue shim: slow main-thread flood coalesces non-budget UPDATEs while ACCEPTED, APPROVALs, HOOK, RESULT and FINALs all survive with exact routing', { skip }, async () => {
  const { stats } = await runQueueShimChild('queue-slow-flood', `
    let nonGapUpdates = 0;
    let gaps = 0;
    let acceptedCount = 0;
    let approvalEvents = 0;
    let finalEvents = 0;
    let blocked = false;
    let approverCalls = 0;
    let hookCalls = 0;
    const approvedOps = [];

    const s = await openAgentSession({
      ...base,
      approve: req => {
        approverCalls++;
        approvedOps.push(req.opId);
        return true;
      },
      hooks: {
        beforeModel: ev => {
          hookCalls++;
          assert.equal(ev.opId, '52');
          assert.equal(ev.inputId, '9007199254740998');
          return true;
        },
      },
      onEvent: ev => {
        if (ev.type === 'accepted') { acceptedCount++; return; }
        if (ev.type === 'approval') { approvalEvents++; return; }
        if (ev.type === 'final') { finalEvents++; return; }
        if (ev.type === 'update') {
          if (!blocked) {
            blocked = true;
            Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 400);
          }
          if (ev.update.update === 'gap') gaps++;
          else nonGapUpdates++;
        }
      },
    });

    const subA = s.submit('one');
    const subB = s.submit('two');
    const getP = s.getTask('9007199254740999');
    const [rA, rB, g] = await withTimeout(Promise.all([subA.result, subB.result, getP]), 10000, 'flood results');
    await delay(50);

    assert.equal(rA.status, 'completed');
    assert.equal(rA.text, 'final-flood-51');
    assert.equal(rA.inputId, '9007199254740999');
    assert.equal(rB.status, 'completed');
    assert.equal(rB.text, 'final-flood-52');
    assert.equal(rB.inputId, '9007199254740998');
    assert.equal(g.state, 'running');

    assert.equal(approverCalls, 2);
    assert.deepEqual(approvedOps.sort(), ['51', '52']);
    assert.equal(hookCalls, 1);
    assert.equal(acceptedCount, 2, 'both ACCEPTED frames delivered, never coalesced');
    assert.equal(approvalEvents, 2, 'both APPROVAL frames delivered to observers, never coalesced');
    assert.equal(finalEvents, 2, 'both FINAL frames delivered, never coalesced');
    assert.ok(nonGapUpdates < 1500, 'excess non-budget UPDATEs coalesced under 400ms main-thread block, got ' + nonGapUpdates);
    assert.ok(gaps >= 1, 'gap backpressure marker emitted');
    assert.deepEqual(await s.close(), { status: 'closed' });
    process.stdout.write(JSON.stringify({ nonGapUpdates, gaps }));
  `);
  assert.equal(stats.decideCalls, 3, '2 approvals + 1 hook decided once each with exact tokens');
  assert.equal(stats.respondCalls, 0);
  assert.ok(stats.allocs >= 1508, `expected at least 1508 buffers allocated, got ${stats.allocs}`);
});

test('queue shim: calling close() inside a custom tool execute callback aborts pending approvals and suppresses its own late respond', { skip }, async () => {
  const { stats } = await runQueueShimChild('close-inside-callback', `
    const lateApprove = Promise.withResolvers();
    let closeInside = null;
    let s;
    s = await openAgentSession({
      ...base,
      tools: ['lookup_ticket'],
      customTools: [{
        name: 'lookup_ticket',
        description: 'Lookup',
        parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
        execute: () => {
          closeInside = s.close();
          return { ok: true, content: 'must-not-send-after-close' };
        },
      }],
      approve: () => lateApprove.promise,
    });

    const sub = s.submit('go');
    assert.equal(sub.status, 'submitted');
    await waitFor(() => closeInside !== null, 5000, 'execute called close');
    const cr = await withTimeout(closeInside, 5000, 'close promise');
    assert.deepEqual(cr, { status: 'closed' });
    assert.equal(s.closed, true);
    const subResult = await withTimeout(sub.result, 2000, 'turn settled after close');
    assert.ok(subResult.status === 'cancelled' || subResult.status === 'unknown');

    lateApprove.resolve(true);
    await delay(80);
    assert.deepEqual(await s.close(), { status: 'closed' });
  `);
  assert.equal(stats.decideCalls, 0, 'approver resolving after close never calls uat_v3_decide');
  assert.equal(stats.respondCalls, 0, 'tool execute returning after close() never calls uat_v3_respond');
  assert.equal(stats.closeCalls, 1, 'repeated close shares one native close');
  assert.equal(stats.allocs, 2);
  assert.equal(stats.frees, 2);
});

test('queue shim: unreferenced idle queue session is collected by FinalizationRegistry, waking blocked next_ex and closing natively', { skip }, async t => {
  if (typeof global.gc !== 'function') t.skip('requires --expose-gc');
  const { stats } = await runQueueShimChild('close-wakes-idle-reader', `
    import { existsSync } from 'node:fs';
    await (async () => {
      const s = await openAgentSession({ ...base, queue: true });
      assert.equal(s.closed, false);
    })();
    const statsPath = process.env.UAT_V3_SHIM_STATS;
    const end = Date.now() + 8000;
    while (!existsSync(statsPath) && Date.now() < end) {
      global.gc();
      await delay(30);
    }
    assert.ok(existsSync(statsPath), 'FinalizationRegistry disposer must close unreferenced queue session');
  `);
  assert.equal(stats.closeCalls, 1);
  assert.ok(stats.shutdownCalls >= 1, 'close path invoked uat_v3_shutdown to wake idle reader');
  assert.equal(stats.nextCalls, 0);
  assert.equal(stats.cancelCalls, 0);
});
