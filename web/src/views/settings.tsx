// Settings: providers and credentials, default models, agents, MCP servers,
// permission rules, appearance, and the server itself. Config edits go to the
// global config (every project; a project's opencode.json still overrides).
import { createEffect, createMemo, createResource, createSignal, For, Match, on, Show, Switch } from "solid-js"
import { api, type AuthMethod, type CustomProvider } from "../api/client"
import { leaveSettings, nav, openSettings } from "../nav/route"
import { state } from "../store/store"
import { Icon } from "../ui/icons"
import { setTheme, theme } from "../ui/theme"
import { canNotify, enableNotifications, notifyOn } from "../platform"
import { server } from "./server"
import { ConnectDialog, type ConnectTarget } from "./connect"
import { CustomProviderDialog } from "./custom-provider"
import { Agents } from "./agents"
import { loadModels } from "../sync/sync"
import { loadCatalog, useCatalog } from "../sync/catalog"
import { anyDirectory, GLOBAL_PROJECT, projectName } from "../fleet/fleet"
import { hm } from "../ui/format"
import { toast } from "./toast"

const PAGES = [
  ["providers", "Providers"],
  ["models", "Models"],
  ["agents", "Agents"],
  ["mcp", "MCP servers"],
  ["permissions", "Permissions"],
  ["appearance", "Appearance"],
  ["server", "Server"],
] as const

const SAVE_NOTE = "Saving reloads every project on this server; a session mid-turn may be interrupted."

export function Settings() {
  let navEl!: HTMLElement
  // On phones the nav is a sideways strip: keep the current page in view.
  createEffect(
    on(
      () => nav.settingsPage,
      () =>
        queueMicrotask(() =>
          navEl?.querySelector('[aria-current="true"]')?.scrollIntoView({ block: "nearest", inline: "nearest" }),
        ),
    ),
  )
  return (
    <>
      <div class="pane-head ws-head">
        <button class="back-link" onClick={leaveSettings}>
          <Icon name="back" />
          Back<kbd>Esc</kbd>
        </button>
        <h2>Settings</h2>
      </div>
      <div class="ws-body">
        <div class="settings">
          <nav aria-label="Settings sections" ref={navEl}>
            <For each={PAGES}>
              {([id, label]) => (
                <button aria-current={nav.settingsPage === id} onClick={() => openSettings(id)}>
                  {label}
                </button>
              )}
            </For>
          </nav>
          <section>
            <Switch fallback={<Providers />}>
              <Match when={nav.settingsPage === "models"}>
                <Models />
              </Match>
              <Match when={nav.settingsPage === "agents"}>
                <Agents />
              </Match>
              <Match when={nav.settingsPage === "mcp"}>
                <Mcp />
              </Match>
              <Match when={nav.settingsPage === "permissions"}>
                <Permissions />
                <Approvals />
              </Match>
              <Match when={nav.settingsPage === "appearance"}>
                <Appearance />
              </Match>
              <Match when={nav.settingsPage === "server"}>
                <Server />
              </Match>
            </Switch>
          </section>
        </div>
      </div>
    </>
  )
}

