import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';
import test from 'node:test';
import { promisify } from 'node:util';
import { makeFixture, replyText, withTimeout } from './lib/v3-fixture.mjs';

const execFileAsync = promisify(execFile);
const distUrl = pathToFileURL(fileURLToPath(new URL('../dist/index.js', import.meta.url))).href;

async function runMockSessionChild(bodySource, { distOverride } = {}) {
  const targetUrl = distOverride || distUrl;
  const script = `
    import assert from 'node:assert/strict';
    import { createRequire } from 'node:module';
    const calls = { submit: [], command: [], decide: [], respond: [], close: 0 };
    let nextId = 1;
    let frameHandler = null;
    const handle = {
      submit(json) {
        const n = nextId++;
        const rec = { id: n, opId: String(n), json, parsed: JSON.parse(json) };
        calls.submit.push(rec);
        return { status: 'submitted', id: n, opId: String(n) };
      },
      command(json) {
        const n = nextId++;
        const rec = { id: n, opId: String(n), json, parsed: JSON.parse(json) };
        calls.command.push(rec);
        return { status: 'submitted', id: n, opId: String(n) };
      },
      decide(id, token, allow) {
        calls.decide.push({ id: String(id), allow });
        return 0;
      },
      respond(id, token, responseJson) {
        calls.respond.push({ id: String(id), responseJson, parsed: JSON.parse(responseJson) });
        return 0;
      },
      close() { calls.close++; return Promise.resolve({ status: 'closed' }); },
      closeStatus() { return 'closed'; },
      dispose() {},
    };
    createRequire(import.meta.url).extensions['.node'] = mod => {
      mod.exports = {
        openAgentSession: async (optionsJson, onFrame) => {
          frameHandler = onFrame;
          return { status: 'ok', sessionId: 'mock-session-id', session: handle };
        },
      };
    };
    const { openAgentSession } = await import(${JSON.stringify(targetUrl)});
    const base = { model: 'test', endpoint: 'http://127.0.0.1:9/v1', key: 'k', cwd: '/tmp', data: '/tmp' };
    const setNextId = n => { nextId = n; };
    const delay = ms => new Promise(r => setTimeout(r, ms));
    const settleTick = async () => { await new Promise(r => setImmediate(r)); await delay(12); };
    const emitRaw = obj => { frameHandler(obj); };
    ${bodySource}
  `;
  const { stdout, stderr } = await execFileAsync(process.execPath, ['--input-type=module', '-e', script], {
    timeout: 30000,
    maxBuffer: 8 * 1024 * 1024,
  });
  assert.equal(stderr, '', `unexpected stderr: ${stderr}`);
  return JSON.parse(stdout.trim());
}

