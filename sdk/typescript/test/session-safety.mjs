import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, readlinkSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createRequire } from 'node:module';
import test from 'node:test';
import { promisify } from 'node:util';
import { Worker } from 'node:worker_threads';
import { SessionOpenError, openSession } from '@4fu/uat-sdk';

const execFileAsync = promisify(execFile);

async function fixture(t, respond) {
  const root = mkdtempSync(join(tmpdir(), 'uat-node-session-safe-'));
  const cwd = join(root, 'work');
  mkdirSync(cwd);
  const sessions = new Set();
  const server = createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    assert.equal(req.url, '/v1/chat/completions');
    respond(JSON.parse(body), res);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(async () => {
    await Promise.allSettled([...sessions].map(s => s.close()));
    server.close();
    server.closeAllConnections();
    assert.deepEqual(openHandlesUnder(root), [], 'no process may retain open handles under the test directory');
    rmSync(root, { recursive: true, force: true });
  });
  const base = {
    model: 'fixture', endpoint: `http://127.0.0.1:${server.address().port}/v1`,
    key: 'fixture', cwd, data: join(root, 'private'),
  };
  return {
    root,
    base,
    async open(options = {}) {
      const s = await openSession({ ...base, ...options });
      sessions.add(s);
      return s;
    },
  };
}

function reply(res, content) {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content }, finish_reason: null }] })}\n\n`);
  res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] })}\n\n`);
  res.end('data: [DONE]\n\n');
}

async function database(options, action) {
  const { stdout } = await execFileAsync(process.execPath, ['test/database.js', join(options.data, 'sessions.db'), action], { timeout: 10000 });
  return JSON.parse(stdout);
}

function openHandlesUnder(target) {
  const hits = [];
  for (const entry of readdirSync('/proc')) {
    if (!/^\d+$/.test(entry)) continue;
    const fdDir = `/proc/${entry}/fd`;
    let fds;
    try { fds = readdirSync(fdDir); } catch { continue; }
    for (const fd of fds) {
      try {
        const link = readlinkSync(`${fdDir}/${fd}`);
        if (link.startsWith(target + '/')) hits.push(`${entry}:${link}`);
      } catch {}
    }
  }
  return hits;
}

function workerChildren({ zombiesOnly = false } = {}) {
  // Scan /proc by PPid instead of task/<tid>/children: gVisor's children file can
  // return non-leader thread IDs rather than only child processes.
  const found = [];
  for (const entry of readdirSync('/proc')) {
    if (!/^\d+$/.test(entry)) continue;
    try {
      const status = readFileSync(`/proc/${entry}/status`, 'utf8');
      const ppid = Number(status.match(/^PPid:\s+(\d+)/m)?.[1]);
      if (ppid !== process.pid) continue;
      const state = status.match(/^State:\s+(\S)/m)?.[1];
      const name = status.match(/^Name:\s+(.+)$/m)?.[1]?.trim();
      if (name !== 'uat-worker') continue;
      if (zombiesOnly && state === 'Z') found.push({ pid: Number(entry), name, state });
      else if (!zombiesOnly && state !== 'Z') found.push({ pid: Number(entry), name, state });
    } catch {}
  }
  return found;
}

test('worker death mid-turn yields unknown, poisons submit, fails close as unknown and blocks resume', async t => {
  const f = await fixture(t, ({ messages }, res) => {
    if (JSON.stringify(messages.at(-1).content).includes('kill')) {
      const workers = workerChildren();
      assert.equal(workers.length, 1, `expected one uat-worker child, saw ${JSON.stringify(workers)}`);
      process.kill(workers[0].pid, 'SIGKILL');
      return;
    }
    reply(res, 'unused');
  });
  const s = await f.open();
  const turn = s.submit('kill worker now');
  assert.equal(turn.status, 'submitted');
  assert.equal(turn.id, 1);
  assert.deepEqual(await turn.result, { id: 1, status: 'unknown' });

  assert.deepEqual(s.submit('retry must not run'), { status: 'unknown' });
  assert.deepEqual(await s.run('retry run'), { id: null, status: 'unknown' });
  assert.deepEqual(await s.close(), { status: 'unknown' });
  assert.deepEqual(await s.close(), { status: 'unknown' });
  assert.equal(s.closed, true);

  await new Promise(resolve => setTimeout(resolve, 100));
  assert.deepEqual(workerChildren({ zombiesOnly: true }), [], 'killed uat-worker was not reaped');
  assert.deepEqual(openHandlesUnder(f.root), []);

  const summary = await database(f.base, 'summary');
  assert.equal(summary.integrity, 'ok');
  assert.equal(summary.finished, 0);

  await assert.rejects(openSession({ ...f.base, resume: s.id }), err => err instanceof SessionOpenError && err.status === 'failed');
});

