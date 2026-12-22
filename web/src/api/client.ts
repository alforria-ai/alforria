// Typed client for the v1 HTTP API. Project-scoped calls pass `?directory=`
// (the server's location middleware reads it before the header); session
// routes resolve their directory from the session row. Same-origin requests
// carry the browser's Basic-auth credentials when the server has a password.
import type {
  Agent,
  Command,
  Goal,
  SnapshotFileDiff,
  VcsFileDiff,
  MessageWithParts,
  PermissionReply,
  Project,
  PermissionRequest,
  QuestionRequest,
  Session,
  Shell,
  SessionStatus,
  Todo,
  WorkflowDefinition,
  WorkflowRun,
} from "./types"

export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly body: unknown,
    message: string,
  ) {
    super(message)
    this.name = "ApiError"
  }
}

type Query = Record<string, string | number | boolean | undefined>

interface RequestOptions {
  directory?: string
  query?: Query
  body?: unknown
  signal?: AbortSignal
}

/** Base URL for API calls; empty means same origin (the embedded case). */
let base = ""
export function setBaseUrl(url: string) {
  base = url.replace(/\/$/, "")
}
export function apiUrl(path: string, query: Query = {}) {
  const params = new URLSearchParams()
  for (const [k, v] of Object.entries(query)) if (v !== undefined) params.set(k, String(v))
  const qs = params.toString()
  return `${base}${path}${qs ? `?${qs}` : ""}`
}

async function request<T>(method: string, path: string, opts: RequestOptions = {}): Promise<T> {
  return (await send<T>(method, path, opts)).body
}

async function send<T>(
  method: string,
  path: string,
  opts: RequestOptions = {},
): Promise<{ body: T; headers: Headers }> {
  const query = { ...opts.query, directory: opts.directory }
  const res = await fetch(apiUrl(path, query), {
    method,
    signal: opts.signal,
    credentials: "same-origin",
    headers: opts.body === undefined ? undefined : { "content-type": "application/json" },
    body: opts.body === undefined ? undefined : JSON.stringify(opts.body),
  })
  if (res.status === 204) return { body: undefined as T, headers: res.headers }
  const text = await res.text()
  const body = text ? safeJson(text) : undefined
  if (!res.ok) {
    const detail = typeof body === "object" && body && "message" in body ? String(body.message) : text.slice(0, 200)
    throw new ApiError(res.status, body, `${method} ${path} → ${res.status}${detail ? `: ${detail}` : ""}`)
  }
  return { body: body as T, headers: res.headers }
}

function safeJson(text: string): unknown {
  try {
    return JSON.parse(text)
  } catch {
    return text
  }
}

/** `action` is the permission (`bash`, …), `resource` the pattern it covers. */
export interface SavedApproval {
  id: string
  projectID?: string
  action: string
  resource: string
}

export interface AuthMethod {
  type: "oauth" | "api"
  label: string
}

export interface OAuthAuthorization {
  url: string
  method: "auto" | "code"
  instructions: string
}

export interface PromptPart {
  type: "text" | "file" | "agent"
  text?: string
  url?: string
  mime?: string
  filename?: string
  name?: string
}

export interface PromptInput {
  parts: PromptPart[]
  agent?: string
  model?: { providerID: string; modelID: string }
  /** The model's reasoning variant (`variants` keys in ProviderList). */
  variant?: string
  messageID?: string
}

/** A custom agent's Markdown file (alforria extension). */
export type AgentScope = "project" | "global"

export interface AgentFileInfo {
  name: string
  scope: AgentScope
  path: string
}

export interface AgentFrontmatter {
  description?: string
  mode?: "primary" | "subagent" | "all"
  model?: string
  variant?: string
  temperature?: number
}

export interface AgentFile extends AgentFileInfo {
  content: string
  prompt: string
  fields: AgentFrontmatter
}

export interface AgentSaveInput {
  name: string
  scope: AgentScope
  description: string
  mode: "primary" | "subagent" | "all"
  model?: string
  variant?: string
  temperature?: number
  prompt: string
  overwrite?: boolean
}

/** A session from `GET /experimental/session`, with its project's name and worktree. */
export type GlobalSession = Session & { project?: { id: string; name?: string; worktree: string } }

export interface CommandInput {
  command: string
  arguments: string
  agent?: string
  /** `providerID/modelID`. */
  model?: string
  variant?: string
  /** File parts sent beside the arguments (mentions, attachments). */
  parts?: { type: "file"; mime: string; filename?: string; url: string }[]
}

/** A model of a custom provider; `context` is its window when the server reports one. */
export interface CustomModel {
  id: string
  name?: string
  context?: number
}

/**
 * An OpenAI-compatible provider the global config defines (alforria
 * extension): a local server, a gateway, any API the catalog lacks.
 */
