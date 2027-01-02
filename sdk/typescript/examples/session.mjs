// Resumable Streaming agent v3 session with async iteration, input-scoped cancel and close.
// Usage: MODEL=... OPENAI_BASE_URL=... OPENAI_API_KEY=... node examples/session.mjs
import { mkdtempSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { openAgentSession } from '@4fu/uat-sdk';

const root = mkdtempSync(join(tmpdir(), 'uat-example-session-'));
const cwd = join(root, 'workspace');
mkdirSync(cwd);
const data = join(root, 'private-data');

const options = {
  model: process.env.MODEL ?? 'gpt-4o-mini',
  endpoint: process.env.OPENAI_BASE_URL ?? 'https://api.openai.com/v1',
  key: process.env.OPENAI_API_KEY ?? '',
  cwd,
  data,
  tools: ['read', 'edit'],
  approve: request => request.name === 'read', // deny edits unless an explicit policy allows them
};

const session = await openAgentSession(options);
let durableId = session.id;
try {
  const stream = session.stream('Explain what files exist here using the read tool if needed.');
  for await (const event of stream) {
    if (event.type === 'update' && event.update.update === 'persisted' && event.update.event.kind === 'assistant_text') {
      console.log('[persisted text]', event.update.event.text);
    } else if (event.type === 'final') {
      console.log('[final]', event.result);
    }
  }

  // Input-scoped cancellation via AbortSignal: stale signals cannot cancel later inputs.
  const ac = new AbortController();
  const pending = session.run('Write a very long essay.', { signal: ac.signal });
  ac.abort();
  console.log('cancelled turn:', await pending);

  const second = await session.run('Summarize our conversation so far in one line.');
  console.log('next turn:', second);
} finally {
  durableId = session.id;
  await session.close();
}

// Later: strict resume with identical cwd, endpoint, model settings, systemPrompt and ordered tools.
const resumed = await openAgentSession({ ...options, resume: durableId });
try {
  console.log('resumed:', await resumed.run('What did we discuss?'));
} finally {
  await resumed.close();
}
