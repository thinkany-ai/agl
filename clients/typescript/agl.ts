/**
 * agl client — zero dependencies, works in Node ≥22 (global WebSocket),
 * browsers, Electron, Deno and Bun.
 *
 * Talks to either
 *   - the local daemon:   ws://127.0.0.1:<port>/ws?token=<token>   (daemon.json)
 *   - a hub's UI socket:  wss://hub/ws/ui?token=<admin>  with `machineId`
 *
 * Usage:
 *   const agl = await AglClient.local();                 // Node: reads ~/.agl/daemon.json
 *   const s = await agl.createSession({ agent: "claude", cwd: "/repo", access: "ask" });
 *   const r = await agl.runTurn(s.id, "fix the failing test", {
 *     onEvent: (e) => e.kind === "text_delta" && process.stdout.write(e.text),
 *     onPermission: async (p) => "allow",               // or show a dialog
 *   });
 *   console.log(r.outcome, r.timing);
 *
 * Reconnects: the client reconnects by itself (re-reading daemon.json when made
 * with `local()`), reports it through `onConnection`, and `runTurn` never
 * hangs across one: a daemon restart resolves it `{outcome: "aborted",
 * restarted: true}`.
 */

export type Access = "full" | "edit" | "ask" | "read_only";
export type Decision = "allow" | "allow_session" | "deny";

/** An image a tool returned (base64). `omitted` images carry no data. */
/** An image in a tool result. `data` is base64, absent when the image was
 *  `omitted` (too large, or images not asked for), `uploaded` to the
 *  caller's `imageUpload` URL (`bytes`: what `data` would have measured), or
 *  `unchanged` since the last screenshot sent for that window (0.3.17+). */
export interface ToolImage {
  mime_type: string;
  data?: string;
  omitted?: boolean;
  uploaded?: boolean;
  bytes?: number;
  unchanged?: boolean;
}

export type AgentEvent =
  | { kind: "status"; status: "idle" | "starting" | "running" | "waiting" | "suspended" | "closed" }
  | { kind: "user_message"; turn_id: string; text: string }
  | { kind: "queued"; turn_id: string; position: number }
  | { kind: "steered"; turn_id: string; into_turn_id: string }
  | { kind: "turn_started"; turn_id: string }
  /** `phase: "commentary"`: an interim update while the agent keeps working (Codex). */
  | { kind: "text_delta"; text: string; phase?: "commentary" }
  | { kind: "reasoning"; text: string }
  | { kind: "tool_start"; call_id: string; name: string; input: unknown }
  | { kind: "tool_end"; call_id: string; ok: boolean; output: string; images?: ToolImage[] }
  | { kind: "plan"; entries: unknown }
  /** agl 0.3.26+: the session's background tasks, whole, on every change. */
  | { kind: "tasks"; tasks: BackgroundTask[] }
  /** `decided_by`: agl answered it itself (`policy` / `session`); don't ask the user. */
  | { kind: "permission_request"; request_id: string; tool: string; title: string; input: unknown; options: Decision[]; expires_at: number; decided_by?: "policy" | "session" }
  | { kind: "permission_resolved"; request_id: string; decision: Decision; by: "client" | "policy" | "session" | "timeout" | "cancelled" }
  | { kind: "heartbeat"; turn_id: string; elapsed_ms: number; idle_ms: number; stalled: boolean }
  | { kind: "retrying"; message: string }
  /** `text` (agl 0.3.12+): the final answer of a completed turn, without interim commentary. */
  | { kind: "turn_ended"; turn_id: string; outcome: "completed" | "failed" | "aborted"; error?: string; usage?: unknown; timing?: Timing; text?: string }
  | { kind: "info"; native_id?: string; model?: string }
  | { kind: "error"; message: string };

/** A task an agent runs in the background, past the turn that started it. */
export interface BackgroundTask {
  id: string; kind: "bash" | "agent" | string; description: string;
  status: "running" | "completed" | "failed" | "stopped";
  started_at: number; ended_at?: number; summary?: string; output_file?: string;
}

