// What the store knows about background shells, and how their output reads.
import type { Shell } from "../../api/types"
import type { State } from "../../store/state"

/** The shells still running for a session: its own and its subagents', oldest first. */
export function runningShells(s: Pick<State, "shells" | "sessions">, sessionID: string): Shell[] {
  return Object.entries(s.shells)
    .filter(([id]) => id === sessionID || s.sessions[id]?.parentID === sessionID)
    .flatMap(([, shells]) => shells)
    .filter((shell) => shell.status === "running")
    .sort((a, b) => a.startedAt - b.startedAt)
}

// CSI and OSC sequences, then any other two-character escape.
// eslint-disable-next-line no-control-regex
const ESCAPES = /\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?|.)/g

/** What a terminal would show: no escape sequences, and only a line's last rewrite (a progress bar). */
export const plainOutput = (text: string) =>
  text
    .replace(ESCAPES, "")
    .split("\n")
    .map((line) => line.replace(/\r+$/, "").replace(/^.*\r/, ""))
    .join("\n")
    .replace(/\n+$/, "")
