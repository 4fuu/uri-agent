// One-shot Streaming agent v3 call: opens a private session, approves only
// listed tool names, streams progress and closes before resolving.
// Usage: MODEL=... OPENAI_BASE_URL=... OPENAI_API_KEY=... PRIVATE_DATA_DIR=... node examples/one-shot.mjs
import { mkdtempSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { startAgentTurn } from '@4fu/uat-sdk';

const root = mkdtempSync(join(tmpdir(), 'uat-example-once-'));
const cwd = join(root, 'workspace');
mkdirSync(cwd);

const allowedTools = ['read', 'bash'];
const result = await startAgentTurn({
  model: process.env.MODEL ?? 'gpt-4o-mini',
  endpoint: process.env.OPENAI_BASE_URL ?? 'https://api.openai.com/v1',
  key: process.env.OPENAI_API_KEY ?? '',
  cwd,
  data: process.env.PRIVATE_DATA_DIR ?? join(root, 'private-sessions'),
  tools: allowedTools,
  prompt: 'List the files in the current directory with bash and summarize what you see.',
  approve: async request => {
    // Inspect request.name and request.arguments before consenting. Only literal true permits.
    console.error(`approval: ${request.name}`, request.arguments);
    return allowedTools.includes(request.name) && request.name === 'bash'
      ? !String(request.arguments.command ?? '').includes('rm ')
      : false;
  },
  onEvent: event => {
    if (event.type === 'update' && event.update.update === 'transient' && event.update.event.kind === 'assistant_text') {
      process.stderr.write(String(event.update.event.text));
    }
  },
});

console.log('\nresult:', result.status, result.status === 'completed' ? result.text : '');
