// The normalized client state. One copy of every record, keyed by id: a
// permission or question exists once however many views render it, and a
// streamed delta touches exactly one part.
import type {
  Goal,
  SnapshotFileDiff,
  Message,
  Part,
  PermissionRequest,
  Project,
  QuestionRequest,
  Session,
  Shell,
  SessionStatus,
  Todo,
} from "../api/types"

export type ConnState = "connecting" | "live" | "retrying"

export interface SessionError {
  name: string
  message: string
}

export interface ModelInfo {
  name: string
  context?: number
  /** The reasoning variants it offers (disabled ones left out); absent when none. */
  variants?: string[]
}

/** What one directory's instance offers; each list is absent until read. */
export interface Catalog {
  /** `providerID/modelID` → display info. */
  models?: Record<string, ModelInfo>
  mcp?: Record<string, { status: string; error?: string }>
  lsp?: { id: string; name: string; root: string; status: "connected" | "error" }[]
}

export interface State {
  projects: Record<string, Project>
  /** Project ids in display order. */
  projectOrder: string[]
  sessions: Record<string, Session>
  status: Record<string, SessionStatus>
  /** sessionID → message ids, ascending (ids sort by creation time). */
  messages: Record<string, string[]>
  message: Record<string, Message>
  /** messageID → part ids, ascending. */
  parts: Record<string, string[]>
  part: Record<string, Part>
  permissions: Record<string, PermissionRequest>
  questions: Record<string, QuestionRequest>
  todos: Record<string, Todo[]>
  /** sessionID → its goal (`/goal`), kept live by `goal.changed`; absent when none is set. */
  goals: Record<string, Goal>
  /** sessionID → the background shells its own agent started, kept live by `shells.changed`. */
  shells: Record<string, Shell[]>
  /** The latest `session.diff` per session (non-empty only after a revert, as in TS). */
  diffs: Record<string, SnapshotFileDiff[]>
  errors: Record<string, SessionError>
  /** Sessions whose transcript has been fetched and is kept live. */
  loaded: Record<string, boolean>
  /** Open transcripts with older messages still on the server: the cursor that reads them. */
  earlier: Record<string, string>
  /** projectID → current VCS branch (from GET /vcs, kept live by vcs.branch.updated). */
  branches: Record<string, string>
  /** `providerID/modelID` → display info (context window for the ctx meter). */
  models: Record<string, ModelInfo>
  /** Per-directory catalogs, read on demand (sync/catalog.ts); `models` above is the server-wide default. */
  catalogs: Record<string, Catalog>
  /** A fleet snapshot has landed since the page loaded. */
  synced: boolean
  conn: { state: ConnState; lastFrame: number; attempt: number; retryAt: number }
}

export function emptyState(): State {
  return {
    projects: {},
    projectOrder: [],
    sessions: {},
    status: {},
    messages: {},
    message: {},
    parts: {},
    part: {},
    permissions: {},
    questions: {},
    todos: {},
    goals: {},
    shells: {},
    diffs: {},
    errors: {},
    loaded: {},
    earlier: {},
    branches: {},
    models: {},
    catalogs: {},
    synced: false,
    conn: { state: "connecting", lastFrame: 0, attempt: 0, retryAt: 0 },
  }
}

/** Insert `id` into an ascending id list, keeping it sorted and unique. */
export function insertSorted(list: string[], id: string) {
  let lo = 0
  let hi = list.length
  while (lo < hi) {
    const mid = (lo + hi) >> 1
    const v = list[mid]!
    if (v === id) return
    if (v < id) lo = mid + 1
    else hi = mid
  }
  list.splice(lo, 0, id)
}

export function removeId(list: string[] | undefined, id: string) {
  if (!list) return
  const i = list.indexOf(id)
  if (i >= 0) list.splice(i, 1)
}
