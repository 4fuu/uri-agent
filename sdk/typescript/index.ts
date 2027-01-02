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
  kind: 'update' | 'approval' | 'callback' | 'hook' | 'backpressure' | 'final';
  inputId: number;
  data?: string;
  token?: Uint8Array;
  status?: number;
  text?: string;
  dropped?: number;
}

interface NativeV3QueueFrame {
  kind: 'update' | 'approval' | 'callback' | 'hook' | 'accepted' | 'result' | 'closed' | 'final' | 'backpressure' | 'queue_end';
  opId: string;
  inputId: string;
  data?: string;
  token?: Uint8Array;
  status?: number;
  dropped?: number;
}

interface NativeV3SessionHandle {
  submit(inputJson: string): { status: 'submitted'; id?: number; opId?: string } | { status: string };
  command(commandJson: string): { status: 'submitted'; opId: string } | { status: string };
  shutdown(): number;
  cancel(inputId: number): number;
  decide(opId: number | string, token: Uint8Array, allow: boolean): number;
  respond(opId: number | string, token: Uint8Array, responseJson: string): number;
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
  openAgentSession(optionsJson: string, onFrame: (frame: NativeV3Frame | NativeV3QueueFrame) => void, queue?: boolean): Promise<
    | { status: 'ok'; sessionId: string; session: NativeV3SessionHandle }
    | { status: 'invalid' | 'failed' }
  >;
  manageOffline(requestJson: string): Promise<{ status: string; code?: number; data?: string }>;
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
export type AgentSelectedTool = AgentToolName | (string & {});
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
 * `request` and nested `arguments` are deeply frozen and isolated per recipient.
 */
export type ToolApprover = (request: ToolApprovalRequest) => boolean | PromiseLike<boolean>;

export interface CustomToolImage {
  readonly mimeType: 'image/png' | 'image/jpeg' | 'image/gif' | 'image/webp' | (string & {});
  /** Base64 string or raw bytes (converted to base64). */
  readonly data: string | Uint8Array;
}

export type CustomToolResult =
  | { readonly ok: true; readonly content: string; readonly images?: readonly CustomToolImage[] }
  | { readonly ok: false; readonly message: string };

export interface CustomToolContext {
  readonly inputId: number;
  /** Aborts when this input is cancelled, completes or the session closes. */
  readonly signal: AbortSignal;
}

export type CustomToolHandler<A = Record<string, unknown>> =
  (args: A, context: CustomToolContext) => CustomToolResult | PromiseLike<CustomToolResult>;

export interface CustomToolDefinition<A = Record<string, unknown>> {
  readonly name: string;
  readonly description: string;
  /** Object JSON Schema (local fragment references only; additionalProperties: false). */
  readonly parameters: Record<string, unknown>;
  /** Invoked only for a valid native CALLBACK frame after approval and schema validation. */
  readonly execute: CustomToolHandler<A>;
}

/** Typed helper for declaring a host tool and its async function handler. */
export function defineCustomTool<A extends Record<string, unknown>>(definition: CustomToolDefinition<A>): CustomToolDefinition<A> {
  return definition;
}

export interface BeforeInputHookEvent {
  readonly hook: 'before_input';
  readonly inputId: number;
  readonly textBlocks: number;
  readonly imageBlocks: number;
}

export interface BeforeModelHookEvent {
  readonly hook: 'before_model';
  readonly inputId: number;
  readonly attempt: number;
  readonly estimatedContext: number;
}

export interface LifecycleHookContext {
  readonly inputId: number;
  /** Aborts on input cancel, close, hook timeout or turn settlement. */
  readonly signal: AbortSignal;
}

/**
 * Lifecycle hook callback. Only a resolved literal `true` permits proceeding;
 * missing callback, false/non-true values, throws and rejections deny or leave
 * native timeout semantics to produce HOOK_TIMEOUT when expired. Hooks never
 * authorize tools and tool `approve` never answers hooks.
 */
export type BeforeInputHook = (
  event: BeforeInputHookEvent,
  context: LifecycleHookContext,
) => boolean | PromiseLike<boolean>;

export type BeforeModelHook = (
  event: BeforeModelHookEvent,
  context: LifecycleHookContext,
) => boolean | PromiseLike<boolean>;

export interface LifecycleHooksOptions {
  beforeInput?: BeforeInputHook;
  beforeModel?: BeforeModelHook;
  /** Integer 1..600000 ms, default 30000. */
  timeoutMs?: number;
}

export interface AgentSessionOptions {
  model: string;
  endpoint: string;
  key: string;
  cwd: string;
  /** Absolute private data directory outside cwd. */
  data: string;
  /** Omit or pass null for a fresh persistent root; exact idle v3 session ID to resume. */
  resume?: string | null;
  /** Built-in or declared custom tool names. Own property only; default []. Frozen on session. */
  tools?: readonly AgentSelectedTool[];
  /** Host tool declarations with handlers. Declaration alone never enables a tool; select in `tools`. */
  customTools?: readonly CustomToolDefinition<any>[];
  systemPrompt?: AgentSystemPrompt;
  api?: AgentApi;
  provider?: string;
  thinking?: AgentThinking;
  contextWindow?: number;
  maxOutputTokens?: number;
  headers?: Record<string, string>;
  /** Must be true on open to submit or return image blocks. Default false. */
  imageInput?: boolean;
  /** Session default tool approver. Omit to deny every tool call that asks for approval. */
  approve?: ToolApprover;
  /** Observes every stream event for this session. Listener exceptions are isolated. */
  onEvent?: (event: AgentEvent) => void;
  /**
   * Optional lifecycle gates for THIS open handle only. Resume/reopen never inherits
   * or replays hook decisions: pass `hooks` explicitly on every open that wants gates.
   */
  hooks?: LifecycleHooksOptions;
  /** Opt into the v3 task queue: concurrent submit/command, single persistent reader, decimal string IDs. Default false. */
  queue?: boolean;
  /** Requires `queue: true` and exact `resume`. Inspection and explicit `reconcile()` only; no submit/cancel. */
  reconcileOnly?: boolean;
}

export type TaskBudgetPricing =
  | 'auto'
  | 'unknown'
  | {
      readonly input: number;
      readonly output: number;
      readonly cache_read: number;
      readonly cache_write: number;
    };

export interface TaskBudgetOptions {
  /** Safe integer >= 0; 0 blocks the first model request. */
  maxModelCalls?: number;
  /** Safe integer >= 0. */
  maxTokens?: number;
  /** Finite number >= 0 (USD). */
  maxCostUsd?: number;
  /** Default 'auto'; 'unknown' forces unknown pricing; explicit object supplies all four finite nonneg rates per 1M tokens. */
  pricing?: TaskBudgetPricing;
}

export type BudgetExceededReason = 'model_calls' | 'tokens' | 'cost' | 'unknown_price' | (string & {});

export interface TaskBudgetUsage {
  readonly model_calls: number;
  readonly input_tokens: number;
  readonly output_tokens: number;
  readonly reasoning_tokens: number;
  readonly cache_read_tokens: number;
  readonly cache_write_tokens: number;
  readonly total_tokens: number;
  readonly cost_usd: number;
  readonly usage_reports: number;
  readonly unpriced_reports: number;
  readonly unreported_calls: number;
}

export interface TaskBudgetReport {
  readonly usage: TaskBudgetUsage;
  readonly exceeded: BudgetExceededReason | null;
}

export interface AgentRunOptions {
  signal?: AbortSignal;
  /** Per-input approver overriding the session's `approve` for this input. */
  approve?: ToolApprover;
  /** Per-input observer in addition to the session's `onEvent`. */
  onEvent?: (event: AgentEvent) => void;
  /**
   * Per-input JSON Schema for structured output (local fragment refs only).
   * Omit or pass null for ordinary text. Non-object values are rejected on submit
   * with status `'invalid'`. Compile failures finish with `'invalid_schema'`;
   * JSON/schema mismatches finish with `'invalid_output'`. Never auto-retried.
   */
  outputSchema?: Record<string, unknown> | null;
  /**
   * Per-task budget limits and pricing. Omit or null restores unlimited auto-pricing.
   * Invalid limits/rates (including NaN, Infinity, negative or non-safe-integer call/token
   * limits) return status `'invalid'` on submit without being stringified to null.
   */
  budget?: TaskBudgetOptions | null;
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

export interface BudgetAgentUpdate {
  readonly update: 'budget';
  readonly usage: TaskBudgetUsage;
  readonly exceeded: BudgetExceededReason | null;
}

export type AgentStreamUpdate = PersistedAgentUpdate | TransientAgentUpdate | GapAgentUpdate | BudgetAgentUpdate;

export type AgentEvent =
  | { readonly type: 'update'; readonly inputId: number; readonly update: AgentStreamUpdate }
  | { readonly type: 'approval'; readonly inputId: number; readonly request: ToolApprovalRequest }
  | { readonly type: 'callback'; readonly inputId: number; readonly name: string; readonly arguments: Record<string, unknown> }
  | { readonly type: 'final'; readonly inputId: number; readonly result: AgentTurnResult };

export type AgentTurnResult =
  | { id: number | null; status: 'completed'; text: string; value: unknown; budget?: TaskBudgetReport }
  | { id: number | null; status: 'completed'; text: string; budget?: TaskBudgetReport }
  | { id: number | null; status: 'budget_exceeded' | 'hook_denied' | 'hook_timeout' | 'invalid_output' | 'invalid_schema' | 'cancelled' | 'busy' | 'invalid' | 'unknown' | 'failed' | 'close_failed'; budget?: TaskBudgetReport };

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

/** Nonzero canonical decimal uint64 string (never a JS Number). */
export type AgentDecimalId = string;

export type AgentQueueTaskStatus =
  | 'completed'
  | 'cancelled'
  | 'interrupted'
  | 'unexecuted'
  | 'budget_exceeded'
  | 'hook_denied'
  | 'hook_timeout'
  | 'invalid_output'
  | 'invalid_schema'
  | 'busy'
  | 'invalid'
  | 'unknown'
  | 'failed'
  | 'close_failed';

/** Verbatim task ledger record from ABI.md (64-bit IDs stay decimal strings). */
export interface AgentTaskRecord {
  readonly input_id: string;
  readonly kind: string;
  readonly state: string;
  readonly status: number | null;
  readonly absorbed_by: string | null;
  readonly text: string | null;
  readonly reason: unknown;
  readonly budget: TaskBudgetReport | null;
  readonly output_schema: unknown;
  /** Ledger flag for whether the answer-producing task used a schema (main task's flag for absorbed steers); falls back to submission option only when absent. */
  readonly structured?: boolean;
  readonly start_sequence: number | null;
  readonly end_sequence: number | null;
  readonly orphaned: boolean;
  readonly [key: string]: unknown;
}

export type AgentQueueTaskResult =
  | {
      readonly opId: string;
      readonly inputId: string | null;
      readonly status: 'completed';
      readonly state?: string;
      readonly text: string;
      readonly value?: unknown;
      readonly task?: AgentTaskRecord;
      readonly budget?: TaskBudgetReport;
    }
  | {
      readonly opId: string;
      readonly inputId: string | null;
      readonly status: Exclude<AgentQueueTaskStatus, 'completed'>;
      readonly state?: string;
      readonly task?: AgentTaskRecord;
      readonly budget?: TaskBudgetReport;
    };

export interface QueueToolApprovalRequest {
  readonly opId: string;
  readonly inputId: string | null;
  readonly name: string;
  readonly arguments: Record<string, unknown>;
}

export type QueueToolApprover = (request: QueueToolApprovalRequest) => boolean | PromiseLike<boolean>;

export interface QueueCustomToolContext {
  readonly opId: string;
  readonly inputId: string | null;
  readonly signal: AbortSignal;
}

export interface QueueBeforeInputHookEvent {
  readonly hook: 'before_input';
  readonly opId: string;
  readonly inputId: string | null;
  readonly textBlocks: number;
  readonly imageBlocks: number;
}

export interface QueueBeforeModelHookEvent {
  readonly hook: 'before_model';
  readonly opId: string;
  readonly inputId: string | null;
  readonly attempt: number;
  readonly estimatedContext: number;
}

export interface QueueLifecycleHookContext {
  readonly opId: string;
  readonly inputId: string | null;
  readonly signal: AbortSignal;
}

export interface AgentQueueSessionOptions extends Omit<
  AgentSessionOptions,
  'queue' | 'reconcileOnly' | 'approve' | 'onEvent' | 'hooks' | 'customTools'
> {
  queue: true;
  reconcileOnly?: boolean;
  approve?(request: ToolApprovalRequest | QueueToolApprovalRequest): boolean | PromiseLike<boolean>;
  onEvent?(event: AgentQueueEvent): void;
  hooks?: {
    beforeInput?(event: BeforeInputHookEvent | QueueBeforeInputHookEvent, context: LifecycleHookContext | QueueLifecycleHookContext): boolean | PromiseLike<boolean>;
    beforeModel?(event: BeforeModelHookEvent | QueueBeforeModelHookEvent, context: LifecycleHookContext | QueueLifecycleHookContext): boolean | PromiseLike<boolean>;
    timeoutMs?: number;
  };
  customTools?: readonly {
    readonly name: string;
    readonly description: string;
    readonly parameters: Record<string, unknown>;
    execute?(args: any, context: CustomToolContext | QueueCustomToolContext): CustomToolResult | PromiseLike<CustomToolResult>;
  }[];
}

export interface AgentQueueRunOptions {
  signal?: AbortSignal;
  approve?: QueueToolApprover;
  onEvent?: (event: AgentQueueEvent) => void;
  outputSchema?: Record<string, unknown> | null;
  budget?: TaskBudgetOptions | null;
  /** Queue submission kind: `'prompt'` (default) or `'steer'`. */
  mode?: 'prompt' | 'steer';
}

export type AgentQueueEvent =
  | { readonly type: 'accepted'; readonly opId: string; readonly inputId: string; readonly kind: string }
  | { readonly type: 'update'; readonly opId: string | null; readonly inputId: string | null; readonly update: AgentStreamUpdate }
  | { readonly type: 'approval'; readonly opId: string; readonly inputId: string | null; readonly request: QueueToolApprovalRequest }
  | { readonly type: 'callback'; readonly opId: string; readonly inputId: string | null; readonly name: string; readonly arguments: Record<string, unknown> }
  | { readonly type: 'final'; readonly opId: string; readonly inputId: string | null; readonly result: AgentQueueTaskResult }
  | { readonly type: 'closed' };

export type AgentQueueSubmission =
  | {
      readonly status: 'submitted';
      /** Handle-local operation ID as exact decimal string (use before ACCEPTED for cancel/identification). */
      readonly opId: string;
      readonly result: Promise<AgentQueueTaskResult>;
      /** Fire-and-forget cancel by op_id (works even before unread ACCEPTED). Outcome arrives via `result`/FINAL. */
      cancel(): void;
    }
  | { readonly status: 'busy' | 'cancelled' | 'invalid' | 'unknown' | 'failed' };

export type AgentQueueCommand =
  | { readonly op: 'get'; readonly inputId: string }
  | { readonly op: 'wait'; readonly inputId: string }
  | { readonly op: 'list'; readonly afterInputId?: string; readonly limit?: number }
  | { readonly op: 'cancel'; readonly opId: string }
  | { readonly op: 'cancel'; readonly inputId: string }
  | { readonly op: 'reconcile' };

export interface AgentListTasksOptions {
  /** Exclusive cursor (nonzero decimal string); omit for the first page. */
  afterInputId?: string;
  /** 1..100, default 50. */
  limit?: number;
}

export interface AgentTaskListPage {
  readonly tasks: AgentTaskRecord[];
  readonly nextAfter: string | null;
  readonly hasMore: boolean;
}

export interface AgentCancelResult {
  readonly inputId: string | null;
  readonly absorbedBy: string | null;
}

export type AgentCommandErrorCode = 'invalid' | 'failed' | 'unknown' | 'cancelled' | 'busy';

/** Nonzero command RESULT or command transport failure. `unknown` means outcome uncertain: never auto-retry. */
export class AgentCommandError extends Error {
  readonly code: AgentCommandErrorCode;
  readonly statusCode: number;
  constructor(code: AgentCommandErrorCode, statusCode: number, message?: string) {
    super(message ?? `Agent queue command failed: ${code} (${statusCode})`);
    this.name = 'AgentCommandError';
    this.code = code;
    this.statusCode = statusCode;
  }
}

export interface AgentQueueSession {
  readonly id: string;
  readonly closed: boolean;
  readonly queue: true;
  readonly reconcileOnly: boolean;
  submit(input: AgentInput, options?: AgentQueueRunOptions): AgentQueueSubmission;
  run(input: AgentInput, options?: AgentQueueRunOptions): Promise<AgentQueueTaskResult>;
  /**
   * Sends a typed ledger command. Cancel commands accepted for transmission also apply local host
   * cancellation synchronously (void tokens, abort in-flight signals, block late decisions). Rejects
   * with AgentCommandError on nonzero RESULT status or send failure. Throws TypeError synchronously on
   * malformed command keys/IDs.
   */
  command(command: AgentQueueCommand): Promise<unknown>;
  getTask(inputId: string): Promise<AgentTaskRecord | null>;
  waitTask(inputId: string): Promise<AgentTaskRecord | null>;
  listTasks(options?: AgentListTasksOptions): Promise<AgentTaskListPage>;
  /**
   * Cancels by exactly one of `opId` or `inputId`. Rejects with AgentCommandError on command error.
   * Throws TypeError synchronously if `target` has extra keys (`op`, `input_id`, etc.) or invalid IDs;
   * the target object is never spread into command JSON.
   */
  cancelTask(target: { opId: string } | { inputId: string }): Promise<AgentCancelResult>;
  /** Reconciliation handles only (`reconcileOnly: true`). */
  reconcile(): Promise<{ reconciled: boolean }>;
  /** Stop admission, cancel outstanding work and let the persistent reader drain to `closed` event (`CLOSED`). */
  shutdown(): void;
  close(): Promise<AgentSessionCloseResult>;
}

export type ManageErrorCode = 'invalid' | 'failed' | 'cancelled' | 'busy' | 'unknown';

/** Offline management failure. `unknown` or mutation `'unknown'` means outcome uncertain: never auto-retry. */
export class ManageError extends Error {
  readonly code: ManageErrorCode;
  readonly statusCode: number;
  constructor(code: ManageErrorCode, statusCode: number, message?: string) {
    super(message ?? `Offline session management failed: ${code} (${statusCode})`);
    this.name = 'ManageError';
    this.code = code;
    this.statusCode = statusCode;
  }
}

export interface ManageListCommand {
  readonly op: 'list';
  readonly after?: string;
  readonly limit?: number;
}

export interface ManageHistoryCommand {
  readonly op: 'history';
  readonly session_id: string;
  readonly after?: string;
  readonly limit?: number;
}

export interface ManageRenameCommand {
  readonly op: 'rename';
  readonly session_id: string;
  readonly name: string;
}

export interface ManageArchiveCommand {
  readonly op: 'archive' | 'restore';
  readonly session_id: string;
}

export type ManageSessionsCommand = ManageListCommand | ManageHistoryCommand | ManageRenameCommand | ManageArchiveCommand;

export interface ManageSessionListResult {
  readonly sessions: readonly unknown[];
  readonly has_more: boolean;
  readonly next_after: string | null;
  readonly [key: string]: unknown;
}

export interface ManageHistoryResult {
  readonly events: readonly unknown[];
  readonly has_more: boolean;
  readonly next_after: string | null;
  readonly [key: string]: unknown;
}

export interface ManageRenameResult {
  readonly name: string;
  readonly [key: string]: unknown;
}

export interface ManageArchiveResult {
  readonly archived: boolean;
  readonly [key: string]: unknown;
}

export type ManageSessionsResult = ManageSessionListResult | ManageHistoryResult | ManageRenameResult | ManageArchiveResult;

export interface ManageSessionsOptions<C extends ManageSessionsCommand = ManageSessionsCommand> {
  cwd: string;
  data: string;
  command: C;
}

export interface AgentTurnOptions extends Omit<AgentSessionOptions, 'queue' | 'reconcileOnly'> {
  input?: AgentInput;
  /** Shorthand for a single text block. Pass either `input` or `prompt`, not both. */
  prompt?: string;
  signal?: AbortSignal;
  /** Per-task structured output schema; omit or null for plain text. */
  outputSchema?: Record<string, unknown> | null;
  /** Per-task budget limits and pricing; omit or null for unlimited auto pricing. */
  budget?: TaskBudgetOptions | null;
}

const AGENT_TOOLS: readonly string[] = ['read', 'write', 'edit', 'bash', 'grep', 'apply_patch'];
const AGENT_RESERVED_HOST_NAMES: readonly string[] = ['write_binary', 'code_exec', 'mcp'];
const AGENT_APIS: readonly string[] = ['openai-completions', 'openai-responses', 'anthropic-messages', 'google-generative-ai'];
const AGENT_THINKING: readonly string[] = ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'];
const HOST_IMAGE_MIMES: readonly string[] = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];
const CANONICAL_BASE64 = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;
const MAX_HOST_RESPONSE_JSON = 4 * 1024 * 1024 - 4096;

const HOST_TOOL_EXCEPTION_JSON = '{"ok":false,"message":"Host tool execution failed"}';
const HOST_TOOL_INVALID_JSON = '{"ok":false,"message":"Invalid host tool result"}';
const HOST_TOOL_REQUEST_INVALID_JSON = '{"ok":false,"message":"Invalid host tool request"}';
const HOST_TOOL_TOO_LARGE_JSON = '{"ok":false,"message":"Host tool result exceeds size limit"}';
const HOST_TOOL_IMAGE_DISABLED_JSON = '{"ok":false,"message":"Host tool images require imageInput"}';
const HOST_TOOL_UNSAFE_ARGS_JSON = '{"ok":false,"message":"Tool arguments contain numbers outside JavaScript safe integer range"}';

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

function deepFreeze<T>(value: T): T {
  if (value !== null && typeof value === 'object' && !Object.isFrozen(value)) {
    Object.freeze(value);
    for (const key of Object.keys(value as Record<string, unknown>)) {
      deepFreeze((value as Record<string, unknown>)[key]);
    }
  }
  return value;
}

function frozenToolRequest(inputId: number, name: string, argsJsonText: string): ToolApprovalRequest {
  return deepFreeze({ inputId, name, arguments: JSON.parse(argsJsonText) as Record<string, unknown> });
}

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

function pickBudgetField(obj: Record<string, unknown>, camel: string, snake: string): { ok: boolean; value?: unknown } {
  const hasCamel = Object.hasOwn(obj, camel) && obj[camel] !== undefined;
  const hasSnake = Object.hasOwn(obj, snake) && obj[snake] !== undefined;
  if (hasCamel && hasSnake) return { ok: false };
  if (hasCamel) return { ok: true, value: obj[camel] };
  if (hasSnake) return { ok: true, value: obj[snake] };
  return { ok: true, value: undefined };
}

/**
 * Validates budget into fresh JSON-safe primitives so NaN/Infinity/null never turn
 * into JSON `null` (which native serde Option<u64>/f64 would treat as "no limit").
 */
function serializeTaskBudget(budget: unknown): { ok: true; value?: Record<string, unknown> } | { ok: false } {
  if (budget === undefined || budget === null) return { ok: true, value: undefined };
  if (!isPlainRecord(budget)) return { ok: false };

  const allowed = new Set([
    'maxModelCalls', 'max_model_calls', 'maxTokens', 'max_tokens',
    'maxCostUsd', 'max_cost_usd', 'pricing',
  ]);
  for (const key of Object.keys(budget)) {
    if (!allowed.has(key)) return { ok: false };
  }

  const out: Record<string, unknown> = {};
  const safeInt = (v: unknown) => typeof v === 'number' && Number.isSafeInteger(v) && v >= 0;
  const nonnegFinite = (v: unknown) => typeof v === 'number' && Number.isFinite(v) && v >= 0;

  const calls = pickBudgetField(budget, 'maxModelCalls', 'max_model_calls');
  if (!calls.ok) return { ok: false };
  if (calls.value !== undefined) {
    if (!safeInt(calls.value)) return { ok: false };
    out.max_model_calls = calls.value;
  }

  const tokens = pickBudgetField(budget, 'maxTokens', 'max_tokens');
  if (!tokens.ok) return { ok: false };
  if (tokens.value !== undefined) {
    if (!safeInt(tokens.value)) return { ok: false };
    out.max_tokens = tokens.value;
  }

  const cost = pickBudgetField(budget, 'maxCostUsd', 'max_cost_usd');
  if (!cost.ok) return { ok: false };
  if (cost.value !== undefined) {
    if (!nonnegFinite(cost.value)) return { ok: false };
    out.max_cost_usd = cost.value;
  }

  if (budget.pricing !== undefined) {
    if (budget.pricing === 'auto' || budget.pricing === 'unknown') {
      out.pricing = budget.pricing;
    } else if (isPlainRecord(budget.pricing)) {
      const pAllowed = new Set(['input', 'output', 'cache_read', 'cacheRead', 'cache_write', 'cacheWrite']);
      for (const key of Object.keys(budget.pricing)) {
        if (!pAllowed.has(key)) return { ok: false };
      }
      const cr = pickBudgetField(budget.pricing, 'cacheRead', 'cache_read');
      const cw = pickBudgetField(budget.pricing, 'cacheWrite', 'cache_write');
      if (!cr.ok || !cw.ok) return { ok: false };
      const { input, output } = budget.pricing;
      if (!nonnegFinite(input) || !nonnegFinite(output) || !nonnegFinite(cr.value) || !nonnegFinite(cw.value)) {
        return { ok: false };
      }
      out.pricing = { input, output, cache_read: cr.value, cache_write: cw.value };
    } else {
      return { ok: false };
    }
  }
  return { ok: true, value: out };
}

function buildInputJson(input: AgentInput, outputSchema?: Record<string, unknown> | null, budgetJson?: Record<string, unknown>, mode?: 'prompt' | 'steer'): string {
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
  if (mode !== undefined && mode !== 'prompt' && mode !== 'steer') {
    throw new TypeError("mode must be 'prompt' or 'steer'");
  }
  const payload: Record<string, unknown> = { content };
  if (mode !== undefined) payload.mode = mode;
  if (outputSchema !== undefined && outputSchema !== null) payload.output_schema = outputSchema;
  if (budgetJson !== undefined) payload.budget = budgetJson;
  return JSON.stringify(payload);
}

interface CustomToolPlan {
  declarations: Array<{ name: string; description: string; parameters: Record<string, unknown> }>;
  handlers: Map<string, CustomToolHandler>;
  names: Set<string>;
}

function prepareCustomTools(options: AgentSessionOptions): CustomToolPlan {
  const plan: CustomToolPlan = { declarations: [], handlers: new Map(), names: new Set() };
  if (!Object.hasOwn(options, 'customTools') || options.customTools === undefined) return plan;
  const list = options.customTools;
  if (!Array.isArray(list)) throw new TypeError('customTools must be an array');

  for (const entry of list) {
    if (!isPlainRecord(entry)) throw new TypeError('Each customTools entry must be an object');
    const name = entry.name;
    const description = entry.description;
    const parameters = entry.parameters;
    const execute = entry.execute;
    checkString(name);
    if (!/^[A-Za-z0-9_]+$/.test(name) ||
        name.startsWith('context_') || name.startsWith('session_') ||
        AGENT_TOOLS.includes(name) || AGENT_RESERVED_HOST_NAMES.includes(name) ||
        plan.names.has(name)) {
      throw new TypeError('customTools names must be unique ASCII identifiers without built-in or reserved collisions');
    }
    checkString(description);
    if (description.trim().length === 0) throw new TypeError('customTools descriptions must be nonblank');
    if (!isPlainRecord(parameters)) throw new TypeError('customTools parameters must be an object JSON Schema');
    if (typeof execute !== 'function') throw new TypeError('customTools execute must be a function');

    let parametersJson: string;
    try {
      parametersJson = JSON.stringify(parameters);
    } catch {
      throw new TypeError('customTools parameters must be JSON-serializable');
    }
    plan.names.add(name);
    plan.handlers.set(name, execute as unknown as CustomToolHandler);
    plan.declarations.push({
      name,
      description,
      parameters: JSON.parse(parametersJson) as Record<string, unknown>,
    });
  }
  return plan;
}

function serializeAgentOptions(options: AgentSessionOptions, customPlan: CustomToolPlan): string {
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
      if (typeof t !== 'string' || (!AGENT_TOOLS.includes(t) && !customPlan.names.has(t)) || seen.has(t)) {
        throw new TypeError('tools must contain distinct built-in or declared custom tool names');
      }
      seen.add(t);
    }
    json.tools = [...tools];
  }
  if (customPlan.declarations.length > 0) json.custom_tools = customPlan.declarations;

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
  if (options.queue !== undefined && typeof options.queue !== 'boolean') {
    throw new TypeError('queue must be a boolean');
  }
  if (options.reconcileOnly !== undefined && typeof options.reconcileOnly !== 'boolean') {
    throw new TypeError('reconcileOnly must be a boolean');
  }
  if (options.queue === true) json.queue = true;
  if (options.reconcileOnly === true) {
    if (options.queue !== true) throw new TypeError('reconcileOnly requires queue: true');
    if (typeof resume !== 'string' || resume.trim().length === 0) {
      throw new TypeError('reconcileOnly requires an exact resume session ID');
    }
    json.reconcile_only = true;
  }
  if (options.hooks !== undefined) {
    if (!isPlainRecord(options.hooks)) {
      throw new TypeError('hooks must be a plain options object');
    }
    for (const key of Object.getOwnPropertyNames(options.hooks)) {
      if (key !== 'beforeInput' && key !== 'beforeModel' && key !== 'timeoutMs') {
        throw new TypeError(`Unknown hooks option: ${key}`);
      }
    }
    const hooksOpt = options.hooks as LifecycleHooksOptions;
    const beforeInput = hooksOpt.beforeInput;
    const beforeModel = hooksOpt.beforeModel;
    const timeoutMs = hooksOpt.timeoutMs;
    if (beforeInput !== undefined && typeof beforeInput !== 'function') throw new TypeError('hooks.beforeInput must be a function');
    if (beforeModel !== undefined && typeof beforeModel !== 'function') throw new TypeError('hooks.beforeModel must be a function');
    if (timeoutMs !== undefined && (typeof timeoutMs !== 'number' || !Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 600000)) {
      throw new TypeError('hooks.timeoutMs must be an integer from 1 through 600000');
    }
    json.hooks = {
      before_input: beforeInput !== undefined,
      before_model: beforeModel !== undefined,
      timeout_ms: timeoutMs ?? 30000,
    };
  }
  if (options.approve !== undefined && typeof options.approve !== 'function') {
    throw new TypeError('approve must be a function');
  }
  if (options.onEvent !== undefined && typeof options.onEvent !== 'function') {
    throw new TypeError('onEvent must be a function');
  }
  const serialized = JSON.stringify(json);
  return serialized;
}