export interface Timing { warm: boolean; launch_ms: number | null; first_event_ms: number | null; first_text_ms: number | null; total_ms: number }

export interface EventEnvelope { session_id: string; seq: number; ts: number; event: AgentEvent; machine_id?: string }

export interface SessionMeta {
  id: string; name?: string; agent: string; cwd: string; model?: string; current_model?: string; effort?: string; access: Access; origin: string;
  native_id?: string; status: string; created_at: number; last_active_at: number; turns: number;
  queued: number; live: boolean; pending_approvals: number; features: string[];
  /** agl 0.3.12+ */
  visibility?: "shared" | "local"; history?: boolean; last_seq?: number;
  extra_args?: string[]; instructions?: string; ephemeral?: boolean;
  /** agl 0.3.13+ */
  app_name?: string;
  /** agl 0.3.26+: background tasks as last reported; the session is busy while one runs. */
  tasks?: BackgroundTask[];
}

export interface InstallInfo {
  /** For an installed agent. */
  source?: "npm" | "bun" | "brew" | "winget" | "native" | "app-bundle" | "unknown";
  package?: string; prefix?: string;
  /**
   * Commands for the user to confirm; agl never runs them. For a POSIX shell,
   * and on Windows for PowerShell.
   */
  install_command?: string; update_command?: string;
  /** agl 0.3.24+ */
  uninstall_command?: string;
  guide?: string;
}

export interface AgentInfo {
  id: string; name: string; protocol: string; available: boolean; path?: string; version?: string; features: string[];
  /**
   * agl 0.3.19+: SVG markup (square, sized by its container). Comes from the
   * machine: show it as an image (`data:image/svg+xml,…`), or sanitize it
   * before inlining.
   */
  icon?: string;
  /** Empty from agl 0.2.0 and earlier. */
  status?: "ready" | "desktop-only" | "not-found";
  desktop_app?: string; install?: InstallInfo;
  /** Only with `check_updates`. */
  latest_version?: string; update?: "available" | "current" | "unknown";
}

export interface CreateSession {
  agent: string; cwd?: string; model?: string; effort?: string; access?: Access; name?: string; resume?: string; warm?: boolean;
  /** agl 0.3.12+: `local` hides the session from every hub link. */
  visibility?: "shared" | "local";
  /** agl 0.3.12+: false keeps its events out of $AGL_HOME/history (memory only). */
  history?: boolean;
  /** agl 0.3.12+, local connections only: appended to the agent's launch arguments. */
  extra_args?: string[];
  /** agl 0.3.12+, local only, agents with the `instructions` feature. */
  instructions?: string;
  /** agl 0.3.12+, local only, agents with the `ephemeral` feature. */
  ephemeral?: boolean;
  /** agl 0.3.13+: macOS privacy prompts name this product instead of agl. */
  app_name?: string;
}

/** agl 0.3.14+: built-in tools need no installed coding agent or model key. */
export type BuiltinToolName = "read" | "write" | "edit" | "exec" | ComputerToolName;
/** agl 0.3.17+ (macOS): operate the Mac's apps in the background. */
export type ComputerToolName =
  | "computer_list_apps" | "computer_get_state" | "computer_click" | "computer_type" | "computer_key"
  | "computer_scroll" | "computer_drag" | "computer_set_value" | "computer_action" | "computer_open_app";