function Providers() {
  const [catalog, { refetch }] = createResource(() => api.providerCatalog(anyDirectory()))
  const [methods] = createResource(() =>
    api.authMethods(anyDirectory()).catch(() => ({}) as Record<string, AuthMethod[]>),
  )
  // OpenAI-compatible endpoints the global config defines. An older server
  // without the route just has none.
  const [custom, { refetch: refetchCustom }] = createResource(() =>
    api.customProviders().catch(() => [] as CustomProvider[]),
  )
  const [connecting, setConnecting] = createSignal<ConnectTarget | null>(null)
  // The custom-provider dialog: `provider` to edit one, empty to add one.
  const [editing, setEditing] = createSignal<{ provider?: CustomProvider } | null>(null)
  const [removing, setRemoving] = createSignal<string | null>(null)
  let addButton: HTMLButtonElement | undefined
  // Success shows in place: the row's state flips to Connected, and this
  // announces it.
  const [said, setSaid] = createSignal("")
  const customOf = (id: string) => custom()?.find((p) => p.id === id)
  const rows = createMemo(() => {
    const c = catalog()
    if (!c) return []
    const connected = new Set(c.connected)
    // A custom provider the catalog leaves out (disabled, say) still lists,
    // so it can be edited or removed.
    const listed = new Set(c.all.map((p) => p.id))
    const missing = (custom() ?? [])
      .filter((p) => !listed.has(p.id))
      .map((p) => ({
        id: p.id,
        name: p.name,
        source: "config",
        env: [] as string[],
        models: Object.fromEntries(p.models.map((m) => [m.id, { name: m.name ?? m.id }])),
      }))
    // LibertAI leads (its sign-in is built in), then what's connected, then A–Z.
    const rank = (id: string) => (id === "libertai" ? 0 : connected.has(id) || customOf(id) ? 1 : 2)
    return [...c.all, ...missing].sort((a, b) => rank(a.id) - rank(b.id) || a.name.localeCompare(b.name))
  })
  const signsIn = (id: string) => (methods()?.[id] ?? []).some((m) => m.type === "oauth")
  const refresh = () => {
    void refetch()
    void refetchCustom()
    void loadModels()
  }
  const remove = async (id: string) => {
    try {
      await api.removeAuth(id)
      setSaid("")
      refresh()
    } catch (err) {
      toast(`Could not remove: ${err instanceof Error ? err.message : err}`, "error")
    }
  }
  const removeCustom = async (p: { id: string; name: string }) => {
    setRemoving(null)
    try {
      await api.removeCustomProvider(p.id)
      setSaid(`${p.name} removed`)
      refresh()
      // Its row is gone; land somewhere that stays.
      addButton?.focus()
    } catch (err) {
      toast(`Could not remove ${p.name}: ${err instanceof Error ? err.message : err}`, "error")
    }
  }
  return (
    <>
      <h3>Providers</h3>
      <p class="lead">Credentials live on the server in auth.json. The browser never stores keys.</p>
      <div class="settings-tools">
        <button class="link-btn" ref={addButton} onClick={() => setEditing({})}>
          <Icon name="plus" />
          Add provider
        </button>
        <span>A local server (Ollama, vLLM, LM Studio), a gateway, or any OpenAI-compatible API.</span>
      </div>
      <p class="sr-only" role="status">
        {said()}
      </p>
      <Show when={!catalog.loading} fallback={<p class="lead">Loading…</p>}>
        <div class="spec providers">
          <div class="row head">
            <span>Provider</span>
            <span>Id</span>
            <span>Credentials</span>
            <span class="r">Models</span>
            <span />
          </div>
          <For each={rows()}>
            {(p) => {
              const on = () => catalog()!.connected.includes(p.id)
              const own = () => customOf(p.id)
              return (
                <div class="row">
                  <span class="n">{p.name}</span>
                  <span class="d mono ep">{p.id}</span>
                  <span class="d cr">
                    {own()
                      ? `Custom · ${own()!.key ? "key stored" : "no key"}`
                      : on()
                        ? p.source === "env"
                          ? `env · ${p.env[0] ?? ""}`
                          : p.source
                        : "Not configured"}
                  </span>
                  <span class="d mono r md">
                    {Object.keys(p.models).length}
                    <span class="unit">{Object.keys(p.models).length === 1 ? " model" : " models"}</span>
                  </span>
                  <Show
                    when={!own()}
                    fallback={
                      <span class="st settings-pair">
                        <button
                          class="link-btn"
                          aria-label={`Edit ${p.name}`}
                          onClick={() => {
                            setRemoving(null)
                            setEditing({ provider: own() })
                          }}
                        >
                          Edit
                        </button>
                        <button
                          class="link-btn"
                          data-remove
                          aria-label={`Remove ${p.name}`}
                          aria-expanded={removing() === p.id}
                          onClick={() => setRemoving(p.id)}
                        >
                          Remove…
                        </button>
                      </span>
                    }
                  >
                    <Show
                      when={on()}
                      fallback={
                        <button
                          class="link-btn st"
                          classList={{ primary: signsIn(p.id) }}
                          aria-label={`${signsIn(p.id) ? "Sign in to" : "Connect"} ${p.name}`}
                          onClick={() => setConnecting({ id: p.id, name: p.name, env: p.env })}
                        >
                          {signsIn(p.id) ? "Sign in" : "Connect"}
                        </button>
                      }
                    >
                      <span class="st settings-pair">
                        <span class="pill-state on">Connected</span>
                        <Show
                          when={p.source === "api"}
                          fallback={
                            // Connected through config or the environment, which can
                            // point at a key that is not there. A stored credential
                            // fills in for it, so signing in stays possible.
                            <button
                              class="link-btn"
                              aria-label={`${signsIn(p.id) ? "Sign in to" : "Set a key for"} ${p.name}`}
                              onClick={() => setConnecting({ id: p.id, name: p.name, env: p.env })}
                            >
                              {signsIn(p.id) ? "Sign in" : "Set key"}
                            </button>
                          }
                        >
                          <button
                            class="link-btn"
                            aria-label={`${signsIn(p.id) ? "Sign out of" : "Remove the key for"} ${p.name}`}
                            onClick={() => void remove(p.id)}
                          >
                            {signsIn(p.id) ? "Sign out" : "Remove"}
                          </button>
                        </Show>
                      </span>
                    </Show>
                  </Show>
                  <Show when={removing() === p.id}>
                    <div class="confirm-row" role="alert">
                      <span>
                        Remove <b>{p.name}</b>
                        {own()?.key ? " and its stored key" : ""}? A default model that uses it is cleared, and every
                        project on this server reloads.
                      </span>
                      <button class="link-btn danger" onClick={() => void removeCustom(p)}>
                        Remove
                      </button>
                      <button
                        class="link-btn"
                        ref={(el) => setTimeout(() => el.focus())}
                        onClick={(e) => {
                          const back = e.currentTarget.closest(".row")?.querySelector<HTMLElement>("[data-remove]")
                          setRemoving(null)
                          back?.focus()
                        }}
                      >
                        Cancel
                      </button>
                    </div>
                  </Show>
                </div>
              )
            }}
          </For>
        </div>
      </Show>
      <Show when={connecting()}>
        {(target) => (
          <ConnectDialog
            provider={target()}
            methods={methods()?.[target().id] ?? []}
            directory={anyDirectory()}
            onClose={() => setConnecting(null)}
            onConnected={() => {
              setSaid(`${target().name} connected`)
              refresh()
            }}
          />
        )}
      </Show>
      <Show when={editing()}>
        {(open) => {
          // Read now: a save that lands after the dialog closed still reports.
          const provider = open().provider
          return (
            <CustomProviderDialog
              provider={provider}
              taken={(custom() ?? []).map((p) => p.id)}
              onClose={() => setEditing(null)}
              onSaved={(saved) => {
                setSaid(`${saved.name} ${provider ? "saved" : "added"}`)
                refresh()
              }}
            />
          )
        }}
      </Show>
    </>
  )
}

