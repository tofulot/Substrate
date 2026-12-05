export interface Project {
  path: string;
  name: string;
  branch: string | null;
}
export type ApprovalMode = "ask" | "approve_edits";

export interface ToolActivity {
  id: string;
  name: string;
  arguments: Record<string, unknown>;
  status: "running" | "approval" | "completed" | "failed" | "rejected";
  output?: string;
  preview?: { path: string; before: string; after: string };
  /** Set when a reopened conversation left out output, diff or arguments. */
  details_omitted?: boolean;
  /** The diff was left out; fetch it with session.tool. */
  has_preview?: boolean;
  /** For a check: whether it counted as verification, and why not. */
  verification?: {
    status: "passed" | "failed" | "not_counted" | "probe";
    reason?: string;
  };
}
export interface Message {
  id: string;
  role: "user" | "assistant" | "tool";
  content: string;
  tool?: ToolActivity;
}
export interface Session {
  running?: boolean;
  /** From session.resume: events with a higher seq came after this state. */
  event_seq?: number;
  approval_mode?: ApprovalMode;
  id: string;
  project: string;
  title: string;
  updated_at: number;
  messages: Message[];
}
export interface FileEntry {
  path: string;
  name: string;
  directory: boolean;
}
/** One page of a directory listing from files.list. */
export interface FilePage {
  entries: FileEntry[];
  total: number;
  next_offset: number | null;
  scan_limited: boolean;
}
export interface Change {
  path: string;
  status: string;
  /** Source path of a rename or copy. */
  original_path?: string;
}
export interface Config {
  model: string;
  has_key: boolean;
  has_search_key: boolean;
  max_steps: number;
  context_budget_bytes: number;
}
export interface AgentEvent {
  method: string;
  params: {
    session_id?: string;
    delta?: string;
    message_id?: string;
    message?: string;
    tool?: ToolActivity;
    [key: string]: unknown;
  };
}
export interface DesktopAPI {
  rpc<T = unknown>(
    method: string,
    params?: Record<string, unknown>,
  ): Promise<T>;
  openProject(): Promise<Project | null>;
  createProject(name: string): Promise<Project>;
  setApiKey(key: string): Promise<void>;
  setSearchApiKey(key: string): Promise<void>;
  openLink(url: string): Promise<void>;
  onEvent(callback: (event: AgentEvent) => void): () => void;
  platform: string;
}
declare global {
  interface Window {
    substrate: DesktopAPI;
  }
}

export interface FileVersion {
  path: string;
  hash: string;
  bytes: number;
  excerpt?: { start_line: number; end_line: number };
}
export interface ContextChange {
  path: string;
  kind: "added" | "modified" | "removed";
  previous_hash: string | null;
  hash: string | null;
}
export interface ContextSnapshot {
  id: string;
  session_id: string;
  revision: number;
  parent_id: string | null;
  digest: string;
  created_at: number;
  git_head: string | null;
  budget_bytes: number;
  source_bytes: number;
  prompt_bytes: number;
  scanned_files: number;
  truncated: boolean;
  files: FileVersion[];
  snippet_packing?: boolean;
  excluded: { path: string; reason: string }[];
  changes: ContextChange[];
  selection?: ContextSelection | null;
}
export interface ContextSelection {
  strategy: "local" | "snap" | "snap_with_fallback" | "fallback";
  model: string | null;
  task_hash: string;
  inventory_digest: string;
  candidate_files: number;
  snap_files: number;
  reason: string | null;
  ranks: {
    path: string;
    hash: string;
    score: number;
    confidence: number | null;
    source: string;
    local_rank?: number | null;
    snap_candidate?: boolean;
    context_stage?: "included" | "rerank" | "packing" | null;
  }[];
}
export interface ContextState {
  snapshot: ContextSnapshot | null;
  stale: boolean;
  /** "unavailable" when the workspace folder can't be read, e.g. it moved. */
  freshness?: "current" | "stale" | "unavailable";
  unavailable_reason?: string;
  changed_paths: string[];
  checked_at: number;
}
export interface TokenUsage {
  input_tokens: number | null;
  output_tokens: number | null;
  total_tokens: number | null;
  cached_tokens: number | null;
  reasoning_tokens: number | null;
}
export interface CallTrace {
  id: string;
  run_id: string;
  session_id: string;
  model: string;
  kind?: "generation" | "context_selection";
  started_at: number;
  status: string;
  snapshot_id: string;
  context_revision: number;
  context_bytes: number;
  history_bytes: number;
  history_stored_bytes?: number;
  estimated_input_tokens: number | null;
  tool_calls: number;
  metrics: {
    request_bytes: number | null;
    response_bytes: number | null;
    duration_ms: number | null;
    first_output_ms: number | null;
    http_status: number | null;
    finish_reason: string | null;
    reasoning_effort?: string;
    usage: TokenUsage | null;
  };
}
export interface RunTrace {
  id: string;
  session_id: string;
  model: string;
  started_at: number;
  ended_at: number | null;
  status: string;
  tool_calls: number;
  tool_ms: number;
  approval_wait_ms: number;
  context_reads?: {
    successful: number;
    missed: number;
    missed_paths: { path: string; snapshot_id: string; eligible: boolean }[];
  };
}
export interface UsageReport {
  calls: CallTrace[];
  runs: RunTrace[];
  total_calls: number;
}
