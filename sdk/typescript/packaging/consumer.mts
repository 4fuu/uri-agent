import {
  openAgentSession, openSession, startAgentTurn, startTurn, manageSessions,
  SessionOpenError, AgentCommandError, ManageError, defineCustomTool, imageBlock,
} from '@4fu/uat-sdk';
import type {
  AgentCommandErrorCode, AgentEvent, AgentInput, AgentListTasksOptions, AgentQueueCommand, AgentQueueEvent,
  AgentQueueSession, AgentQueueTaskResult, AgentSession, AgentSessionCloseResult, AgentSessionOptions, AgentSubmission,
  AgentTaskRecord, AgentTurnResult, CustomToolResult, LifecycleHooksOptions, ManageArchiveResult,
  ManageErrorCode, ManageHistoryResult, ManageRenameResult, ManageSessionListResult, ManageSessionsCommand,
  ManageSessionsResult, QueueToolApprover, RunResult,
  SessionCloseResult, SessionOptions, TaskBudgetOptions, ToolApprover, TurnResult,
} from '@4fu/uat-sdk';

export async function checkSession(options: SessionOptions): Promise<RunResult> {
  try {
    const session = await openSession(options);
    try {
      return await session.run('type-check', { signal: new AbortController().signal });
    } finally {
      const closed: SessionCloseResult = await session.close();
      void closed.status;
    }
  } catch (error) {
    if (error instanceof SessionOpenError) void error.status;
    throw error;
  }
}

export async function checkTurn(options: SessionOptions): Promise<TurnResult> {
  return await startTurn({ ...options, prompt: 'type-check' }).result;
}

export async function checkAgentSession(options: AgentSessionOptions, input: AgentInput, signal: AbortSignal): Promise<AgentTurnResult> {
  const approve: ToolApprover = async request => {
    const path: unknown = request.arguments.path;
    return request.name === 'read' && typeof path === 'string';
  };
  const session: AgentSession = await openAgentSession({ ...options, tools: ['read', 'write'], approve, imageInput: true });
  try {
    const submission: AgentSubmission = session.submit(input, { signal });
    if (submission.status === 'submitted') {
      submission.cancel();
      void submission.id;
    }
    const stream = session.stream([{ type: 'text', text: 'check' }, imageBlock(new Uint8Array([1, 2, 3]), 'image/png')]);
    for await (const ev of stream) {
      const typed: AgentEvent = ev;
      if (typed.type === 'update' && typed.update.update === 'gap') void typed.update.after;
    }
    return await session.run('resume-safe', { signal, approve });
  } finally {
    const closed: AgentSessionCloseResult = await session.close();
    void closed.status;
  }
}

export async function checkAgentOneShot(options: AgentSessionOptions): Promise<AgentTurnResult> {
  return startAgentTurn({ ...options, prompt: 'one-shot', approve: () => false });
}

const lookupTicket = defineCustomTool<{ id: number }>({
  name: 'lookup_ticket',
  description: 'Look up a ticket by ID',
  parameters: {
    type: 'object',
    properties: { id: { type: 'integer' } },
    required: ['id'],
    additionalProperties: false,
  },
  execute: async (args, ctx): Promise<CustomToolResult> => {
    const signal: AbortSignal = ctx.signal;
    void signal;
    return { ok: true, content: `ticket ${args.id}`, images: [{ mimeType: 'image/png', data: new Uint8Array([1]) }] };
  },
});

export async function checkHostTools(options: AgentSessionOptions): Promise<AgentTurnResult> {
  return startAgentTurn({
    ...options,
    customTools: [lookupTicket],
    tools: ['lookup_ticket'],
    approve: r => r.name === 'lookup_ticket',
    prompt: 'query',
  });
}

export async function checkStructured(options: AgentSessionOptions): Promise<unknown> {
  const r = await startAgentTurn({
    ...options,
    prompt: 'structured',
    outputSchema: { type: 'object', properties: { open: { type: 'boolean' } }, required: ['open'] },
  });
  if (r.status === 'completed' && 'value' in r) {
    void r.text;
    return r.value;
  }
  return r.status === 'invalid_output' || r.status === 'invalid_schema' ? null : r;
}