/** What computer tools (except computer_list_apps) return: the app's state after acting. */
export interface ComputerState {
  state_id: string;
  app: { bundle_id: string; name: string; pid: number };
  window: { id: number | null; title: string };
  /** The accessibility tree as text; elements are numbered `[n]`. */
  tree: string;
  truncated: boolean;
  elements: number;
  /** Screenshot size in pixels; x/y arguments are in these pixels. */
  screenshot?: { width: number; height: number; scale: number };
  /** With `images: true` on callTool; otherwise `omitted` placeholders. */
  images?: ToolImage[];
  /** What the action did, e.g. "performed AXPress on". */
  done?: string;
  /** "stale_state": nothing was done; this is the current state. */
  error?: string;
  message?: string;
  warnings?: string[];
}
export interface BuiltinTool {
  name: BuiltinToolName; description: string; input_schema: Record<string, unknown>;
}
/** agl 0.3.15+: a tools.call held for the person's approval (`approvals: true`). */
export interface ApprovalRequired {
  status: "approval_required"; approval_id: string; tool: BuiltinToolName; title: string;
  options: ("allow" | "allow_session" | "deny")[]; expires_at: number;
}
export function isApprovalRequired(r: unknown): r is ApprovalRequired {
  return typeof r === "object" && r !== null && (r as { status?: unknown }).status === "approval_required";
}
export interface ToolCallOptions {
  /** Hold calls the link allows only with approval instead of refusing them (0.3.15+). */
  approvals?: boolean;
  /** Scopes an `allow_session` answer, e.g. your conversation id. Computer
   * tools also keep their state and `computer.stop` per session. */
  session?: string;
  /** Computer tools: return screenshots as base64 `images` (0.3.17+). */
  images?: boolean;
  /** Computer tools: the product the helper runs under, so macOS asks for
   *  its permissions in that name, when the link has no app name of its
   *  own (0.3.17+). */
  app_name?: string;
  /** Computer tools, with `images: true`: PUT each new screenshot (JPEG) to
   *  this signed URL instead of returning its bytes (0.3.17+). */
  imageUpload?: { url: string };
}

/**
 * Splits a tool result into model content: the JSON (without image data)
 * as text, then each image. `anthropic` gives Messages API tool_result
 * blocks; `openai` gives Responses API function_call_output content.
 */
export function toModelContent(result: unknown, provider: "anthropic" | "openai" = "anthropic"): unknown[] {
  const r = (typeof result === "object" && result !== null ? { ...(result as Record<string, unknown>) } : { value: result }) as Record<string, unknown>;
  const images = (Array.isArray(r.images) ? r.images : []) as ToolImage[];
  delete r.images;
  const text = JSON.stringify(r);
  // Images without data (omitted, uploaded, unchanged) stay out.
  const shown = images.filter((i): i is ToolImage & { data: string } => !!i.data);
  if (provider === "openai") {
    return [{ type: "input_text", text }, ...shown.map((i) => ({ type: "input_image", image_url: `data:${i.mime_type};base64,${i.data}` }))];
  }
  return [{ type: "text", text }, ...shown.map((i) => ({ type: "image", source: { type: "base64", media_type: i.mime_type, data: i.data } }))];
}
export interface ReadFileOptions { offset?: number; limit?: number }
export interface TextFileResult {
  content: string; size: number; offset: number; lines: number;
  next_offset: number | null; truncated: boolean;
}
/** Supply exactly one of argv (no shell) or command (/bin/sh -c). */
export type ExecInput = ({ argv: string[]; command?: never } | { command: string; argv?: never }) & {
  cwd?: string; timeout_ms?: number; env?: Record<string, string>; stdin?: string; app_name?: string;
  /** Stable across start retries; IDs are scoped to the calling app. */
  execution_id?: string;
};
export interface ExecReadOptions {
  /** UTF-8 byte cursors returned by exec.read, initially 0. */
  stdout_offset?: number; stderr_offset?: number;
  /** 4..65536 bytes per stream. */
  limit?: number;
  /** Long poll for output or completion, at most 30000 ms. */
  wait_ms?: number;
}
export interface ExecutionResult {
  execution_id: string; status: "running" | "completed";
  stdout: string; stderr: string; stdout_offset: number; stderr_offset: number; has_more: boolean;
  exit_code: number | null; timed_out: boolean; cancelled: boolean; truncated: boolean; error: string | null;
}

/**
 * `text`: every non-commentary `text_delta` of the turn. `answer`: the final
 * answer agl reported on `turn_ended` (agl 0.3.12+), else undefined.
 */
