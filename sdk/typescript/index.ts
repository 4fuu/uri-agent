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
interface NativeV3Frame {
  kind: 'update' | 'approval' | 'final';
  inputId: number;
  data?: string;
  token?: Uint8Array;
  status?: number;
  text?: string;
}

interface NativeV3SessionHandle {
  submit(inputJson: string): { status: 'submitted'; id: number } | { status: string };
  cancel(inputId: number): number;
  decide(inputId: number, token: Uint8Array, allow: boolean): number;
  close(): Promise<SessionCloseResult>;
  closeStatus(): SessionCloseResult['status'] | null | undefined;
  dispose(): void;
}

const native = isMainThread ? createRequire(import.meta.url)(addon) as {
  start(model: string, endpoint: string, key: string, cwd: string, data: string,
        prompt: string, read: boolean): Pick<Turn, 'result' | 'cancel'>;
  openSession(model: string, endpoint: string, key: string, cwd: string, data: string,
              resume: string | null, read: boolean): Promise<
    | { status: 'ok'; sessionId: string; session: NativeSessionHandle }
    | { status: 'invalid' | 'failed' }
  >;
  openAgentSession(optionsJson: string, onFrame: (frame: NativeV3Frame) => void): Promise<
    | { status: 'ok'; sessionId: string; session: NativeV3SessionHandle }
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

function makeDisposer(handle: { dispose(): void }): () => void {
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

// ---------------------------------------------------------------------------
// Streaming agent v3 API (uat_v3_*).
// v1 startTurn and v2 openSession above keep their existing contracts.
// ---------------------------------------------------------------------------

export type AgentToolName = 'read' | 'write' | 'edit' | 'bash' | 'grep' | 'apply_patch';
export type AgentApi = 'openai-completions' | 'openai-responses' | 'anthropic-messages' | 'google-generative-ai';
export type AgentThinking = 'off' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max';

export type AgentSystemPrompt =
  | { mode: 'inherit' }
  | { mode: 'append'; content: string }
  | { mode: 'replace'; content: string };

export interface AgentTextBlock {
  type: 'text';
  text: string;
}

export interface AgentImageBlock {
  type: 'image';
  /** e.g. image/png, image/jpeg, image/gif, image/webp */
  mimeType: string;
  /** Inline base64-encoded image bytes (no data: URL prefix). */
  data: string;
}

export type AgentContentBlock = AgentTextBlock | AgentImageBlock;
export type AgentInput = string | readonly AgentContentBlock[] | { content: readonly AgentContentBlock[] };

export interface ToolApprovalRequest {
  readonly inputId: number;
  readonly name: string;
  readonly arguments: Record<string, unknown>;
}

/**
 * Only a resolved literal `true` permits the tool call. Missing approver,
 * thrown/rejected errors, non-boolean truthy values and undefined all deny.
 */
export type ToolApprover = (request: ToolApprovalRequest) => boolean | PromiseLike<boolean>;

export interface AgentSessionOptions {
  model: string;
  endpoint: string;
  key: string;
  cwd: string;
  /** Absolute private data directory outside cwd. */
  data: string;
  /** Omit or pass null for a fresh persistent root; exact idle v3 session ID to resume. */
  resume?: string | null;
  /** Distinct names from read/write/edit/bash/grep/apply_patch. Own property only; default []. */
  tools?: readonly AgentToolName[];
  systemPrompt?: AgentSystemPrompt;
  api?: AgentApi;
  provider?: string;
  thinking?: AgentThinking;
  contextWindow?: number;
  maxOutputTokens?: number;
  headers?: Record<string, string>;
  /** Must be true on open to submit image blocks. Default false. */
  imageInput?: boolean;
  /** Session default tool approver. Omit to deny every tool call that asks for approval. */
  approve?: ToolApprover;
  /** Observes every stream event for this session. Listener exceptions are isolated. */
  onEvent?: (event: AgentEvent) => void;
}

export interface AgentRunOptions {
  signal?: AbortSignal;
  /** Per-input approver overriding the session's `approve` for this input. */
  approve?: ToolApprover;
  /** Per-input observer in addition to the session's `onEvent`. */
  onEvent?: (event: AgentEvent) => void;
}

export interface PersistedAgentUpdate {
  readonly update: 'persisted';
  readonly event: { readonly sequence: number; readonly kind: string; readonly [key: string]: unknown };
}

export interface TransientAgentUpdate {
  readonly update: 'transient';
  readonly event: { readonly kind: string; readonly [key: string]: unknown };
}

export interface GapAgentUpdate {
  readonly update: 'gap';
  readonly after: number;
}

export type AgentStreamUpdate = PersistedAgentUpdate | TransientAgentUpdate | GapAgentUpdate;

export type AgentEvent =
  | { readonly type: 'update'; readonly inputId: number; readonly update: AgentStreamUpdate }
  | { readonly type: 'approval'; readonly inputId: number; readonly request: ToolApprovalRequest }
  | { readonly type: 'final'; readonly inputId: number; readonly result: AgentTurnResult };

export type AgentTurnResult =
  | { id: number | null; status: 'completed'; text: string }
  | { id: number | null; status: 'cancelled' | 'busy' | 'invalid' | 'unknown' | 'failed' | 'close_failed' };

export type AgentSubmission =
  | {
      readonly status: 'submitted';
      readonly id: number;
      readonly result: Promise<AgentTurnResult>;
      /** Idempotently cancels only this input ID. Late calls never affect later inputs. */
      cancel(): void;
    }
  | { readonly status: 'busy' | 'cancelled' | 'invalid' | 'unknown' | 'failed' };

export type AgentSessionCloseResult = SessionCloseResult;

export interface AgentEventStream extends AsyncIterable<AgentEvent> {
  readonly id: number | null;
  readonly status: 'submitted' | 'busy' | 'cancelled' | 'invalid' | 'unknown' | 'failed';
  readonly result: Promise<AgentTurnResult>;
  cancel(): void;
}

export interface AgentSession {
  readonly id: string;
  readonly closed: boolean;
  submit(input: AgentInput, options?: AgentRunOptions): AgentSubmission;
  run(input: AgentInput, options?: AgentRunOptions): Promise<AgentTurnResult>;
  /** Real-time async iterable over events for one input; always ends with a `final` event. */
  stream(input: AgentInput, options?: AgentRunOptions): AgentEventStream;
  close(): Promise<AgentSessionCloseResult>;
}

export interface AgentTurnOptions extends AgentSessionOptions {
  input?: AgentInput;
  /** Shorthand for a single text block. Pass either `input` or `prompt`, not both. */
  prompt?: string;
  signal?: AbortSignal;
}

const AGENT_TOOLS: readonly string[] = ['read', 'write', 'edit', 'bash', 'grep', 'apply_patch'];
const AGENT_APIS: readonly string[] = ['openai-completions', 'openai-responses', 'anthropic-messages', 'google-generative-ai'];
const AGENT_THINKING: readonly string[] = ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'];

/** Convenience helper converting bytes or base64 into a typed inline image block. */
export function imageBlock(data: Uint8Array | string, mimeType: string): AgentImageBlock {
  checkString(mimeType);
  const base64 = typeof data === 'string' ? data : Buffer.from(data).toString('base64');
  checkString(base64);
  return { type: 'image', mimeType, data: base64 };
}

function checkAgentSignal(value: unknown): AbortSignal | undefined {
  if (value === undefined) return undefined;
  if (value === null || typeof value !== 'object' ||
      typeof (value as AbortSignal).aborted !== 'boolean' ||
      typeof (value as AbortSignal).addEventListener !== 'function' ||
      typeof (value as AbortSignal).removeEventListener !== 'function') {
    throw new TypeError('Expected an AbortSignal');
  }
  return value as AbortSignal;
}

function buildInputJson(input: AgentInput): string {
  let rawBlocks: readonly AgentContentBlock[];
  if (typeof input === 'string') {
    rawBlocks = [{ type: 'text', text: input }];
  } else if (Array.isArray(input)) {
    rawBlocks = input;
  } else if (input !== null && typeof input === 'object' &&
             Array.isArray((input as { content?: unknown }).content)) {
    rawBlocks = (input as { content: readonly AgentContentBlock[] }).content;
  } else {
    throw new TypeError('Expected a prompt string, content block array or { content }');
  }
  const content: Array<AgentTextBlock | AgentImageBlock> = rawBlocks.map(block => {
    if (block === null || typeof block !== 'object') throw new TypeError('Expected a content block object');
    if (block.type === 'text') {
      checkString(block.text);
      return { type: 'text', text: block.text };
    }
    if (block.type === 'image') {
      checkString(block.mimeType);
      checkString(block.data);
      return { type: 'image', mimeType: block.mimeType, data: block.data };
    }
    throw new TypeError('Content block type must be text or image');
  });
  return JSON.stringify({ content });
}

function serializeAgentOptions(options: AgentSessionOptions): string {
  if (options === null || typeof options !== 'object') throw new TypeError('Expected agent session options');
  const { model, endpoint, key, cwd, data, resume } = options;
  for (const value of [model, endpoint, key, cwd, data]) checkString(value);
  if (resume !== undefined && resume !== null) checkString(resume);

  const json: Record<string, unknown> = { model, endpoint, key, cwd, data, resume: resume ?? null };

  if (Object.hasOwn(options, 'tools') && options.tools !== undefined) {
    const tools = options.tools;
    if (!Array.isArray(tools)) throw new TypeError('Expected tools to be an array');
    const seen = new Set<string>();
    for (const t of tools) {
      if (typeof t !== 'string' || !AGENT_TOOLS.includes(t) || seen.has(t)) {
        throw new TypeError('tools must contain distinct supported tool names');
      }
      seen.add(t);
    }
    json.tools = [...tools];
  }

  if (options.systemPrompt !== undefined) {
    const sp = options.systemPrompt;
    if (sp === null || typeof sp !== 'object' ||
        (sp.mode !== 'inherit' && sp.mode !== 'append' && sp.mode !== 'replace')) {
      throw new TypeError('Invalid systemPrompt mode');
    }
    if (sp.mode === 'inherit') json.system_prompt = { mode: 'inherit' };
    else {
      checkString(sp.content);
      json.system_prompt = { mode: sp.mode, content: sp.content };
    }
  }

  if (options.api !== undefined) {
    if (typeof options.api !== 'string' || !AGENT_APIS.includes(options.api)) throw new TypeError('Invalid api');
    json.api = options.api;
  }
  if (options.provider !== undefined) {
    checkString(options.provider);
    json.provider = options.provider;
  }
  if (options.thinking !== undefined) {
    if (typeof options.thinking !== 'string' || !AGENT_THINKING.includes(options.thinking)) {
      throw new TypeError('Invalid thinking level');
    }
    json.thinking = options.thinking;
  }
  if (options.contextWindow !== undefined) {
    if (!Number.isSafeInteger(options.contextWindow) || options.contextWindow <= 0) {
      throw new TypeError('contextWindow must be a positive integer');
    }
    json.context_window = options.contextWindow;
  }
  if (options.maxOutputTokens !== undefined) {
    if (!Number.isSafeInteger(options.maxOutputTokens) || options.maxOutputTokens <= 0) {
      throw new TypeError('maxOutputTokens must be a positive integer');
    }
    json.max_output_tokens = options.maxOutputTokens;
  }
  if (options.headers !== undefined) {
    const headers = options.headers;
    if (headers === null || typeof headers !== 'object' || Array.isArray(headers)) {
      throw new TypeError('Expected headers to be an object of strings');
    }
    const clean: Record<string, string> = {};
    for (const [name, value] of Object.entries(headers)) {
      if (name.length === 0) throw new TypeError('Header names must not be empty');
      checkString(name);
      checkString(value);
      clean[name] = value;
    }
    json.headers = clean;
  }
  if (options.imageInput !== undefined) {
    if (typeof options.imageInput !== 'boolean') throw new TypeError('imageInput must be a boolean');
    json.image_input = options.imageInput;
  }
  if (options.approve !== undefined && typeof options.approve !== 'function') {
    throw new TypeError('approve must be a function');
  }
  if (options.onEvent !== undefined && typeof options.onEvent !== 'function') {
    throw new TypeError('onEvent must be a function');
  }
  return JSON.stringify(json);
}

interface PendingApprovalEntry {
  inputId: number;
  state: 'pending' | 'void' | 'sent';
}

interface V3TurnRecord {
  deferred: PromiseWithResolvers<AgentTurnResult>;
  settled: boolean;
  approver: ToolApprover | undefined;
  onEvent: ((event: AgentEvent) => void) | undefined;
  streamPush: ((event: AgentEvent) => void) | undefined;
  streamFinish: (() => void) | undefined;
  cleanupSignal: (() => void) | undefined;
}

function emitIsolated(fn: ((event: AgentEvent) => void) | undefined, event: AgentEvent): void {
  if (fn === undefined) return;
  try { fn(event); } catch {}
}

const agentV3FrameHandlers = new WeakMap<AgentSession, (frame: NativeV3Frame) => void>();

export function openAgentSession(options: AgentSessionOptions): Promise<AgentSession> {
  if (!native) throw new Error('openAgentSession requires the Node.js main thread');
  const optionsJson = serializeAgentOptions(options);
  const sessionApprove = options.approve;
  const sessionOnEvent = options.onEvent;

  // Native holds onFrame strongly until env teardown. Route through a WeakRef and a
  // WeakMap ephemeron so an unreferenced session wrapper stays collectable and its
  // FinalizationRegistry disposer can close the native session and reap its worker.
  const sessionRefBox: { ref?: WeakRef<AgentSession> } = {};
  return native.openAgentSession(optionsJson, frame => {
    const target = sessionRefBox.ref?.deref();
    if (target !== undefined) agentV3FrameHandlers.get(target)?.(frame);
  }).then(opened => {
    if (opened.status !== 'ok') throw new SessionOpenError(opened.status);
    const handle = opened.session;
    const turns = new Map<number, V3TurnRecord>();
    const pendingApprovals = new Set<PendingApprovalEntry>();
    let closedFlag = false;
    let sessionPoisoned = false;
    let closeAttempt: PromiseWithResolvers<AgentSessionCloseResult> | undefined;
    let closeDelivered = false;

    const invalidateApprovalsFor = (inputId: number) => {
      for (const entry of pendingApprovals) {
        if (entry.inputId === inputId && entry.state === 'pending') {
          entry.state = 'void';
          pendingApprovals.delete(entry);
        }
      }
    };

    const invalidateAllApprovals = () => {
      for (const entry of pendingApprovals) {
        if (entry.state === 'pending') entry.state = 'void';
      }
      pendingApprovals.clear();
    };

    const settleTurn = (inputId: number, result: AgentTurnResult) => {
      const record = turns.get(inputId);
      if (!record || record.settled) return;
      record.settled = true;
      invalidateApprovalsFor(inputId);
      if (record.cleanupSignal !== undefined) {
        try { record.cleanupSignal(); } catch {}
        record.cleanupSignal = undefined;
      }
      turns.delete(inputId);
      if (record.streamFinish !== undefined) {
        try { record.streamFinish(); } catch {}
      }
      record.deferred.resolve(result);
    };

    const settleRemainingAfterClose = (closeStatus: SessionCloseResult['status']) => {
      for (const inputId of [...turns.keys()]) {
        const status = closeStatus === 'closed' ? 'cancelled' : 'unknown';
        if (status === 'unknown') sessionPoisoned = true;
        settleTurn(inputId, { id: inputId, status });
      }
    };

    const startApproval = (inputId: number, token: Uint8Array, data: string | undefined, turn: V3TurnRecord) => {
      let parsed: Record<string, unknown> = {};
      if (typeof data === 'string') {
        try {
          const value: unknown = JSON.parse(data);
          if (value !== null && typeof value === 'object') parsed = value as Record<string, unknown>;
        } catch {
          parsed = {};
        }
      }
      const name = typeof parsed.name === 'string' ? parsed.name
                 : (typeof parsed.tool === 'string' ? parsed.tool : '');
      const rawArgs = parsed.arguments;
      const args = rawArgs !== null && typeof rawArgs === 'object' && !Array.isArray(rawArgs)
        ? rawArgs as Record<string, unknown> : {};
      const request: ToolApprovalRequest = Object.freeze({ inputId, name, arguments: args });

      emitIsolated(sessionOnEvent, { type: 'approval', inputId, request });
      emitIsolated(turn.onEvent, { type: 'approval', inputId, request });
      if (turn.streamPush !== undefined) turn.streamPush({ type: 'approval', inputId, request });

      if (closedFlag || turn.settled) return;
      const entry: PendingApprovalEntry = { inputId, state: 'pending' };
      pendingApprovals.add(entry);
      const approver = turn.approver;

      const decision = approver === undefined
        ? Promise.resolve(false)
        : Promise.resolve().then(() => approver(request)).then(value => value === true, () => false);

      void decision.then(allow => {
        pendingApprovals.delete(entry);
        if (entry.state !== 'pending' || closedFlag) return;
        entry.state = 'sent';
        let rc = 5;
        try { rc = handle.decide(inputId, token, allow); } catch { rc = 5; }
        if (rc === 5) sessionPoisoned = true;
      }, () => {
        pendingApprovals.delete(entry);
      }).catch(() => {});
    };

    const handleFrame = (frame: NativeV3Frame) => {
      try {
        const turn = turns.get(frame.inputId);
        if (frame.kind === 'final') {
          const st = frame.status;
          let result: AgentTurnResult;
          if (st === 0) {
            result = { id: frame.inputId, status: 'completed', text: typeof frame.text === 'string' ? frame.text : '' };
          } else if (st === 3) {
            result = { id: frame.inputId, status: 'cancelled' };
          } else if (st === 2) {
            result = { id: frame.inputId, status: 'failed' };
          } else if (st === 1) {
            result = { id: frame.inputId, status: 'invalid' };
          } else {
            result = { id: frame.inputId, status: 'unknown' };
            sessionPoisoned = true;
          }
          if (turn !== undefined) {
            if (turn.streamPush !== undefined) turn.streamPush({ type: 'final', inputId: frame.inputId, result });
            emitIsolated(sessionOnEvent, { type: 'final', inputId: frame.inputId, result });
            emitIsolated(turn.onEvent, { type: 'final', inputId: frame.inputId, result });
            settleTurn(frame.inputId, result);
          }
          return;
        }
        if (turn === undefined || turn.settled || closedFlag) return;

        if (frame.kind === 'update') {
          let update: AgentStreamUpdate;
          try {
            update = JSON.parse(frame.data ?? '') as AgentStreamUpdate;
          } catch {
            sessionPoisoned = true;
            try { handle.cancel(frame.inputId); } catch {}
            invalidateApprovalsFor(frame.inputId);
            settleTurn(frame.inputId, { id: frame.inputId, status: 'unknown' });
            return;
          }
          if (update === null || typeof update !== 'object' || typeof update.update !== 'string') {
            sessionPoisoned = true;
            try { handle.cancel(frame.inputId); } catch {}
            settleTurn(frame.inputId, { id: frame.inputId, status: 'unknown' });
            return;
          }
          const event: AgentEvent = { type: 'update', inputId: frame.inputId, update };
          if (turn.streamPush !== undefined) turn.streamPush(event);
          emitIsolated(sessionOnEvent, event);
          emitIsolated(turn.onEvent, event);
          return;
        }

        if (frame.kind === 'approval') {
          startApproval(frame.inputId, frame.token ?? new Uint8Array(32), frame.data, turn);
        }
      } catch {
        sessionPoisoned = true;
        settleTurn(frame.inputId, { id: frame.inputId, status: 'unknown' });
      }
    };

    const submit = (input: AgentInput, runOptions?: AgentRunOptions): AgentSubmission => {
      const inputJson = buildInputJson(input);
      let signal: AbortSignal | undefined;
      if (runOptions !== undefined) {
        if (runOptions === null || typeof runOptions !== 'object') throw new TypeError('Expected run options');
        signal = checkAgentSignal(runOptions.signal);
        if (runOptions.approve !== undefined && typeof runOptions.approve !== 'function') {
          throw new TypeError('approve must be a function');
        }
        if (runOptions.onEvent !== undefined && typeof runOptions.onEvent !== 'function') {
          throw new TypeError('onEvent must be a function');
        }
      }

      if (closedFlag) return { status: 'invalid' };
      if (sessionPoisoned) return { status: 'unknown' };
      if (signal?.aborted) return { status: 'cancelled' };

      let nativeSub: { status: string; id?: number };
      try { nativeSub = handle.submit(inputJson); } catch { return { status: 'invalid' }; }
      if (nativeSub.status !== 'submitted' || typeof nativeSub.id !== 'number') {
        if (nativeSub.status === 'unknown') sessionPoisoned = true;
        const status = nativeSub.status;
        if (status === 'busy' || status === 'cancelled' || status === 'invalid' || status === 'unknown') {
          return { status };
        }
        return { status: 'failed' };
      }

      const id = nativeSub.id;
      const deferred = Promise.withResolvers<AgentTurnResult>();
      const record: V3TurnRecord = {
        deferred,
        settled: false,
        approver: runOptions?.approve ?? sessionApprove,
        onEvent: runOptions?.onEvent,
        streamPush: undefined,
        streamFinish: undefined,
        cleanupSignal: undefined,
      };
      turns.set(id, record);

      const cancelTurn = () => {
        invalidateApprovalsFor(id);
        try { handle.cancel(id); } catch {}
      };

      if (signal !== undefined) {
        const onAbort = () => { cancelTurn(); };
        try {
          signal.addEventListener('abort', onAbort, { once: true });
          record.cleanupSignal = () => {
            try { signal.removeEventListener('abort', onAbort); } catch {}
          };
          if (signal.aborted) cancelTurn();
        } catch {
          cancelTurn();
        }
      }

      return { status: 'submitted', id, result: deferred.promise, cancel: cancelTurn };
    };

    const makeStream = (input: AgentInput, runOptions?: AgentRunOptions): AgentEventStream => {
      const queue: AgentEvent[] = [];
      let finished = false;
      let wake: (() => void) | undefined;

      const sub = submit(input, runOptions);
      if (sub.status !== 'submitted') {
        finished = true;
        const result: AgentTurnResult = { id: null, status: sub.status };
        return {
          id: null,
          status: sub.status,
          result: Promise.resolve(result),
          cancel() {},
          async *[Symbol.asyncIterator]() {
            // No turn started: empty stream, result reports the rejection status.
          },
        };
      }

      const record = turns.get(sub.id);
      if (record !== undefined) {
        record.streamPush = event => {
          if (finished) return;
          queue.push(event);
          if (wake !== undefined) {
            const w = wake;
            wake = undefined;
            w();
          }
        };
        record.streamFinish = () => {
          finished = true;
          if (wake !== undefined) {
            const w = wake;
            wake = undefined;
            w();
          }
        };
      }

      const iterator = async function* (): AsyncGenerator<AgentEvent> {
        let completedYielded = false;
        try {
          for (;;) {
            if (queue.length > 0) {
              const nextEvent = queue.shift()!;
              if (nextEvent.type === 'final') completedYielded = true;
              yield nextEvent;
              if (completedYielded) return;
              continue;
            }
            if (finished) return;
            await new Promise<void>(resolve => { wake = resolve; });
          }
        } finally {
          finished = true;
        }
      };

      return {
        id: sub.id,
        status: 'submitted',
        result: sub.result,
        cancel: sub.cancel,
        [Symbol.asyncIterator]: iterator,
      };
    };

    const session: AgentSession = {
      id: opened.sessionId,
      get closed() { return closedFlag; },
      submit,
      async run(input: AgentInput, runOptions?: AgentRunOptions): Promise<AgentTurnResult> {
        const sub = submit(input, runOptions);
        if (sub.status !== 'submitted') return { id: null, status: sub.status };
        return sub.result;
      },
      stream: makeStream,
      close(): Promise<AgentSessionCloseResult> {
        closedFlag = true;
        invalidateAllApprovals();
        if (closeAttempt) {
          if (!closeDelivered) {
            const status = handle.closeStatus();
            if (status != null) {
              closeDelivered = true;
              settleRemainingAfterClose(status);
              closeAttempt.resolve({ status });
            }
          }
          return closeAttempt.promise;
        }
        const nativeClose = handle.close();
        if (handle.closeStatus() === null) return Promise.resolve({ status: 'failed' });
        const attempt = Promise.withResolvers<AgentSessionCloseResult>();
        void nativeClose.then(result => {
          if (closeDelivered) return;
          closeDelivered = true;
          settleRemainingAfterClose(result.status);
          attempt.resolve(result);
        }, attempt.reject);
        closeAttempt = attempt;
        return attempt.promise;
      },
    };

    agentV3FrameHandlers.set(session, handleFrame);
    sessionRefBox.ref = new WeakRef(session);
    finalizer.register(session, makeDisposer(handle));
    return session;
  });
}

/**
 * One-shot Streaming agent v3 call: opens a persistent session, runs one input to
 * its final result, and closes (reaping the worker) before resolving.
 * Argument errors reject with TypeError; open errors reject with SessionOpenError.
 */
export async function startAgentTurn(options: AgentTurnOptions): Promise<AgentTurnResult> {
  if (options === null || typeof options !== 'object') throw new TypeError('Expected agent turn options');
  if (options.input !== undefined && options.prompt !== undefined) {
    throw new TypeError('Pass either input or prompt, not both');
  }
  const input: AgentInput = options.prompt !== undefined ? options.prompt : options.input as AgentInput;
  if (options.prompt !== undefined) checkString(options.prompt);
  else if (options.input !== undefined) buildInputJson(input);
  else throw new TypeError('Expected input or prompt');
  const signal = checkAgentSignal(options.signal);

  if (signal?.aborted) return { id: null, status: 'cancelled' };
  const { input: _input, prompt: _prompt, signal: _signal, approve: _approve, onEvent: _onEvent, ...sessionOptions } = options;
  const session = await openAgentSession(sessionOptions);
  try {
    const result = await session.run(input, { signal, approve: options.approve, onEvent: options.onEvent });
    const closed = await session.close();
    if (result.status === 'completed' && closed.status !== 'closed') {
      return { id: result.id, status: 'close_failed' };
    }
    return result;
  } catch (err) {
    await session.close().catch(() => {});
    throw err;
  }
}