test('an ignored terminal write reports unknown and keeps head and history consistent', async t => {
  const f = await fixture(t, (_body, res) => reply(res, 'ok'));
  const s0 = await f.open();
  assert.deepEqual(await s0.run('seed'), { id: 1, status: 'completed', text: 'ok' });
  assert.deepEqual(await s0.close(), { status: 'closed' });

  await database(f.base, 'ignore-finish');
  const s = await f.open({ resume: s0.id });
  const turn = s.submit('faulted turn');
  assert.equal(turn.status, 'submitted');
  assert.equal(turn.id, 1);
  assert.deepEqual(await turn.result, { id: 1, status: 'unknown' });
  assert.deepEqual(s.submit('retry'), { status: 'unknown' });
  assert.deepEqual(await s.close(), { status: 'unknown' });

  const summary = await database(f.base, 'summary');
  assert.equal(summary.integrity, 'ok');
  assert.equal(summary.finished, 1);
  assert.notEqual(summary.last.kind, 'turn_finished');
  assert.equal(summary.head, summary.last.sequence);
  await assert.rejects(openSession({ ...f.base, resume: s0.id }), err => err instanceof SessionOpenError && err.status === 'failed');
});

test('direct native repeated and concurrent close report actual status and free slots', async t => {
  const addon = createRequire(import.meta.url)('../dist/uat.node');
  const f = await fixture(t, (_body, res) => reply(res, 'ok'));
  let a;
  let b;

  try {
    // Idle worker killed: native close status is unknown and every concurrent/later call agrees.
    const openedA = await addon.openSession('fixture', f.base.endpoint, 'fixture', f.base.cwd, join(f.root, 'native-a'), null, false);
    assert.equal(openedA.status, 'ok');
    a = openedA.session;
    const workers = workerChildren();
    assert.equal(workers.length, 1);
    process.kill(workers[0].pid, 'SIGKILL');
    await new Promise(r => setTimeout(r, 100));

    const aResults = await Promise.all([a.close(), a.close(), a.close(), a.close()]);
    for (const r of aResults) assert.deepEqual(r, { status: 'unknown' });
    assert.deepEqual(await a.close(), { status: 'unknown' });
    assert.deepEqual(workerChildren({ zombiesOnly: true }), [], 'idle-killed uat-worker was not reaped by close');

    // Clean close: concurrent and repeated native calls all report closed, and release slots.
    const openedB = await addon.openSession('fixture', f.base.endpoint, 'fixture', f.base.cwd, join(f.root, 'native-b'), null, false);
    assert.equal(openedB.status, 'ok');
    b = openedB.session;
    const bResults = await Promise.all([b.close(), b.close(), b.close(), b.close(), b.close()]);
    for (const r of bResults) assert.deepEqual(r, { status: 'closed' });

    if (typeof global.gc === 'function') {
      // A leaked DeferredSlot retains keepalive (a strong ObjectReference to the Promise),
      // which keeps its resolved result object strongly reachable across full GCs.
      const refs = await Promise.all(Array.from({ length: 300 }, () => b.close().then(r => new WeakRef(r))));
      await new Promise(r => setTimeout(r, 30));
      for (let i = 0; i < 5; i++) {
        global.gc();
        await new Promise(r => setTimeout(r, 15));
      }
      const alive = refs.filter(w => w.deref() !== undefined).length;
      t.diagnostic(`native close result WeakRefs still alive after full GC: ${alive}/300`);
      assert.ok(alive < 50, `repeated native close leaked result objects (${alive}/300 still rooted)`);
    }
    assert.deepEqual(await b.close(), { status: 'closed' });
  } finally {
    await Promise.allSettled([a?.close(), b?.close()].filter(Boolean));
  }
});