export interface TurnResult {
  turn_id: string; outcome: "completed" | "failed" | "aborted"; error?: string; usage?: unknown; timing?: Timing; text: string; answer?: string;
  /** The daemon restarted while the turn ran: it is gone, not merely unanswered. */
  restarted?: boolean;
}

type Listener = (e: EventEnvelope) => void;

/** A URL, or a function giving the current one; it runs again before every reconnect. */
export type UrlSource = string | (() => string | Promise<string>);

/**
 * Connection changes (`onConnection`):
 * - `disconnected`: the socket closed. Calls in flight were rejected with
 *   `AglError("connection closed")`; events sent meanwhile are missed (read
 *   them back with `session.history {after_seq}`). The client reconnects by
 *   itself (1s, backing off to 10s) until `close()`.
 * - `reconnected`: the socket is back and subscriptions are restored.
 *   `restarted` is true when it reached a different daemon process than
 *   before (agl restarted or updated: every turn that was running is gone
 *   and its `turn_ended` was never sent live), false when it is the same
 *   one, null when that cannot be told (no answer to `ping`/`daemon.status`).
 */
export type ConnectionEvent =
  | { state: "disconnected" }
  | { state: "reconnected"; restarted: boolean | null };

export class AglError extends Error {}

export class AglClient {
  private ws?: WebSocket;
  private nextId = 1;
  private pending = new Map<string, { resolve: (v: any) => void; reject: (e: Error) => void }>();
  private listeners = new Set<Listener>();
  private connectionListeners = new Set<(e: ConnectionEvent) => void>();
  private subscriptions = new Set<string>();
  private subscribedAll = false;
  private opening?: Promise<void>;
  private closed = false;
  private connectedOnce = false;
  private retryMs = 1000;
  /** Which daemon process answered last: `started_at` (agl 0.3.12+) or its pid. */
  private daemonId?: string;

  private url: UrlSource;
  private opts: { machineId?: string; WebSocket?: typeof WebSocket };
  /** For `forMachine` clients: the client that owns the connection. */
  private base?: AglClient;

  /**
   * @param url       ws(s) URL including the token query parameter, or a
   *                  function returning it (re-run before every reconnect)
   * @param machineId set when talking to a hub: requests are routed to this machine
   */
  constructor(url: UrlSource, opts: { machineId?: string; WebSocket?: typeof WebSocket } = {}) {
    this.url = url;
    this.opts = opts;
  }

  /**
   * Node/Electron main: connect to the local daemon via $AGL_HOME/daemon.json.
   * The file is read again before every reconnect, since a restarted daemon
   * has a new port and token.
   */
  static async local(home?: string): Promise<AglClient> {
    const fs = await import("node:fs");
    const os = await import("node:os");
    const path = await import("node:path");
    const file = path.join(home ?? process.env.AGL_HOME ?? path.join(os.homedir(), ".agl"), "daemon.json");
    const c = new AglClient(() => {
      const info = JSON.parse(fs.readFileSync(file, "utf8"));
      return `ws://127.0.0.1:${info.port}/ws?token=${encodeURIComponent(info.token)}`;
    });
    await c.connect();
    return c;
  }

  /** Same client for a hub (`/ws/ui`), bound to one machine. */
  forMachine(machineId: string): AglClient {
    const c = new AglClient(this.url, { ...this.opts, machineId });
    c.base = this.base ?? this;
    c.listeners = this.listeners;
    c.connectionListeners = this.connectionListeners;
    return c;
  }

  /** Listen to connection changes; see `ConnectionEvent`. */
  onConnection(listener: (e: ConnectionEvent) => void): () => void {
    this.connectionListeners.add(listener);
    return () => this.connectionListeners.delete(listener);
  }

