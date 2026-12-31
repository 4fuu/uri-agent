import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { startTurn } from '@4fu/uat-sdk';

async function fixture(t, respond) {
  const root = mkdtempSync(join(tmpdir(), 'uat-node-'));
  const cwd = join(root, 'work');
  mkdirSync(cwd);
  const server = createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    assert.equal(req.url, '/v1/chat/completions');
    const request = JSON.parse(body);
    assert.equal(request.model, 'fixture');
    respond(request, res);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    server.close();
    server.closeAllConnections();
    rmSync(root, { recursive: true, force: true });
  });
  return {
    model: 'fixture', endpoint: `http://127.0.0.1:${server.address().port}/v1`,
    key: 'fixture', cwd, data: join(root, 'private'), prompt: 'Check proof.txt',
  };
}

function reply(res, delta) {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  const reason = delta.tool_calls ? 'tool_calls' : 'stop';
  for (const [part, finish_reason] of [[{ role: 'assistant', ...delta }, null], [{}, reason]]) {
    const event = { id: 'chatcmpl-test', model: 'fixture', choices: [{ index: 0, delta: part, finish_reason }] };
    res.write(`data: ${JSON.stringify(event)}\n\n`);
  }
  res.end('data: [DONE]\n\n');
}

async function database(options, action) {
  const { stdout } = await promisify(execFile)(process.execPath, ['test/database.js', join(options.data, 'sessions.db'), action]);
  return JSON.parse(stdout);
}

test('relative read reaches the model and the copied answer survives close', async t => {
  const proof = randomUUID();
  let requests = 0;
  const options = await fixture(t, ({ tools, messages }, res) => {
    assert.deepEqual(tools.map(tool => tool.function.name), ['read']);
    if (++requests === 1) {
      reply(res, { tool_calls: [{ index: 0, id: 'read1', type: 'function',
        function: { name: 'read', arguments: JSON.stringify({ path: 'proof.txt' }) } }] });
    } else {
      assert.equal(messages.at(-1).role, 'tool');
      assert.ok(JSON.stringify(messages.at(-1).content).includes(proof));
      reply(res, { content: 'done\0好' });
    }
  });
  writeFileSync(join(options.cwd, 'proof.txt'), proof);
  const turn = startTurn({ ...options, tools: 'read' });
  const result = await turn.result;
  assert.equal(turn.close(), turn.result);
  assert.deepEqual(result, { status: 'completed', text: 'done\0好' });
  assert.equal(requests, 2);
  assert.deepEqual((await database(options, 'events')).filter(k => k.startsWith('tool_')), ['tool_call', 'tool_result']);
});

test('an inherited tools option cannot enable read', async t => {
  const options = await fixture(t, (body, res) => {
    assert.deepEqual(body.tools ?? [], []);
    reply(res, { content: 'no tools' });
  });
  Object.setPrototypeOf(options, { tools: 'read' });
  assert.deepEqual(await startTurn(options).result, { status: 'completed', text: 'no tools' });
});

test('Worker shutdown and queued close in a single-pool subprocess', async t => {
  const { stdout } = await promisify(execFile)(process.execPath, ['test/lifecycle.js'], {
    env: { ...process.env, UV_THREADPOOL_SIZE: '1' }, timeout: 28000,
  });
  t.diagnostic(stdout.trim());
});

test('immediate cancellation survives startup', async t => {
  const options = await fixture(t, () => {});
  const turn = startTurn(options);
  turn.cancel();
  turn.cancel();
  assert.deepEqual(await turn.result, { status: 'cancelled' });
});

for (const action of ['cancel', 'close']) {
  test(`${action} during an outstanding request leaves timers responsive`, async t => {
    const received = Promise.withResolvers();
    const options = await fixture(t, (body, res) => {
      assert.deepEqual(body.tools ?? [], []);
      received.resolve(res);
    });
    const turn = startTurn(options);
    const response = await received.promise;
    const disconnected = once(response, 'close');
    await delay(20);
    assert.equal(response.destroyed, false);
    const pending = turn[action]();
    if (action === 'close') assert.equal(pending, turn.close());
    assert.deepEqual(await turn.result, { status: 'cancelled' });
    await disconnected;
    assert.equal(turn.close(), turn.result);
    assert.equal((await database(options, 'events')).at(-1), 'turn_finished');
  });
}

test('close reports a failed terminal write instead of cancellation', async t => {
  const received = Promise.withResolvers();
  const options = await fixture(t, () => received.resolve());
  const turn = startTurn(options);
  await received.promise;
  await database(options, 'reject-finish');
  assert.deepEqual(await turn.close(), { status: 'failed' });
  assert.ok(!(await database(options, 'events')).includes('turn_finished'));
});

test('invalid inputs and a provider failure stay distinct from cancellation', async t => {
  const options = await fixture(t, (_, res) => res.writeHead(400).end('the turn was cancelled'));
  assert.throws(() => startTurn({ ...options, data: 'bad\0path' }), TypeError);
  assert.throws(() => startTurn({ ...options, tools: 'bash' }), TypeError);
  assert.deepEqual(await startTurn({ ...options, cwd: '.' }).result, { status: 'invalid' });
  assert.deepEqual(await startTurn(options).result, { status: 'failed' });
});

test('abandoning the entire JS turn still finishes the native work', async t => {
  const options = await fixture(t, (_, res) => reply(res, { content: 'finished' }));
  await promisify(execFile)(process.execPath, ['--expose-gc', '--input-type=module', '-e', `
    import { startTurn } from '@4fu/uat-sdk';
    startTurn(JSON.parse(process.argv[1]));
    global.gc();
  `, JSON.stringify(options)], { timeout: 10000 });
  assert.equal((await database(options, 'events')).at(-1), 'turn_finished');
});
