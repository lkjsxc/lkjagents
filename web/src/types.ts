// The JSON contract of `crew web` (slice-1 contract §5), plus the details web/README.md pins.

export type SourceState = "ok" | "stale" | "malformed" | "missing" | "unavailable";

export interface Source {
  label: string;
  state: SourceState;
  read_at: string | null;
  changed_at: string | null;
  error: string | null;
}

export interface Snapshot<T> {
  generation: string;
  seq: number;
  taken_at: string;
  view: string;
  name: string | null;
  sources: Record<string, Source>;
  data: T;
}

export interface Patch {
  seq: number;
  source: string;
  op: "upsert" | "remove" | "append" | "status" | "replace";
  key: string;
  value: any;
}

export interface ScreenFrame {
  name: string;
  captured_at: string | null;
  ansi: string | null;
  source?: "native_output";
}

export interface RecordState {
  file: string;
  version: string | null;
  pinned: boolean;
  lines: number;
  last_line_at: string | null;
  turn: { state: "in_turn" | "idle" | "unknown"; since: string | null };
  open_tool: { name: string; input?: string; since: string | null } | null;
  context_tokens: number | null;
  mode: { value: string; ok: boolean; at: string | null } | null;
}

/** Shared identity and evidence fields across native, ChatGPT, Gemini and detached provider rows. */
export interface ProviderAgent {
  agent_name: string;
  provider: string | null;
  model: string | null;
  state: string | null;
  parent: string | null;
  started: string | null;
  wait_started?: string | null;
  last_activity: string | null;
  task: string | null;
  url: string | null;
  /** Sanitized, observed wait reason; never inferred from an active service. */
  wait_reason?: string | null;
  /** Outstanding completion-reporting jobs, not evidence of a blocked turn. */
  active_detached_jobs?: number;
}

export interface AgentRow extends ProviderAgent {
  waiting_on_job?: boolean;
  name: string;
  kind: "claude" | "claude-api" | "codex" | "pi" | "agy" | null;
  model: string | null;
  effort: string | null;
  /** Core model policy joined with the running model; absent for agents Core does not track. */
  model_state?: ModelState | null;
  parent: string | null;
  cwd?: string | null;
  registry: { status: string; started: string | null; closed: string | null } | null;
  /** Original seat start time when this row is a verified restarted successor. */
  seat_started?: string | null;
  native: NativeSession | null;
  external: boolean;
  holder?: { state: "running" | "idle" | "waiting" | "stopped" | "stale" | "unobserved" | "parked"; since: string | null; heartbeat: string | null; interval_seconds: number | null; started?: string | null } | null;
  record: RecordState | null;
  mail: { unread: number; total: number } | null;
}

export interface ModelState {
  /** `provider:model` the agent runs now, and its Codex effort. */
  running: string | null;
  effort: string | null;
  /** `auto` follows the default chain, `prefer` sets the primary, `pin` allows no failover. */
  mode: "auto" | "prefer" | "pin";
  policy_model: string | null;
  primary: string | null;
  failover: boolean;
  switch_pending: boolean;
  /** `next_turn` for seat holders, `next_generation` for native workers. */
  applies: "next_turn" | "next_generation" | null;
  policy_error: string | null;
}

export interface NativeSession {
  native_id: string;
  provider: "claude" | "codex";
  /** `running`, `ended` or `dead`. */
  state: string;
  unit: string | null;
  generation: string | number | null;
}

export type Block =
  | { type: "text"; text: string }
  | { type: "thinking"; text: string }
  | { type: "tool_use"; id: string; name: string; input: any }
  | { type: "tool_result"; id: string; text: string; is_error: boolean }
  | { type: "raw"; json: any };

export interface RecordLine {
  line: number;
  offset: number;
  ts: string | null;
  kind: "user" | "assistant" | "tool_result" | "system" | "meta" | "unknown" | "unparsed" | "session_change";
  subtype: string | null;
  uuid: string | null;
  mail_id: number | null;
  mail_from: string | null;
  blocks: Block[];
  bytes: number;
  truncated: boolean;
}

export interface StreamRow extends ProviderAgent {
  name: string;
  beat: string | null;
  closed?: string | null;
  last_observed: string | null;
  task_ref: string | null;
  mode?: string | null;
  hold?: boolean;
  [k: string]: unknown;
}

export interface TimerRow {
  key: string;
  at: number;
  at_iso: string;
  due?: string;
  from?: string;
  to?: string;
  text?: string;
  interval?: number;
  repeat?: string;
  step_back?: number;
  [k: string]: unknown;
}

export interface MailRow {
  id: number;
  line: number;
  from?: string;
  to?: string;
  ts?: string;
  text?: string;
  read?: boolean;
  pushed?: boolean;
  [k: string]: unknown;
}

