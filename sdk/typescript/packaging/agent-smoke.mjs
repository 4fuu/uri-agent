import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { once } from 'node:events';
import { openAgentSession, startAgentTurn } from '@4fu/uat-sdk';

const root = mkdtempSync(join(tmpdir(), 'uat-installed-agent-'));
const cwd = join(root, 'work');
mkdirSync(cwd);
let requests = 0;
const server = createServer(async (req, res) => {
  for await (const _ of req) {}
  requests++;
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  if (requests % 2 === 1) {
    res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: 'w' + requests, type: 'function', function: { name: 'write', arguments: JSON.stringify({ path: 'installed.txt', content: 'from-v3' }) } }] }, finish_reason: null }] })}\n\n`);
    res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] })}\n\n`);
  } else {
    res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content: 'v3-installed-ok' }, finish_reason: null }] })}\n\n`);
    res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] })}\n\n`);
  }
  res.end('data: [DONE]\n\n');
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');

try {
  const base = {
    model: 'fixture',
    endpoint: `http://127.0.0.1:${server.address().port}/v1`,
    key: 'fixture',
    cwd,
    tools: ['write'],
    approve: req => req.name === 'write',
  };
  const oneShot = await startAgentTurn({ ...base, data: join(root, 'one-shot-data'), prompt: 'write installed' });
  assert.deepEqual(oneShot, { id: 1, status: 'completed', text: 'v3-installed-ok' });
  assert.equal(readFileSync(join(cwd, 'installed.txt'), 'utf8'), 'from-v3');

  const session = await openAgentSession({ ...base, data: join(root, 'session-data') });
  try {
    const r = await session.run('another');
    assert.equal(r.status, 'completed');
  } finally {
    assert.deepEqual(await session.close(), { status: 'closed' });
  }
  assert.equal(existsSync(join(root, 'one-shot-data', 'sessions.db')), true);
  console.log('PASS: installed package v3 one-shot and session complete with approval and clean close');
} finally {
  server.close();
  server.closeAllConnections();
  rmSync(root, { recursive: true, force: true });
}
