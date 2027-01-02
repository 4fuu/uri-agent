import assert from 'node:assert/strict';
import test from 'node:test';
import { startAgentTurn } from '@4fu/uat-sdk';
import { makeFixture, replyText, replyTool } from './lib/v3-fixture.mjs';
import { runShimChild } from './lib/v3-shim-runner.mjs';

const skip = process.platform !== 'linux';

test('JS stream queue boundary: when waiting for stream.result before iterating, gap.after equals last enqueued sequence and never exceeds undelivered ones', { skip }, async () => {
  // Paced shim sends 320 persisted updates with 400us spacing so C++ TSFN backlog never coalesces them.
  // Precondition asserts onEvent observer received all 320, proving drops happen ONLY in JS stream queue.
  const { stdout, stats } = await runShimChild('paced-persisted', `
    let observerUpdates = 0;
    const s = await openAgentSession({ ...base, onEvent: ev => {
      if (ev.type === 'update') observerUpdates++;
    } });
    const stream = s.stream('paced', { approve: () => true });
    const r = await stream.result; // do not start iterating until producer finished
    assert.equal(observerUpdates, 320, 'C++ must deliver all paced updates to JS for this JS-queue-only test');

    const yielded = [];
    for await (const ev of stream) yielded.push(ev);
    await s.close();
    process.stdout.write(JSON.stringify({ yielded, r }));
  `, { extraEnv: { UAT_V3_SHIM_PACE_COUNT: '320', UAT_V3_SHIM_DELAY_US: '400' } });

  const { yielded, r } = JSON.parse(stdout);
  assert.equal(r.status, 'completed');
  assert.equal(r.text, 'paced-done');
  assert.equal(yielded.at(-1).type, 'final');

  let maxSeqDeliveredBefore = 0;
  let gapCount = 0;
  for (const ev of yielded) {
    if (ev.type === 'final') continue;
    assert.equal(ev.type, 'update');
    if (ev.update.update === 'persisted') {
      assert.ok(ev.update.event.sequence <= 256, `persisted sequence beyond initial 256 queue capacity leaked unexpectedly: ${ev.update.event.sequence}`);
      maxSeqDeliveredBefore = Math.max(maxSeqDeliveredBefore, ev.update.event.sequence);
    } else if (ev.update.update === 'gap') {
      gapCount++;
      assert.ok(ev.update.after <= maxSeqDeliveredBefore,
        `gap.after (${ev.update.after}) exceeded last delivered persisted sequence (${maxSeqDeliveredBefore})`);
    }
  }
  assert.ok(gapCount >= 1, 'expected coalesced gap for overflow beyond 256');
  const firstGap = yielded.find(e => e.type === 'update' && e.update.update === 'gap');
  assert.equal(firstGap.update.after, 256, 'after first 256 enqueued, coalesced gap.after must be 256, not 257');
  assert.ok(yielded.length < 400, 'bounded stream yielded fewer updates than 320');
  assert.equal(stats.allocs, 321);
  assert.equal(stats.frees, 321);
});

test('JS stream queue boundary: first persisted event (seq=10) dropped behind full transient queue never advances gap.after past 0', { skip }, async () => {
  const { stdout } = await runShimChild('transients-then-persisted', `
    let observerSawPersisted10 = false;
    const s = await openAgentSession({ ...base, onEvent: ev => {
      if (ev.type === 'update' && ev.update.update === 'persisted' && ev.update.event.sequence === 10) observerSawPersisted10 = true;
    } });
    const stream = s.stream('go');
    const r = await stream.result; // consumer has not pulled from local queue yet
    assert.equal(observerSawPersisted10, true, 'precondition: seq=10 reached JS observer so only local stream queue dropped it');

    const yielded = [];
    for await (const ev of stream) yielded.push(ev);
    await s.close();
    process.stdout.write(JSON.stringify({ yielded, saw10: observerSawPersisted10 }));
  `, { extraEnv: { UAT_V3_SHIM_TRANSIENTS: '300', UAT_V3_SHIM_DELAY_US: '400' } });

  const { yielded, saw10 } = JSON.parse(stdout);
  assert.equal(saw10, true);
  let maxSeqDelivered = 0;
  let gapSeen = false;
  for (const ev of yielded) {
    if (ev.type !== 'update') continue;
    if (ev.update.update === 'persisted') maxSeqDelivered = Math.max(maxSeqDelivered, ev.update.event.sequence);
    if (ev.update.update === 'gap') {
      gapSeen = true;
      assert.ok(ev.update.after <= maxSeqDelivered, `gap.after ${ev.update.after} exceeded delivered max seq ${maxSeqDelivered}`);
      assert.notEqual(ev.update.after, 10, 'gap.after must not skip over dropped undelivered persisted seq 10');
    }
  }
  assert.equal(gapSeen, true);
});