interface PendingApprovalEntry {
  inputId: number;
  state: 'pending' | 'void' | 'sent';
}

interface PendingCallbackEntry {
  inputId: number;
  state: 'pending' | 'void' | 'sent';
  controller: AbortController;
}

interface PendingHookEntry {
  inputId: number;
  state: 'pending' | 'void' | 'sent';
  controller: AbortController;
  timer?: ReturnType<typeof setTimeout>;
}

interface V3TurnRecord {
  deferred: PromiseWithResolvers<AgentTurnResult>;
  settled: boolean;
  approver: ToolApprover | undefined;
  onEvent: ((event: AgentEvent) => void) | undefined;
  streamPush: ((event: AgentEvent, sizeHint?: number) => void) | undefined;
  streamCoalesceGap: (() => void) | undefined;
  streamFinish: (() => void) | undefined;
  cleanupSignal: (() => void) | undefined;
  lastPersistedSeq: number;
  structured: boolean;
  budgetReport: TaskBudgetReport | undefined;
}

function hasLossyNumbers(jsonText: string): boolean {
  const len = jsonText.length;
  let i = 0;
  while (i < len) {
    const ch = jsonText.charCodeAt(i);
    if (ch === 0x22) {
      i++;
      while (i < len) {
        const c = jsonText.charCodeAt(i);
        if (c === 0x5c) {
          i += 2;
          continue;
        }
        i++;
        if (c === 0x22) break;
      }
      continue;
    }
    if (ch === 0x2d || (ch >= 0x30 && ch <= 0x39)) {
      const start = i;
      i++;
      while (i < len) {
        const c = jsonText.charCodeAt(i);
        if ((c >= 0x30 && c <= 0x39) || c === 0x2e || c === 0x65 || c === 0x45 || c === 0x2b || c === 0x2d) {
          i++;
        } else {
          break;
        }
      }
      const num = Number(jsonText.slice(start, i));
      if (!Number.isFinite(num)) return true;
      if (Number.isInteger(num) && !Number.isSafeInteger(num)) return true;
      continue;
    }
    i++;
  }
  return false;
}

