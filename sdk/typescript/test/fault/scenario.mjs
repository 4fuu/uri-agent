// Child-process scenario driver for fault-injection.mjs. Prints one SCENARIO_RESULT line.
// Synchronizes via exact fault-event counts, named-thread exit and /proc worker state.
// Fixed sleeps are never used to decide that cleanup happened or a promise stayed pending.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { pathToFileURL } from 'node:url';

const [scenario, buildDir, prodDir] = process.argv.slice(2);
const require = createRequire(import.meta.url);
const isPreloadCase = scenario.startsWith('alloc-sweep-') || scenario === 'preload-size-fault';
const addon = isPreloadCase ? null : require(join(buildDir, 'dist', 'uat.node'));
const tsOpenSession = isPreloadCase ? null : (await import(pathToFileURL(join(buildDir, 'dist', 'index.js')).href)).openSession;
const prodTs = isPreloadCase ? await import(pathToFileURL(join(prodDir, 'dist', 'index.js')).href) : null;
const eventFile = process.env.UAT_FAULT_EVENT_FILE;
let details = {};

function sendSse(res, content) {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content }, finish_reason: null }] })}\n\n`);
  res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] })}\n\n`);
  res.end('data: [DONE]\n\n');
}

const root = mkdtempSync(join(tmpdir(), `uat-fi-${scenario}-`));
const cwd = join(root, 'work');
mkdirSync(cwd);
let replyCount = 0;
let requestsReceived = 0;
const heldRequests = [];
const server = createServer(async (req, res) => {
  requestsReceived++;
  let body = '';
  for await (const chunk of req) body += chunk;
  const messages = JSON.parse(body).messages;
  const lastText = JSON.stringify(messages.at(-1).content);
  if (lastText.includes('hold-gated')) {
    heldRequests.push(res); // held open until releaseGate() writes the response
    return;
  }
  if (lastText.includes('big')) {
    sendSse(res, 'B'.repeat(1024 * 1024));
    return;
  }
  sendSse(res, `ans:${++replyCount}`);
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
const endpoint = `http://127.0.0.1:${server.address().port}/v1`;
const baseData = join(root, 'data');

function releaseGate() {
  const res = heldRequests.shift();
  assert.ok(res, 'expected a held provider request to release');
  sendSse(res, `ans:${++replyCount}`);
}

let tsfnSerial = 1, makeSerial = 1;
const setTsfnBudget = n => {
  process.env.UAT_FAULT_TSFN_BUDGET = String(n);
  process.env.UAT_FAULT_TSFN_CFG = String(++tsfnSerial);
};
const setMakeBudget = n => {
  process.env.UAT_FAULT_MAKE_TSFN_BUDGET = String(n);
  process.env.UAT_FAULT_MAKE_TSFN_CFG = String(++makeSerial);
};
const clearFaultEnv = () => {
  for (const k of ['UAT_FAULT_TSFN_BUDGET', 'UAT_FAULT_MAKE_TSFN_BUDGET', 'UAT_FAULT_OBJ_BUDGET']) {
    process.env[k] = '0';
  }
  process.env.UAT_FAULT_OBJ_FAIL_AT = '0';
  process.env.UAT_FAULT_NEW_AT = '0';
  delete process.env.UAT_FAULT_THREAD_NAME;
  delete process.env.UAT_FAULT_NEW_SIZE;
};
clearFaultEnv();

function workerProcs(wantZombie) {
  const out = [];
  for (const e of readdirSync('/proc')) {
    if (!/^\d+$/.test(e)) continue;
    try {
      const st = readFileSync(`/proc/${e}/status`, 'utf8');
      const ppid = Number(st.match(/^PPid:\s+(\d+)/m)?.[1]);
      if (ppid !== process.pid) continue;
      const name = st.match(/^Name:\s+(.+)$/m)?.[1]?.trim();
      if (name !== 'uat-worker') continue;
      const isZ = /^State:\s+Z/m.test(st);
      if (isZ === wantZombie) out.push(Number(e));
    } catch {}
  }
  return out;
}
const allWorkersGone = () => workerProcs(false).length === 0 && workerProcs(true).length === 0;

function namedThreadCount(name) {
  let count = 0;
  for (const tid of readdirSync('/proc/self/task')) {
    try {
      if (readFileSync(`/proc/self/task/${tid}/comm`, 'utf8').trim() === name) count++;
    } catch {}
  }
  return count;
}

function faultCounts() {
  const counts = { queued: 0, free_big: 0, tsfn_fail: 0, make_tsfn_fail: 0, obj_call: 0, obj_fail: 0, new_fail: 0 };
  if (eventFile && existsSync(eventFile)) {
    for (const line of readFileSync(eventFile, 'utf8').split('\n')) {
      if (Object.hasOwn(counts, line)) counts[line]++;
    }
  }
  return counts;
}

const sleep = ms => new Promise(r => setTimeout(r, ms));
async function waitFor(cond, timeoutMs, label) {
  const deadline = Date.now() + timeoutMs;
  while (true) {
    if (cond()) return;
    if (Date.now() >= deadline) {
      throw new Error(`condition timed out after ${timeoutMs}ms: ${label}; workers=${JSON.stringify(workerProcs(false))}, zombies=${JSON.stringify(workerProcs(true))}, faults=${JSON.stringify(faultCounts())}`);
    }
    await sleep(15); // poll interval between condition checks only; never a settle assumption
  }
}
const gcSettle = async () => {
  for (let i = 0; i < 3; i++) {
    if (global.gc) global.gc();
    await new Promise(r => setImmediate(r));
  }
};

function withTimeout(promise, ms = 5000) {
  let timer;
  return Promise.race([
    Promise.resolve(promise),
    new Promise(r => { timer = setTimeout(() => r('__TIMEOUT__'), ms); }),
  ]).finally(() => clearTimeout(timer));
}
async function mustSettle(promise, ms = 8000) {
  const r = await withTimeout(promise, ms);
  assert.notEqual(r, '__TIMEOUT__', 'promise did not settle within timeout');
  return r;
}
const rssMb = () => Number(readFileSync('/proc/self/status', 'utf8').match(/^VmRSS:\s+(\d+)/m)[1]) / 1024;
const openNative = (data = baseData) => mustSettle(addon.openSession('fixture', endpoint, 'k', cwd, data, null, false));
const openCleanNative = async (data = baseData) => {
  const r = await openNative(data);
  assert.equal(r.status, 'ok', `native open failed: ${JSON.stringify(r)}`);
  return r.session;
};
const openTsOpts = (data = baseData) => ({ model: 'fixture', endpoint, key: 'k', cwd, data });

const openHandles = [];
const track = s => { openHandles.push(s); return s; };

try {
  if (scenario === 'tsfn-retry-open') {
    const before = faultCounts().tsfn_fail;
    setTsfnBudget(1);
    const r = await mustSettle(addon.openSession('fixture', endpoint, 'k', cwd, baseData, null, false));
    assert.equal(r.status, 'ok');
    assert.equal(faultCounts().tsfn_fail - before, 1, 'expected exactly one injected tsfn delivery failure');
    const turn = r.session.submit('go');
    assert.equal(turn.status, 'submitted');
    assert.deepEqual(await mustSettle(turn.result), { id: 1, status: 'completed', text: 'ans:1' });
    assert.deepEqual(await mustSettle(r.session.close()), { status: 'closed' });
  } else if (scenario === 'tsfn-retry-wait') {
    const s = await openCleanNative();
    const before = faultCounts().tsfn_fail;
    setTsfnBudget(1);
    const t = s.submit('go');
    assert.deepEqual(await mustSettle(t.result), { id: 1, status: 'completed', text: 'ans:1' });
    assert.equal(faultCounts().tsfn_fail - before, 1);
    setTsfnBudget(0);
    assert.deepEqual(await mustSettle(s.close()), { status: 'closed' });
  } else if (scenario === 'tsfn-retry-close') {
    const s = await openCleanNative();
    const before = faultCounts().tsfn_fail;
    setTsfnBudget(1);
    const [r1, r2] = await mustSettle(Promise.all([s.close(), s.close()]));
    assert.deepEqual(r1, { status: 'closed' });
    assert.deepEqual(r2, { status: 'closed' });
    assert.equal(faultCounts().tsfn_fail - before, 1);
    setTsfnBudget(0);
    assert.deepEqual(await mustSettle(s.close()), { status: 'closed' });
  } else if (scenario === 'tsfn-persistent-open') {
    setTsfnBudget(100000);
    const faultData = join(root, 'fault-data');
    const before = faultCounts().tsfn_fail;
    let observed = 'pending';
    const p = addon.openSession('fixture', endpoint, 'k', cwd, faultData, null, false);
    void p.then(v => { observed = 'settled:' + v.status; }, () => { observed = 'rejected'; });

    // Bounded condition polling, not a fixed sleep: wait for both failed attempts AND thread/worker exit.
    await waitFor(() => faultCounts().tsfn_fail - before >= 2, 30000, 'two failed open delivery attempts');
    await waitFor(() => namedThreadCount('uat-open') === 0 && allWorkersGone(), 30000, 'open thread exited and worker reaped');
    // Both napi_call_threadsafe_function calls returned failure, so nothing is queued; callback can never run.
    assert.equal(observed, 'pending');

    setTsfnBudget(0);
    const s = track(await mustSettle(tsOpenSession(openTsOpts(faultData))));
    assert.deepEqual(await mustSettle(s.run('after fault')), { id: 1, status: 'completed', text: 'ans:1' });
    assert.deepEqual(await mustSettle(s.close()), { status: 'closed' });
  } else if (scenario === 'tsfn-persistent-close') {
    const s = await tsOpenSession(openTsOpts());
    setTsfnBudget(100000);
    const before = faultCounts().tsfn_fail;
    const closing = s.close();
    assert.equal(s.close(), closing);

    await waitFor(() => faultCounts().tsfn_fail - before >= 2, 30000, 'two failed close delivery attempts');
    await waitFor(() => namedThreadCount('uat-close') === 0 && allWorkersGone(), 30000, 'close thread exited after FailCloseOffThread and worker reaped');
    setTsfnBudget(0);
    assert.equal(s.close(), closing);
    assert.deepEqual(await mustSettle(closing), { status: 'closed' });
    assert.equal(s.close(), closing);
  } else if (scenario === 'queued-wait') {
    const s = await tsOpenSession(openTsOpts());
    const turn = s.submit('hold-gated');
    await waitFor(() => heldRequests.length === 1, 10000, 'held request');
    releaseGate();
    // Keep JS inside this callback until both open and wait were enqueued.
    const deadline = Date.now() + 10000;
    while (faultCounts().queued < 2) {
      assert.ok(Date.now() < deadline, 'wait not queued');
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5);
    }
    assert.deepEqual(s.submit('premature'), { status: 'busy' });
    assert.equal((await mustSettle(turn.result)).status, 'completed');
    assert.equal((await mustSettle(s.run('next'))).id, 2);
    assert.deepEqual(await mustSettle(s.close()), { status: 'closed' });
  } else if (scenario.startsWith('wait-')) {
    const s = await tsOpenSession(openTsOpts());
    if (scenario === 'wait-persistent') setTsfnBudget(2);
    if (scenario === 'wait-closing') process.env.UAT_FAULT_CLOSING = '1';
    if (scenario === 'wait-null-env') process.env.UAT_FAULT_NULL_ENV = '1';
    assert.equal(s.submit('big').status, 'submitted');
    await waitFor(() => faultCounts().free_big === 1 && namedThreadCount('uat-wait') === 0, 15000, 'wait buffer released');
    delete process.env.UAT_FAULT_CLOSING;
    delete process.env.UAT_FAULT_NULL_ENV;
    assert.deepEqual(s.submit('after loss'), { status: 'unknown' });
    assert.deepEqual(await mustSettle(s.close()), { status: 'unknown' });
    assert.equal(requestsReceived, 1);
  } else if (scenario === 'close-setup-loss') {
    const s = await tsOpenSession(openTsOpts());
    process.env.UAT_FAULT_OBJ_CFG = '1';
    process.env.UAT_FAULT_OBJ_BUDGET = '2';
    const first = s.close();
    process.env.UAT_FAULT_OBJ_BUDGET = '0';
    process.env.UAT_FAULT_OBJ_CFG = '0';
    assert.equal(faultCounts().obj_fail, 2);
    assert.deepEqual(s.submit('closed'), { status: 'invalid' });
    await sleep(20);
    const retry = s.close();
    assert.notEqual(first, retry);
    assert.equal(s.close(), retry);
    assert.deepEqual(await mustSettle(Promise.all([first, retry])), [{ status: 'failed' }, { status: 'closed' }]);
    assert.equal(s.close(), retry);
  } else if (scenario === 'make-tsfn-failures') {
    // A. Close-time MakeDispatcher failure resolves failed (session not poisoned) and permits retry close.
    const sA = track(await tsOpenSession(openTsOpts(join(root, 'a'))));
    const mfA = faultCounts().make_tsfn_fail;
    setMakeBudget(1);
    const failed = sA.close();
    assert.deepEqual(await mustSettle(failed), { status: 'failed' });
    assert.equal(sA.closed, true);
    assert.deepEqual(sA.submit('after close'), { status: 'invalid' });
    assert.deepEqual(await sA.run('after close'), { id: null, status: 'invalid' });
    assert.equal(faultCounts().make_tsfn_fail - mfA, 1);
    setMakeBudget(0);
    const retry = sA.close();
    assert.notEqual(retry, failed);
    assert.deepEqual(await mustSettle(retry), { status: 'closed' });
    assert.equal(sA.close(), retry);

    // B. Submit-time MakeDispatcher failure resolves unknown AND poisons the session.
    const sB = track(await mustSettle(tsOpenSession(openTsOpts(join(root, 'b')))));
    const mfB = faultCounts().make_tsfn_fail;
    setMakeBudget(1);
    const t = sB.submit('go');
    assert.equal(t.status, 'submitted');
    assert.deepEqual(await mustSettle(t.result), { id: 1, status: 'unknown' });
    assert.equal(faultCounts().make_tsfn_fail - mfB, 1);
    setMakeBudget(0);
    const reqAfterUnknown = requestsReceived;
    assert.deepEqual(sB.submit('retry after unknown'), { status: 'unknown' });
    assert.deepEqual(await mustSettle(sB.run('run after unknown')), { id: null, status: 'unknown' });
    assert.equal(requestsReceived, reqAfterUnknown, 'poisoned session sent another provider request');
    assert.deepEqual(await mustSettle(sB.close()), { status: 'unknown' });
    assert.deepEqual(await mustSettle(sB.close()), { status: 'unknown' });
    await waitFor(allWorkersGone, 20000, 'poisoned close worker reaped');

    // C. Open-time MakeDispatcher failure resolves native open {status:'failed'} with no worker spawned.
    setMakeBudget(1);
    const mfC = faultCounts().make_tsfn_fail;
    assert.deepEqual(await mustSettle(openNative(join(root, 'c'))), { status: 'failed' });
    assert.equal(faultCounts().make_tsfn_fail - mfC, 1);
    assert.deepEqual(workerProcs(false), []);
    setMakeBudget(0);
    const sC = track(await openCleanNative(join(root, 'c')));
    assert.deepEqual(await mustSettle(sC.close()), { status: 'closed' });
    details = { makeTsfnFailures: faultCounts().make_tsfn_fail, unknownPoisonedOnMakeTsfn: true };
  } else if (scenario === 'obj-fail-fallback') {
    // A. Gated turn rendezvous: provider holds reply until exact result-object allocation failure is armed.
    const dataA = join(root, 'obj-poison-a');
    const s = track(await mustSettle(tsOpenSession(openTsOpts(dataA))));
    const heldBefore = heldRequests.length;
    const t = s.submit('hold-gated turn');
    assert.equal(t.status, 'submitted');
    await waitFor(() => heldRequests.length > heldBefore, 20000, 'provider received gated turn request');

    const objFailBefore = faultCounts().obj_fail;
    process.env.UAT_FAULT_OBJ_FAIL_AT = String(faultCounts().obj_call + 1); // next Object::New is result object
    releaseGate(); // now worker replies, uat_v2_wait returns and result callback runs
    const r = await mustSettle(t.result, 10000);
    assert.deepEqual(r, { id: 1, status: 'unknown' });
    assert.equal(faultCounts().obj_fail - objFailBefore, 1, 'expected exactly one result-object allocation failure');
    process.env.UAT_FAULT_OBJ_FAIL_AT = '0';

    // UNKNOWN contract: subsequent submit/run must not submit or contact provider; close reports unknown and reaps worker.
    const reqAfterFault = requestsReceived;
    assert.deepEqual(s.submit('after unknown 1'), { status: 'unknown' });
    assert.deepEqual(s.submit('after unknown 2'), { status: 'unknown' });
    assert.deepEqual(await mustSettle(s.run('run after unknown 1')), { id: null, status: 'unknown' });
    assert.deepEqual(await mustSettle(s.run('run after unknown 2')), { id: null, status: 'unknown' });
    assert.equal(requestsReceived, reqAfterFault, 'poisoned session sent another prompt to provider');
    assert.equal(s.closed, false);
    assert.deepEqual(await mustSettle(s.close()), { status: 'unknown' });
    assert.equal(s.closed, true);
    assert.deepEqual(await mustSettle(s.close()), { status: 'unknown' });
    await waitFor(allWorkersGone, 20000, 'poisoned close reaped worker cleanly');

    // Directory lock and worker were released cleanly: a fresh session on the SAME data dir works normally.
    const fresh = track(await mustSettle(tsOpenSession(openTsOpts(dataA))));
    const freshRun = await mustSettle(fresh.run('fresh root on same dir'));
    assert.equal(freshRun.status, 'completed');
    assert.deepEqual(await mustSettle(fresh.close()), { status: 'closed' });

    // B. Exact n-th napi_create_object failure sweep on native open (reviewer n=1..6 pattern).
    const sweep = [];
    for (let n = 1; n <= 6; n++) {
      const callsBefore = faultCounts().obj_call;
      const failsBefore = faultCounts().obj_fail;
      process.env.UAT_FAULT_OBJ_FAIL_AT = String(callsBefore + n);
      const openR = await mustSettle(openNative(join(root, `sweep-${n}`)), 10000);
      process.env.UAT_FAULT_OBJ_FAIL_AT = '0';
      const objFailDelta = faultCounts().obj_fail - failsBefore;
      assert.ok(objFailDelta === 0 || objFailDelta === 1, `unexpected obj_fail delta ${objFailDelta} at n=${n}`);
      const expectedStatus = n <= 3 ? 'failed' : 'ok';
      assert.equal(openR.status, expectedStatus, `n=${n} open status mismatch`);
      assert.equal(objFailDelta, n <= 3 ? 1 : 0, `n=${n} expected exact obj_fail delta`);
      if (openR.status === 'ok') {
        assert.deepEqual(await mustSettle(openR.session.close()), { status: 'closed' });
      } else {
        assert.deepEqual(openR, { status: 'failed' });
      }
      await waitFor(allWorkersGone, 20000, `workers reaped after sweep n=${n}`);
      sweep.push({ n, status: openR.status, objFailDelta });
    }
    details = { poisonContractVerified: true, sweep };
  } else if (scenario.startsWith('alloc-sweep-')) {
    // Uses unmodified production dist via LD_PRELOAD hooks (thread-name filtered operator new).
    const { openSession } = prodTs;
    const start = Number(scenario.split('-').at(-1));
    for (let n = start; n < start + 4; n++) {
      process.env.UAT_FAULT_THREAD_NAME = 'uat-open';
      process.env.UAT_FAULT_NEW_AT = String(n);
      const s = track(await mustSettle(openSession({
        model: 'fixture', endpoint, key: 'k', cwd, data: join(root, `o-${n}`),
      }), 10000));
      process.env.UAT_FAULT_NEW_AT = '0';
      const expected = replyCount + 1;
      assert.deepEqual(await mustSettle(s.run(`open-${n}`), 10000), { id: 1, status: 'completed', text: `ans:${expected}` });
      await mustSettle(s.close(), 10000);
    }
    process.env.UAT_FAULT_NEW_AT = '0';
    const sw = track(await openSession({ model: 'fixture', endpoint, key: 'k', cwd, data: join(root, 'w') }));
    for (let n = start; n < start + 4; n++) {
      process.env.UAT_FAULT_THREAD_NAME = 'uat-wait';
      process.env.UAT_FAULT_NEW_AT = String(n);
      const r = await mustSettle(sw.run(n === 4 ? 'big' : `wait-${n}`), 10000);
      assert.equal(r.status, 'completed');
      assert.equal(r.id, n - start + 1);
      process.env.UAT_FAULT_NEW_AT = '0';
    }
    await mustSettle(sw.close(), 10000);

    for (let n = start; n < start + 4; n++) {
      const s = track(await mustSettle(openSession({
        model: 'fixture', endpoint, key: 'k', cwd, data: join(root, `c-${n}`),
      }), 10000));
      process.env.UAT_FAULT_THREAD_NAME = 'uat-close';
      process.env.UAT_FAULT_NEW_AT = String(n);
      assert.deepEqual(await mustSettle(s.close(), 10000), { status: 'closed' });
      process.env.UAT_FAULT_NEW_AT = '0';
    }
    details = { sweepDone: true };
  } else if (scenario === 'preload-size-fault') {
    const prodAddon = require(join(prodDir, 'dist', 'uat.node'));
    const o = await mustSettle(prodAddon.openSession('fixture', endpoint, 'k', cwd, join(root, 'ps'), null, false), 10000);
    assert.equal(o.status, 'ok');
    await mustSettle(o.session.submit('big').result, 10000);
    await waitFor(() => namedThreadCount('uat-wait') === 0, 20000, 'warm wait thread exited');
    await gcSettle();
    const startRss = rssMb();
    process.env.UAT_FAULT_NEW_SIZE = String(1024 * 1024 + 1);
    let completed = 0;
    for (let i = 0; i < 6; i++) {
      const r = await mustSettle(o.session.submit('big').result, 10000);
      assert.equal(r.status, 'completed');
      completed++;
    }
    delete process.env.UAT_FAULT_NEW_SIZE;
    assert.deepEqual(await mustSettle(o.session.close(), 10000), { status: 'closed' });
    await waitFor(allWorkersGone, 20000, 'workers reaped before size-fault RSS sample');
    await gcSettle();
    details = { completed, deltaMb: Math.round((rssMb() - startRss) * 10) / 10 };
    assert.equal(completed, 6);
  } else {
    throw new Error('unknown scenario ' + scenario);
  }

  clearFaultEnv();
  if (openHandles.length > 0) {
    await Promise.allSettled(openHandles.map(s => mustSettle(s.close(), 5000).catch(() => {})));
  }
  server.close();
  server.closeAllConnections();
  await waitFor(allWorkersGone, 20000, 'all workers reaped before scenario exit');
  rmSync(root, { recursive: true, force: true });
  process.stdout.write('SCENARIO_RESULT ' + JSON.stringify({ scenario, ok: true, ...details }) + '\n');
} catch (err) {
  clearFaultEnv();
  server.close();
  server.closeAllConnections();
  const msg = 'SCENARIO FAILED: ' + scenario + ' ' + String((err && err.stack) || err) + '\n';
  process.stderr.write(msg, () => process.exit(1));
  setTimeout(() => process.exit(1), 2000);
}
