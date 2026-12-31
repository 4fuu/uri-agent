import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { isMainThread } from 'node:worker_threads';

export interface TurnOptions {
  model: string;
  endpoint: string;
  key: string;
  cwd: string;
  data: string;
  prompt: string;
  tools?: 'none' | 'read';
}

export type TurnResult =
  | { status: 'completed'; text: string }
  | { status: 'cancelled' | 'invalid' | 'failed' | 'close_failed' };

export interface Turn {
  readonly result: Promise<TurnResult>;
  cancel(): void;
  close(): Promise<TurnResult>;
}

export interface SessionOptions {
  model: string;
  endpoint: string;
  key: string;
  cwd: string;
  data: string;
  /** Omit to create a fresh bound root. Otherwise an exact idle session ID for strict resume. */
  resume?: string;
  /** Defaults to 'none'. Only an own 'read' property enables read. */
  tools?: 'none' | 'read';
}

export type SessionCloseResult =
  | { status: 'closed' }
  | { status: 'failed' | 'unknown' | 'invalid' };

export type SessionTurnResult =
  | { id: number; status: 'completed'; text: string }
  | { id: number; status: 'cancelled' | 'failed' | 'unknown' | 'invalid' };

export type SessionSubmission =
  | {
      status: 'submitted';
      readonly id: number;
      readonly result: Promise<SessionTurnResult>;
      cancel(): void;
    }
  | { status: 'busy' | 'invalid' | 'unknown' | 'failed' };

export type RunResult =
  | SessionTurnResult
  | { id: null; status: 'cancelled' | 'busy' | 'invalid' | 'unknown' | 'failed' };

export interface RunOptions {
  signal?: AbortSignal;
}

export interface Session {
  /** Durable session ID to pass as `resume` to a later `openSession` call. */
  readonly id: string;
  /** True once `close()` has been called on this wrapper. */
  readonly closed: boolean;
  /**
   * Submits one prompt and waits on a dedicated native thread. Handle-local IDs
   * start at 1 and increase by one per accepted submission on this handle.
   * Competing submissions while one is outstanding return `{ status: 'busy' }`.
   * Throws synchronously on malformed prompt strings.
   */
  submit(prompt: string): SessionSubmission;
  /**
   * Sequential convenience over `submit()`. Supports cancellation through an
   * `AbortSignal`. When no turn starts, resolves with `id: null`.
   * Precedence: argument validation (`TypeError`) -> closed/closing session
   * (`'invalid'`) -> pre-aborted signal (`'cancelled'`) -> submit.
   */
  run(prompt: string, options?: RunOptions): Promise<RunResult>;
  /**
   * Idempotently closes the session. Cancels any active turn, lets native calls
   * return, then runs exclusive `uat_v2_close` off the event loop. Repeated calls
   * return the identical promise unless setup failed before native close began.
   * In that case, call close again to retry disposal, never to reopen the session.
   */
  close(): Promise<SessionCloseResult>;
}

export type SessionOpenFailure = 'invalid' | 'failed';

export class SessionOpenError extends Error {
  readonly status: SessionOpenFailure;

  constructor(status: SessionOpenFailure) {
    super(status === 'invalid'
      ? 'Invalid session options or paths'
      : 'Session open or strict resume failed');
    this.name = 'SessionOpenError';
    this.status = status;
  }
}

interface NativeSessionHandle {
  submit(prompt: string): SessionSubmission;
  close(): Promise<SessionCloseResult>;
  /** null before startup, undefined while running, otherwise the final status. */
  closeStatus(): SessionCloseResult['status'] | null | undefined;
  dispose(): void;
}

const addon = existsSync(new URL('./uat.node', import.meta.url))
  ? './uat.node'
  : `./${process.platform}-${process.arch}/uat.node`;
const native = isMainThread ? createRequire(import.meta.url)(addon) as {
  start(model: string, endpoint: string, key: string, cwd: string, data: string,
        prompt: string, read: boolean): Pick<Turn, 'result' | 'cancel'>;
  openSession(model: string, endpoint: string, key: string, cwd: string, data: string,
              resume: string | null, read: boolean): Promise<
    | { status: 'ok'; sessionId: string; session: NativeSessionHandle }
    | { status: 'invalid' | 'failed' }
  >;
} : undefined;