  connect(): Promise<void> {
    if (this.base) return this.base.connect();
    if (this.opening) return this.opening;
    const WS = this.opts.WebSocket ?? (globalThis as any).WebSocket;
    if (!WS) throw new AglError("no WebSocket implementation; pass opts.WebSocket");
    const opening = (async () => {
      const url = typeof this.url === "string" ? this.url : await this.url();
      await new Promise<void>((resolve, reject) => {
        const ws: WebSocket = new WS(url);
        let open = false;
        ws.onopen = async () => {
          open = true;
          this.ws = ws;
          this.retryMs = 1000;
          const again = this.connectedOnce;
          this.connectedOnce = true;
          // Restore subscriptions after a reconnect.
          if (this.subscribedAll) void this.send("subscribe", { all: true }).catch(() => {});
          for (const s of this.subscriptions) void this.send("subscribe", { session_id: s }).catch(() => {});
          // Tell listeners whether the daemon restarted before any other
          // call goes out on the new connection.
          await this.checkDaemon(again);
          resolve();
        };
        ws.onerror = () => reject(new AglError(`cannot connect to ${url.replace(/token=[^&]+/, "token=…")}`));
        ws.onclose = () => {
          for (const p of this.pending.values()) p.reject(new AglError("connection closed"));
          this.pending.clear();
          if (this.opening === opening) this.opening = undefined;
          if (open) this.emitConnection({ state: "disconnected" });
          this.scheduleReconnect();
        };
        ws.onmessage = (m: MessageEvent) => this.onMessage(JSON.parse(String(m.data)));
      });
    })();
    // A daemon.json that cannot be read yet (daemon down) is retried too.
    opening.catch(() => {
      if (this.opening === opening) this.opening = undefined;
      this.scheduleReconnect();
    });
    this.opening = opening;
    return opening;
  }

  private reconnectTimer?: ReturnType<typeof setTimeout>;

