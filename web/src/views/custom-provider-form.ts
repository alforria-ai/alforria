// The custom-provider dialog's arithmetic: the id a name suggests, model ids
// typed by hand, a detection merged into the checklist, and what Save sends.
import type { CustomModel } from "../api/client"

/** A display name as a provider id, the server's `slug`: "My Gateway" → "my-gateway". */
export function slug(name: string): string {
  let out = ""
  for (const c of name.trim()) {
    if (/^[A-Za-z0-9]$/.test(c)) out += c.toLowerCase()
    else if (out && !out.endsWith("-")) out += "-"
  }
  return out.replace(/-+$/, "")
}

/** Model ids typed by hand, comma or newline separated: trimmed, blanks and repeats dropped. */
export function parseModelIds(text: string): string[] {
  return [
    ...new Set(
      text
        .split(/[,\n]/)
        .map((id) => id.trim())
        .filter(Boolean),
    ),
  ]
}

/** A context window, compactly: 131072 → "131k", 1048576 → "1M". */
export function contextSize(tokens: number): string {
  if (tokens < 1000) return String(tokens)
  const k = Math.round(tokens / 1000)
  return k < 1000 ? `${k}k` : `${Number((tokens / 1_000_000).toFixed(1))}M`
}

/**
 * A detection as the checklist shows it: every model the server lists,
 * checked, then the provider's saved models it no longer lists, as they
 * were. A saved name survives a detection that has none.
 */
export function mergeDetected(
  detected: CustomModel[],
  saved: CustomModel[],
  checked: ReadonlySet<string>,
): { models: CustomModel[]; checked: Set<string> } {
  const known = new Map(saved.map((m) => [m.id, m]))
  const models: CustomModel[] = []
  const listed = new Set<string>()
  for (const m of detected) {
    if (listed.has(m.id)) continue
    listed.add(m.id)
    const prior = known.get(m.id)
    const name = m.name ?? prior?.name
    const context = m.context ?? prior?.context
    models.push({ id: m.id, ...(name ? { name } : {}), ...(context ? { context } : {}) })
  }
  const on = new Set(listed)
  for (const m of saved) {
    if (listed.has(m.id)) continue
    models.push(m)
    if (checked.has(m.id)) on.add(m.id)
  }
  return { models, checked: on }
}

/**
 * What Save sends as `models`. Typed ids carry what a detection knows of
 * them; a checklist sends its checked models. No `models` lets the server
 * list them; an `error` means the form would save none.
 */
export function modelsToSave(form: {
  manual: boolean
  typed: string
  listed: CustomModel[]
  checked: ReadonlySet<string>
}): { models?: (string | CustomModel)[]; error?: string } {
  if (form.manual) {
    const ids = parseModelIds(form.typed)
    if (!ids.length) return { error: "Type at least one model id." }
    return { models: ids.map((id) => form.listed.find((m) => m.id === id) ?? id) }
  }
  if (!form.listed.length) return {}
  const models = form.listed.filter((m) => form.checked.has(m.id))
  return models.length ? { models } : { error: "Pick at least one model." }
}