function normalizeHostResultJson(value: unknown, imageInputEnabled: boolean): string {
  try {
    if (!isPlainRecord(value)) return HOST_TOOL_INVALID_JSON;
    if (value.ok === true && typeof value.content === 'string' && value.message === undefined) {
      let imagesOut: Array<{ mimeType: string; data: string }> | undefined;
      if (value.images !== undefined) {
        if (!Array.isArray(value.images)) return HOST_TOOL_INVALID_JSON;
        if (value.images.length > 0) {
          if (!imageInputEnabled) return HOST_TOOL_IMAGE_DISABLED_JSON;
          imagesOut = [];
          for (const img of value.images) {
            if (!isPlainRecord(img) || typeof img.mimeType !== 'string' || !HOST_IMAGE_MIMES.includes(img.mimeType)) {
              return HOST_TOOL_INVALID_JSON;
            }
            const b64 = typeof img.data === 'string'
              ? img.data
              : (img.data instanceof Uint8Array ? Buffer.from(img.data).toString('base64') : '');
            if (b64.length < 4 || !CANONICAL_BASE64.test(b64)) return HOST_TOOL_INVALID_JSON;
            const pad = b64.endsWith('==') ? 2 : (b64.endsWith('=') ? 1 : 0);
            if (Math.floor(b64.length * 3 / 4) - pad <= 0) return HOST_TOOL_INVALID_JSON;
            imagesOut.push({ mimeType: img.mimeType, data: b64 });
          }
        }
      }
      const out = imagesOut !== undefined && imagesOut.length > 0
        ? { ok: true, content: value.content, images: imagesOut }
        : { ok: true, content: value.content };
      const json = JSON.stringify(out);
      return json.length <= MAX_HOST_RESPONSE_JSON ? json : HOST_TOOL_TOO_LARGE_JSON;
    }
    if (value.ok === false && typeof value.message === 'string' && value.message.trim().length > 0 &&
        value.content === undefined && value.images === undefined) {
      const json = JSON.stringify({ ok: false, message: value.message });
      return json.length <= MAX_HOST_RESPONSE_JSON ? json : HOST_TOOL_TOO_LARGE_JSON;
    }
    return HOST_TOOL_INVALID_JSON;
  } catch {
    return HOST_TOOL_INVALID_JSON;
  }
}

function emitIsolated(fn: ((event: AgentEvent) => void) | undefined, event: AgentEvent): void {
  if (fn === undefined) return;
  try { fn(event); } catch {}
}

const agentV3FrameHandlers = new WeakMap<AgentSession, (frame: NativeV3Frame) => void>();
const agentV3QueueFrameHandlers = new WeakMap<AgentQueueSession, (frame: NativeV3QueueFrame) => void>();

export function openAgentSession(options: AgentQueueSessionOptions): Promise<AgentQueueSession>;
export function openAgentSession(options: AgentSessionOptions): Promise<AgentSession>;
export function openAgentSession(options: AgentSessionOptions | AgentQueueSessionOptions): Promise<AgentSession | AgentQueueSession> {
  if (!native) throw new Error('openAgentSession requires the Node.js main thread');
  const asDefault = options as AgentSessionOptions;
  const customPlan = prepareCustomTools(asDefault);
  const optionsJson = serializeAgentOptions(asDefault, customPlan);
  if (asDefault.queue === true) {
    return openAgentQueueSession(options as AgentQueueSessionOptions, optionsJson, customPlan);
  }
  return openDefaultAgentSession(asDefault, optionsJson, customPlan);
}

