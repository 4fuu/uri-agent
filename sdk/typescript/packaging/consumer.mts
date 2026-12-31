import { openSession, startTurn, SessionOpenError } from '@4fu/uat-sdk';
import type { SessionOptions, RunResult, SessionCloseResult, TurnResult } from '@4fu/uat-sdk';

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
