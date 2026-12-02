// Settings → Agents: the roster of built-in, project, global and config
// agents, and the editor for the Markdown files a loader reads.
import { createEffect, createMemo, createResource, createSignal, For, Show } from "solid-js"
import { api, type AgentFile, type AgentFileInfo, type AgentScope, type AgentSaveInput } from "../api/client"
import type { Agent } from "../api/types"
import { anyDirectory } from "../fleet/fleet"
import { state } from "../store/store"
import { agentsFor, catalogEpoch, dropAgents } from "../sync/catalog"
import { Icon } from "../ui/icons"
import { AGENT_TEMPLATES, type AgentTemplate } from "./agent-templates"
import { toast } from "./toast"

type Mode = Agent["mode"]
type Source = "builtin" | "project" | "global" | "config"

interface Row {
  agent: Agent
  source: Source
  file?: AgentFileInfo
}

interface Draft {
  /** The agent this draft edits; absent for a new or duplicated agent. */
  original?: Agent
  file?: AgentFileInfo
  template?: AgentTemplate
  name: string
  scope: AgentScope | ""
  description: string
  mode: Mode
  model: string
  variant: string
  temperature: string
  prompt: string
  initial: string
}

function snapshot(draft: Omit<Draft, "initial">): string {
  return JSON.stringify({
    name: draft.name,
    scope: draft.scope,
    description: draft.description,
    mode: draft.mode,
    model: draft.model,
    variant: draft.variant,
    temperature: draft.temperature,
    prompt: draft.prompt,
  })
}

function fromFields(fields: Omit<Draft, "initial">): Draft {
  return { ...fields, initial: snapshot(fields) }
}

function draftOf(agent: Agent, file?: AgentFileInfo): Draft {
  return fromFields({
    original: agent,
    file,
    name: agent.name,
    scope: file?.scope ?? "",
    description: agent.description ?? "",
    mode: agent.mode,
    model: agent.model ? `${agent.model.providerID}/${agent.model.modelID}` : "",
    variant: agent.variant ?? "",
    temperature: agent.temperature?.toString() ?? "",
    prompt: agent.prompt ?? "",
  })
}

function draftOfFile(agent: Agent, file: AgentFile): Draft {
  return fromFields({
    original: agent,
    file,
    name: agent.name,
    scope: file.scope,
    description: file.fields.description ?? "",
    mode: file.fields.mode ?? "all",
    model: file.fields.model ?? "",
    variant: file.fields.variant ?? "",
    temperature: file.fields.temperature?.toString() ?? "",
    prompt: file.prompt,
  })
}

function copyOf(agent: Agent): Draft {
  const name = `${agent.name}-custom`
  return fromFields({
    name,
    scope: "",
    description: agent.description ?? "",
    mode: agent.mode,
    model: agent.model ? `${agent.model.providerID}/${agent.model.modelID}` : "",
    variant: agent.variant ?? "",
    temperature: agent.temperature?.toString() ?? "",
    prompt: agent.prompt ?? "",
  })
}

function blankDraft(): Draft {
  return fromFields({
    name: "",
    scope: "",
    description: "",
    mode: "subagent",
    model: "",
    variant: "",
    temperature: "",
    prompt: "",
  })
}

function templateDraft(template: AgentTemplate): Draft {
  return fromFields({
    template,
    name: template.id,
    scope: "",
    description: template.agent.description,
    mode: template.agent.mode,
    model: template.agent.model ?? "",
    variant: template.agent.variant ?? "",
    temperature: template.agent.temperature?.toString() ?? "",
    prompt: template.agent.prompt,
  })
}