/** True when every value in `body` is already what `config` holds. */
function unchanged(config: unknown, body: Record<string, unknown>): boolean {
  const cur = (config ?? {}) as Record<string, unknown>
  return Object.entries(body).every(([k, v]) =>
    v !== null && typeof v === "object"
      ? typeof cur[k] === "object" && unchanged(cur[k], v as Record<string, unknown>)
      : cur[k] === v,
  )
}

function useGlobalConfig() {
  const [config, { refetch, mutate }] = createResource(() => api.globalConfig())
  const [saved, setSaved] = createSignal<number | null>(null)
  const patch = async (body: Record<string, unknown>) => {
    // Saving reloads every instance; a click that changes nothing sends nothing.
    if (config() && unchanged(config(), body)) return
    try {
      mutate(await api.patchGlobalConfig(body))
      setSaved(Date.now())
    } catch (err) {
      toast(`Could not save: ${err instanceof Error ? err.message : err}`, "error")
      void refetch()
    }
  }
  return { config, patch, saved }
}

/** Where a save is confirmed: beside the page title, never in a toast. */
function SavedNote(props: { at: number | null }) {
  return (
    <p class="saved-note" role="status">
      <Show when={props.at}>{(at) => `Saved ${hm(at())}`}</Show>
    </p>
  )
}