export interface QueueRow {
  key?: string;
  rev?: number;
  bytes?: number;
  truncated?: string[];
  stream_key?: string;
  stream_open?: number;
  stream_total?: number;
  stream: string;
  id: number;
  status?: string;
  text?: string;
  added?: string;
  done?: string;
  summary?: string;
  [k: string]: unknown;
}

export interface FeedLine {
  line: number;
  offset: number;
  text: string;
}

export interface Mailbox {
  name: string;
  messages: number;
  unread: number;
  live: boolean;
}

export interface ProviderJob extends ProviderAgent {
  finished_at?: string | null;
  exit_code?: number | null;
  output_bytes?: number | null;
  name: string;
  job_name: string;
  route?: string | null;
}

export type RosterList = "agents" | "streams" | "jobs" | "closed_recent";

export interface AgentsData {
  agents: AgentRow[];
  streams: StreamRow[];
  jobs: ProviderJob[];
  before: Record<RosterList, string | null>;
  totals: Record<RosterList, number>;
  closed_recent: { name: string; started?: string | null; closed: string; state?: string }[];
}

export interface GeminiRun extends ProviderAgent {
  name: string;
  run_name: string;
  id: string;
  app: "gemini.google.com" | "aistudio.google.com" | null;
  model: "neon" | "hydrogen" | "argon" | null;
  status: "working" | "done" | "failed" | "deadline" | "interrupted";
  stage: "opening" | "prepare" | "dispatch" | "response" | "sign_in" | "consent" | "readback" | null;
  at: string | null;
  submitted: boolean;
  prompt: string | null;
  excerpt: string | null;
  url: string | null;
}

export interface GeminiData {
  runs: GeminiRun[];
  before: string | null;
}

export interface Text {
  text: string;
  bytes: number;
  truncated: boolean;
}

export interface AgentData {
  agent: AgentRow;
  assignment: Text | null;
  done_report: Text | null;
  lines: RecordLine[];
  first_line: number;
  total_lines: number;
}

export interface FeedData {
  lines: FeedLine[];
  first_line: number;
  total_lines: number;
}

export interface BoardTimerRow {
  key: string;
  at: number;
  at_iso: string | null;
  task_id: string | null;
  from: string | null;
  to: string | null;
  text: string | null;
  truncated: string[];
}

export interface BoardData {
  capacity: Record<string, unknown>;
  occupancy: { codex: number; claude: number; pro: number };
  codex_pace: { used_percent: number; pace_percent: number; ahead: number; resets_at: string | number } | null;
  storage: { path: string; free_bytes: number; total_bytes: number };
  timers_next_6h: BoardTimerRow[];
  timers_next_6h_total: number;
  hold: boolean;
  not_shown: string[];
}

export interface MailData {
  mailboxes: Mailbox[];
}

export interface MailboxData {
  name: string;
  messages: MailRow[];
  total: number;
}

export interface TimersData {
  timers: TimerRow[];
}

export interface QueuesData {
  queues: { stream: string; open: number; items: QueueRow[] }[];
}

/** Store Queues/Timers share one raw task cut with the Ledger. */
export interface InventoryRow { key: string; rev: number; bytes: number; truncated: string[] }
export interface InventoryData<T> { rev: number; total: number; rows: T[]; next: string | null }

/** Bounded row projection. Only key is identity; labels may carry a shortening suffix. */
export interface LedgerTask {
  key: string;
  id: string;
  rev: number;
  owner: string | null;
  status: string | null;
  project: string | null;
  title: unknown;
  next_action: unknown;
  resume_when: unknown;
  due_at: unknown;
  interval_seconds: unknown;
  source_refs: unknown;
  bytes: number;
  truncated: string[];
}

export interface LedgerOwner {
  key: string;
  label: string | null;
  count: number;
  bytes?: number;
}

export interface LedgerOwners {
  rev: number;
  groups: number;
  matched_groups: number;
  values: LedgerOwner[];
  next: string | null;
}

export interface LedgerData {
  rev: number;
  schema_version: unknown;
  generated_at: unknown;
  cutover: unknown;
  total: number;
  counts_by_status: Record<string, number>;
  owners: { groups: number; values: LedgerOwner[]; next: string | null };
  filter: { status: string | null; owner: LedgerOwner | null };
  matched: number;
  tasks: LedgerTask[];
  next: string | null;
}

export interface Attachment { name: string; mime: string; size: number; sha256: string }
export interface AttachmentDescriptor extends Attachment { path: string }

/** One chat timeline message. Owner and concierge messages are independent; nothing pairs them. */
export interface PostRow {
  id: number;
  from: "owner" | "concierge";
  key: string;
  at: string;
  text: string;
  attachments?: AttachmentDescriptor[];
  read_at?: string | null; // owner messages only: when concierge pulled the handoff mail
}
export interface PostsData { posts: PostRow[]; total: number }
export type ReceivedPost = Omit<PostRow, "attachments"> & { attachments?: Attachment[] };
export interface PostReceipt { id: number; at: string }