test('P1-1: inputId cancel issued before unread ACCEPTED blocks queued hook, approval and callback and sends zero decide/respond', async () => {
  const out = await runMockSessionChild(`
    const s = await openAgentSession({
      ...base,
      queue: true,
      tools: ['lookup_ticket'],
      customTools: [{
        name: 'lookup_ticket',
        description: 'Lookup',
        parameters: { type: 'object', properties: { id: { type: 'integer' } } },
        execute() { globalThis.__execRan = (globalThis.__execRan || 0) + 1; return { ok: true, content: 'bad' }; },
      }],
      hooks: { beforeModel() { globalThis.__hookRan = (globalThis.__hookRan || 0) + 1; return true; } },
      approve() { globalThis.__apprRan = (globalThis.__apprRan || 0) + 1; return true; },
    });

    setNextId(11);
    const subH = s.submit('cancel target hook');
    const c1 = s.cancelTask({ inputId: '3' });
    const subA = s.submit('cancel target approval');
    const c2 = s.cancelTask({ inputId: '30' });
    const subC = s.submit('cancel target callback');
    const c3 = s.command({ op: 'cancel', inputId: '31' });

    emitRaw({ opId: subH.opId, inputId: '3', kind: 'accepted', status: 0, token: new Uint8Array(32), data: '{"input_id":"3","kind":"prompt"}' });
    emitRaw({ opId: subH.opId, inputId: '3', kind: 'hook', status: 0, token: new Uint8Array(32), data: '{"hook":"before_model","estimated_context":123,"attempt":1}' });
    emitRaw({ opId: subA.opId, inputId: '30', kind: 'accepted', status: 0, token: new Uint8Array(32), data: '{"input_id":"30","kind":"prompt"}' });
    emitRaw({ opId: subA.opId, inputId: '30', kind: 'approval', status: 0, token: new Uint8Array(32), data: '{"name":"write","arguments":{"path":"x"}}' });
    emitRaw({ opId: subC.opId, inputId: '31', kind: 'accepted', status: 0, token: new Uint8Array(32), data: '{"input_id":"31","kind":"prompt"}' });
    emitRaw({ opId: subC.opId, inputId: '31', kind: 'callback', status: 0, token: new Uint8Array(32), data: '{"name":"lookup_ticket","arguments":{"id":5}}' });
    await settleTick();

    const cancelCmds = calls.command.filter(c => c.parsed.op === 'cancel');
    assert.equal(cancelCmds.length, 3);
    for (const c of cancelCmds) {
      emitRaw({ opId: c.opId, inputId: '0', kind: 'result', status: 0, token: new Uint8Array(32), data: JSON.stringify({ input_id: c.parsed.input_id, absorbed_by: null }) });
    }
    const [res1, res2, res3] = await Promise.all([c1, c2, c3]);
    emitRaw({ opId: subH.opId, inputId: '3', kind: 'final', status: 3, token: new Uint8Array(32), data: '{"input_id":"3","state":"cancelled","status":3}' });
    emitRaw({ opId: subA.opId, inputId: '30', kind: 'final', status: 3, token: new Uint8Array(32), data: '{"input_id":"30","state":"cancelled","status":3}' });
    emitRaw({ opId: subC.opId, inputId: '31', kind: 'final', status: 3, token: new Uint8Array(32), data: '{"input_id":"31","state":"cancelled","status":3}' });
    const [rH, rA, rC] = await Promise.all([subH.result, subA.result, subC.result]);

    const closeRes = await s.close();
    process.stdout.write(JSON.stringify({
      hookRan: globalThis.__hookRan || 0,
      apprRan: globalThis.__apprRan || 0,
      execRan: globalThis.__execRan || 0,
      decideCalls: calls.decide,
      respondCalls: calls.respond,
      cancelReturns: [res1, res2, res3],
      turnStatuses: [rH.status, rA.status, rC.status],
      closeRes,
    }));
  `);

  assert.equal(out.hookRan, 0);
  assert.equal(out.apprRan, 0);
  assert.equal(out.execRan, 0);
  assert.deepEqual(out.decideCalls, [], 'zero decide FFI calls for pre-binding cancelled ops');
  assert.deepEqual(out.respondCalls, [], 'zero respond FFI calls for pre-binding cancelled ops');
  assert.deepEqual(out.turnStatuses, ['cancelled', 'cancelled', 'cancelled']);
  assert.deepEqual(out.closeRes, { status: 'closed' });
});

