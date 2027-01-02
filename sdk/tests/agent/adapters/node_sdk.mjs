// Stdio adapter for the Node binding's v1 startTurn() entry point.
//
// Supports today's tool options: [] -> 'none' and ['read'] -> 'read'. Run with:
//   node /abs/path/adapters/node_sdk.mjs   (via run_fixture.py --adapter)
//
// For the fix scenario, map spec.tools to the agent-capable turn entry point
// from your binding integration and resolve to { status, text }.

import { startTurn } from '@4fu/uat-sdk';

const chunks = [];
for await (const chunk of process.stdin) chunks.push(chunk);
const spec = JSON.parse(Buffer.concat(chunks).toString('utf8'));

const requested = spec.tools || [];
const tools = requested.length === 1 && requested[0] === 'read'
  ? 'read'
  : (requested.length === 0 ? 'none' : null);
if (tools === null) {
  console.error(`unmodified Node v1 binding supports only none/read, got ${JSON.stringify(requested)}`);
  process.exit(2);
}

const turn = startTurn({
  model: spec.model,
  endpoint: spec.endpoint,
  key: spec.key,
  cwd: spec.cwd,
  data: spec.data,
  prompt: spec.prompt,
  tools,
});
try {
  const result = await turn.result;
  process.stdout.write(JSON.stringify(result) + '\n');
} finally {
  await turn.close();
}