function checkString(value: unknown): asserts value is string {
  if (typeof value !== 'string' || value.includes('\0') || !value.isWellFormed()) {
    throw new TypeError('Expected well-formed strings without NUL');
  }
}

function checkTools(options: object): boolean {
  const tools = Object.hasOwn(options, 'tools') ? (options as { tools?: unknown }).tools : undefined;
  if (tools !== undefined && tools !== 'none' && tools !== 'read') {
    throw new TypeError('Expected none or read');
  }
  return tools === 'read';
}

export function startTurn(options: TurnOptions): Turn {
  if (!native) throw new Error('startTurn requires the Node.js main thread');
  const { model, endpoint, key, cwd, data, prompt } = options;
  for (const value of [model, endpoint, key, cwd, data, prompt]) checkString(value);
  const read = checkTools(options);
  const { result, cancel } = native.start(model, endpoint, key, cwd, data, prompt, read);
  return { result, cancel, close() { cancel(); return result; } };
}

const finalizer = new FinalizationRegistry<() => void>(dispose => dispose());

function makeDisposer(handle: NativeSessionHandle): () => void {
  return () => handle.dispose();
}

export function openSession(options: SessionOptions): Promise<Session> {
  if (!native) throw new Error('openSession requires the Node.js main thread');
  if (options === null || typeof options !== 'object') throw new TypeError('Expected session options');
  const { model, endpoint, key, cwd, data, resume } = options;
  for (const value of [model, endpoint, key, cwd, data]) checkString(value);
  if (resume !== undefined) checkString(resume);
  const read = checkTools(options);

  return native.openSession(model, endpoint, key, cwd, data, resume ?? null, read).then(opened => {
    if (opened.status !== 'ok') throw new SessionOpenError(opened.status);
    const handle = opened.session;
    let closedFlag = false;
    let closeAttempt: PromiseWithResolvers<SessionCloseResult> | undefined;
    let closeDelivered = false;

    const submit = (prompt: string): SessionSubmission => {
      checkString(prompt);
      if (closedFlag) return { status: 'invalid' };
      return handle.submit(prompt);
    };

    const session: Session = {
      id: opened.sessionId,
      get closed() {
        return closedFlag;
      },
      submit,
      async run(prompt: string, runOptions?: RunOptions): Promise<RunResult> {
        if (runOptions !== undefined && (runOptions === null || typeof runOptions !== 'object')) {
          throw new TypeError('Expected run options');
        }
        const signal = runOptions?.signal;
        if (signal !== undefined && (signal === null || typeof signal !== 'object' ||
            typeof signal.aborted !== 'boolean' || typeof signal.addEventListener !== 'function' ||
            typeof signal.removeEventListener !== 'function')) {
          throw new TypeError('Expected an AbortSignal');
        }
        checkString(prompt);
        if (closedFlag) return { id: null, status: 'invalid' };
        if (signal?.aborted) return { id: null, status: 'cancelled' };
        const submission = submit(prompt);
        if (submission.status !== 'submitted') return { id: null, status: submission.status };
        if (signal !== undefined) {
          const onAbort = () => {
            try { submission.cancel(); } catch {}
          };
          const cleanup = () => {
            try { signal.removeEventListener('abort', onAbort); } catch {}
          };
          try {
            signal.addEventListener('abort', onAbort, { once: true });
          } catch (err) {
            submission.cancel();
            throw err;
          }
          if (signal.aborted) submission.cancel();
          void submission.result.then(cleanup, cleanup).catch(() => {});
        }
        return submission.result;
      },
      close(): Promise<SessionCloseResult> {
        closedFlag = true;
        if (closeAttempt) {
          if (!closeDelivered) {
            const status = handle.closeStatus();
            if (status != null) {
              closeDelivered = true;
              closeAttempt.resolve({ status });
            }
          }
          return closeAttempt.promise;
        }
        const nativeClose = handle.close();
        if (handle.closeStatus() === null) return Promise.resolve({ status: 'failed' });
        const attempt = Promise.withResolvers<SessionCloseResult>();
        void nativeClose.then(result => {
          if (closeDelivered) return;
          closeDelivered = true;
          attempt.resolve(result);
        }, attempt.reject);
        closeAttempt = attempt;
        return attempt.promise;
      },
    };
    finalizer.register(session, makeDisposer(handle));
    return session;
  });
}