test('P1-1 (exact reviewer script shape) and neighbor isolation: other task hook runs with signal not aborted', async () => {
  const out = await runMockSessionChild(`
    const seen = [];
    const s = await openAgentSession({
      ...base,
      queue: true,
      hooks: {
        beforeModel(e, c) {
          seen.push({ inputId: e.inputId, opId: e.opId, aborted: c.signal.aborted });
          return true;
        },
      },
    });
    setNextId(1);
    const main = s.submit('main');
    const child = s.submit('adjust', { mode: 'steer', outputSchema: { type: 'null' } });
    const emitT = (opId, inputId, kind, data, status = 0) => emitRaw({ opId, inputId, kind, data, status, token: new Uint8Array(32).fill(7) });
    emitT('1', '1', 'accepted', '{"input_id":"1","kind":"prompt"}');
    emitT('2', '2', 'accepted', '{"input_id":"2","kind":"steer"}');
    emitT('1', '1', 'final', '{"input_id":"1","state":"completed","status":0,"text":"done","absorbed_by":null}');
    emitT('2', '2', 'final', '{"input_id":"2","state":"completed","status":0,"text":"done","absorbed_by":"1"}');
    const mr = await main.result;
    const cr0 = await child.result;

    setNextId(3);
    const next = s.submit('third');
    assert.equal(next.opId, '3');
    const cancel = s.cancelTask({ inputId: '3' });
    emitT('3', '3', 'accepted', '{"kind":"prompt","input_id":"3"}');
    emitT('3', '3', 'hook', '{"hook":"before_model","estimated_context":123,"attempt":1}');
    await flushOnce();
    emitT('4', '0', 'result', '{"input_id":"3","absorbed_by":null}');
    const cancelRes = await cancel;
    emitT('3', '3', 'final', '{"state":"cancelled","input_id":"3","status":3}', 3);
    const last = s.submit('last');
    emitT('5', '4', 'accepted', '{"input_id":"4","kind":"prompt"}');
    emitT('5', '4', 'hook', '{"hook":"before_model","estimated_context":50,"attempt":1}');
    await settleTick();
    emitT('5', '4', 'final', '{"input_id":"4","state":"completed","status":0,"text":"last-ok","absorbed_by":null}');
    const lastRes = await last.result;
    const closeRes = await s.close();
    process.stdout.write(JSON.stringify({ seen, mainStatus: mr.status, nextCancelRes: cancelRes, lastStatus: lastRes.status, lastText: lastRes.text, decideCount: calls.decide.length, decideIds: calls.decide.map(d => d.id), closeRes }));

    function flushOnce() { return new Promise(r => setImmediate(r)); }
  `);
  assert.equal(out.mainStatus, 'completed');
  assert.deepEqual(out.seen, [{ inputId: '4', opId: '5', aborted: false }], 'only neighbor last task hook ran, with signal not aborted');
  assert.deepEqual(out.decideIds, ['5']);
  assert.equal(out.nextCancelRes.inputId, '3');
  assert.equal(out.lastStatus, 'completed');
  assert.equal(out.lastText, 'last-ok');
  assert.deepEqual(out.closeRes, { status: 'closed' });
});