export async function checkQueueSession(options: AgentSessionOptions): Promise<AgentQueueTaskResult[]> {
  const approve: QueueToolApprover = req => req.name === 'read' && typeof req.opId === 'string';
  const s: AgentQueueSession = await openAgentSession({
    ...options,
    queue: true,
    approve,
    onEvent: (ev: AgentQueueEvent) => { if (ev.type === 'final') void ev.result.status; },
    hooks: {
      beforeInput: (ev, ctx) => ev.textBlocks >= 0 && !ctx.signal.aborted,
      beforeModel: ev => ev.attempt >= 1,
    },
  });
  try {
    const cmd: AgentQueueCommand = { op: 'list', afterInputId: '41', limit: 10 };
    const unknownCmd: Promise<unknown> = s.command(cmd);
    const sub = s.submit('queue task', {
      mode: 'steer', approve, signal: new AbortController().signal,
      onEvent: (ev: AgentQueueEvent) => { if (ev.type === 'accepted') void ev.inputId; },
    });
    if (sub.status !== 'submitted') return [];
    const opId: string = sub.opId;
    void opId;
    sub.cancel();
    const t: AgentTaskRecord | null = await s.getTask('9007199254740993');
    if (t !== null) void t.state;
    const w: AgentTaskRecord | null = await s.waitTask('9007199254740993');
    void w;
    const opts: AgentListTasksOptions = { limit: 50 };
    const page = await s.listTasks(opts);
    void page.hasMore;
    void page.nextAfter;
    void (await s.cancelTask({ inputId: '9007199254740993' })).absorbedBy;
    try {
      await s.reconcile();
    } catch (err) {
      if (err instanceof AgentCommandError) {
        const code: AgentCommandErrorCode = err.code;
        void code;
      }
    }
    await unknownCmd.catch(() => {});
    s.shutdown();
    const results: AgentQueueTaskResult[] = [await sub.result];
    await s.close();
    const plain: AgentSession = await openAgentSession({ ...options, queue: false });
    await plain.close();
    return results;
  } finally {
    await s.close();
  }
}

export async function checkManageSessions(cwd: string, data: string): Promise<ManageSessionsResult> {
  const l: ManageSessionListResult = await manageSessions({ cwd, data, command: { op: 'list', limit: 50 } });
  void l.sessions;
  void l.has_more;
  const next: string | null = l.next_after;
  if (next !== null) {
    const l2 = await manageSessions({ cwd, data, command: { op: 'list', after: next } });
    void l2.has_more;
  }
  const h: ManageHistoryResult = await manageSessions({ cwd, data, command: { op: 'history', session_id: 's-1' } });
  void h.events;
  const rn: ManageRenameResult = await manageSessions({ cwd, data, command: { op: 'rename', session_id: 's-1', name: 'new' } });
  const ar: ManageArchiveResult = await manageSessions({ cwd, data, command: { op: 'archive', session_id: 's-1' } });
  const rs: ManageArchiveResult = await manageSessions({ cwd, data, command: { op: 'restore', session_id: 's-1' } });
  try {
    const spec: ManageSessionsCommand = { op: 'list' };
    await manageSessions({ cwd, data, command: spec });
  } catch (err) {
    if (err instanceof ManageError) {
      const code: ManageErrorCode = err.code;
      const sc: number = err.statusCode;
      void code;
      void sc;
    }
  }
  void rn;
  void ar;
  void rs;
  return l;
}

export async function checkBudgetAndHooks(options: AgentSessionOptions): Promise<AgentTurnResult> {
  const budget: TaskBudgetOptions = {
    maxModelCalls: 2, maxTokens: 1000, maxCostUsd: 0.5,
    pricing: { input: 1, output: 2, cache_read: 0.5, cache_write: 0.1 },
  };
  const hooks: LifecycleHooksOptions = {
    timeoutMs: 5000,
    beforeInput: async (ev, ctx) => ev.textBlocks >= 0 && !ctx.signal.aborted,
    beforeModel: async ev => ev.attempt >= 1,
  };
  const s = await openAgentSession({ ...options, hooks });
  try {
    const r = await s.run('task', { budget });
    if (r.status === 'budget_exceeded' && r.budget) void r.budget.usage.total_tokens;
    if (r.status === 'hook_denied' || r.status === 'hook_timeout') void r.status;
    return r;
  } finally {
    await s.close();
  }
}