test('strict unhandled-rejections subprocess survives fake and throwing signals cleanly', async t => {
  const root = mkdtempSync(join(tmpdir(), 'uat-node-strict-signal-'));
  const cwd = join(root, 'work');
  mkdirSync(cwd);
  const opts = {
    model: 'fixture', endpoint: '', key: 'fixture', cwd, data: join(root, 'data'),
  };
  try {
    const script = `
      import assert from 'node:assert/strict';
      import { createServer } from 'node:http';
      import { once } from 'node:events';
      import { openSession } from '@4fu/uat-sdk';
      const opts = JSON.parse(process.argv[1]);
      const server = createServer(async (req, res) => {
        for await (const _ of req) {}
        res.writeHead(200, { 'Content-Type': 'text/event-stream' });
        res.write('data: ' + JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content: 'ok' }, finish_reason: null }] }) + '\\n\\n');
        res.write('data: ' + JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] }) + '\\n\\n');
        res.end('data: [DONE]\\n\\n');
      });
      server.listen(0, '127.0.0.1');
      await once(server, 'listening');
      opts.endpoint = 'http://127.0.0.1:' + server.address().port + '/v1';
      const s = await openSession(opts);
      await assert.rejects(s.run('hello', { signal: { aborted: false, addEventListener() {}, removeEventListener: undefined } }), TypeError);
      await assert.rejects(s.run('bad\\0prompt', { signal: { aborted: true, addEventListener() {}, removeEventListener() {} } }), TypeError);
      const res = await s.run('hello', { signal: { aborted: false, addEventListener() {}, removeEventListener() { throw new Error('boom'); } } });
      assert.deepEqual(res, { id: 1, status: 'completed', text: 'ok' });
      await new Promise(r => setTimeout(r, 100));
      await s.close();
      server.close();
      server.closeAllConnections();
      process.stdout.write('STRICT_OK');
    `;
    const { stdout, stderr } = await execFileAsync(process.execPath, ['--unhandled-rejections=strict', '--input-type=module', '-e', script, JSON.stringify(opts)], {
      cwd: process.cwd(), timeout: 15000,
    });
    assert.equal(stdout, 'STRICT_OK');
    assert.equal(stderr, '');
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('terminating an unrelated Worker never disturbs an active main-thread session', async t => {
  const gate = Promise.withResolvers();
  const f = await fixture(t, async (_body, res) => {
    await gate.promise;
    reply(res, 'finished');
  });
  const s = await f.open();
  const pending = s.run('busy while worker dies');
  const worker = new Worker(`import('@4fu/uat-sdk').then(() => { setInterval(() => {}, 1000); });`, { eval: true });
  await once(worker, 'online');
  await worker.terminate();
  gate.resolve();
  assert.deepEqual(await pending, { id: 1, status: 'completed', text: 'finished' });
  assert.deepEqual(await s.close(), { status: 'closed' });
});

test('abandoned sessions and in-flight turns are reclaimed without leaks or process hangs', async t => {
  let requests = 0;
  const heldResponses = [];
  const server = createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    const request = JSON.parse(body);
    requests++;
    if (JSON.stringify(request.messages.at(-1).content).includes('hold')) {
      heldResponses.push(res);
      return; // only GC-triggered cancellation or close can settle this turn
    }
    reply(res, 'settled-answer');
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    for (const res of heldResponses) res.destroy();
    server.close();
    server.closeAllConnections();
  });

  try {
    for (const mode of ['closed-drop', 'abandon-after-turn', 'abandon-held-turn']) {
      const root = mkdtempSync(join(tmpdir(), `uat-node-gc-${mode}-`));
      const cwd = join(root, 'work');
      mkdirSync(cwd);
      const opts = {
        model: 'fixture', endpoint: `http://127.0.0.1:${server.address().port}/v1`,
        key: 'fixture', cwd, data: join(root, 'data'),
      };
      const script = `
        import { openSession } from '@4fu/uat-sdk';
        const opts = JSON.parse(process.argv[1]);
        const mode = process.argv[2];
        let s = await openSession(opts);
        const id = s.id;
        if (mode === 'closed-drop') {
          await s.run('first');
          await s.close();
        } else if (mode === 'abandon-after-turn') {
          await s.run('first');
        } else {
          s.submit('hold forever');
          await new Promise(r => setTimeout(r, 100));
        }
        s = null;
        global.gc();
        let junk = [];
        for (let i = 0; i < 30; i++) {
          junk.push(new Array(10000).fill(i));
          global.gc();
          await new Promise(r => setTimeout(r, 5));
        }
        process.stdout.write('done:' + id.length);
      `;
      const { stdout } = await execFileAsync(process.execPath, ['--expose-gc', '--input-type=module', '-e', script, JSON.stringify(opts), mode], {
        cwd: process.cwd(), timeout: 15000, maxBuffer: 4 * 1024 * 1024,
      });
      assert.match(stdout, /^done:/);
      await new Promise(r => setTimeout(r, 100));
      assert.deepEqual(openHandlesUnder(root), [], `leaked handles after ${mode}`);
      const summary = await database(opts, 'summary');
      assert.equal(summary.integrity, 'ok');
      assert.equal(summary.sessions.length, 1);
      t.diagnostic(`${mode}: finished=${summary.finished}, requests=${requests}`);
      assert.ok(existsSync(join(opts.data, 'sessions.db')));
      rmSync(root, { recursive: true, force: true });
    }
  } finally {
    server.close();
    server.closeAllConnections();
  }
});
