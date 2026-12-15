// Friendly names over the generated OpenAPI types (src/api/schema.d.ts, from
// fixtures/openapi/openapi.json). Regenerate with `bun run gen:api`.
import type { components } from "./schema"

type Schemas = components["schemas"]

// openapi-typescript renders open objects (`metadata`, tool `input`, JSON
// schemas) as Record<string, never>; widen exactly those slots, everywhere,
// so reads type-check and every exported type agrees with every other.
type IsClosedRecord<T> = T extends Record<string, never> ? (string extends keyof T ? true : false) : false
type Open<T> =
  IsClosedRecord<T> extends true
    ? Record<string, unknown>
    : T extends (infer U)[]
      ? Open<U>[]
      : T extends object
        ? { [K in keyof T]: Open<T[K]> }
        : T

export type Project = Open<Schemas["Project"]>
export type Session = Open<Schemas["Session"]>
export type SessionStatus = Open<Schemas["SessionStatus"]>
export type Message = Open<Schemas["Message"]>
export type UserMessage = Open<Schemas["UserMessage"]>
export type AssistantMessage = Open<Schemas["AssistantMessage"]>
export type Part = Open<Schemas["Part"]>
export type TextPart = Open<Schemas["TextPart"]>
export type ReasoningPart = Open<Schemas["ReasoningPart"]>
export type ToolPart = Open<Schemas["ToolPart"]>
export type ToolState = Open<Schemas["ToolState"]>
export type StepFinishPart = Open<Schemas["StepFinishPart"]>
export type PermissionRequest = Open<Schemas["PermissionRequest"]>
export type QuestionRequest = Open<Schemas["QuestionRequest"]>
export type QuestionInfo = Open<Schemas["QuestionInfo"]>
export type Todo = Open<Schemas["Todo"]>
export type FileDiff = Open<Schemas["FileDiff"]>
/** A turn's file change (user message `summary.diffs`, `session.diff`, GET /session/:id/diff). */
export type SnapshotFileDiff = Open<Schemas["SnapshotFileDiff"]>
/** A working-tree change (GET /vcs/diff). */
export type VcsFileDiff = Open<Schemas["VcsFileDiff"]>
export type Agent = Open<Schemas["Agent"]>
export type Command = Open<Schemas["Command"]>

export type GlobalEvent = Open<Schemas["GlobalEvent"]>
export type EventPayload = GlobalEvent["payload"]
export type EventType = EventPayload["type"]
/** The payload variant for one event type, e.g. `Payload<"session.status">`. */
export type Payload<T extends EventType> = Extract<EventPayload, { type: T }>

export type PermissionReply = "once" | "always" | "reject"

/** A message with its parts, as `GET /session/{id}/message` returns it. */
export interface MessageWithParts {
  info: Message
  parts: Part[]
}

// alforria extension — session goals (hand-written; the route and its event
// sit outside the OpenAPI document).
export interface Goal {
  id: string
  objective: string
  status: "active" | "paused" | "complete"
  /** The reviewer's last reason, or what paused it. */
  reason?: string
  /** Continuations sent so far. */
  rounds: number
  maxRounds: number
  stalls?: number
  boot: string
  updatedAt: number
}

/** `goal.changed`: fires on every change; `null` means the goal was cleared. */
export interface GoalChanged {
  type: "goal.changed"
  properties: { sessionID: string; goal: Goal | null }
}

// alforria extension — background shells (hand-written, like goals).
export interface Shell {
  id: string
  /** The session whose agent started it. */
  sessionID: string
  command: string
  cwd: string
  status: "running" | "exited" | "killed"
  /** The exit code of an `exited` shell; absent when a signal ended it. */
  exit?: number
  startedAt: number
}

/** `shells.changed`: one started or ended; carries all of that session's own. */
export interface ShellsChanged {
  type: "shells.changed"
  properties: { sessionID: string; shells: Shell[] }
}

// alforria extension — dynamic workflows (hand-written; no upstream schema).
export type WorkflowSource = "project" | "global" | "external" | "builtin"
export type WorkflowState = "queued" | "running" | "completed" | "failed" | "cancelled"

export interface WorkflowDefinition {
  name: string
  description?: string
  path: string
  source: WorkflowSource
  phases?: string[]
  script: string
}

export interface WorkflowPhase {
  title: string
  state: WorkflowState
  started: number
  finished?: number
}

export interface WorkflowAgent {
  id: string
  sessionID?: string
  phase: string
  label: string
  agent: string
  prompt: string
  state: WorkflowState
  result?: string
  error?: string
  started: number
  finished?: number
}

export interface WorkflowLog {
  time: number
  message: string
}

export interface WorkflowRun {
  id: string
  name: string
  description?: string
  directory: string
  sessionID?: string
  state: WorkflowState
  args?: unknown
  script: string
  phases: WorkflowPhase[]
  agents: WorkflowAgent[]
  logs: WorkflowLog[]
  result?: unknown
  error?: string
  started: number
  finished?: number
}