test('P1-2: lossy numbers rejected before approve and before callback in BOTH default and queue modes (nested, negative, normal, strings)', async () => {
  const out = await runMockSessionChild(`
    const all = [];
    for (const queue of [false, true]) {
      const approvals = [];
      const executes = [];
      const s = await openAgentSession({
        ...base,
        queue,
        tools: ['lookup_ticket'],
        customTools: [{
          name: 'lookup_ticket',
          description: 'Lookup',
          parameters: { type: 'object', properties: { id: { type: 'integer' } } },
          execute(args) {
            executes.push(args);
            return { ok: true, content: 'exec-ok' };
          },
        }],
        approve(r) {
          approvals.push(r.arguments);
          return r.arguments.id === 9007199254740992 || r.arguments.allow === true;
        },
      });

      const cases = [
        { label: 'review exact 2^53+1', argsRaw: '{"id":9007199254740993}', lossy: true },
        { label: 'negative unsafe', argsRaw: '{"id":-9007199254740993}', lossy: true },
        { label: 'nested object and array', argsRaw: '{"wrap":{"list":[1,-2,{"deep":9007199254740993}],"s":"9007199254740993"}}', lossy: true },
        { label: '2^53 itself unsafe integer', argsRaw: '{"id":9007199254740992}', lossy: true },
        { label: 'u64 max rounded by Number', argsRaw: '{"id":18446744073709551615}', lossy: true },
        { label: 'exponent overflow to Infinity', argsRaw: '{"id":1e400}', lossy: true },
        { label: 'scientific notation lossy integer', argsRaw: '{"id":9.007199254740993e15}', lossy: true },
        { label: 'negative overflow -1e400', argsRaw: '{"id":-1e400}', lossy: true },
        { label: 'safe string digits and keys decoy', argsRaw: '{"allow":true,"id":"9007199254740993","negStr":"-9007199254740993","note":"9007199254740993","9007199254740993":"k"}', lossy: false },
        { label: 'normal numbers and safe limits', argsRaw: '{"allow":true,"id":42,"neg":-42,"maxSafe":9007199254740991,"minSafe":-9007199254740991,"dec":3.25,"small":0.1,"arr":[-5,0,1e3]}', lossy: false },
      ];

      for (let idx = 0; idx < cases.length; idx++) {
        const tc = cases[idx];
        const data = '{"name":"lookup_ticket","arguments":' + tc.argsRaw + '}';
        const durableId = String(9000 + idx);

        // A: APPROVAL path
        {
          const apprBefore = approvals.length;
          const execBefore = executes.length;
          const decideBefore = calls.decide.length;
          const respondBefore = calls.respond.length;
          const sub = s.submit('approval-case');
          if (!queue) {
            emitRaw({ kind: 'approval', inputId: sub.id, status: 0, data, token: new Uint8Array(32) });
          } else {
            emitRaw({ kind: 'accepted', opId: sub.opId, inputId: durableId, status: 0, data: '{"input_id":"' + durableId + '","kind":"prompt"}', token: new Uint8Array(32) });
            emitRaw({ kind: 'approval', opId: sub.opId, inputId: durableId, status: 0, data, token: new Uint8Array(32) });
          }
          await settleTick();
          const apprDelta = approvals.length - apprBefore;
          const execDelta = executes.length - execBefore;
          const decideDelta = calls.decide.slice(decideBefore);
          const respondDelta = calls.respond.slice(respondBefore);
          assert.equal(apprDelta, tc.lossy ? 0 : 1, (queue ? 'queue' : 'default') + '/approval/' + tc.label);
          assert.equal(execDelta, 0);
          assert.equal(decideDelta.length, 1);
          assert.equal(decideDelta[0].allow, tc.lossy ? false : true);
          assert.equal(respondDelta.length, 0);
          all.push({ queue, kind: 'approval', label: tc.label, ok: true });
          if (!queue) {
            emitRaw({ kind: 'final', inputId: sub.id, status: 0, text: 'done' });
          } else {
            emitRaw({ kind: 'final', opId: sub.opId, inputId: durableId, status: 0, data: '{"input_id":"' + durableId + '","state":"completed","status":0,"text":"done"}' });
          }
          const r = await sub.result;
          assert.equal(r.status, 'completed');
        }

        // B: CALLBACK path
        {
          const apprBefore = approvals.length;
          const execBefore = executes.length;
          const decideBefore = calls.decide.length;
          const respondBefore = calls.respond.length;
          const sub = s.submit('callback-case');
          if (!queue) {
            emitRaw({ kind: 'callback', inputId: sub.id, status: 0, data, token: new Uint8Array(32) });
          } else {
            emitRaw({ kind: 'accepted', opId: sub.opId, inputId: durableId, status: 0, data: '{"input_id":"' + durableId + '","kind":"prompt"}', token: new Uint8Array(32) });
            emitRaw({ kind: 'callback', opId: sub.opId, inputId: durableId, status: 0, data, token: new Uint8Array(32) });
          }
          await settleTick();
          const apprDelta = approvals.length - apprBefore;
          const execDelta = executes.length - execBefore;
          const decideDelta = calls.decide.slice(decideBefore);
          const respondDelta = calls.respond.slice(respondBefore);
          assert.equal(apprDelta, 0);
          assert.equal(execDelta, tc.lossy ? 0 : 1, (queue ? 'queue' : 'default') + '/callback/' + tc.label);
          assert.equal(decideDelta.length, 0);
          assert.equal(respondDelta.length, 1);
          assert.equal(respondDelta[0].parsed.ok, tc.lossy ? false : true);
          if (!tc.lossy) {
            const got = executes[executes.length - 1];
            if (tc.label.startsWith('safe string')) {
              assert.equal(got.id, '9007199254740993');
              assert.equal(got.negStr, '-9007199254740993');
              assert.equal(got['9007199254740993'], 'k');
            } else {
              assert.equal(got.maxSafe, 9007199254740991);
              assert.equal(got.minSafe, -9007199254740991);
              assert.equal(got.neg, -42);
              assert.equal(got.dec, 3.25);
              assert.equal(got.small, 0.1);
              assert.deepEqual(got.arr, [-5, 0, 1000]);
            }
          }
          all.push({ queue, kind: 'callback', label: tc.label, ok: true });
          if (!queue) {
            emitRaw({ kind: 'final', inputId: sub.id, status: 0, text: 'done-cb' });
          } else {
            emitRaw({ kind: 'final', opId: sub.opId, inputId: durableId, status: 0, data: '{"input_id":"' + durableId + '","state":"completed","status":0,"text":"done-cb"}' });
          }
          const r = await sub.result;
          assert.equal(r.status, 'completed');
        }
      }
      await s.close();
    }
    process.stdout.write(JSON.stringify(all));
  `);
  assert.equal(out.length, 40);
  assert.ok(out.every(r => r.ok));
});

