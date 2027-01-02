// Stdio adapter for the shared offline agent fixture (RunSpec on stdin -> RunResult on stdout).
// Uses the Streaming agent v3 one-shot entry point and approves only tools listed in spec.tools.
import { startAgentTurn } from '@4fu/uat-sdk';

const chunks = [];
for await (const chunk of process.stdin) chunks.push(chunk);
const spec = JSON.parse(Buffer.concat(chunks).toString('utf8'));

const allowed = new Set(Array.isArray(spec.tools) ? spec.tools : []);

let out;
try {
  const result = await startAgentTurn({
    model: spec.model,
    endpoint: spec.endpoint,
    key: spec.key,
    cwd: spec.cwd,
    data: spec.data,
    prompt: spec.prompt,
    tools: spec.tools,
    approve: request => allowed.has(request.name),
  });
  if (result.status === 'completed') {
    out = { status: 'completed', text: result.text };
  } else {
    const status = result.status === 'cancelled' || result.status === 'invalid' ? result.status : 'failed';
    out = { status, text: null, error: `agent turn ended with status ${result.status}` };
  }
} catch (err) {
  out = {
    status: err && err.status === 'invalid' ? 'invalid' : 'failed',
    text: null,
    error: err instanceof Error ? err.message : String(err),
  };
}

process.stdout.write(JSON.stringify(out) + '\n');
