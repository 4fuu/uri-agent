// Opt-in v3 task queue (queue: true): concurrent submissions, op_id routing, durable string IDs and commands.
// Requires a native client exporting uat_v3_next_ex/uat_v3_command/uat_v3_shutdown AND a uat-worker with
// durable task ledger support (native revision 59851f0+; earlier workers reject queue:true at open).
// Usage: MODEL=... OPENAI_BASE_URL=... OPENAI_API_KEY=... node examples/queue.mjs
import { mkdtempSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { openAgentSession, AgentCommandError } from '@4fu/uat-sdk';

const root = mkdtempSync(join(tmpdir(), 'uat-example-queue-'));
const cwd = join(root, 'workspace');
mkdirSync(cwd);

const session = await openAgentSession({
  model: process.env.MODEL ?? 'gpt-4o-mini',
  endpoint: process.env.OPENAI_BASE_URL ?? 'https://api.openai.com/v1',
  key: process.env.OPENAI_API_KEY ?? '',
  cwd,
  data: join(root, 'private-data'),
  queue: true,
  tools: ['read'],
  // Every tool approval request carries this handle's operation ID (opId) and durable inputId (null before ACCEPTED).
  approve: request => {
    console.log('[approval]', request.opId, request.inputId, request.name, request.arguments);
    return request.name === 'read';
  },
  onEvent: event => {
    if (event.type === 'accepted') {
      console.log('[accepted]', event.opId, '-> durable input_id', event.inputId, event.kind);
    } else if (event.type === 'update' && event.update.update === 'persisted') {
      console.log('[update]', event.opId, event.update.event.sequence);
    } else if (event.type === 'final') {
      console.log('[final]', event.opId, event.result.status, event.result.state ?? '');
    } else if (event.type === 'closed') {
      console.log('[closed] stream drained after shutdown');
    }
  },
});

try {
  // Multiple tasks can be in flight on one session; one persistent native reader multiplexes all frames.
  const first = session.submit('Summarize the project README in one sentence.');
  const steer = session.submit('Keep the summary under 20 words.', { mode: 'steer' });

  // Cancel before ACCEPTED is read still routes by handle-local opId and never spills into other tasks.
  const queued = session.submit('Inspect the repository layout.');
  queued.cancel();

  // Durable input IDs arrive on 'accepted' or on results; they are decimal strings, never JS Numbers.
  const [firstResult, steerResult, queuedResult] = await Promise.all([first.result, steer.result, queued.result]);
  for (const r of [firstResult, steerResult, queuedResult]) {
    console.log('result:', { opId: r.opId, inputId: r.inputId, status: r.status, state: r.state });
    // Ledger states 'interrupted' and 'unexecuted' both carry ledger status 2 (FAILED) but stay distinct here;
    // 'interrupted' means the outcome is unknown: never automatically resubmit it.
    if (r.status === 'interrupted') console.warn('outcome unknown after interruption; reconcile before deciding');
    if (r.status === 'completed' && r.task?.absorbed_by) {
      console.log('steer was absorbed by main task', r.task.absorbed_by, '(count budget once per absorbed_by ?? input_id)');
    }
  }

  // Ledger queries use nonzero decimal string IDs and complete asynchronously via RESULT without consuming a turn's stream.
  if (firstResult.inputId !== null) {
    const record = await session.getTask(firstResult.inputId);
    console.log('ledger record state:', record?.state, 'input_id:', record?.input_id);
  }
  const page = await session.listTasks({ limit: 50 });
  console.log('ledger page:', page.tasks.length, 'hasMore:', page.hasMore, 'nextAfter:', page.nextAfter);

  try {
    // cancel by op_id is only valid while the operation is still tracked locally; after FINAL use durable inputId.
    await session.cancelTask({ opId: first.opId });
  } catch (err) {
    if (err instanceof AgentCommandError && err.code === 'invalid') {
      console.log('operation already finished locally; use inputId to cancel ledger tasks');
    } else {
      throw err;
    }
  }

  // Graceful shutdown stops admission and drains native frames through CLOSED before exclusive close().
  session.shutdown();
} finally {
  await session.close();
}