test('P2-3: absorbed steer decodes by ledger structured flag (forward plain text and reverse structured), fallback when field missing', async () => {
  const out = await runMockSessionChild(`
    const s = await openAgentSession({ ...base, queue: true });
    let seq = 1;
    async function pair(optsMain, optsSteer, mainRecExtra, steerRecExtra, mainText, steerText) {
      const main = s.submit('main prompt', optsMain);
      const child = s.submit('steer prompt', { mode: 'steer', ...optsSteer });
      const mId = String(seq++);
      const cId = String(seq++);
      const emitF = (opId, iid, rec) => emitRaw({
        kind: 'final', opId, inputId: iid, status: 0, token: new Uint8Array(32),
        data: JSON.stringify({ input_id: iid, state: 'completed', status: 0, text: rec.text, absorbed_by: rec.absorbed_by, output_schema: rec.output_schema, ...(rec.extra || {}) }),
      });
      emitRaw({ kind: 'accepted', opId: main.opId, inputId: mId, status: 0, data: '{"input_id":"' + mId + '","kind":"prompt"}', token: new Uint8Array(32) });
      emitRaw({ kind: 'accepted', opId: child.opId, inputId: cId, status: 0, data: '{"input_id":"' + cId + '","kind":"steer"}', token: new Uint8Array(32) });
      emitF(main.opId, mId, { text: mainText, absorbed_by: null, output_schema: optsMain?.outputSchema ?? null, extra: mainRecExtra });
      emitF(child.opId, cId, { text: steerText, absorbed_by: mId, output_schema: optsSteer?.outputSchema ?? null, extra: steerRecExtra });
      const [mr, cr] = await Promise.all([main.result, child.result]);
      return { mr, cr, mId, cId };
    }

    // 1. Forward: main plain text 'done' (no schema), steer submitted with {type:'null'} schema. Ledger structured:false on both.
    const p1 = await pair({}, { outputSchema: { type: 'null' } }, { structured: false }, { structured: false }, 'done', 'done');

    // 2. Reverse A: main has object schema, steer has NO outputSchema of its own (steer turn.structured false), ledger structured:true on both.
    const p2 = await pair(
      { outputSchema: { type: 'object' } }, {},
      { structured: true }, { structured: true },
      '{"ok":true}', '{"ok":true}',
    );

    // 3. Reverse B: task.structured true with unparseable text still maps invalid_output per schema applicability.
    const p3 = await pair({}, { outputSchema: { type: 'null' } }, { structured: true }, { structured: true }, '{"v":1}', 'plain-not-json');

    // 4. Fallback when native record omits structured field: falls back to turn.structured.
    const p4 = await pair(
      { outputSchema: { type: 'object' } }, { outputSchema: { type: 'object' } },
      {}, {},
      '{"fallback":7}', '{"fallback":7}',
    );

    const cr = await s.close();
    process.stdout.write(JSON.stringify({ p1, p2, p3, p4, cr }));
  `);

  assert.equal(out.p1.mr.status, 'completed');
  assert.equal(out.p1.mr.text, 'done');
  assert.equal(out.p1.cr.status, 'completed');
  assert.equal(out.p1.cr.text, 'done');
  assert.equal('value' in out.p1.cr, false, 'steer does not use its own {type:null} schema on absorbed main text');
  assert.equal(out.p1.cr.task.absorbed_by, out.p1.mr.inputId);

  assert.equal(out.p2.mr.status, 'completed');
  assert.deepEqual(out.p2.mr.value, { ok: true });
  assert.equal(out.p2.cr.status, 'completed');
  assert.deepEqual(out.p2.cr.value, { ok: true }, 'absorbed steer parses value because main schema structured:true');
  assert.equal(out.p2.cr.task.output_schema, null, 'steer ledger record keeps its own null output_schema yet still decodes as main');

  assert.equal(out.p3.cr.status, 'invalid_output');

  assert.equal(out.p4.cr.status, 'completed');
  assert.deepEqual(out.p4.cr.value, { fallback: 7 }, 'missing structured field falls back to turn.structured');
});