function Models() {
  const { config, patch, saved } = useGlobalConfig()
  const models = createMemo(() =>
    Object.entries(state.models)
      .map(([id, m]) => ({ id, name: m.name }))
      .sort((a, b) => a.id.localeCompare(b.id)),
  )
  const Select = (p: { field: "model" | "small_model"; label: string; note: string }) => (
    <div class="row">
      <span class="n">{p.label}</span>
      <span class="d">{p.note}</span>
      <select
        class="select"
        aria-label={p.label}
        value={(config()?.[p.field] as string | undefined) ?? ""}
        // null clears the key (the server deletes it); undefined would serialize away.
        onChange={(e) => void patch({ [p.field]: e.currentTarget.value || null })}
      >
        <option value="">Server default</option>
        <For each={models()}>{(m) => <option value={m.id}>{m.id}</option>}</For>
      </select>
    </div>
  )
  return (
    <>
      <h3>Models</h3>
      <p class="lead">Defaults for new sessions. {SAVE_NOTE}</p>
      <SavedNote at={saved()} />
      <div class="spec">
        <Select field="model" label="Default" note="Used by build and plan unless an agent sets its own." />
        <Select field="small_model" label="Small" note="Titles, summaries and other light work." />
      </div>
    </>
  )
}

function Mcp() {
  // The status lives in the directory's catalog (sync/catalog.ts), shared with the rest of the app.
  useCatalog(anyDirectory)
  const status = () => state.catalogs[anyDirectory() ?? ""]?.mcp
  const toggle = async (name: string, connected: boolean) => {
    const dir = anyDirectory()
    try {
      await (connected ? api.mcpDisconnect(name, dir) : api.mcpConnect(name, dir))
      if (dir) void loadCatalog(dir, ["mcp"])
    } catch (err) {
      toast(`MCP ${name}: ${err instanceof Error ? err.message : err}`, "error")
    }
  }
  return (
    <>
      <h3>MCP servers</h3>
      <p class="lead">Model Context Protocol servers from opencode.json.</p>
      <div class="spec">
        <For
          each={Object.entries(status() ?? {})}
          fallback={
            <div class="row">
              <span class="n">None</span>
              <span class="d">No MCP servers are configured.</span>
              <span />
            </div>
          }
        >
          {([name, st]) => (
            <div class="row">
              <span class="n">{name}</span>
              <span class="d">{st.error ?? st.status}</span>
              <button class="link-btn" onClick={() => void toggle(name, st.status === "connected")}>
                {st.status === "connected" ? "Disconnect" : "Connect"}
              </button>
            </div>
          )}
        </For>
      </div>
    </>
  )
}

type Action = "allow" | "ask" | "deny"
const TOOLS = ["bash", "edit", "read", "webfetch", "websearch", "external_directory", "doom_loop", "task"]