  private scheduleReconnect() {
    if (this.closed || !this.connectedOnce || this.reconnectTimer) return;
    const ms = this.retryMs;
    this.retryMs = Math.min(this.retryMs * 2, 10_000);
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = undefined;
      this.connect().catch(() => {});
    }, ms);
  }

  /** Note which daemon process answers; after a reconnect, say whether it changed. */
  private async checkDaemon(reconnected: boolean) {
    let id: string | undefined;
    try {
      const ask = <T>(method: string) =>
        Promise.race([this.send<T>(method, {}), new Promise<never>((_, reject) => setTimeout(() => reject(new AglError("timeout")), 5000))]);
      const pong = await ask<{ started_at?: number }>("ping");
      if (pong?.started_at) id = `started:${pong.started_at}`;
      else id = `pid:${(await ask<{ pid?: number }>("daemon.status")).pid}`;
    } catch {
      id = undefined;
    }
    const before = this.daemonId;
    if (id) this.daemonId = id;
    if (reconnected) this.emitConnection({ state: "reconnected", restarted: id && before ? id !== before : null });
  }

  private emitConnection(e: ConnectionEvent) {
    for (const l of this.connectionListeners) {
      try {
        l(e);
      } catch {}
    }
  }

  close(): void {
    if (this.base) return this.base.close();
    this.closed = true;
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer);
    this.ws?.close();
  }

  private onMessage(msg: any) {
    if (msg.type === "response") {
      const p = this.pending.get(msg.id);
      if (!p) return;
      this.pending.delete(msg.id);
      msg.error ? p.reject(new AglError(msg.error)) : p.resolve(msg.result);
    } else if (msg.type === "event") {
      const { type, ...env } = msg;
      for (const l of this.listeners) l(env as EventEnvelope);
    }
  }

  async call<T = any>(method: string, params: Record<string, unknown> = {}): Promise<T> {
    await (this.base ?? this).connect();
    return this.send<T>(method, params);
  }

  /** A request on the current socket, without waiting for `connect`. */
  private send<T>(method: string, params: Record<string, unknown>): Promise<T> {
    const conn = this.base ?? this;
    const id = String(conn.nextId++);
    return new Promise<T>((resolve, reject) => {
      if (conn.ws?.readyState !== 1) return reject(new AglError("connection closed"));
      conn.pending.set(id, { resolve, reject });
      conn.ws!.send(JSON.stringify({ type: "request", id, method, params, machine_id: this.opts.machineId }));
    });
  }

  /** Listen to events (all sessions you subscribed to; on a hub, every event). */
  on(listener: Listener): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  async subscribe(sessionId?: string) {
    if (this.opts.machineId) return; // the hub forwards every event
    if (sessionId) {
      this.subscriptions.add(sessionId);
      await this.call("subscribe", { session_id: sessionId });
    } else {
      this.subscribedAll = true;
      await this.call("subscribe", { all: true });
    }
  }

  agents = (opts: { check_updates?: boolean } = {}) => this.call<AgentInfo[]>("agents.list", opts);
  /** Schemas filtered by this connection's access; map input_schema to your model provider's parameters field. */
  tools = (opts: { approvals?: boolean } = {}) => this.call<BuiltinTool[]>("tools.list", opts);
  /** With `approvals`, the result may be `ApprovalRequired`: answer it with approveTool. */
  callTool = <T = unknown>(name: BuiltinToolName, args: Record<string, unknown>, opts: ToolCallOptions = {}) => {
    const { imageUpload, ...rest } = opts;
    return this.call<T | ApprovalRequired>("tools.call", { name, arguments: args, ...rest, ...(imageUpload ? { image_upload: imageUpload } : {}) });
  };
  /** Answers a held call; allow / allow_session return the tool's result. */
  approveTool = <T = unknown>(approvalId: string, decision: "allow" | "allow_session" | "deny") =>
    this.call<T>("tools.approve", { approval_id: approvalId, decision });
  /** 0.3.17+ (macOS): Accessibility and Screen Recording for this link's product; `request` asks macOS and opens System Settings. */
  computerPermissions = (opts: { request?: boolean; app_name?: string } = {}) =>
    this.call<{ accessibility: "granted" | "denied"; screen_recording: "granted" | "denied"; app_name: string }>("computer.permissions", opts);
  /** The person pressed stop: computer tools in `session` fail with stopped_by_user until computerReset. */
  computerStop = (session = "") => this.call<{ ok: boolean }>("computer.stop", { session });
  /** Call when the person sends their next message after a stop. */
  computerReset = (session = "") => this.call<{ ok: boolean }>("computer.reset", { session });
  readFile = (path: string, opts: ReadFileOptions = {}) => this.call<TextFileResult>("fs.read", { path, encoding: "utf8", ...opts });
  writeFile = (path: string, content: string) => this.call<{ size: number }>("fs.write", { path, content });
  editFile = (path: string, oldText: string, newText: string) =>
    this.call<{ size: number; replacements: number }>("fs.edit", { path, old_text: oldText, new_text: newText });
  startExec = (input: ExecInput) => this.call<{ execution_id: string }>("exec.start", input);
  readExec = (id: string, opts: ExecReadOptions = {}) => this.call<ExecutionResult>("exec.read", { execution_id: id, ...opts });
  cancelExec = (id: string) => this.call<{ execution_id: string; ok: boolean }>("exec.cancel", { execution_id: id });
  models = (agent: string) => this.call<{ agent: string; models: { id: string; name?: string; efforts?: string[]; default?: boolean }[] }>("agents.models", { agent });
  createSession = (p: CreateSession) => this.call<SessionMeta>("session.create", p as any);
  sessions = () => this.call<SessionMeta[]>("session.list");
  session = (id: string) => this.call<SessionMeta>("session.get", { session_id: id });
  history = (id: string, afterSeq = 0, limit?: number) => this.call<EventEnvelope[]>("session.history", { session_id: id, after_seq: afterSeq, limit });
  prompt = (id: string, text: string, mode: "queue" | "steer" | "interrupt" = "queue", turnId?: string) =>
    this.call<{ session_id: string; turn_id: string }>("session.prompt", { session_id: id, text, mode, turn_id: turnId });
  approve = (id: string, requestId: string, decision: Decision) => this.call("session.approve", { session_id: id, request_id: requestId, decision });
  abort = (id: string) => this.call("session.abort", { session_id: id });
  warm = (id: string) => this.call("session.warm", { session_id: id });
  configure = (id: string, p: { model?: string; effort?: string; access?: Access; name?: string }) => this.call<SessionMeta>("session.configure", { session_id: id, ...p });
  closeSession = (id: string) => this.call("session.close", { session_id: id });

  /**
   * Send a prompt and resolve when its turn ends. Collects the reply text,
   * forwards every event, and answers permission requests via `onPermission`
   * (unanswered requests are denied by agl after its approval timeout).
   *
   * Across a reconnect it never hangs: if the same daemon answers, the events
   * missed meanwhile are read back from `session.history` (so a turn that
   * ended during the gap resolves); if the daemon restarted, the turn is gone
   * and resolves `{outcome: "aborted", restarted: true}`.
   */
  async runTurn(
    sessionId: string,
    text: string,
    o: { mode?: "queue" | "steer" | "interrupt"; onEvent?: (e: AgentEvent) => void; onPermission?: (p: Extract<AgentEvent, { kind: "permission_request" }>) => Promise<Decision> | Decision; signal?: AbortSignal } = {},
  ): Promise<TurnResult> {
    await this.subscribe(sessionId);
    const turnId = Math.random().toString(36).slice(2, 14);
    let started = false;
    let reply = "";
    let lastSeq = 0;
    let finished = false;
    const offs: (() => void)[] = [];
    let finish!: (r: TurnResult) => void;
    const done = new Promise<TurnResult>((resolve) => {
      finish = (r) => {
        if (finished) return;
        finished = true;
        offs.forEach((off) => off());
        resolve(r);
      };
    });
    const handle = async (env: EventEnvelope) => {
      if (finished || env.session_id !== sessionId || (this.opts.machineId && env.machine_id && env.machine_id !== this.opts.machineId)) return;
      // Live events and events read back after a reconnect may overlap.
      if (env.seq <= lastSeq) return;
      lastSeq = env.seq;
      const e = env.event;
      if (e.kind === "turn_started" && e.turn_id === turnId) started = true;
      if (e.kind === "steered" && e.turn_id === turnId) return finish({ turn_id: turnId, outcome: "completed", text: "" });
      if (e.kind === "turn_ended" && e.turn_id === turnId) {
        o.onEvent?.(e);
        return finish({ turn_id: turnId, outcome: e.outcome, error: e.error, usage: e.usage, timing: e.timing, text: reply, answer: e.text });
      }
      if (!started) return;
      if (e.kind === "text_delta" && e.phase !== "commentary") reply += e.text;
      o.onEvent?.(e);
      if (e.kind === "permission_request" && !e.decided_by && o.onPermission) {
        const d = await o.onPermission(e);
        await this.approve(sessionId, e.request_id, d).catch(() => {});
      }
    };
    offs.push(this.on((env) => void handle(env)));
    o.signal?.addEventListener("abort", () => void this.abort(sessionId));
    try {
      await this.prompt(sessionId, text, o.mode ?? "queue", turnId);
    } catch (err) {
      offs.forEach((off) => off());
      throw err;
    }
    // From here the turn lives on the daemon that accepted it.
    offs.push(
      this.onConnection(async (c) => {
        if (c.state !== "reconnected" || finished) return;
        if (c.restarted) {
          return finish({ turn_id: turnId, outcome: "aborted", error: "the agl daemon restarted during this turn", text: reply, restarted: true });
        }
        try {
          for (const env of await this.history(sessionId, lastSeq)) await handle(env);
        } catch (err) {
          // The session is gone (closed, or a daemon that forgot it).
          finish({ turn_id: turnId, outcome: "aborted", error: String((err as Error)?.message ?? err), text: reply });
        }
      }),
    );
    if (finished) offs.forEach((off) => off());
    return done;
  }
}