function openDefaultAgentSession(options: AgentSessionOptions, optionsJson: string, customPlan: CustomToolPlan): Promise<AgentSession> {
  const sessionApprove = options.approve;
  const sessionOnEvent = options.onEvent;
  const imageInputEnabled = options.imageInput === true;
  const beforeInputHook = options.hooks?.beforeInput;
  const beforeModelHook = options.hooks?.beforeModel;
  const hookTimeoutMs = options.hooks?.timeoutMs ?? 30000;

  // Native holds onFrame strongly until env teardown. Route through a WeakRef and a
  // WeakMap ephemeron so an unreferenced session wrapper stays collectable and its
  // FinalizationRegistry disposer can close the native session and reap its worker.
  const sessionRefBox: { ref?: WeakRef<AgentSession> } = {};
  return native!.openAgentSession(optionsJson, frame => {
    const target = sessionRefBox.ref?.deref();
    if (target !== undefined) agentV3FrameHandlers.get(target)?.(frame as NativeV3Frame);
  }, false).then(opened => {
    if (opened.status !== 'ok') throw new SessionOpenError(opened.status);
    const handle = opened.session;
    const turns = new Map<number, V3TurnRecord>();
    const pendingApprovals = new Set<PendingApprovalEntry>();
    const pendingCallbacks = new Set<PendingCallbackEntry>();
    const pendingHooks = new Set<PendingHookEntry>();
    const cancelledInputs = new Set<number>();
    let closedFlag = false;
    let sessionPoisoned = false;
    let closeAttempt: PromiseWithResolvers<AgentSessionCloseResult> | undefined;
    let closeDelivered = false;

    const invalidateApprovalsFor = (inputId: number) => {
      for (const entry of [...pendingApprovals]) {
        if (entry.inputId === inputId && entry.state === 'pending') {
          entry.state = 'void';
          pendingApprovals.delete(entry);
        }
      }
    };

    const invalidateCallbacksFor = (inputId: number) => {
      for (const entry of [...pendingCallbacks]) {
        if (entry.inputId === inputId && entry.state === 'pending') {
          entry.state = 'void';
          pendingCallbacks.delete(entry);
          try { entry.controller.abort(); } catch {}
        }
      }
    };

    const disposeHookEntry = (entry: PendingHookEntry) => {
      entry.state = 'void';
      pendingHooks.delete(entry);
      if (entry.timer !== undefined) {
        clearTimeout(entry.timer);
        entry.timer = undefined;
      }
      try { entry.controller.abort(); } catch {}
    };

    const invalidateHooksFor = (inputId: number) => {
      for (const entry of [...pendingHooks]) {
        if (entry.inputId === inputId && entry.state === 'pending') disposeHookEntry(entry);
      }
    };

    const invalidateAllHooks = () => {
      for (const entry of [...pendingHooks]) disposeHookEntry(entry);
      pendingHooks.clear();
    };

    const invalidateAllApprovals = () => {
      for (const entry of [...pendingApprovals]) {
        if (entry.state === 'pending') entry.state = 'void';
        pendingApprovals.delete(entry);
      }
    };

    const invalidateAllCallbacks = () => {
      for (const entry of [...pendingCallbacks]) {
        entry.state = 'void';
        pendingCallbacks.delete(entry);
        try { entry.controller.abort(); } catch {}
      }
      pendingCallbacks.clear();
    };

    const settleTurn = (inputId: number, result: AgentTurnResult) => {
      const record = turns.get(inputId);
      if (!record || record.settled) return;
      record.settled = true;
      invalidateApprovalsFor(inputId);
      invalidateCallbacksFor(inputId);
      invalidateHooksFor(inputId);
      if (record.cleanupSignal !== undefined) {
        try { record.cleanupSignal(); } catch {}
        record.cleanupSignal = undefined;
      }
      turns.delete(inputId);
      cancelledInputs.delete(inputId);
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

    const deliverHostResponse = (inputId: number, token: Uint8Array, responseJson: string) => {
      if (closedFlag) return;
      let rc = 5;
      try { rc = handle.respond(inputId, token, responseJson); } catch { rc = 5; }
      if (rc === 5) sessionPoisoned = true;
    };

    const startApproval = (inputId: number, token: Uint8Array, data: string | undefined, turn: V3TurnRecord) => {
      let parsed: unknown;
      try { parsed = typeof data === 'string' ? JSON.parse(data) : undefined; } catch { parsed = undefined; }
      const lossyArgs = typeof data === 'string' && hasLossyNumbers(data);

      if (!isPlainRecord(parsed) || typeof parsed.name !== 'string' || parsed.name.length === 0 ||
          !isPlainRecord(parsed.arguments) || closedFlag || turn.settled || cancelledInputs.has(inputId) || lossyArgs) {
        // Malformed requests never reach user approvers and can never be permitted.
        if (!closedFlag && !cancelledInputs.has(inputId)) {
          try { handle.decide(inputId, token, false); } catch {}
        }
        return;
      }

      const name = parsed.name;
      const argsText = JSON.stringify(parsed.arguments);
      // Each recipient gets an independent, deeply frozen copy (nested values included).
      emitIsolated(sessionOnEvent, { type: 'approval', inputId, request: frozenToolRequest(inputId, name, argsText) });
      emitIsolated(turn.onEvent, { type: 'approval', inputId, request: frozenToolRequest(inputId, name, argsText) });
      if (turn.streamPush !== undefined) {
        turn.streamPush({ type: 'approval', inputId, request: frozenToolRequest(inputId, name, argsText) }, 256);
      }

      // An observer may have cancelled synchronously before user approver runs.
      if (closedFlag || turn.settled || cancelledInputs.has(inputId)) return;

      const approverRequest = frozenToolRequest(inputId, name, argsText);
      const entry: PendingApprovalEntry = { inputId, state: 'pending' };
      pendingApprovals.add(entry);
      const approver = turn.approver;

      const decision = approver === undefined
        ? Promise.resolve(false)
        : Promise.resolve().then(() => {
          if (entry.state !== 'pending' || closedFlag || cancelledInputs.has(inputId)) return false;
          return approver(approverRequest);
        }).then(value => value === true, () => false);

      void decision.then(allow => {
        pendingApprovals.delete(entry);
        if (entry.state !== 'pending' || closedFlag || cancelledInputs.has(inputId)) return;
        entry.state = 'sent';
        let rc = 5;
        try { rc = handle.decide(inputId, token, allow); } catch { rc = 5; }
        if (rc === 5) sessionPoisoned = true;
      }, () => {
        pendingApprovals.delete(entry);
      }).catch(() => {});
    };

    const startCallback = (inputId: number, token: Uint8Array, data: string | undefined, turn: V3TurnRecord) => {
      let parsed: unknown;
      try { parsed = typeof data === 'string' ? JSON.parse(data) : undefined; } catch { parsed = undefined; }

      if (closedFlag || turn.settled) return;
      if (typeof data === 'string' && hasLossyNumbers(data)) {
        deliverHostResponse(inputId, token, HOST_TOOL_UNSAFE_ARGS_JSON);
        return;
      }
      if (!isPlainRecord(parsed) || typeof parsed.name !== 'string' || parsed.name.length === 0 ||
          !isPlainRecord(parsed.arguments) || !customPlan.handlers.has(parsed.name)) {
        deliverHostResponse(inputId, token, HOST_TOOL_REQUEST_INVALID_JSON);
        return;
      }

      const name = parsed.name;
      const argsText = JSON.stringify(parsed.arguments);
      const handler = customPlan.handlers.get(name)!;

      const callbackView = () => deepFreeze({
        type: 'callback' as const, inputId, name,
        arguments: JSON.parse(argsText) as Record<string, unknown>,
      });
      emitIsolated(sessionOnEvent, callbackView());
      emitIsolated(turn.onEvent, callbackView());
      if (turn.streamPush !== undefined) turn.streamPush(callbackView(), 256);

      // Cancellation during observer delivery (or before microtasks run) must never call execute.
      if (closedFlag || turn.settled || cancelledInputs.has(inputId)) return;

      const entry: PendingCallbackEntry = { inputId, state: 'pending', controller: new AbortController() };
      pendingCallbacks.add(entry);
      const hostArgs = JSON.parse(argsText) as Record<string, unknown>;
      const context: CustomToolContext = Object.freeze({ inputId, signal: entry.controller.signal });

      const SKIP = Symbol('skip-host');
      const runHost = Promise.resolve()
        .then(() => {
          if (entry.state !== 'pending' || closedFlag || cancelledInputs.has(inputId)) return SKIP;
          return handler(hostArgs, context);
        })
        .then(value => (value === SKIP ? SKIP : normalizeHostResultJson(value, imageInputEnabled)), () => HOST_TOOL_EXCEPTION_JSON);

      void runHost.then(responseJson => {
        pendingCallbacks.delete(entry);
        if (responseJson === SKIP || entry.state !== 'pending' || closedFlag || cancelledInputs.has(inputId)) return;
        entry.state = 'sent';
        deliverHostResponse(inputId, token, responseJson);
      }, () => {
        pendingCallbacks.delete(entry);
      }).catch(() => {});
    };

    const startHook = (inputId: number, token: Uint8Array, data: string | undefined, turn: V3TurnRecord) => {
      let parsed: unknown;
      try { parsed = typeof data === 'string' ? JSON.parse(data) : undefined; } catch { parsed = undefined; }

      const sendDenyNow = () => {
        if (!closedFlag && !cancelledInputs.has(inputId)) {
          try { handle.decide(inputId, token, false); } catch {}
        }
      };

      if (!isPlainRecord(parsed) || closedFlag || turn.settled || cancelledInputs.has(inputId)) return;

      let hookEvent: BeforeInputHookEvent | BeforeModelHookEvent | undefined;
      let hookFn: BeforeInputHook | BeforeModelHook | undefined;
      if (parsed.hook === 'before_input' &&
          Number.isSafeInteger(parsed.text_blocks) && (parsed.text_blocks as number) >= 0 &&
          Number.isSafeInteger(parsed.image_blocks) && (parsed.image_blocks as number) >= 0) {
        hookEvent = Object.freeze({
          hook: 'before_input', inputId,
          textBlocks: parsed.text_blocks as number,
          imageBlocks: parsed.image_blocks as number,
        });
        hookFn = beforeInputHook;
      } else if (parsed.hook === 'before_model' &&
                 Number.isSafeInteger(parsed.attempt) && (parsed.attempt as number) >= 1 &&
                 Number.isSafeInteger(parsed.estimated_context) && (parsed.estimated_context as number) >= 0) {
        hookEvent = Object.freeze({
          hook: 'before_model', inputId,
          attempt: parsed.attempt as number,
          estimatedContext: parsed.estimated_context as number,
        });
        hookFn = beforeModelHook;
      }

      // Missing handler for the hook kind or malformed payload -> never permit (deny).
      if (hookEvent === undefined || hookFn === undefined) {
        sendDenyNow();
        return;
      }

      const entry: PendingHookEntry = { inputId, state: 'pending', controller: new AbortController() };
      pendingHooks.add(entry);
      const context: LifecycleHookContext = Object.freeze({ inputId, signal: entry.controller.signal });
      entry.timer = setTimeout(() => disposeHookEntry(entry), hookTimeoutMs);
      (entry.timer as { unref?: () => void }).unref?.();

      const runHookCallback = (): boolean | PromiseLike<boolean> =>
        hookEvent!.hook === 'before_input'
          ? (hookFn as BeforeInputHook)(hookEvent as BeforeInputHookEvent, context)
          : (hookFn as BeforeModelHook)(hookEvent as BeforeModelHookEvent, context);

      const decision = Promise.resolve()
        .then(() => {
          if (entry.state !== 'pending' || closedFlag || cancelledInputs.has(inputId)) return false;
          return runHookCallback();
        })
        .then(value => value === true, () => false);

      void decision.then(allow => {
        if (entry.timer !== undefined) {
          clearTimeout(entry.timer);
          entry.timer = undefined;
        }
        pendingHooks.delete(entry);
        if (entry.state !== 'pending' || closedFlag || cancelledInputs.has(inputId)) return;
        entry.state = 'sent';
        let rc = 5;
        try { rc = handle.decide(inputId, token, allow); } catch { rc = 5; }
        if (rc === 5) sessionPoisoned = true;
      }, () => {
        if (entry.timer !== undefined) clearTimeout(entry.timer);
        pendingHooks.delete(entry);
      }).catch(() => {});
    };

    const handleFrame = (frame: NativeV3Frame) => {
      try {
        const turn = turns.get(frame.inputId);
        if (frame.kind === 'final') {
          const st = frame.status;
          let result: AgentTurnResult;
          if (st === 0) {
            const text = typeof frame.text === 'string' ? frame.text : '';
            if (turn !== undefined && turn.structured) {
              try {
                result = { id: frame.inputId, status: 'completed', text, value: JSON.parse(text) };
              } catch {
                result = { id: frame.inputId, status: 'invalid_output' };
              }
            } else {
              result = { id: frame.inputId, status: 'completed', text };
            }
          } else if (st === 6) {
            result = { id: frame.inputId, status: 'invalid_output' };
          } else if (st === 7) {
            result = { id: frame.inputId, status: 'invalid_schema' };
          } else if (st === 8) {
            result = { id: frame.inputId, status: 'budget_exceeded' };
          } else if (st === 9) {
            result = { id: frame.inputId, status: 'hook_denied' };
          } else if (st === 10) {
            result = { id: frame.inputId, status: 'hook_timeout' };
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
            const finalResult = turn.budgetReport !== undefined ? { ...result, budget: turn.budgetReport } : result;
            // Each consumer gets its own deeply frozen result copy; never share `result` with observers.
            const resultView = (): AgentTurnResult => deepFreeze('value' in finalResult
              ? { ...finalResult, value: JSON.parse(JSON.stringify(finalResult.value)) }
              : { ...finalResult });
            if (turn.streamPush !== undefined) turn.streamPush({ type: 'final', inputId: frame.inputId, result: resultView() });
            emitIsolated(sessionOnEvent, { type: 'final', inputId: frame.inputId, result: resultView() });
            emitIsolated(turn.onEvent, { type: 'final', inputId: frame.inputId, result: resultView() });
            settleTurn(frame.inputId, finalResult);
          }
          return;
        }
        if (turn === undefined || turn.settled || closedFlag) return;

        if (frame.kind === 'backpressure') {
          if (turn.streamCoalesceGap !== undefined) turn.streamCoalesceGap();
          const makeGap = (): AgentEvent => ({ type: 'update', inputId: frame.inputId, update: { update: 'gap', after: turn.lastPersistedSeq } });
          emitIsolated(sessionOnEvent, makeGap());
          emitIsolated(turn.onEvent, makeGap());
          return;
        }

        if (frame.kind === 'update') {
          let update: AgentStreamUpdate;
          try {
            update = deepFreeze(JSON.parse(frame.data ?? '')) as AgentStreamUpdate;
          } catch {
            sessionPoisoned = true;
            try { handle.cancel(frame.inputId); } catch {}
            settleTurn(frame.inputId, { id: frame.inputId, status: 'unknown' });
            return;
          }
          if (update === null || typeof update !== 'object' || typeof update.update !== 'string') {
            sessionPoisoned = true;
            try { handle.cancel(frame.inputId); } catch {}
            settleTurn(frame.inputId, { id: frame.inputId, status: 'unknown' });
            return;
          }
          if (update.update === 'persisted' && isPlainRecord(update.event) && typeof update.event.sequence === 'number') {
            turn.lastPersistedSeq = update.event.sequence;
          }
          if (update.update === 'budget' && isPlainRecord(update.usage)) {
            turn.budgetReport = Object.freeze({
              usage: update.usage as unknown as TaskBudgetUsage,
              exceeded: (typeof update.exceeded === 'string' ? update.exceeded : null) as BudgetExceededReason | null,
            });
          }
          const sizeHint = typeof frame.data === 'string' ? frame.data.length : 256;
          if (turn.streamPush !== undefined) turn.streamPush({ type: 'update', inputId: frame.inputId, update }, sizeHint);
          emitIsolated(sessionOnEvent, { type: 'update', inputId: frame.inputId, update });
          emitIsolated(turn.onEvent, { type: 'update', inputId: frame.inputId, update });
          return;
        }

        if (frame.kind === 'approval') {
          startApproval(frame.inputId, frame.token ?? new Uint8Array(32), frame.data, turn);
        } else if (frame.kind === 'callback') {
          startCallback(frame.inputId, frame.token ?? new Uint8Array(32), frame.data, turn);
        } else if (frame.kind === 'hook') {
          startHook(frame.inputId, frame.token ?? new Uint8Array(32), frame.data, turn);
        }
      } catch {
        sessionPoisoned = true;
        settleTurn(frame.inputId, { id: frame.inputId, status: 'unknown' });
      }
    };

    const submit = (input: AgentInput, runOptions?: AgentRunOptions): AgentSubmission => {
      const budgetSer = serializeTaskBudget(runOptions?.budget);
      const inputJson = budgetSer.ok ? buildInputJson(input, runOptions?.outputSchema, budgetSer.value) : '';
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
        if ((runOptions as { mode?: unknown }).mode !== undefined) {
          throw new TypeError('mode requires queue: true');
        }
      }

      if (closedFlag) return { status: 'invalid' };
      if (!budgetSer.ok) return { status: 'invalid' };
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
        streamCoalesceGap: undefined,
        streamFinish: undefined,
        cleanupSignal: undefined,
        lastPersistedSeq: 0,
        structured: runOptions?.outputSchema !== undefined && runOptions.outputSchema !== null,
        budgetReport: undefined,
      };
      turns.set(id, record);

      const cancelTurn = () => {
        cancelledInputs.add(id);
        invalidateApprovalsFor(id);
        invalidateCallbacksFor(id);
        invalidateHooksFor(id);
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
      // Bounded queue for slow async-iterator consumers. UPDATE events beyond the
      // count/byte budget coalesce into one pending gap marker; approvals, callbacks
      // and the final event are never dropped. Producers never await consumers.
      interface StreamEntry {
        event: AgentEvent;
        tag: 'update' | 'gap' | 'control';
        bytes: number;
      }
      const MAX_STREAM_UPDATES = 256;
      const MAX_STREAM_BYTES = 8 * 1024 * 1024;
      const queue: StreamEntry[] = [];
      let queuedUpdates = 0;
      let queuedBytes = 0;
      let gapQueued = false;
      let finished = false;
      let wake: (() => void) | undefined;

      const notify = () => {
        if (wake !== undefined) {
          const w = wake;
          wake = undefined;
          w();
        }
      };

      const sub = submit(input, runOptions);
      if (sub.status !== 'submitted') {
        finished = true;
        const result: AgentTurnResult = { id: null, status: sub.status };
        return {
          id: null,
          status: sub.status,
          result: Promise.resolve(result),
          cancel() {},
          async *[Symbol.asyncIterator]() {},
        };
      }

      // Highest persisted sequence actually enqueued for this stream (never a dropped one).
      let lastEnqueuedPersistedSeq = 0;
      const pushCoalescedGap = () => {
        if (finished || gapQueued) return;
        gapQueued = true;
        queue.push({
          event: { type: 'update', inputId: sub.id, update: { update: 'gap', after: lastEnqueuedPersistedSeq } },
          tag: 'gap',
          bytes: 64,
        });
        notify();
      };

      const record = turns.get(sub.id);
      if (record !== undefined) {
        record.streamPush = (event, sizeHint = 256) => {
          if (finished) return;
          if (event.type !== 'update' || event.update.update === 'budget') {
            queue.push({ event, tag: 'control', bytes: sizeHint });
            notify();
            return;
          }
          const isGap = event.update.update === 'gap';
          const overBudget = queuedUpdates >= MAX_STREAM_UPDATES || queuedBytes + sizeHint > MAX_STREAM_BYTES;
          if (!isGap && !overBudget) {
            if (event.update.update === 'persisted' && isPlainRecord(event.update.event) && typeof event.update.event.sequence === 'number') {
              if (event.update.event.sequence > lastEnqueuedPersistedSeq) lastEnqueuedPersistedSeq = event.update.event.sequence;
            }
            queue.push({ event, tag: 'update', bytes: sizeHint });
            queuedUpdates++;
            queuedBytes += sizeHint;
            notify();
            return;
          }
          pushCoalescedGap();
        };
        record.streamCoalesceGap = pushCoalescedGap;
        record.streamFinish = () => {
          finished = true;
          notify();
        };
      }

      const iterator = async function* (): AsyncGenerator<AgentEvent> {
        try {
          for (;;) {
            if (queue.length > 0) {
              const entry = queue.shift()!;
              if (entry.tag === 'update') {
                queuedUpdates--;
                queuedBytes -= entry.bytes;
              } else if (entry.tag === 'gap') {
                gapQueued = false;
              }
              yield entry.event;
              if (entry.event.type === 'final') return;
              continue;
            }
            if (finished) return;
            await new Promise<void>(resolve => { wake = resolve; });
          }
        } finally {
          finished = true;
          queue.length = 0;
          queuedUpdates = 0;
          queuedBytes = 0;
          gapQueued = false;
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
        invalidateAllCallbacks();
        invalidateAllHooks();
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

interface QueueTurnRecord {
  opId: string;
  inputId: string | null;
  deferred: PromiseWithResolvers<AgentQueueTaskResult>;
  settled: boolean;
  cancelRequested: boolean;
  approver: QueueToolApprover | undefined;
  onEvent: ((event: AgentQueueEvent) => void) | undefined;
  cleanupSignal: (() => void) | undefined;
  structured: boolean;
  budgetReport: TaskBudgetReport | undefined;
}

interface QueuePendingBase {
  opId: string;
  token: Uint8Array;
  state: 'pending' | 'void' | 'sent';
}

interface QueuePendingCallback extends QueuePendingBase {
  controller: AbortController;
}

interface QueuePendingHook extends QueuePendingBase {
  controller: AbortController;
  timer?: ReturnType<typeof setTimeout>;
}

function isCanonicalDecimalId(value: unknown): value is string {
  if (typeof value !== 'string' || !/^[1-9][0-9]{0,19}$/.test(value)) return false;
  return BigInt(value) <= 18446744073709551615n;
}

function checkQueueId(value: unknown, label: string): string {
  if (!isCanonicalDecimalId(value)) {
    throw new TypeError(`${label} must be a nonzero decimal uint64 string without leading zeros`);
  }
  return value;
}

function queueStatusFromCode(code: number): Exclude<AgentQueueTaskStatus, 'completed' | 'interrupted' | 'unexecuted'> {
  switch (code) {
    case 1: return 'invalid';
    case 2: return 'failed';
    case 3: return 'cancelled';
    case 4: return 'busy';
    case 6: return 'invalid_output';
    case 7: return 'invalid_schema';
    case 8: return 'budget_exceeded';
    case 9: return 'hook_denied';
    case 10: return 'hook_timeout';
    default: return 'unknown';
  }
}

function commandErrorCodeFromStatus(code: number): AgentCommandErrorCode {
  switch (code) {
    case 1: return 'invalid';
    case 3: return 'cancelled';
    case 4: return 'busy';
    default: return code === 2 ? 'failed' : 'unknown';
  }
}

function frozenQueueApprovalRequest(opId: string, inputId: string | null, name: string, argsJsonText: string): QueueToolApprovalRequest {
  return deepFreeze({ opId, inputId, name, arguments: JSON.parse(argsJsonText) as Record<string, unknown> });
}

function openAgentQueueSession(options: AgentQueueSessionOptions, optionsJson: string, customPlan: CustomToolPlan): Promise<AgentQueueSession> {
  const sessionApprove = options.approve;
  const sessionOnEvent = options.onEvent;
  const imageInputEnabled = options.imageInput === true;
  const beforeInputHook = options.hooks?.beforeInput;
  const beforeModelHook = options.hooks?.beforeModel;
  const hookTimeoutMs = options.hooks?.timeoutMs ?? 30000;
  const reconcileOnlyFlag = options.reconcileOnly === true;

  const sessionRefBox: { ref?: WeakRef<AgentQueueSession> } = {};
  return native!.openAgentSession(optionsJson, frame => {
    const target = sessionRefBox.ref?.deref();
    if (target !== undefined) agentV3QueueFrameHandlers.get(target)?.(frame as NativeV3QueueFrame);
  }, true).then(opened => {
    if (opened.status !== 'ok') throw new SessionOpenError(opened.status);
    const handle = opened.session;
    const turns = new Map<string, QueueTurnRecord>();
    const inputIdToOps = new Map<string, Set<string>>();
    const commandWaiters = new Map<string, PromiseWithResolvers<{ status: number; data?: string }>>();
    const pendingApprovals = new Set<QueuePendingBase>();
    const pendingCallbacks = new Set<QueuePendingCallback>();
    const pendingHooks = new Set<QueuePendingHook>();
    const cancelledOps = new Set<string>();
    const pendingInputCancels = new Map<string, Set<string>>();
    let closedFlag = false;
    let shutdownFlag = false;
    let streamEndedFlag = false;
    let sessionPoisoned = false;
    let closeAttempt: PromiseWithResolvers<AgentSessionCloseResult> | undefined;
    let closeDelivered = false;
    let lastPersistedSeq = 0;

    const invalidateApprovalsForOp = (opId: string) => {
      for (const entry of [...pendingApprovals]) {
        if (entry.opId === opId && entry.state === 'pending') {
          entry.state = 'void';
          pendingApprovals.delete(entry);
        }
      }
    };

    const invalidateCallbacksForOp = (opId: string) => {
      for (const entry of [...pendingCallbacks]) {
        if (entry.opId === opId && entry.state === 'pending') {
          entry.state = 'void';
          pendingCallbacks.delete(entry);
          try { entry.controller.abort(); } catch {}
        }
      }
    };

    const disposeHookEntry = (entry: QueuePendingHook) => {
      entry.state = 'void';
      pendingHooks.delete(entry);
      if (entry.timer !== undefined) {
        clearTimeout(entry.timer);
        entry.timer = undefined;
      }
      try { entry.controller.abort(); } catch {}
    };

    const invalidateHooksForOp = (opId: string) => {
      for (const entry of [...pendingHooks]) {
        if (entry.opId === opId && entry.state === 'pending') disposeHookEntry(entry);
      }
    };

    const invalidateAllApprovals = () => {
      for (const entry of [...pendingApprovals]) {
        entry.state = 'void';
        pendingApprovals.delete(entry);
      }
    };

    const invalidateAllCallbacks = () => {
      for (const entry of [...pendingCallbacks]) {
        entry.state = 'void';
        pendingCallbacks.delete(entry);
        try { entry.controller.abort(); } catch {}
      }
    };

    const invalidateAllHooks = () => {
      for (const entry of [...pendingHooks]) disposeHookEntry(entry);
    };

    const markLocalCancelled = (opId: string) => {
      invalidateApprovalsForOp(opId);
      invalidateCallbacksForOp(opId);
      invalidateHooksForOp(opId);
      const turn = turns.get(opId);
      if (turn !== undefined && !turn.settled) {
        turn.cancelRequested = true;
        cancelledOps.add(opId);
      }
    };

    const clearPendingInputCancelForOp = (opId: string) => {
      for (const [inputId, set] of pendingInputCancels) {
        set.delete(opId);
        if (set.size === 0) pendingInputCancels.delete(inputId);
      }
    };

    const noteTurnInputId = (turn: QueueTurnRecord, inputId: string) => {
      if (!isCanonicalDecimalId(inputId)) return;
      const matchesPendingCancel = turn.inputId !== inputId && (pendingInputCancels.get(inputId)?.has(turn.opId) ?? false);
      if (turn.inputId !== inputId) {
        clearPendingInputCancelForOp(turn.opId);
        if (turn.inputId !== null) {
          const prev = inputIdToOps.get(turn.inputId);
          if (prev !== undefined) {
            prev.delete(turn.opId);
            if (prev.size === 0) inputIdToOps.delete(turn.inputId);
          }
        }
        turn.inputId = inputId;
      }
      let set = inputIdToOps.get(inputId);
      if (set === undefined) {
        set = new Set();
        inputIdToOps.set(inputId, set);
      }
      set.add(turn.opId);
      if (matchesPendingCancel) markLocalCancelled(turn.opId);
    };

    const trackPendingInputCancel = (inputId: string) => {
      for (const [opId, turn] of turns) {
        if (turn.settled) continue;
        if (turn.inputId === inputId) {
          markLocalCancelled(opId);
        } else if (turn.inputId === null) {
          let set = pendingInputCancels.get(inputId);
          if (set === undefined) {
            set = new Set();
            pendingInputCancels.set(inputId, set);
          }
          set.add(opId);
        }
      }
    };

    const settleTurn = (turn: QueueTurnRecord, result: AgentQueueTaskResult) => {
      if (turn.settled) return;
      turn.settled = true;
      invalidateApprovalsForOp(turn.opId);
      invalidateCallbacksForOp(turn.opId);
      invalidateHooksForOp(turn.opId);
      if (turn.cleanupSignal !== undefined) {
        try { turn.cleanupSignal(); } catch {}
        turn.cleanupSignal = undefined;
      }
      turns.delete(turn.opId);
      cancelledOps.delete(turn.opId);
      clearPendingInputCancelForOp(turn.opId);
      if (turn.inputId !== null) {
        const set = inputIdToOps.get(turn.inputId);
        if (set !== undefined) {
          set.delete(turn.opId);
          if (set.size === 0) inputIdToOps.delete(turn.inputId);
        }
      }
      turn.deferred.resolve(deepFreeze(result));
    };

    const failRemainingWork = (turnStatus: 'cancelled' | 'unknown', commandStatus: number) => {
      pendingInputCancels.clear();
      for (const turn of [...turns.values()]) {
        settleTurn(turn, { opId: turn.opId, inputId: turn.inputId, status: turnStatus });
      }
      const waiters = [...commandWaiters.values()];
      commandWaiters.clear();
      for (const waiter of waiters) {
        waiter.resolve({ status: commandStatus });
      }
    };

    const sendDecide = (opId: string, token: Uint8Array, allow: boolean) => {
      if (closedFlag) return;
      let rc = 5;
      try { rc = handle.decide(opId, token, allow); } catch { rc = 5; }
      if (rc === 5) sessionPoisoned = true;
    };

    const sendRespond = (opId: string, token: Uint8Array, responseJson: string) => {
      if (closedFlag) return;
      let rc = 5;
      try { rc = handle.respond(opId, token, responseJson); } catch { rc = 5; }
      if (rc === 5) sessionPoisoned = true;
    };

    const emitQueueEvent = (fn: ((event: AgentQueueEvent) => void) | undefined, event: AgentQueueEvent) => {
      if (fn === undefined) return;
      try { fn(event); } catch {}
    };

    const startApproval = (opId: string, inputId: string | null, token: Uint8Array, data: string | undefined, turn: QueueTurnRecord) => {
      let parsed: unknown;
      try { parsed = typeof data === 'string' ? JSON.parse(data) : undefined; } catch { parsed = undefined; }
      const lossyArgs = typeof data === 'string' && hasLossyNumbers(data);

      const isCancelled = () => closedFlag || turn.settled || turn.cancelRequested || cancelledOps.has(opId);
      if (!isPlainRecord(parsed) || typeof parsed.name !== 'string' || parsed.name.length === 0 ||
          !isPlainRecord(parsed.arguments) || isCancelled() || lossyArgs) {
        if (!isCancelled()) sendDecide(opId, token, false);
        return;
      }

      const name = parsed.name;
      const argsText = JSON.stringify(parsed.arguments);
      const emitApproval = () => ({ type: 'approval' as const, opId, inputId, request: frozenQueueApprovalRequest(opId, inputId, name, argsText) });
      emitIsolatedQueue(emitApproval(), sessionOnEvent, turn.onEvent);

      if (isCancelled()) return;

      const approverRequest = frozenQueueApprovalRequest(opId, inputId, name, argsText);
      const entry: QueuePendingBase = { opId, token, state: 'pending' };
      pendingApprovals.add(entry);
      const approver = turn.approver;

      const decision = approver === undefined
        ? Promise.resolve(false)
        : Promise.resolve().then(() => {
          if (entry.state !== 'pending' || isCancelled()) return false;
          return approver(approverRequest);
        }).then(value => value === true, () => false);

      void decision.then(allow => {
        pendingApprovals.delete(entry);
        if (entry.state !== 'pending' || isCancelled()) return;
        entry.state = 'sent';
        sendDecide(opId, token, allow);
      }, () => {
        pendingApprovals.delete(entry);
      }).catch(() => {});
    };

    const startCallback = (opId: string, inputId: string | null, token: Uint8Array, data: string | undefined, turn: QueueTurnRecord) => {
      let parsed: unknown;
      try { parsed = typeof data === 'string' ? JSON.parse(data) : undefined; } catch { parsed = undefined; }

      const isCancelled = () => closedFlag || turn.settled || turn.cancelRequested || cancelledOps.has(opId);
      if (isCancelled()) return;
      if (typeof data === 'string' && hasLossyNumbers(data)) {
        sendRespond(opId, token, HOST_TOOL_UNSAFE_ARGS_JSON);
        return;
      }
      if (!isPlainRecord(parsed) || typeof parsed.name !== 'string' || parsed.name.length === 0 ||
          !isPlainRecord(parsed.arguments) || !customPlan.handlers.has(parsed.name)) {
        sendRespond(opId, token, HOST_TOOL_REQUEST_INVALID_JSON);
        return;
      }

      const name = parsed.name;
      const argsText = JSON.stringify(parsed.arguments);
      const handler = customPlan.handlers.get(name)!;
      const callbackView = () => deepFreeze({
        type: 'callback' as const, opId, inputId, name,
        arguments: JSON.parse(argsText) as Record<string, unknown>,
      });
      emitQueueEvent(sessionOnEvent, callbackView());
      emitQueueEvent(turn.onEvent, callbackView());

      if (isCancelled()) return;

      const entry: QueuePendingCallback = { opId, token, state: 'pending', controller: new AbortController() };
      pendingCallbacks.add(entry);
      const hostArgs = JSON.parse(argsText) as Record<string, unknown>;
      const context = Object.freeze({ opId, inputId, signal: entry.controller.signal });

      const SKIP = Symbol('skip-host');
      const runHost = Promise.resolve()
        .then(() => {
          if (entry.state !== 'pending' || isCancelled()) return SKIP;
          return handler(hostArgs, context as unknown as CustomToolContext);
        })
        .then(value => (value === SKIP ? SKIP : normalizeHostResultJson(value, imageInputEnabled)), () => HOST_TOOL_EXCEPTION_JSON);

      void runHost.then(responseJson => {
        pendingCallbacks.delete(entry);
        if (responseJson === SKIP || entry.state !== 'pending' || isCancelled()) return;
        entry.state = 'sent';
        sendRespond(opId, token, responseJson);
      }, () => {
        pendingCallbacks.delete(entry);
      }).catch(() => {});
    };

    const startHook = (opId: string, inputId: string | null, token: Uint8Array, data: string | undefined, turn: QueueTurnRecord) => {
      let parsed: unknown;
      try { parsed = typeof data === 'string' ? JSON.parse(data) : undefined; } catch { parsed = undefined; }

      const isCancelled = () => closedFlag || turn.settled || turn.cancelRequested || cancelledOps.has(opId);
      if (!isPlainRecord(parsed) || isCancelled()) {
        if (!isCancelled()) sendDecide(opId, token, false);
        return;
      }

      let hookEvent: QueueBeforeInputHookEvent | QueueBeforeModelHookEvent | undefined;
      let hookFn: ((event: any, context: any) => boolean | PromiseLike<boolean>) | undefined;
      if (parsed.hook === 'before_input' &&
          Number.isSafeInteger(parsed.text_blocks) && (parsed.text_blocks as number) >= 0 &&
          Number.isSafeInteger(parsed.image_blocks) && (parsed.image_blocks as number) >= 0) {
        hookEvent = deepFreeze({
          hook: 'before_input', opId, inputId,
          textBlocks: parsed.text_blocks as number, imageBlocks: parsed.image_blocks as number,
        });
        hookFn = beforeInputHook;
      } else if (parsed.hook === 'before_model' &&
                 Number.isSafeInteger(parsed.attempt) && (parsed.attempt as number) >= 1 &&
                 Number.isSafeInteger(parsed.estimated_context) && (parsed.estimated_context as number) >= 0) {
        hookEvent = deepFreeze({
          hook: 'before_model', opId, inputId,
          attempt: parsed.attempt as number, estimatedContext: parsed.estimated_context as number,
        });
        hookFn = beforeModelHook;
      }

      if (hookEvent === undefined || hookFn === undefined) {
        sendDecide(opId, token, false);
        return;
      }

      const frozenEvent = hookEvent;
      const hookCallback = hookFn;
      const entry: QueuePendingHook = { opId, token, state: 'pending', controller: new AbortController() };
      pendingHooks.add(entry);
      const liveContext: QueueLifecycleHookContext = Object.freeze({ opId, inputId, signal: entry.controller.signal });
      entry.timer = setTimeout(() => disposeHookEntry(entry), hookTimeoutMs);
      (entry.timer as { unref?: () => void }).unref?.();

      const decision = Promise.resolve()
        .then(() => {
          if (entry.state !== 'pending' || isCancelled()) return false;
          return hookCallback(frozenEvent, liveContext);
        })
        .then(value => value === true, () => false);

      void decision.then(allow => {
        if (entry.timer !== undefined) {
          clearTimeout(entry.timer);
          entry.timer = undefined;
        }
        pendingHooks.delete(entry);
        if (entry.state !== 'pending' || isCancelled()) return;
        entry.state = 'sent';
        sendDecide(opId, token, allow);
      }, () => {
        if (entry.timer !== undefined) clearTimeout(entry.timer);
        pendingHooks.delete(entry);
      }).catch(() => {});
    };

    const buildFinalResult = (opId: string, frameInputId: string, statusCode: number, dataText: string | undefined, turn: QueueTurnRecord | undefined): AgentQueueTaskResult => {
      const inputId = frameInputId !== '0' ? frameInputId : (turn?.inputId ?? null);
      let task: AgentTaskRecord | undefined;
      if (typeof dataText === 'string' && dataText.length > 0) {
        try {
          const parsed: unknown = JSON.parse(dataText);
          if (isPlainRecord(parsed)) task = deepFreeze(parsed) as AgentTaskRecord;
        } catch {}
      }

      let budget: TaskBudgetReport | undefined = turn?.budgetReport;
      if (task !== undefined && task.budget !== null && isPlainRecord(task.budget)) {
        budget = task.budget;
      }

      if (task !== undefined && typeof task.state === 'string') {
        const state = task.state;
        let semanticStatus: AgentQueueTaskStatus;
        if (state === 'interrupted') semanticStatus = 'interrupted';
        else if (state === 'unexecuted') semanticStatus = 'unexecuted';
        else if (state === 'cancelled') semanticStatus = 'cancelled';
        else if (statusCode === 0) semanticStatus = 'completed';
        else semanticStatus = queueStatusFromCode(statusCode);

        if (semanticStatus === 'completed') {
          const text = typeof task.text === 'string' ? task.text : '';
          const useStructured = typeof task.structured === 'boolean' ? task.structured : (turn?.structured ?? false);
          if (useStructured) {
            try {
              const value: unknown = JSON.parse(text);
              return { opId, inputId, status: 'completed', state, text, value, task, ...(budget !== undefined ? { budget } : {}) };
            } catch {
              return { opId, inputId, status: 'invalid_output', state, ...(budget !== undefined ? { budget } : {}), ...(task !== undefined ? { task } : {}) };
            }
          }
          return { opId, inputId, status: 'completed', state, text, task, ...(budget !== undefined ? { budget } : {}) };
        }

        return { opId, inputId, status: semanticStatus, state, ...(task !== undefined ? { task } : {}), ...(budget !== undefined ? { budget } : {}) } as AgentQueueTaskResult;
      }

      if (statusCode === 5) sessionPoisoned = true;
      if (statusCode === 0) {
        return { opId, inputId, status: 'completed', text: dataText ?? '' };
      }
      const status = queueStatusFromCode(statusCode);
      return { opId, inputId, status, ...(task !== undefined ? { task } : {}), ...(budget !== undefined ? { budget } : {}) };
    };

    const handleFrame = (frame: NativeV3QueueFrame) => {
      try {
        if (frame.kind === 'queue_end') {
          if (closedFlag) return;
          sessionPoisoned = true;
          streamEndedFlag = true;
          invalidateAllApprovals();
          invalidateAllCallbacks();
          invalidateAllHooks();
          failRemainingWork('unknown', 5);
          return;
        }

        if (frame.kind === 'closed') {
          streamEndedFlag = true;
          shutdownFlag = true;
          invalidateAllApprovals();
          invalidateAllCallbacks();
          invalidateAllHooks();
          failRemainingWork('cancelled', 3);
          if (sessionOnEvent !== undefined) {
            try { sessionOnEvent(deepFreeze({ type: 'closed' })); } catch {}
          }
          return;
        }

        if (frame.kind === 'result') {
          const waiter = commandWaiters.get(frame.opId);
          if (waiter !== undefined) {
            commandWaiters.delete(frame.opId);
            const st = frame.status ?? 0;
            waiter.resolve(st === 0 ? { status: 0, data: frame.data } : { status: st });
          }
          return;
        }

        if (frame.kind === 'accepted') {
          const turn = turns.get(frame.opId);
          let parsed: unknown;
          try { parsed = typeof frame.data === 'string' ? JSON.parse(frame.data) : undefined; } catch { parsed = undefined; }
          const durableId = frame.inputId !== '0' ? frame.inputId
            : (isPlainRecord(parsed) && isCanonicalDecimalId(parsed.input_id) ? parsed.input_id : null);
          if (durableId === null || !isCanonicalDecimalId(durableId)) {
            sessionPoisoned = true;
            return;
          }
          const kind = isPlainRecord(parsed) && typeof parsed.kind === 'string' ? parsed.kind : 'prompt';
          if (turn !== undefined) {
            noteTurnInputId(turn, durableId);
            if (!turn.settled) emitQueueEvent(turn.onEvent, deepFreeze({ type: 'accepted', opId: frame.opId, inputId: durableId, kind }));
          }
          emitQueueEvent(sessionOnEvent, deepFreeze({ type: 'accepted', opId: frame.opId, inputId: durableId, kind }));
          return;
        }

        if (frame.kind === 'final') {
          const turn = turns.get(frame.opId);
          const result = buildFinalResult(frame.opId, frame.inputId, frame.status ?? 5, frame.data, turn);
          if (turn !== undefined && !turn.settled) {
            const inputId = result.inputId;
            if (sessionOnEvent !== undefined) {
              try { sessionOnEvent(deepFreeze(JSON.parse(JSON.stringify({ type: 'final', opId: frame.opId, inputId, result })))); } catch {}
            }
            if (turn.onEvent !== undefined) {
              try { turn.onEvent(deepFreeze(JSON.parse(JSON.stringify({ type: 'final', opId: frame.opId, inputId, result })))); } catch {}
            }
            settleTurn(turn, result);
          }
          return;
        }

        if (frame.kind === 'backpressure') {
          const inputId = frame.inputId !== '0' ? frame.inputId : (turns.get(frame.opId)?.inputId ?? null);
          const ev = deepFreeze({
            type: 'update' as const,
            opId: frame.opId !== '0' ? frame.opId : null,
            inputId,
            update: deepFreeze({ update: 'gap' as const, after: lastPersistedSeq }),
          });
          emitQueueEvent(sessionOnEvent, ev);
          const turn = turns.get(frame.opId);
          if (turn !== undefined && !turn.settled) emitQueueEvent(turn.onEvent, ev);
          return;
        }

        const turn = frame.opId !== '0' ? turns.get(frame.opId) : undefined;
        if (turn !== undefined && frame.inputId !== '0') noteTurnInputId(turn, frame.inputId);
        if (turn !== undefined && (turn.settled || closedFlag)) return;

        if (frame.kind === 'update') {
          let update: AgentStreamUpdate;
          try {
            update = deepFreeze(JSON.parse(frame.data ?? '')) as AgentStreamUpdate;
          } catch {
            sessionPoisoned = true;
            if (turn !== undefined) settleTurn(turn, { opId: frame.opId, inputId: turn.inputId, status: 'unknown' });
            return;
          }
          if (update === null || typeof update !== 'object' || typeof update.update !== 'string') {
            sessionPoisoned = true;
            if (turn !== undefined) settleTurn(turn, { opId: frame.opId, inputId: turn.inputId, status: 'unknown' });
            return;
          }
          if (update.update === 'persisted' && isPlainRecord(update.event) && typeof update.event.sequence === 'number') {
            if (update.event.sequence > lastPersistedSeq) lastPersistedSeq = update.event.sequence;
          }
          const inputId = frame.inputId !== '0' ? frame.inputId : (turn?.inputId ?? null);
          const ev = deepFreeze({ type: 'update' as const, opId: frame.opId !== '0' ? frame.opId : null, inputId, update });
          emitQueueEvent(sessionOnEvent, ev);
          if (turn !== undefined) emitQueueEvent(turn.onEvent, ev);
          return;
        }

        if (turn === undefined || closedFlag) {
          if (closedFlag || sessionPoisoned) return;
          if (frame.kind === 'approval' || frame.kind === 'hook') {
            try { handle.decide(frame.opId, frame.token ?? new Uint8Array(32), false); } catch {}
          }
          return;
        }

        const token = frame.token ?? new Uint8Array(32);
        const inputId = frame.inputId !== '0' ? frame.inputId : turn.inputId;
        if (frame.kind === 'approval') startApproval(frame.opId, inputId, token, frame.data, turn);
        else if (frame.kind === 'callback') startCallback(frame.opId, inputId, token, frame.data, turn);
        else if (frame.kind === 'hook') startHook(frame.opId, inputId, token, frame.data, turn);
      } catch {
        sessionPoisoned = true;
      }
    };

    const sendCommandJson = (payload: Record<string, unknown>): Promise<{ status: number; data?: string }> => {
      const json = JSON.stringify(payload);
      let nativeRes: { status: string; opId?: string };
      try { nativeRes = handle.command(json); } catch { return Promise.resolve({ status: 1 }); }
      if (nativeRes.status !== 'submitted' || typeof nativeRes.opId !== 'string') {
        const st = nativeRes.status === 'invalid' ? 1
          : nativeRes.status === 'busy' ? 4
          : nativeRes.status === 'unknown' ? 5 : 2;
        if (st === 5) sessionPoisoned = true;
        return Promise.resolve({ status: st });
      }
      if (payload.op === 'cancel') {
        if (typeof payload.op_id === 'string') markLocalCancelled(payload.op_id);
        else if (typeof payload.input_id === 'string') trackPendingInputCancel(payload.input_id);
      }
      const waiter = Promise.withResolvers<{ status: number; data?: string }>();
      commandWaiters.set(nativeRes.opId, waiter);
      return waiter.promise;
    };

    const runCommand = async (payload: Record<string, unknown>): Promise<unknown> => {
      const res = await sendCommandJson(payload);
      if (res.status !== 0) {
        throw new AgentCommandError(commandErrorCodeFromStatus(res.status), res.status);
      }
      if (typeof res.data !== 'string') throw new AgentCommandError('unknown', 5);
      try {
        return deepFreeze(JSON.parse(res.data) as unknown);
      } catch {
        throw new AgentCommandError('unknown', 5);
      }
    };

    const buildNativeCommand = (cmd: AgentQueueCommand): Record<string, unknown> => {
      if (!isPlainRecord(cmd) || typeof cmd.op !== 'string') throw new TypeError('Expected a queue command object');
      switch (cmd.op) {
        case 'get':
          return { op: 'get', input_id: checkQueueId(cmd.inputId, 'inputId') };
        case 'wait':
          return { op: 'wait', input_id: checkQueueId(cmd.inputId, 'inputId') };
        case 'list': {
          const out: Record<string, unknown> = { op: 'list' };
          if (cmd.afterInputId !== undefined) out.after_input_id = checkQueueId(cmd.afterInputId, 'afterInputId');
          if (cmd.limit !== undefined) {
            if (!Number.isSafeInteger(cmd.limit) || cmd.limit < 1 || cmd.limit > 100) {
              throw new TypeError('list limit must be an integer from 1 through 100');
            }
            out.limit = cmd.limit;
          }
          return out;
        }
        case 'cancel': {
          for (const key of Object.getOwnPropertyNames(cmd)) {
            if (key !== 'op' && key !== 'opId' && key !== 'inputId') {
              throw new TypeError(`Unexpected key on cancel command: ${key}`);
            }
          }
          const target = cmd as { opId?: unknown; inputId?: unknown };
          const hasOp = target.opId !== undefined;
          const hasInput = target.inputId !== undefined;
          if (hasOp === hasInput) throw new TypeError('cancel requires exactly one of opId or inputId');
          if (hasOp) return { op: 'cancel', op_id: checkQueueId(target.opId, 'opId') };
          return { op: 'cancel', input_id: checkQueueId(target.inputId, 'inputId') };
        }
        case 'reconcile':
          return { op: 'reconcile' };
        default:
          throw new TypeError(`Unknown queue command op: ${String((cmd as { op?: unknown }).op)}`);
      }
    };

    const asTaskRecordOrNull = (value: unknown): AgentTaskRecord | null => {
      if (value === null || value === undefined) return null;
      if (!isPlainRecord(value) || typeof value.input_id !== 'string' || typeof value.state !== 'string') {
        throw new AgentCommandError('unknown', 5, 'Unexpected task record shape in command result');
      }
      return value as AgentTaskRecord;
    };

    const submit = (input: AgentInput, runOptions?: AgentQueueRunOptions): AgentQueueSubmission => {
      if (runOptions !== undefined && (runOptions === null || typeof runOptions !== 'object' || Array.isArray(runOptions))) {
        throw new TypeError('Expected run options');
      }
      const signal = checkAgentSignal(runOptions?.signal);
      if (runOptions?.approve !== undefined && typeof runOptions.approve !== 'function') {
        throw new TypeError('approve must be a function');
      }
      if (runOptions?.onEvent !== undefined && typeof runOptions.onEvent !== 'function') {
        throw new TypeError('onEvent must be a function');
      }
      if (runOptions?.mode !== undefined && runOptions.mode !== 'prompt' && runOptions.mode !== 'steer') {
        throw new TypeError("mode must be 'prompt' or 'steer'");
      }
      const budgetSer = serializeTaskBudget(runOptions?.budget);
      const inputJson = budgetSer.ok ? buildInputJson(input, runOptions?.outputSchema, budgetSer.value, runOptions?.mode) : '';

      if (closedFlag || shutdownFlag) return { status: 'invalid' };
      if (!budgetSer.ok) return { status: 'invalid' };
      if (sessionPoisoned || streamEndedFlag) return { status: 'unknown' };
      if (signal?.aborted) return { status: 'cancelled' };

      let nativeSub: { status: string; opId?: string };
      try { nativeSub = handle.submit(inputJson); } catch { return { status: 'invalid' }; }
      if (nativeSub.status !== 'submitted' || typeof nativeSub.opId !== 'string') {
        if (nativeSub.status === 'unknown') sessionPoisoned = true;
        const status = nativeSub.status;
        if (status === 'busy' || status === 'cancelled' || status === 'invalid' || status === 'unknown') return { status };
        return { status: 'failed' };
      }

      const opId = nativeSub.opId;
      const deferred = Promise.withResolvers<AgentQueueTaskResult>();
      const record: QueueTurnRecord = {
        opId,
        inputId: null,
        deferred,
        settled: false,
        cancelRequested: false,
        approver: runOptions?.approve ?? sessionApprove,
        onEvent: runOptions?.onEvent,
        cleanupSignal: undefined,
        structured: runOptions?.outputSchema !== undefined && runOptions.outputSchema !== null,
        budgetReport: undefined,
      };
      turns.set(opId, record);

      const cancelTurn = () => {
        if (record.cancelRequested || record.settled) return;
        markLocalCancelled(opId);
        // Cancel by handle-local op_id works even before ACCEPTED was read; RESULT is not awaited.
        try { handle.command(JSON.stringify({ op: 'cancel', op_id: opId })); } catch {}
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

      return { status: 'submitted', opId, result: deferred.promise, cancel: cancelTurn };
    };

    const session: AgentQueueSession = {
      id: opened.sessionId,
      get closed() { return closedFlag; },
      queue: true,
      reconcileOnly: reconcileOnlyFlag,
      submit,
      async run(input: AgentInput, runOptions?: AgentQueueRunOptions): Promise<AgentQueueTaskResult> {
        const sub = submit(input, runOptions);
        if (sub.status !== 'submitted') return { opId: '0', inputId: null, status: sub.status };
        return sub.result;
      },
      command(commandSpec: AgentQueueCommand): Promise<unknown> {
        const payload = buildNativeCommand(commandSpec);
        return runCommand(payload);
      },
      getTask(inputId: string): Promise<AgentTaskRecord | null> {
        const id = checkQueueId(inputId, 'inputId');
        return runCommand({ op: 'get', input_id: id }).then(asTaskRecordOrNull);
      },
      waitTask(inputId: string): Promise<AgentTaskRecord | null> {
        const id = checkQueueId(inputId, 'inputId');
        return runCommand({ op: 'wait', input_id: id }).then(asTaskRecordOrNull);
      },
      listTasks(listOptions?: AgentListTasksOptions): Promise<AgentTaskListPage> {
        if (listOptions !== undefined && !isPlainRecord(listOptions)) throw new TypeError('Expected list options object');
        const payload = buildNativeCommand({
          op: 'list',
          ...(listOptions?.afterInputId !== undefined ? { afterInputId: listOptions.afterInputId } : {}),
          ...(listOptions?.limit !== undefined ? { limit: listOptions.limit } : {}),
        } as AgentQueueCommand);
        return runCommand(payload).then(raw => {
          if (!isPlainRecord(raw) || !Array.isArray(raw.tasks)) {
            throw new AgentCommandError('unknown', 5, 'Unexpected list result shape');
          }
          const tasks = deepFreeze(raw.tasks.slice()) as AgentTaskRecord[];
          const nextAfter = typeof raw.next_after === 'string' ? raw.next_after : null;
          return Object.freeze({ tasks, nextAfter, hasMore: raw.has_more === true });
        });
      },
      cancelTask(target: { opId: string } | { inputId: string }): Promise<AgentCancelResult> {
        if (target === null || typeof target !== 'object' || Array.isArray(target)) {
          throw new TypeError('cancel target must be { opId } or { inputId }');
        }
        for (const key of Object.getOwnPropertyNames(target)) {
          if (key !== 'opId' && key !== 'inputId') {
            throw new TypeError(`cancel target accepts only opId or inputId, got unexpected key: ${key}`);
          }
        }
        const fields = target as { opId?: unknown; inputId?: unknown };
        const hasOp = fields.opId !== undefined;
        const hasInput = fields.inputId !== undefined;
        if (hasOp === hasInput) throw new TypeError('cancel requires exactly one of opId or inputId');
        const payload = hasOp
          ? { op: 'cancel', op_id: checkQueueId(fields.opId, 'opId') }
          : { op: 'cancel', input_id: checkQueueId(fields.inputId, 'inputId') };
        return runCommand(payload).then(raw => {
          if (!isPlainRecord(raw)) throw new AgentCommandError('unknown', 5, 'Unexpected cancel result shape');
          return Object.freeze({
            inputId: typeof raw.input_id === 'string' ? raw.input_id : null,
            absorbedBy: typeof raw.absorbed_by === 'string' ? raw.absorbed_by : null,
          });
        });
      },
      reconcile(): Promise<{ reconciled: boolean }> {
        return runCommand({ op: 'reconcile' }).then(raw => {
          if (!isPlainRecord(raw) || raw.reconciled !== true) throw new AgentCommandError('unknown', 5, 'Unexpected reconcile result');
          return { reconciled: true };
        });
      },
      shutdown(): void {
        if (closedFlag || shutdownFlag) return;
        shutdownFlag = true;
        for (const opId of turns.keys()) cancelledOps.add(opId);
        invalidateAllApprovals();
        invalidateAllCallbacks();
        invalidateAllHooks();
        try { handle.shutdown(); } catch { sessionPoisoned = true; }
      },
      close(): Promise<AgentSessionCloseResult> {
        closedFlag = true;
        shutdownFlag = true;
        invalidateAllApprovals();
        invalidateAllCallbacks();
        invalidateAllHooks();
        if (closeAttempt) {
          if (!closeDelivered) {
            const status = handle.closeStatus();
            if (status != null) {
              closeDelivered = true;
              failRemainingWork(status === 'closed' ? 'cancelled' : 'unknown', status === 'closed' ? 3 : 5);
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
          failRemainingWork(result.status === 'closed' ? 'cancelled' : 'unknown', result.status === 'closed' ? 3 : 5);
          attempt.resolve(result);
        }, err => {
          if (closeDelivered) return;
          closeDelivered = true;
          failRemainingWork('unknown', 5);
          attempt.reject(err);
        });
        closeAttempt = attempt;
        return attempt.promise;
      },
    };

    agentV3QueueFrameHandlers.set(session, handleFrame);
    sessionRefBox.ref = new WeakRef(session);
    finalizer.register(session, makeDisposer(handle));
    return session;
  });
}

function emitIsolatedQueue(event: AgentQueueEvent, ...fns: Array<((event: AgentQueueEvent) => void) | undefined>): void {
  for (const fn of fns) {
    if (fn === undefined) continue;
    try { fn(deepFreeze(JSON.parse(JSON.stringify(event)) as AgentQueueEvent)); } catch {}
  }
}

function checkManageKeys(obj: Record<string, unknown>, allowed: readonly string[], label: string): void {
  for (const key of Object.getOwnPropertyNames(obj)) {
    if (!allowed.includes(key)) throw new TypeError(`${label} does not accept key: ${key}`);
  }
}

function checkManageLimit(value: unknown): number {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 1 || value > 100) {
    throw new TypeError('limit must be an integer from 1 through 100');
  }
  return value;
}

/**
 * Offline session management via paired native uat_v3_manage (directly linked).
 * The blocking C call runs on a dedicated background thread and returned buffers are freed once via
 * uat_v3_free. Request JSON to native has exactly three fields: cwd, data and command.
 * Precondition: close every session using the same data directory before calling; directory lock
 * conflicts return FAILED (2) as ManageError code 'failed' statusCode 2. Mutating commands are never
 * automatically retried on 'unknown' or lock conflict.
 */
export function manageSessions(options: ManageSessionsOptions<ManageListCommand>): Promise<ManageSessionListResult>;
export function manageSessions(options: ManageSessionsOptions<ManageHistoryCommand>): Promise<ManageHistoryResult>;
export function manageSessions(options: ManageSessionsOptions<ManageRenameCommand>): Promise<ManageRenameResult>;
export function manageSessions(options: ManageSessionsOptions<ManageArchiveCommand>): Promise<ManageArchiveResult>;
export function manageSessions(options: ManageSessionsOptions): Promise<ManageSessionsResult>;
export function manageSessions(options: ManageSessionsOptions): Promise<ManageSessionsResult> {
  if (!native) throw new Error('manageSessions requires the Node.js main thread');
  if (options === null || typeof options !== 'object' || Array.isArray(options)) {
    throw new TypeError('Expected manage options object { cwd, data, command }');
  }
  checkString(options.cwd);
  checkString(options.data);
  if (options.cwd.trim().length === 0 || options.data.trim().length === 0) {
    throw new TypeError('cwd and data must be non-empty strings');
  }
  const cmd: unknown = options.command;
  if (!isPlainRecord(cmd) || typeof cmd.op !== 'string') throw new TypeError('command must be an object with string op');

  let nativeCommand: Record<string, unknown>;
  switch (cmd.op) {
    case 'list': {
      checkManageKeys(cmd, ['op', 'after', 'limit'], 'list command');
      const out: Record<string, unknown> = { op: 'list' };
      if (cmd.after !== undefined) { checkString(cmd.after); out.after = cmd.after; }
      if (cmd.limit !== undefined) out.limit = checkManageLimit(cmd.limit);
      nativeCommand = out;
      break;
    }
    case 'history': {
      checkManageKeys(cmd, ['op', 'session_id', 'after', 'limit'], 'history command');
      checkString(cmd.session_id);
      if (cmd.session_id.length === 0) throw new TypeError('session_id must not be empty');
      const out: Record<string, unknown> = { op: 'history', session_id: cmd.session_id };
      if (cmd.after !== undefined) { checkString(cmd.after); out.after = cmd.after; }
      if (cmd.limit !== undefined) out.limit = checkManageLimit(cmd.limit);
      nativeCommand = out;
      break;
    }
    case 'rename': {
      checkManageKeys(cmd, ['op', 'session_id', 'name'], 'rename command');
      checkString(cmd.session_id);
      if (cmd.session_id.length === 0) throw new TypeError('session_id must not be empty');
      if (cmd.name === undefined) throw new TypeError('rename requires name');
      checkString(cmd.name);
      nativeCommand = { op: 'rename', session_id: cmd.session_id, name: cmd.name };
      break;
    }
    case 'archive':
    case 'restore': {
      checkManageKeys(cmd, ['op', 'session_id'], `${cmd.op} command`);
      checkString(cmd.session_id);
      if (cmd.session_id.length === 0) throw new TypeError('session_id must not be empty');
      nativeCommand = { op: cmd.op, session_id: cmd.session_id };
      break;
    }
    default:
      throw new TypeError(`Unknown manage command op: ${cmd.op}`);
  }

  const requestJson = JSON.stringify({ cwd: options.cwd, data: options.data, command: nativeCommand });
  const op = cmd.op;

  return native.manageOffline(requestJson).then(res => {
    if (res.status !== 'ok') {
      const known: ManageErrorCode[] = ['invalid', 'failed', 'cancelled', 'busy', 'unknown'];
      const code = (known.includes(res.status as ManageErrorCode) ? res.status : 'failed') as ManageErrorCode;
      throw new ManageError(code, typeof res.code === 'number' ? res.code : -1);
    }
    let parsed: unknown;
    try { parsed = JSON.parse(res.data ?? ''); } catch {
      throw new ManageError('unknown', 5, 'uat_v3_manage returned non-JSON response bytes');
    }
    if (!isPlainRecord(parsed)) throw new ManageError('unknown', 5, 'uat_v3_manage response must be a JSON object');

    if (op === 'list' || op === 'history') {
      const itemsKey = op === 'list' ? 'sessions' : 'events';
      if (!Array.isArray(parsed[itemsKey]) || typeof parsed.has_more !== 'boolean' ||
          !(parsed.next_after === null || typeof parsed.next_after === 'string')) {
        throw new ManageError('unknown', 5, 'uat_v3_manage list/history response envelope mismatch');
      }
      return deepFreeze(parsed) as unknown as ManageSessionListResult | ManageHistoryResult;
    }
    if (op === 'rename') {
      if (typeof parsed.name !== 'string') throw new ManageError('unknown', 5, 'rename response missing name');
      return deepFreeze(parsed) as unknown as ManageRenameResult;
    }
    if (typeof parsed.archived !== 'boolean') throw new ManageError('unknown', 5, 'archive/restore response missing archived');
    return deepFreeze(parsed) as unknown as ManageArchiveResult;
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
  const { input: _input, prompt: _prompt, signal: _signal, approve: _approve, onEvent: _onEvent, outputSchema: _os, budget: _b, ...sessionOptions } = options;
  const session = await openAgentSession(sessionOptions);
  try {
    const result = await session.run(input, { signal, approve: options.approve, onEvent: options.onEvent, outputSchema: options.outputSchema, budget: options.budget });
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
