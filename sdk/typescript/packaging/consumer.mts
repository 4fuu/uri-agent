import {
  openAgentSession, openSession, startAgentTurn, startTurn, SessionOpenError, defineCustomTool, imageBlock,
} from '@4fu/uat-sdk';
import type {
  AgentEvent, AgentInput, AgentSession, AgentSessionCloseResult, AgentSessionOptions, AgentSubmission,
  AgentTurnResult, CustomToolResult, RunResult, SessionCloseResult, SessionOptions, ToolApprover, TurnResult,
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