export interface CustomProvider {
  id: string
  name: string
  baseURL: string
  models: CustomModel[]
  /** An API key for it is stored in auth.json. */
  key: boolean
}

export interface ProviderList {
  providers: {
    id: string
    name: string
    models: Record<
      string,
      {
        id: string
        name: string
        limit?: { context?: number; output?: number }
        /** Reasoning variants by name (e.g. "high"); a disabled one is not offered. */
        variants?: Record<string, { disabled?: boolean } & Record<string, unknown>>
      }
    >
  }[]
  default: Record<string, string>
}

export const api = {
  health: () => request<{ healthy: boolean; version: string }>("GET", "/global/health"),
  projects: () => request<Project[]>("GET", "/project"),
  vcs: (directory: string) => request<{ branch?: string; default_branch?: string }>("GET", "/vcs", { directory }),
  path: (directory?: string) =>
    request<{ home: string; state: string; config: string; worktree: string; directory: string }>("GET", "/path", {
      directory,
    }),

  // Sessions
  /**
   * `scope: "project"` lists the project's sessions in every directory, not
   * just this one. Newest first; `start` keeps those updated since then, and
   * the server stops at `limit` (100 when unset).
   */
  sessions: (directory: string, query: { scope?: "project"; start?: number; limit?: number } = {}) =>
    request<Session[]>("GET", "/session", { directory, query }),
  /**
   * Sessions of every project, newest first, one page at a time: `next` is
   * the cursor for the following page, absent on the last. No directory, so
   * it boots no instance.
   */
  allSessions: async (
    query: {
      start?: number
      cursor?: number
      limit?: number
      search?: string
      archived?: boolean
      roots?: boolean
    } = {},
  ) => {
    const { body, headers } = await send<GlobalSession[]>("GET", "/experimental/session", { query })
    const next = headers.get("x-next-cursor")
    return { items: body, next: next ? Number(next) : undefined }
  },
  sessionStatus: (directory: string) => request<Record<string, SessionStatus>>("GET", "/session/status", { directory }),
  session: (id: string) => request<Session>("GET", `/session/${id}`),
  createSession: (directory: string, body: { title?: string; parentID?: string } = {}) =>
    request<Session>("POST", "/session", { directory, body }),
  updateSession: (id: string, body: { title?: string }) => request<Session>("PATCH", `/session/${id}`, { body }),
  deleteSession: (id: string) => request<boolean>("DELETE", `/session/${id}`),
  archiveSession: (id: string, at = Date.now()) =>
    request<Session>("PATCH", `/session/${id}`, { body: { time: { archived: at } } }),
  /** A git project's extra worktrees (sandboxes), by directory. */
  worktrees: (directory: string) => request<string[]>("GET", "/experimental/worktree", { directory }),
  /** `git worktree add` on a new `opencode/<name>` branch, checked out and booted before it answers. */
  createWorktree: (directory: string, name?: string) =>
    request<{ name: string; branch?: string; directory: string }>("POST", "/experimental/worktree", {
      directory,
      body: name ? { name } : {},
    }),
  /** Force-removes the worktree and deletes its branch. */
  removeWorktree: (directory: string, worktree: string) =>
    request<boolean>("DELETE", "/experimental/worktree", { directory, body: { directory: worktree } }),
  messages: (id: string, opts: { limit?: number; before?: string } = {}) =>
    request<MessageWithParts[]>("GET", `/session/${id}/message`, { query: { ...opts, compact: 1 } }),
  /** The newest `limit` messages before `before` (oldest first); `next` reads the page before, absent at the start. */
  messagePage: async (id: string, opts: { limit: number; before?: string }) => {
    const { body, headers } = await send<MessageWithParts[]>("GET", `/session/${id}/message`, {
      query: { ...opts, compact: 1 },
    })
    // A 200 with a malformed body (empty, wrong shape) must fail loudly here,
    // not as a TypeError deep in the store's reduce ("Symbol.iterator of undefined").
    if (!Array.isArray(body)) throw new ApiError(200, body, `GET /session/${id}/message → 200 with a malformed body`)
    return { items: body, next: headers.get("x-next-cursor") ?? undefined }
  },
  todos: (id: string) => request<Todo[]>("GET", `/session/${id}/todo`),
  /** The session's goal, or `null`. An alforria extension: it takes the session's directory. */
  goal: (id: string, directory: string) => request<Goal | null>("GET", `/session/${id}/goal`, { directory }),
  /** The "always" answers a project remembers; `directory` only says which server instance answers. */
  savedApprovals: async (projectID: string, directory?: string) =>
    (
      await request<{ data: SavedApproval[] }>("GET", "/api/permission/saved", {
        query: { projectID, "location[directory]": directory },
      })
    ).data,
  forgetApproval: (id: string, directory?: string) =>
    request<void>("DELETE", `/api/permission/saved/${id}`, { query: { "location[directory]": directory } }),
  /** Background shells of the session and its subagents. An alforria extension, like the goal. */
  shells: (id: string, directory: string) => request<Shell[]>("GET", `/session/${id}/shells`, { directory }),
  /** One of them with its latest output; reading it does not take it from the agent. */
  shellOutput: (id: string, shellID: string, directory: string) =>
    request<Shell & { output: string }>("GET", `/session/${id}/shells/${shellID}`, { directory }),
  killShell: (id: string, shellID: string, directory: string) =>
    request<Shell>("DELETE", `/session/${id}/shells/${shellID}`, { directory }),
  /** TS answers [] without a messageID; a turn's diff is its user message's `summary.diffs`. */
  diff: (id: string, messageID?: string) =>
    request<SnapshotFileDiff[]>("GET", `/session/${id}/diff`, { query: { messageID } }),
  /** Uncommitted changes in the working tree (git projects). */
  vcsDiff: (directory: string) => request<VcsFileDiff[]>("GET", "/vcs/diff", { directory, query: { mode: "git" } }),
  promptAsync: (id: string, body: PromptInput) => request<void>("POST", `/session/${id}/prompt_async`, { body }),
  command: (id: string, body: CommandInput) => request<MessageWithParts>("POST", `/session/${id}/command`, { body }),
  /** Runs `command` in the session's shell as a turn; answers when it ends. */
  shell: (id: string, body: { command: string; agent: string; model?: { providerID: string; modelID: string } }) =>
    request<MessageWithParts>("POST", `/session/${id}/shell`, { body }),
  abort: (id: string) => request<boolean>("POST", `/session/${id}/abort`),
  fork: (id: string, messageID?: string) => request<Session>("POST", `/session/${id}/fork`, { body: { messageID } }),
  revert: (id: string, messageID: string, partID?: string) =>
    request<Session>("POST", `/session/${id}/revert`, { body: { messageID, partID } }),
  unrevert: (id: string) => request<Session>("POST", `/session/${id}/unrevert`),
  summarize: (id: string, body: { providerID: string; modelID: string }) =>
    request<boolean>("POST", `/session/${id}/summarize`, { body }),

  // Waiting-on-you
  permissions: (directory: string) => request<PermissionRequest[]>("GET", "/permission", { directory }),
  replyPermission: (id: string, reply: PermissionReply, message?: string, directory?: string) =>
    request<boolean>("POST", `/permission/${id}/reply`, { directory, body: { reply, message } }),
  questions: (directory: string) => request<QuestionRequest[]>("GET", "/question", { directory }),
  replyQuestion: (id: string, answers: string[][], directory?: string) =>
    request<boolean>("POST", `/question/${id}/reply`, { directory, body: { answers } }),
  rejectQuestion: (id: string, directory?: string) => request<boolean>("POST", `/question/${id}/reject`, { directory }),

  // Settings
  globalConfig: () => request<Record<string, unknown>>("GET", "/global/config"),
  patchGlobalConfig: (body: Record<string, unknown>) =>
    request<Record<string, unknown>>("PATCH", "/global/config", { body }),
  providerCatalog: (directory?: string) =>
    request<{
      all: { id: string; name: string; source: string; env: string[]; models: Record<string, { name: string }> }[]
      default: Record<string, string>
      connected: string[]
    }>("GET", "/provider", { directory }),
  setAuth: (providerID: string, key: string) =>
    request<boolean>("PUT", `/auth/${providerID}`, { body: { type: "api", key } }),
  removeAuth: (providerID: string) => request<boolean>("DELETE", `/auth/${providerID}`),
  /** Sign-in methods per provider (plugins); a provider without an entry takes an API key. */
  authMethods: (directory?: string) => request<Record<string, AuthMethod[]>>("GET", "/provider/auth", { directory }),
  oauthAuthorize: (providerID: string, method: number, directory?: string) =>
    request<OAuthAuthorization | null | undefined>("POST", `/provider/${providerID}/oauth/authorize`, {
      directory,
      body: { method },
    }),
  /** Without a code this waits for the browser leg to finish (the "auto" flow). */
  oauthCallback: (
    providerID: string,
    method: number,
    opts: { code?: string; directory?: string; signal?: AbortSignal },
  ) =>
    request<boolean>("POST", `/provider/${providerID}/oauth/callback`, {
      directory: opts.directory,
      signal: opts.signal,
      body: { method, code: opts.code },
    }),
  // Custom providers (alforria extension). Saving or removing one reloads
  // every instance, like PATCH /global/config.
  customProviders: () => request<CustomProvider[]>("GET", "/provider/custom"),
  /**
   * The models `baseURL` lists. With no key given, `providerID` lends that
   * provider's stored one. A URL that can't be listed answers 502 with
   * `service: "models"`.
   */
  discoverModels: (body: { baseURL: string; apiKey?: string; providerID?: string }, signal?: AbortSignal) =>
    request<{ models: CustomModel[] }>("POST", "/provider/discover", { body, signal }),
  /**
   * Add or edit one. An absent or empty key keeps the stored one; absent or
   * empty models are listed by the server (502 `service: "models"` when it can't).
   */
  saveCustomProvider: (
    id: string,
    body: { name?: string; baseURL: string; apiKey?: string; models?: (string | CustomModel)[] },
  ) => request<CustomProvider>("PUT", `/provider/custom/${encodeURIComponent(id)}`, { body }),
  /** Removes its config entry, its stored key, and a default model that points at it. */
  removeCustomProvider: (id: string) => request<boolean>("DELETE", `/provider/custom/${encodeURIComponent(id)}`),
  mcpStatus: (directory?: string) =>
    request<Record<string, { status: string; error?: string }>>("GET", "/mcp", { directory }),
  lspStatus: (directory?: string) =>
    request<{ id: string; name: string; root: string; status: "connected" | "error" }[]>("GET", "/lsp", { directory }),
  mcpConnect: (name: string, directory?: string) => request<boolean>("POST", `/mcp/${name}/connect`, { directory }),
  mcpDisconnect: (name: string, directory?: string) =>
    request<boolean>("POST", `/mcp/${name}/disconnect`, { directory }),

  // Workflows (alforria extension)
  workflows: (directory: string) => request<WorkflowDefinition[]>("GET", "/workflow", { directory }),
  saveWorkflow: (
    directory: string,
    body: { name: string; description?: string; script: string; scope?: "project" | "global"; overwrite?: boolean },
  ) => request<WorkflowDefinition>("POST", "/workflow", { directory, body }),
  deleteWorkflow: (directory: string, name: string) =>
    request<{ deleted: boolean }>("DELETE", `/workflow/${encodeURIComponent(name)}`, { directory }),
  workflowRuns: (directory: string) => request<WorkflowRun[]>("GET", "/workflow/run", { directory }),
  startWorkflow: (
    directory: string,
    body: { name?: string; script?: string; description?: string; args?: unknown; sessionID?: string },
  ) => request<WorkflowRun>("POST", "/workflow/run", { directory, body }),
  workflowRun: (directory: string, runID: string) =>
    request<WorkflowRun | null>("GET", `/workflow/run/${encodeURIComponent(runID)}`, { directory }),
  waitWorkflow: (directory: string, runID: string) =>
    request<WorkflowRun>("POST", `/workflow/run/${encodeURIComponent(runID)}/wait`, { directory }),
  abortWorkflow: (directory: string, runID: string) =>
    request<WorkflowRun>("POST", `/workflow/run/${encodeURIComponent(runID)}/abort`, { directory }),

  // Catalog
  providers: (directory?: string) => request<ProviderList>("GET", "/config/providers", { directory }),
  agents: (directory?: string) => request<Agent[]>("GET", "/agent", { directory }),
  agentFiles: (directory: string) => request<AgentFileInfo[]>("GET", "/agent/files", { directory }),
  agentFile: (directory: string, name: string) =>
    request<AgentFile>("GET", "/agent/file", { directory, query: { name } }),
  saveAgent: (directory: string, body: AgentSaveInput) =>
    request<AgentFileInfo>("PUT", "/agent/file", { directory, body }),
  deleteAgent: (directory: string, name: string, scope: AgentScope) =>
    request<{ deleted: boolean }>("DELETE", "/agent/file", { directory, query: { name, scope } }),
  commands: (directory?: string) => request<Command[]>("GET", "/command", { directory }),
  listFiles: (directory: string, path: string) =>
    request<{ name: string; path: string; absolute: string; type: "file" | "directory"; ignored: boolean }[]>(
      "GET",
      "/file",
      { directory, query: { path } },
    ),
  /**
   * A folder's direct children (v2), entries relative to `base`, folders
   * ending in "/". Every call under one base is served by that base's
   * instance: listing a git folder doesn't boot it or register a project.
   */
  listDir: async (base: string, path: string) =>
    (
      await request<{ data: { path: string; type: "file" | "directory" }[] }>("GET", "/api/fs/list", {
        query: { "location[directory]": base, path },
      })
    ).data,
  readFile: (directory: string, path: string) =>
    request<{ type: "text" | "binary"; content: string; encoding?: "base64"; mimeType?: string }>(
      "GET",
      "/file/content",
      { directory, query: { path } },
    ),
  findFiles: (directory: string, query: string, limit = 20) =>
    request<string[]>("GET", "/find/file", { directory, query: { query, limit } }),
}