for (const mode of ['sync-signal-abort', 'sync-submission-cancel', 'microtask-abort', 'per-run-onEvent-abort']) {
  test(`cancellation before microtask executes execute handler (${mode}) never invokes execute`, { skip }, async () => {
    const { stdout, stats } = await runShimChild('callback-flow', `
      const tool = {
        name: 'lookup_ticket',
        description: 'Lookup ticket',
        parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
        execute: () => { handlerCalls++; return { ok: true, content: 'should never run' }; },
      };
      let handlerCalls = 0;
      const mode = ${JSON.stringify(mode)};
      const ac = new AbortController();
      let sub = null;
      const onCb = ev => {
        if (ev.type !== 'callback') return;
        if (mode === 'sync-signal-abort') ac.abort();
        else if (mode === 'sync-submission-cancel') sub.cancel();
        else if (mode === 'microtask-abort') queueMicrotask(() => ac.abort());
        else if (mode === 'per-run-onEvent-abort') ac.abort();
      };
      const s = await openAgentSession({
        ...base,
        customTools: [tool],
        tools: ['lookup_ticket'],
        approve: () => true,
        onEvent: ev => { if (mode !== 'per-run-onEvent-abort') onCb(ev); },
      });
      sub = s.submit('go', { signal: ac.signal, onEvent: ev => { if (mode === 'per-run-onEvent-abort') onCb(ev); } });
      const r = await sub.result;
      assert.equal(r.status, 'cancelled', 'turn outcome should be cancelled: ' + JSON.stringify(r));
      assert.equal(handlerCalls, 0, 'execute must NOT be called after cancellation before microtask');
      assert.deepEqual(await s.close(), { status: 'closed' });
      process.stdout.write(JSON.stringify({ handlerCalls }));
    `);
    assert.deepEqual(JSON.parse(stdout), { handlerCalls: 0 });
    assert.equal(stats.respondCalls, 0, 'no respond sent for cancelled callback');
  });
}

test('cancellation in approval onEvent before microtask also skips user approver callback', { skip }, async () => {
  const { stats } = await runShimChild('gap', `
    const ac = new AbortController();
    let approveCalls = 0;
    const s = await openAgentSession({
      ...base,
      onEvent: ev => { if (ev.type === 'approval') ac.abort(); },
    });
    const t = s.submit('go', {
      signal: ac.signal,
      approve: () => { approveCalls++; return true; },
    });
    const r = await t.result;
    assert.equal(r.status, 'cancelled');
    assert.equal(approveCalls, 0, 'approve must not run after cancel in observer');
    assert.deepEqual(await s.close(), { status: 'closed' });
  `);
  assert.equal(stats.decideCalls, 0, 'no decide sent after cancellation');
});

test('real worker: onEvent callback synchronously ac.abort() on callback yields cancelled and zero execute calls', async t => {
  const f = await makeFixture(t, (req, res) => {
    if (req.body.messages.some(m => m.role === 'tool')) replyText(res, 'unexpected tool result');
    else replyTool(res, 'lookup_ticket', { id: 7 }, 'cb-real-1');
  });
  let handlerCalls = 0;
  const ac = new AbortController();
  const s = await f.open({
    customTools: [{
      name: 'lookup_ticket',
      description: 'Lookup ticket',
      parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
      execute: () => { handlerCalls++; return { ok: true, content: 'ticket' }; },
    }],
    tools: ['lookup_ticket'],
    approve: () => true,
    onEvent: ev => { if (ev.type === 'callback') ac.abort(); },
  });
  const sub = s.submit('go', { signal: ac.signal });
  const r = await sub.result;
  assert.equal(r.status, 'cancelled');
  assert.equal(handlerCalls, 0);
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('final observer mutation of e.result.text cannot change returned result (real worker and stream)', async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'done'));

  // Per-call and session observers both try to overwrite e.result.text; neither affects returned result.
  let sawMutatedValue = null;
  const r1 = await startAgentTurn({
    ...f.base,
    prompt: 'one',
    onEvent: e => {
      if (e.type === 'final') e.result.text = 'changed';
    },
  });
  assert.deepEqual(r1, { id: 1, status: 'completed', text: 'done' });

  const s = await f.open({
    onEvent: e => { if (e.type === 'final') e.result.text = 'changed-by-session'; },
  });
  const sResult = await s.run('two', {
    onEvent: e => { if (e.type === 'final') sawMutatedValue = e.result.text; },
  });
  assert.equal(sResult.text, 'done');
  assert.equal(sawMutatedValue, 'done', 'per-run observer must receive its own unmodified result copy');

  const stream = s.stream('three');
  for await (const ev of stream) {
    if (ev.type === 'final') {
      try { ev.result.text = 'stream-changed'; } catch {}
    }
  }
  assert.equal((await stream.result).text, 'done');
  await s.close();
});
