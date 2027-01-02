// Human-in-the-loop host tool example: `ask_user` plus a ticket lookup tool.
// Usage: MODEL=... OPENAI_BASE_URL=... OPENAI_API_KEY=... node examples/ask-user.mjs
import { createInterface } from 'node:readline/promises';
import { stdin, stdout } from 'node:process';
import { mkdtempSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { defineCustomTool, startAgentTurn } from '@4fu/uat-sdk';

const root = mkdtempSync(join(tmpdir(), 'uat-ask-user-'));
const cwd = join(root, 'workspace');
mkdirSync(cwd);
const rl = createInterface({ input: stdin, output: stdout });

function ask(question, signal) {
  return new Promise((resolve, reject) => {
    const onAbort = () => reject(new Error('aborted'));
    signal.addEventListener('abort', onAbort, { once: true });
    rl.question(`${question}\n> `).then(
      answer => { signal.removeEventListener('abort', onAbort); resolve(answer); },
      err => { signal.removeEventListener('abort', onAbort); reject(err); },
    );
  });
}

const lookupTicket = defineCustomTool({
  name: 'lookup_ticket',
  description: 'Look up a ticket by numeric ID',
  parameters: {
    type: 'object',
    properties: { id: { type: 'integer', minimum: 1 } },
    required: ['id'],
    additionalProperties: false,
  },
  execute: async ({ id }, { signal }) => {
    // Simulate an async database/API lookup; pass signal to fetch in real apps.
    await new Promise(r => setTimeout(r, 30));
    if (signal.aborted) return { ok: false, message: 'Cancelled' };
    if (id === 42) return { ok: true, content: 'Ticket #42: deploy pipeline needs an environment' };
    return { ok: false, message: `Ticket #${id} not found` };
  },
});

const askUser = defineCustomTool({
  name: 'ask_user',
  description: 'Ask the human operator a question when requirements are unclear',
  parameters: {
    type: 'object',
    properties: { question: { type: 'string' } },
    required: ['question'],
    additionalProperties: false,
  },
  execute: async ({ question }, { signal }) => ({ ok: true, content: await ask(question, signal) }),
});

try {
  const result = await startAgentTurn({
    model: process.env.MODEL ?? 'gpt-4o-mini',
    endpoint: process.env.OPENAI_BASE_URL ?? 'https://api.openai.com/v1',
    key: process.env.OPENAI_API_KEY ?? '',
    cwd,
    data: join(root, 'private-data'),
    customTools: [lookupTicket, askUser],
    tools: ['lookup_ticket', 'ask_user'],
    approve: request => request.name === 'lookup_ticket' || request.name === 'ask_user',
    prompt: 'Check ticket 42 and, if it needs an environment, use ask_user to ask which environment to deploy to.',
  });
  console.log('status:', result.status, result.status === 'completed' ? result.text : '');
} finally {
  rl.close();
}
