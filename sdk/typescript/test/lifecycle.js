import assert from 'node:assert/strict';
import { pbkdf2 } from 'node:crypto';
import { once } from 'node:events';
import { existsSync, mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { stat } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { Worker } from 'node:worker_threads';
import { openSession, startTurn } from '@uat/node';

assert.equal(process.env.UV_THREADPOOL_SIZE, '1');
const root = mkdtempSync(join(tmpdir(), 'uat-lifecycle-'));
const server = createServer();
server.listen(0, '127.0.0.1');
await once(server, 'listening');
const options = {
  model: 'fixture', endpoint: `http://127.0.0.1:${server.address().port}/v1`,
  cwd: process.cwd(), key: 'fixture', data: join(root, 'worker'), prompt: 'test',
};
let requests = 0;
server.on('request', req => { requests++; req.resume(); });
try {
  for (const terminate of [false, true]) {
    const worker = new Worker(`
      const { parentPort, workerData } = require('node:worker_threads');
      import('@uat/node').then(({ openSession, startTurn }) => {
        const assert = require('node:assert/strict');
        assert.throws(() => startTurn(workerData.options), /main thread/);
        assert.throws(() => openSession(workerData.options), /main thread/);
        if (workerData.terminate) parentPort.on('message', () => {});
        parentPort.postMessage('rejected');
      });
    `, { eval: true, workerData: { options, terminate } });
    const exit = once(worker, 'exit');
    assert.deepEqual(await once(worker, 'message'), ['rejected']);
    if (terminate) await worker.terminate();
    const [code] = await exit;
    assert.equal(code, terminate ? 1 : 0);
    assert.equal(requests, 0);
    assert.equal(existsSync(options.data), false);
    console.log({ terminate, code, requests });
  }

  const active = startTurn({ ...options, data: join(root, 'active') });
  const [, response] = await once(server, 'request');
  const data = join(root, 'queued');
  const queued = startTurn({ ...options, data });
  const closed = queued.close();
  assert.equal(queued.close(), closed);
  let statDone = false;
  const pending = stat('.').then(() => { statDone = true; });
  try {
    const result = await closed;
    await delay(50);
    assert.deepEqual(result, { status: 'cancelled' });
    assert.equal(response.destroyed, false);
    assert.equal(statDone, false);
    console.log({ queued: result.status, statDone, created: existsSync(data) });
  } finally {
    assert.deepEqual(await active.close(), { status: 'cancelled' });
  }
  await pending;
  assert.equal(requests, 1);
  assert.equal(existsSync(data), false);
  console.log({ requests, statDone, created: existsSync(data) });

  // Session open, turn wait and close run on dedicated native threads, not libuv's pool.
  const sessionCwd = join(root, 'session-work');
  const sessionData = join(root, 'session-data');
  mkdirSync(sessionCwd);
  const sessionServer = createServer(async (req, res) => {
    for await (const chunk of req) void chunk;
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    res.end([
      `data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content: 'pool-ok' }, finish_reason: null }] })}\n\n`,
      `data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] })}\n\n`,
      'data: [DONE]\n\n',
    ].join(''));
  });
  sessionServer.listen(0, '127.0.0.1');
  await once(sessionServer, 'listening');
  const derive = promisify(pbkdf2);
  let poolDone = 0;
  const firstPoolJob = derive('a', 'b', 5000000, 32, 'sha256').then(() => { poolDone++; });
  const secondPoolJob = derive('c', 'd', 5000000, 32, 'sha256').then(() => { poolDone++; });
  let poolStatDone = false;
  const poolStat = stat('.').then(() => { poolStatDone = true; });
  let ticks = 0;
  const ticker = setInterval(() => { ticks++; }, 5);
  try {
    const s = await openSession({
      model: 'fixture', endpoint: `http://127.0.0.1:${sessionServer.address().port}/v1`,
      key: 'fixture', cwd: sessionCwd, data: sessionData,
    });
    const turnResult = await s.run('pool test');
    assert.deepEqual(turnResult, { id: 1, status: 'completed', text: 'pool-ok' });
    assert.deepEqual(await s.close(), { status: 'closed' });
    assert.equal(poolDone, 0);
    assert.equal(poolStatDone, false);
    assert.ok(ticks > 5);
    console.log({ sessionUnderPoolLoad: turnResult.status, poolDone, poolStatDone, ticks });
  } finally {
    clearInterval(ticker);
    await Promise.all([firstPoolJob, secondPoolJob, poolStat]);
    sessionServer.close();
    sessionServer.closeAllConnections();
  }
  assert.equal(poolStatDone, true);
  assert.equal(poolDone, 2);
} finally {
  server.close();
  server.closeAllConnections();
  rmSync(root, { recursive: true, force: true });
}
