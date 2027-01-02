import { mkdirSync, mkdtempSync, readdirSync, readFileSync, readlinkSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';

export function replyText(res, text) {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content: text }, finish_reason: null }] })}\n\n`);
  res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] })}\n\n`);
  res.end('data: [DONE]\n\n');
}

export function replyTool(res, name, args, callId = 'call-1') {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  res.write(`data: ${JSON.stringify({
    id: 'x', model: 'fixture',
    choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: callId, type: 'function', function: { name, arguments: JSON.stringify(args) } }] }, finish_reason: null }],
  })}\n\n`);
  res.write(`data: ${JSON.stringify({ id: 'x', model: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] })}\n\n`);
  res.end('data: [DONE]\n\n');
}

export async function makeFixture(t, respond, { prefix = 'uat-agent-v3' } = {}) {
  const root = mkdtempSync(join(tmpdir(), `${prefix}-`));
  const cwd = join(root, 'work');
  mkdirSync(cwd);
  const sessions = new Set();
  const requests = [];
  const server = createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    const parsed = JSON.parse(body);
    const record = { headers: req.headers, url: req.url, body: parsed };
    requests.push(record);
    respond(record, res, requests.length);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(async () => {
    await Promise.allSettled([...sessions].map(s => s.close()));
    server.close();
    server.closeAllConnections();
    rmSync(root, { recursive: true, force: true });
  });
  const base = {
    model: 'fixture',
    endpoint: `http://127.0.0.1:${server.address().port}/v1`,
    key: 'fixture-key',
    cwd,
    data: join(root, 'private'),
  };
  return {
    root,
    cwd,
    base,
    requests,
    sessions,
    async open(options = {}) {
      const s = await (await import('@4fu/uat-sdk')).openAgentSession({ ...base, ...options });
      sessions.add(s);
      return s;
    },
  };
}

export function workerChildren({ zombiesOnly = false } = {}) {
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

export function openHandlesUnder(target) {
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

export async function waitFor(cond, timeoutMs, label) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    if (cond()) return;
    if (Date.now() >= deadline) throw new Error(`condition timed out after ${timeoutMs}ms: ${label}`);
    await delay(15);
  }
}

export async function withTimeout(promise, ms, label) {
  let timer;
  return Promise.race([
    promise,
    new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`timed out after ${ms}ms: ${label}`)), ms);
    }),
  ]).finally(() => clearTimeout(timer));
}

export function isOpenFailure(status) {
  return err => err && err.name === 'SessionOpenError' && err.status === status;
}