function Permissions() {
  const { config, patch, saved } = useGlobalConfig()
  // What applies today when the global config says nothing: the default
  // agent's resolved ruleset (built-ins + project config), last match wins.
  const [agents] = createResource(() => api.agents(anyDirectory()))
  const effective = (tool: string): Action | undefined => {
    const agent = (agents() ?? []).find((a) => a.name === "build") ?? agents()?.[0]
    let action: Action | undefined
    for (const rule of agent?.permission ?? [])
      if ((rule.permission === tool || rule.permission === "*") && rule.pattern === "*") action = rule.action as Action
    return action
  }
  /** Flatten `permission` config into ordered rules: tool, pattern, action. */
  const rules = createMemo(() => {
    const perm = config()?.permission as string | Record<string, Action | Record<string, Action>> | undefined
    const out: { tool: string; pattern: string; action: Action }[] = []
    if (typeof perm === "string") return [{ tool: "*", pattern: "*", action: perm as Action }]
    for (const tool of new Set([...TOOLS, ...Object.keys(perm ?? {})])) {
      const v = perm?.[tool]
      if (typeof v === "string") out.push({ tool, pattern: "*", action: v })
      else if (v) for (const [pattern, action] of Object.entries(v)) out.push({ tool, pattern, action })
      else out.push({ tool, pattern: "*", action: "default" as Action })
    }
    return out
  })
  // A tool with per-pattern rules keeps them: its "*" row is one more pattern,
  // since a plain action would replace the whole object.
  const apply = (tool: string, pattern: string, action: Action) => {
    const perm = config()?.permission
    const patterned = typeof perm === "object" && typeof (perm as Record<string, unknown>)[tool] === "object"
    void patch({ permission: { [tool]: pattern === "*" && !patterned ? action : { [pattern]: action } } })
  }
  // Tightening (ask / deny) applies at once; loosening to "allow" removes the
  // human from the loop for every project, so it needs an explicit confirm.
  const [confirm, setConfirm] = createSignal<{ tool: string; pattern: string } | null>(null)
  const set = (tool: string, pattern: string, action: Action) => {
    if (action === "allow") return setConfirm({ tool, pattern })
    setConfirm(null)
    apply(tool, pattern, action)
  }
  return (
    <>
      <h3>Permissions</h3>
      <p class="lead">Global rules, evaluated last-match-wins. Anything set to Ask lands in your queue. {SAVE_NOTE}</p>
      <SavedNote at={saved()} />
      <div class="spec numbered">
        <For each={rules()}>
          {(r, i) => (
            <div class="row">
              <span class="no">{String(i() + 1).padStart(2, "0")}</span>
              <span class="n">{r.tool}</span>
              <span class="d mono">
                {r.pattern}
                {(r.action as string) === "default"
                  ? `  · default${effective(r.tool) ? `: ${effective(r.tool)}` : ""}`
                  : ""}
              </span>
              <div class="seg perm-seg" role="group" aria-label={`${r.tool} ${r.pattern}`}>
                <For each={["allow", "ask", "deny"] as Action[]}>
                  {(a) => (
                    <button
                      aria-pressed={r.action === a}
                      classList={{ effective: (r.action as string) === "default" && effective(r.tool) === a }}
                      onClick={() => set(r.tool, r.pattern, a)}
                    >
                      {a}
                    </button>
                  )}
                </For>
              </div>
              <Show when={confirm()?.tool === r.tool && confirm()?.pattern === r.pattern}>
                <div class="confirm-row" role="alert">
                  <span>
                    Allow every <b>{r.tool}</b> call{r.pattern === "*" ? "" : ` matching ${r.pattern}`} without asking,
                    in every project on this server?
                  </span>
                  <button
                    class="link-btn danger"
                    onClick={() => {
                      setConfirm(null)
                      apply(r.tool, r.pattern, "allow")
                    }}
                  >
                    Allow without asking
                  </button>
                  <button class="link-btn" onClick={() => setConfirm(null)}>
                    Cancel
                  </button>
                </div>
              </Show>
            </div>
          )}
        </For>
      </div>
    </>
  )
}

