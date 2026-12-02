import { describe, expect, it } from "vitest"
import { AGENT_TEMPLATES } from "../src/views/agent-templates"

describe("agent templates", () => {
  it("have unique ids, a routing description and a real prompt", () => {
    const ids = new Set<string>()
    for (const template of AGENT_TEMPLATES) {
      expect(template.id).toMatch(/^[a-z0-9-]+$/)
      expect(ids.has(template.id)).toBe(false)
      ids.add(template.id)
      expect(template.name.trim()).not.toBe("")
      expect(template.blurb.trim()).not.toBe("")
      expect(template.agent.description.trim().length).toBeGreaterThan(20)
      expect(template.agent.prompt.trim().length).toBeGreaterThan(200)
      expect(["primary", "subagent", "all"]).toContain(template.agent.mode)
    }
  })

  it("carry the anti-slop brief for the specialist personas", () => {
    const marketer = AGENT_TEMPLATES.find((template) => template.id === "marketer")
    const designer = AGENT_TEMPLATES.find((template) => template.id === "designer")
    expect(marketer?.agent.prompt).toContain("Definition of done")
    expect(designer?.agent.prompt).toContain("No generic AI aesthetic")
  })
})
