import { describe, expect, test } from "vitest"
import type { GlobalEvent, Shell } from "../src/api/types"
import { applyShells, applySnapshot, reduce } from "../src/store/reduce"
import { emptyState } from "../src/store/state"
import { plainOutput, runningShells } from "../src/views/focus/shell-text"

const shell = (id: string, sessionID: string, extra: Partial<Shell> = {}): Shell => ({
  id,
  sessionID,
  command: `run ${id}`,
  cwd: "/p",
  status: "running",
  startedAt: 1,
  ...extra,
})
const changed = (sessionID: string, shells: Shell[]): GlobalEvent =>
  ({
    directory: "/p",
    payload: { id: "evt_1", type: "shells.changed", properties: { sessionID, shells } },
  }) as unknown as GlobalEvent

function family() {
  const s = emptyState()
  for (const [id, parentID] of [["parent"], ["child", "parent"], ["other"]] as const)
    s.sessions[id] = { id, parentID, directory: "/p" } as unknown as (typeof s.sessions)[string]
  return s
}
const ids = (s: ReturnType<typeof emptyState>, id: string) => runningShells(s, id).map((x) => x.id)

describe("background shells", () => {
  test("a session shows its own and its subagents', running, oldest first", () => {
    const s = family()
    reduce(s, changed("child", [shell("b", "child", { startedAt: 2 })]))
    reduce(s, changed("parent", [shell("c", "parent", { startedAt: 3 }), shell("a", "parent")]))
    reduce(s, changed("other", [shell("x", "other")]))
    expect(ids(s, "parent")).toEqual(["a", "b", "c"])
    expect(ids(s, "child")).toEqual(["b"])
    reduce(s, changed("child", [shell("b", "child", { status: "exited", exit: 0 })]))
    expect(ids(s, "parent")).toEqual(["a", "c"])
  })

  test("a read replaces what was known of the session and its subagents", () => {
    const s = family()
    reduce(s, changed("child", [shell("gone", "child")]))
    reduce(s, changed("other", [shell("x", "other")]))
    applyShells(s, "parent", [shell("a", "parent"), shell("b", "child", { startedAt: 2 })])
    expect(ids(s, "parent")).toEqual(["a", "b"])
    expect(ids(s, "other")).toEqual(["x"])
  })

  test("they go with their session", () => {
    const s = family()
    reduce(s, changed("parent", [shell("a", "parent")]))
    applySnapshot(s, [], [], [])
    expect(s.shells).toEqual({})
  })

  test("output reads as a terminal would show it", () => {
    expect(plainOutput("\x1b[32mready\x1b[0m\r\n10%\r100%\n")).toBe("ready\n100%")
    expect(plainOutput("\x1b]0;title\x07done")).toBe("done")
  })
})