/** What "Always allow" answers left standing, project by project. */
function Approvals() {
  const [list, { mutate }] = createResource(async () => {
    const read = state.projectOrder
      .filter((id) => id !== GLOBAL_PROJECT && state.projects[id])
      .map(async (id) => {
        const project = state.projects[id]!
        return { id, name: projectName(project), items: await api.savedApprovals(id, anyDirectory()) }
      })
    return (await Promise.all(read)).filter((p) => p.items.length)
  })
  const forget = (project: string, id: string) =>
    api
      .forgetApproval(id, anyDirectory())
      .then(() =>
        mutate((all) =>
          all
            ?.map((p) => (p.id === project ? { ...p, items: p.items.filter((item) => item.id !== id) } : p))
            .filter((p) => p.items.length),
        ),
      )
      .catch((err) => toast(`Could not forget it: ${err instanceof Error ? err.message : err}`, "error"))
  return (
    <>
      <h3>Always allowed</h3>
      <p class="lead">
        What you answered Always allow to. It holds in that project until you forget it; a Deny rule still wins.
      </p>
      <Show when={!list.error} fallback={<p class="lead">Could not read them.</p>}>
        <Show when={list()?.length} fallback={<p class="lead">{list.loading ? "Loading…" : "Nothing yet."}</p>}>
          <div class="spec">
            <For each={list()}>
              {(project) => (
                <For each={project.items}>
                  {(item) => (
                    <div class="row approval">
                      <span class="n">{item.action}</span>
                      <span class="d mono">
                        {item.resource} · {project.name}
                      </span>
                      <button
                        class="link-btn"
                        aria-label={`Forget ${item.action} ${item.resource} in ${project.name}`}
                        onClick={() => void forget(project.id, item.id)}
                      >
                        Forget
                      </button>
                    </div>
                  )}
                </For>
              )}
            </For>
          </div>
        </Show>
      </Show>
    </>
  )
}

function Appearance() {
  return (
    <>
      <h3>Appearance</h3>
      <p class="lead">Stored in this browser only.</p>
      <div class="spec">
        <div class="row">
          <span class="n">Theme</span>
          <span class="d">Dark suits long supervision; light matches the printed datasheet.</span>
          <div class="seg" role="group" aria-label="Theme">
            <For each={["dark", "light"] as const}>
              {(t) => (
                <button aria-pressed={theme() === t} onClick={() => setTheme(t)}>
                  {t}
                </button>
              )}
            </For>
          </div>
        </div>
        <div class="row">
          <span class="n">Notifications</span>
          <span class="d">
            {canNotify()
              ? "Notify when an agent waits on you, finishes or fails while this tab is in the background."
              : "This browser does not support notifications."}
          </span>
          <div class="seg" role="group" aria-label="Notifications">
            <button aria-pressed={notifyOn()} disabled={!canNotify()} onClick={() => void enableNotifications(true)}>
              on
            </button>
            <button aria-pressed={!notifyOn()} onClick={() => void enableNotifications(false)}>
              off
            </button>
          </div>
        </div>
      </div>
    </>
  )
}

function Server() {
  return (
    <>
      <h3>Server</h3>
      <p class="lead">
        This client talks to one alforria server. A LibertAI account can list more machines here later.
      </p>
      <div class="spec">
        <div class="row">
          <span class="n">Address</span>
          <span class="d mono ok">{server.address}</span>
          <span class="pill-state" classList={{ on: state.conn.state === "live" }}>
            {state.conn.state === "live" ? "Linked" : state.conn.state}
          </span>
        </div>
        <div class="row">
          <span class="n">Version</span>
          <span class="d mono ok">alforria {server.version || "?"} · API v1</span>
          <span />
        </div>
        <div class="row">
          <span class="n">Home</span>
          <span class="d mono ok">{server.home}</span>
          <span />
        </div>
        <div class="row">
          <span class="n">Event stream</span>
          <span class="d mono ok">/global/event · heartbeat 10 s · reconnect 1–30 s</span>
          <span />
        </div>
        <div class="row">
          <span class="n">Projects</span>
          <span class="d mono ok">{state.projectOrder.length}</span>
          <span />
        </div>
      </div>
    </>
  )
}