function sseRawToolArgs(res, toolName, rawArgsJson, callId = 'call-lossy-1') {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  res.write(`data: ${JSON.stringify({
    id: 'x', model: 'fixture',
    choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: callId, type: 'function', function: { name: toolName, arguments: rawArgsJson } }] }, finish_reason: null }],
  })}\n\n`);
  res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] })}\n\n`);
  res.end('data: [DONE]\n\n');
}

test('P1-2 on real bundled worker: exact wire integer 9007199254740993 rejected before approver and execute in both modes', async t => {
  const rawArgs = '{"id":9007199254740993}';
  for (const queue of [false, true]) {
    const f = await makeFixture(t, (req, res) => {
      const last = req.body.messages.at(-1);
      if (last && last.role === 'tool') return replyText(res, 'tool-denied-or-skipped');
      sseRawToolArgs(res, 'lookup_ticket', rawArgs);
    });
    const approvals = [];
    let executeCount = 0;
    const opts = {
      ...f.base,
      queue,
      tools: ['lookup_ticket'],
      customTools: [{
        name: 'lookup_ticket',
        description: 'Lookup',
        parameters: { type: 'object', properties: { id: { type: 'integer' } }, required: ['id'], additionalProperties: false },
        execute(args) { executeCount++; return { ok: true, content: 'wrong:' + args.id }; },
      }],
      approve(r) {
        approvals.push(r.arguments.id);
        return r.arguments.id === 9007199254740992;
      },
    };
    if (!queue) {
      const s = await f.open(opts);
      const r = await withTimeout(s.run('lookup'), 8000, 'default real worker turn');
      assert.equal(r.status, 'completed');
      assert.deepEqual(approvals, []);
      assert.equal(executeCount, 0);
      await s.close();
    } else {
      const s = await f.open(opts);
      const r = await withTimeout(s.run('lookup'), 8000, 'queue real worker turn');
      assert.equal(r.status, 'completed');
      assert.deepEqual(approvals, []);
      assert.equal(executeCount, 0);
      await s.close();
    }
  }
});