function projectLabel(project: { name?: string; worktree: string }): string {
  return project.name || project.worktree.split("/").filter(Boolean).pop() || project.worktree
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

export function Agents() {
  const projects = createMemo(() =>
    state.projectOrder.flatMap((id) => {
      const project = state.projects[id]
      return project ? [project] : []
    }),
  )
  const [directory, setDirectory] = createSignal(anyDirectory() ?? "")
  createEffect(() => {
    if (!directory() && projects().length) setDirectory(projects()[0]!.worktree)
  })

  const [agents] = createResource(
    () => [directory(), catalogEpoch()] as const,
    ([dir]) => (dir ? agentsFor(dir) : api.agents(undefined).catch(() => [] as Agent[])),
  )
  const [files, { refetch: refetchFiles }] = createResource(
    () => [directory(), catalogEpoch()] as const,
    ([dir]) => (dir ? api.agentFiles(dir) : Promise.resolve([] as AgentFileInfo[])),
  )

  const [selected, setSelected] = createSignal<string | null>(null)
  const [editor, setEditor] = createSignal<Draft | null>(null)
  const [choosing, setChoosing] = createSignal(true)
  const [saving, setSaving] = createSignal(false)
  const [error, setError] = createSignal("")
  const [saved, setSaved] = createSignal("")

  const rows = createMemo(() => {
    const byName = new Map((files() ?? []).map((file) => [file.name, file]))
    return (agents() ?? [])
      .filter((agent) => !agent.hidden)
      .map((agent): Row => {
        const file = byName.get(agent.name)
        if (file) return { agent, file, source: file.scope }
        if (agent.native === true) return { agent, source: "builtin" }
        return { agent, source: "config" }
      })
  })
  const grouped = createMemo(() => ({
    builtin: rows().filter((row) => row.source === "builtin"),
    custom: rows()
      .filter((row) => row.source === "project" || row.source === "global")
      .sort((a, b) => a.agent.name.localeCompare(b.agent.name)),
    config: rows()
      .filter((row) => row.source === "config")
      .sort((a, b) => a.agent.name.localeCompare(b.agent.name)),
  }))
  const selectedRow = createMemo(() => rows().find((row) => row.agent.name === selected()))
  // A file the loader could not parse is not in the registry, so it has no
  // row. Show it anyway, so it can be removed instead of blocking a name.
  const orphans = createMemo(() => {
    const known = new Set((agents() ?? []).map((agent) => agent.name))
    return (files() ?? []).filter((file) => !known.has(file.name))
  })

  const dirty = () => {
    const draft = editor()
    return draft !== null && snapshot(draft) !== draft.initial
  }

  function discardGuard(): boolean {
    if (!dirty()) return true
    return confirm("Discard the unsaved changes to this agent?")
  }

  function select(name: string | null) {
    if (!discardGuard()) return
    setEditor(null)
    setChoosing(name === null)
    setSelected(name)
    setError("")
    setSaved("")
  }

  async function edit(row: Row) {
    if (!discardGuard()) return
    setSelected(row.agent.name)
    setChoosing(false)
    setError("")
    setSaved("")
    const dir = directory()
    if (row.file && dir) {
      try {
        setEditor(draftOfFile(row.agent, await api.agentFile(dir, row.agent.name)))
        return
      } catch (err) {
        setError(errorText(err))
      }
    }
    setEditor(draftOf(row.agent, row.file))
  }

  function copy(row: Row) {
    if (!discardGuard()) return
    setSelected(null)
    setChoosing(false)
    setEditor(copyOf(row.agent))
    setError("")
    setSaved("")
  }

  function createFrom(template: AgentTemplate) {
    if (!discardGuard()) return
    setSelected(null)
    setChoosing(false)
    setEditor(templateDraft(template))
    setError("")
    setSaved("")
  }

  function createBlank() {
    if (!discardGuard()) return
    setSelected(null)
    setChoosing(false)
    setEditor(blankDraft())
    setError("")
    setSaved("")
  }

  function closeEditor() {
    if (!discardGuard()) return
    setEditor(null)
    setError("")
  }

  function update<K extends keyof Draft>(key: K, value: Draft[K]) {
    setEditor((draft) => (draft ? { ...draft, [key]: value } : draft))
  }

  function nameProblem(name: string): string {
    const value = name.trim()
    if (!value) return "A name is required."
    if (
      !/^[A-Za-z0-9._/-]+$/.test(value) ||
      value.split("/").some((part) => !part || part === "." || part === ".." || part.startsWith("."))
    )
      return "Use letters, digits, '-', '_', '.' or '/' between segments; a segment cannot start with '.'."
    const other = editor()?.original?.name
    const scope = editor()?.scope
    if (
      rows().some(
        (row) =>
          row.agent.name === value &&
          row.agent.name !== other &&
          !(scope === "project" && row.source === "global") &&
          !(scope === "global" && row.source === "project"),
      )
    )
      return `An agent named ${value} already exists. Pick another name.`
    return ""
  }

  async function save() {
    const draft = editor()
    if (!draft) return
    const dir = directory()
    if (!dir) return setError("Open a folder before saving an agent.")
    const problem = nameProblem(draft.name)
    if (problem) return setError(problem)
    if (!draft.scope) return setError("Choose where to save this agent.")
    if (!draft.description.trim()) return setError("The description is the line the orchestrator routes on. Write it.")
    if (!draft.prompt.trim()) return setError("The prompt is empty.")
    const temperature = draft.temperature.trim() ? Number(draft.temperature) : undefined
    if (temperature !== undefined && (!Number.isFinite(temperature) || temperature < 0 || temperature > 2))
      return setError("Temperature must be between 0 and 2.")

    setSaving(true)
    setError("")
    try {
      const input: AgentSaveInput = {
        name: draft.name.trim(),
        scope: draft.scope,
        description: draft.description.trim(),
        mode: draft.mode,
        model: draft.model.trim() || undefined,
        variant: draft.variant.trim() || undefined,
        temperature,
        prompt: draft.prompt,
        overwrite: !!draft.original,
      }
      const result = await api.saveAgent(dir, input)
      dropAgents(dir)
      setSelected(result.name)
      setEditor(null)
      setChoosing(false)
      setSaved(result.name)
      await refetchFiles()
    } catch (err) {
      setError(errorText(err))
    } finally {
      setSaving(false)
    }
  }

  async function remove(row: Row) {
    const dir = directory()
    if (!dir || !row.file) return
    if (!confirm(`Delete the ${row.file.scope} agent "${row.agent.name}"?`)) return
    try {
      const result = await api.deleteAgent(dir, row.agent.name, row.file.scope)
      if (!result.deleted) throw new Error("The server did not find that agent file. Refresh and try again.")
      dropAgents(dir)
      if (selected() === row.agent.name) {
        setSelected(null)
        setChoosing(true)
      }
      setEditor(null)
      setSaved("")
      await refetchFiles()
    } catch (err) {
      toast(errorText(err), "error")
    }
  }

  async function removeFile(file: AgentFileInfo) {
    const dir = directory()
    if (!dir) return
    if (!confirm(`Delete the ${file.scope} agent "${file.name}"?`)) return
    try {
      const result = await api.deleteAgent(dir, file.name, file.scope)
      if (!result.deleted) throw new Error("The server did not find that agent file.")
      dropAgents(dir)
      if (selected() === file.name) {
        setSelected(null)
        setChoosing(true)
      }
      setEditor(null)
      setSaved("")
      await refetchFiles()
    } catch (err) {
      toast(errorText(err), "error")
    }
  }

  return (
    <div class="ag">
      <header class="ag-head">
        <div>
          <h3>Agents</h3>
          <p class="lead">
            Primary agents take prompts; subagents are called by the task tool. Write the brief once, then invoke it
            with <code>@name</code>.
          </p>
        </div>
        <div class="ag-tools">
          <label class="ag-dir">
            <Icon name="folder" />
            <select
              aria-label="Project directory"
              value={directory()}
              onChange={(event) => {
                const next = event.currentTarget.value
                if (!discardGuard()) {
                  event.currentTarget.value = directory()
                  return
                }
                setDirectory(next)
                setSelected(null)
                setEditor(null)
                setChoosing(true)
                setError("")
                setSaved("")
              }}
            >
              <Show when={!directory()}>
                <option value="">No folder open</option>
              </Show>
              <Show when={directory() && !projects().some((project) => project.worktree === directory())}>
                <option value={directory()}>{directory().split("/").filter(Boolean).pop() || directory()}</option>
              </Show>
              <For each={projects()}>
                {(project) => (
                  <option value={project.worktree} title={project.worktree}>
                    {projectLabel(project)}
                  </option>
                )}
              </For>
            </select>
          </label>
          <button
            class="link-btn"
            onClick={() => {
              if (!discardGuard()) return
              setEditor(null)
              setSelected(null)
              setChoosing(true)
              setError("")
              setSaved("")
            }}
          >
            <Icon name="plus" />
            New agent
          </button>
        </div>
      </header>

      <div class="ag-body">
        <aside class="ag-roster" aria-label="Agents">
          <Show when={grouped().builtin.length || grouped().custom.length || grouped().config.length}>
            <Show when={grouped().custom.length}>
              <section class="ag-group">
                <h4>Your agents</h4>
                <For each={grouped().custom}>
                  {(row) => (
                    <button
                      class="ag-row"
                      aria-current={selected() === row.agent.name && !editor()}
                      onClick={() => select(row.agent.name)}
                    >
                      <span class="ag-row-name">{row.agent.name}</span>
                      <span class="ag-row-desc">{row.agent.description || "No description."}</span>
                      <span class="ag-row-meta">
                        <span class="ag-pill">{row.source}</span>
                        {row.agent.mode === "all" ? "primary + sub" : row.agent.mode}
                      </span>
                    </button>
                  )}
                </For>
              </section>
            </Show>
            <Show when={grouped().builtin.length}>
              <section class="ag-group">
                <h4>Built-in</h4>
                <For each={grouped().builtin}>
                  {(row) => (
                    <button
                      class="ag-row"
                      aria-current={selected() === row.agent.name && !editor()}
                      onClick={() => select(row.agent.name)}
                    >
                      <span class="ag-row-name">{row.agent.name}</span>
                      <span class="ag-row-desc">{row.agent.description || "No description."}</span>
                      <span class="ag-row-meta">
                        <span class="ag-pill">built-in</span>
                        {row.agent.mode === "all" ? "primary + sub" : row.agent.mode}
                      </span>
                    </button>
                  )}
                </For>
              </section>
            </Show>
            <Show when={grouped().config.length}>
              <section class="ag-group">
                <h4>From opencode.json</h4>
                <For each={grouped().config}>
                  {(row) => (
                    <button
                      class="ag-row"
                      aria-current={selected() === row.agent.name && !editor()}
                      onClick={() => select(row.agent.name)}
                    >
                      <span class="ag-row-name">{row.agent.name}</span>
                      <span class="ag-row-desc">{row.agent.description || "No description."}</span>
                      <span class="ag-row-meta">
                        <span class="ag-pill">config</span>
                        {row.agent.mode === "all" ? "primary + sub" : row.agent.mode}
                      </span>
                    </button>
                  )}
                </For>
              </section>
            </Show>
            <p class="ag-roster-note">
              Built-ins are read-only. Duplicate one to make it yours, or start from a template.
            </p>
          </Show>
          <Show when={files.error}>
            <p class="field-error" role="alert">
              Could not read agent files: {errorText(files.error)}
            </p>
          </Show>
          <Show when={orphans().length}>
            <section class="ag-group">
              <h4>Unreadable files</h4>
              <For each={orphans()}>
                {(file) => (
                  <div class="ag-row ag-row-orphan">
                    <span class="ag-row-name">{file.name}</span>
                    <span class="ag-row-desc">{file.path}</span>
                    <span class="ag-row-meta">
                      <span class="ag-pill">{file.scope}</span>
                      <button class="link-btn" onClick={() => void removeFile(file)}>
                        Delete
                      </button>
                    </span>
                  </div>
                )}
              </For>
            </section>
          </Show>
        </aside>

        <section class="ag-main">
          <Show
            when={editor()}
            fallback={
              <Show
                when={!choosing() && selectedRow()}
                fallback={<TemplatePicker onPick={createFrom} onBlank={createBlank} />}
              >
                {(row) => (
                  <AgentDetail
                    row={row()}
                    saved={saved() === row().agent.name}
                    onEdit={() => void edit(row())}
                    onCopy={() => copy(row())}
                    onDelete={() => void remove(row())}
                  />
                )}
              </Show>
            }
          >
            {(draft) => (
              <AgentEditor
                draft={draft()}
                rows={rows()}
                saving={saving()}
                hasDirectory={!!directory()}
                error={error()}
                onUpdate={update}
                onSave={() => void save()}
                onCancel={closeEditor}
              />
            )}
          </Show>
        </section>
      </div>
    </div>
  )
}

function TemplatePicker(props: { onPick: (template: AgentTemplate) => void; onBlank: () => void }) {
  return (
    <div class="ag-picker">
      <div class="ag-picker-head">
        <h4>New specialist</h4>
        <p>
          Start from a brief, not a blank box. Each one carries a role, a process, a rubric and the generic output it
          must not produce.
        </p>
      </div>
      <div class="ag-cards">
        <For each={AGENT_TEMPLATES}>
          {(template) => (
            <button class="ag-card" onClick={() => props.onPick(template)}>
              <span class="ag-card-name">{template.name}</span>
              <span class="ag-card-blurb">{template.blurb}</span>
              <span class="ag-card-meta">
                {template.agent.mode === "all" ? "primary + sub" : template.agent.mode}
                {template.agent.temperature !== undefined ? ` · temp ${template.agent.temperature}` : ""}
              </span>
            </button>
          )}
        </For>
        <button class="ag-card ag-card-blank" onClick={props.onBlank}>
          <span class="ag-card-name">Blank agent</span>
          <span class="ag-card-blurb">Start with an empty prompt when you already know exactly what you want.</span>
          <span class="ag-card-meta">your call</span>
        </button>
      </div>
    </div>
  )
}

function AgentDetail(props: {
  row: Row
  saved: boolean
  onEdit: () => void
  onCopy: () => void
  onDelete: () => void
}) {
  const agent = () => props.row.agent
  const editable = () => !!props.row.file
  return (
    <article class="ag-detail">
      <header class="ag-detail-head">
        <div>
          <h3>
            {agent().name}
            <span class={`ag-pill ag-pill-${props.row.source}`}>{props.row.source}</span>
            <Show when={props.saved}>
              <span class="ag-saved" role="status">
                Saved
              </span>
            </Show>
          </h3>
          <p>{agent().description || "No description."}</p>
        </div>
        <div class="ag-actions">
          <Show when={editable()}>
            <button class="link-btn primary" onClick={props.onEdit}>
              Edit
            </button>
          </Show>
          <Show when={!editable()}>
            <button class="link-btn primary" onClick={props.onCopy}>
              {props.row.source === "builtin" ? "Duplicate" : "Copy to file"}
            </button>
          </Show>
          <Show when={editable()}>
            <button class="link-btn" onClick={props.onDelete}>
              Delete
            </button>
          </Show>
        </div>
      </header>

      <dl class="ag-spec">
        <div>
          <dt>Mode</dt>
          <dd>{agent().mode === "all" ? "primary + subagent" : agent().mode}</dd>
        </div>
        <div>
          <dt>Model</dt>
          <dd>{agent().model ? `${agent().model!.providerID}/${agent().model!.modelID}` : "Inherited"}</dd>
        </div>
        <div>
          <dt>Temperature</dt>
          <dd>{agent().temperature ?? "Inherited"}</dd>
        </div>
        <div class="ag-spec-source">
          <dt>Source</dt>
          <dd class="mono">
            {props.row.file?.path ?? (props.row.source === "builtin" ? "Built in" : "opencode.json")}
          </dd>
        </div>
      </dl>

      <section class="ag-prompt-block">
        <h4>System prompt</h4>
        <pre class="ag-prompt-view">
          {agent().prompt || "No prompt. This agent runs with the provider's default instructions."}
        </pre>
      </section>

      <Show when={agent().permission.length}>
        <details class="ag-access">
          <summary>Access rules</summary>
          <pre>{JSON.stringify(agent().permission, null, 2)}</pre>
        </details>
      </Show>
    </article>
  )
}

function AgentEditor(props: {
  draft: Draft
  rows: Row[]
  saving: boolean
  hasDirectory: boolean
  error: string
  onUpdate: <K extends keyof Draft>(key: K, value: Draft[K]) => void
  onSave: () => void
  onCancel: () => void
}) {
  const existing = () => !!props.draft.original
  const taken = () => {
    const value = props.draft.name.trim()
    const other = props.draft.original?.name
    const scope = props.draft.scope
    return (
      !!value &&
      props.rows.some(
        (row) =>
          row.agent.name === value &&
          row.agent.name !== other &&
          !(scope === "project" && row.source === "global") &&
          !(scope === "global" && row.source === "project"),
      )
    )
  }
  return (
    <form
      class="ag-editor"
      onSubmit={(event) => {
        event.preventDefault()
        props.onSave()
      }}
    >
      <header class="ag-editor-head">
        <div>
          <h3>
            {existing()
              ? `Edit ${props.draft.original!.name}`
              : props.draft.template
                ? props.draft.template.name
                : "New agent"}
          </h3>
          <p>
            {existing()
              ? "Saving rewrites this Markdown file from the fields below."
              : "The description is what the orchestrator routes on. The prompt is the brief the agent runs under."}
          </p>
        </div>
      </header>

      <div class="ag-fields">
        <label>
          <span>Name</span>
          <input
            value={props.draft.name}
            disabled={existing()}
            spellcheck={false}
            aria-invalid={taken()}
            aria-describedby={taken() || props.error ? "ag-editor-error" : undefined}
            onInput={(event) => props.onUpdate("name", event.currentTarget.value)}
          />
        </label>
        <label>
          <span>Save to</span>
          <select
            value={props.draft.scope}
            disabled={existing()}
            onChange={(event) => props.onUpdate("scope", event.currentTarget.value as AgentScope | "")}
          >
            <option value="">Choose a scope…</option>
            <option value="project" disabled={!props.hasDirectory}>
              Project (.opencode/agent)
            </option>
            <option value="global">Global (user config)</option>
          </select>
        </label>
        <label>
          <span>Mode</span>
          <select
            value={props.draft.mode}
            onChange={(event) => props.onUpdate("mode", event.currentTarget.value as Mode)}
          >
            <option value="subagent">Subagent</option>
            <option value="primary">Primary</option>
            <option value="all">Primary + subagent</option>
          </select>
        </label>
        <label>
          <span>Model</span>
          <input
            value={props.draft.model}
            placeholder="Inherit"
            spellcheck={false}
            onInput={(event) => props.onUpdate("model", event.currentTarget.value)}
          />
        </label>
        <label>
          <span>Temperature</span>
          <input
            value={props.draft.temperature}
            placeholder="Inherit"
            inputmode="decimal"
            onInput={(event) => props.onUpdate("temperature", event.currentTarget.value)}
          />
        </label>
        <label>
          <span>Variant</span>
          <input
            value={props.draft.variant}
            placeholder="Inherit"
            spellcheck={false}
            onInput={(event) => props.onUpdate("variant", event.currentTarget.value)}
          />
        </label>
      </div>

      <Show when={props.draft.file}>{(file) => <p class="ag-editor-path">{file().path}</p>}</Show>

      <label class="ag-wide">
        <span>Description</span>
        <textarea
          rows={2}
          value={props.draft.description}
          placeholder="Use for X. Not for Y."
          onInput={(event) => props.onUpdate("description", event.currentTarget.value)}
        />
      </label>

      <label class="ag-wide">
        <span>System prompt</span>
        <textarea
          class="ag-prompt-input"
          rows={18}
          spellcheck={false}
          value={props.draft.prompt}
          onInput={(event) => props.onUpdate("prompt", event.currentTarget.value)}
        />
      </label>

      <Show when={taken() || props.error}>
        <p id="ag-editor-error" class="field-error" role="alert">
          {taken() ? "An agent with this name already exists. Pick another name, or change the scope." : props.error}
        </p>
      </Show>

      <footer class="ag-editor-actions">
        <button type="button" class="link-btn" onClick={props.onCancel}>
          Cancel
        </button>
        <button
          type="submit"
          class="link-btn primary"
          disabled={
            props.saving ||
            taken() ||
            !props.draft.scope ||
            !props.draft.description.trim() ||
            !props.draft.prompt.trim()
          }
        >
          {props.saving ? "Saving…" : "Save"}
        </button>
      </footer>
    </form>
  )
}
