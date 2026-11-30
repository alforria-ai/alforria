// Adding or editing a custom provider: an OpenAI-compatible endpoint such as
// a local Ollama, vLLM or LM Studio server, a gateway, or a hosted API the
// catalog lacks. The server writes it to the global config and keeps its key
// in auth.json; the browser never keeps the key.
import { createSignal, For, Match, onCleanup, Show, Switch } from "solid-js"
import { api, ApiError, type CustomModel, type CustomProvider } from "../api/client"
import { DialogHead, dialogId, Modal } from "../ui/modal"
import { contextSize, mergeDetected, modelsToSave, slug } from "./custom-provider-form"
import { toast } from "./toast"

type Field = "name" | "id" | "baseURL" | "apiKey"
const FIELDS = new Set<string>(["name", "id", "baseURL", "apiKey"])

/** What a failed call says: the server's own message, and the field or service it names. */
function failure(err: unknown): { message: string; field?: string; service?: string } {
  if (err instanceof ApiError && typeof err.body === "object" && err.body) {
    const body = err.body as Record<string, unknown>
    const str = (v: unknown) => (typeof v === "string" && v ? v : undefined)
    return { message: str(body.message) ?? err.message, field: str(body.field), service: str(body.service) }
  }
  return { message: err instanceof Error ? err.message : String(err) }
}

export function CustomProviderDialog(props: {
  /** The provider to edit; absent to add one. */
  provider?: CustomProvider
  /** Ids of the custom providers already defined: adding one of these would replace it. */
  taken: string[]
  onClose: () => void
  onSaved: (provider: CustomProvider) => void
}) {
  // One dialog per open: the provider being edited doesn't change under it.
  const editing = props.provider
  const saved = editing?.models ?? []
  const title = dialogId()
  const ids: Record<Field, string> = { name: dialogId(), id: dialogId(), baseURL: dialogId(), apiKey: dialogId() }
  const urlNote = dialogId()
  const keyNote = dialogId()
  const modelsHead = dialogId()
  const typedId = dialogId()

  const [name, setName] = createSignal(editing?.name ?? "")
  const [id, setId] = createSignal(editing?.id ?? "")
  // The id follows the name until it is typed into.
  const [idTyped, setIdTyped] = createSignal(false)
  const [baseURL, setBaseURL] = createSignal(editing?.baseURL ?? "")
  const [key, setKey] = createSignal("")
  const [listed, setListed] = createSignal<CustomModel[]>(saved)
  const [checked, setChecked] = createSignal<ReadonlySet<string>>(new Set(saved.map((m) => m.id)))
  const [manual, setManual] = createSignal(false)
  const [typed, setTyped] = createSignal("")
  const [modelsError, setModelsError] = createSignal("")
  const [found, setFound] = createSignal("")
  const [errors, setErrors] = createSignal<Partial<Record<Field, string>>>({})
  const [detecting, setDetecting] = createSignal(false)
  const [saving, setSaving] = createSignal(false)

  // Set when the dialog closes: a detection or save still in flight must not
  // flip state or move focus afterwards.
  let disposed = false
  let detection: AbortController | undefined
  onCleanup(() => {
    disposed = true
    detection?.abort()
  })

  const focus = (elId: string) => queueMicrotask(() => document.getElementById(elId)?.focus())
  const clearError = (f: Field) => {
    if (errors()[f]) setErrors((e) => ({ ...e, [f]: undefined }))
  }
  const fieldError = (f: Field, message: string) => {
    setErrors((e) => ({ ...e, [f]: message }))
    focus(ids[f])
  }
  const describedBy = (f: Field, note?: string) =>
    [note, errors()[f] ? `${ids[f]}-err` : undefined].filter(Boolean).join(" ") || undefined

  const onName = (value: string) => {
    setName(value)
    clearError("name")
    if (!editing && !idTyped()) {
      setId(slug(value))
      clearError("id")
    }
  }
  const onId = (value: string) => {
    setId(value)
    // Emptied, it follows the name again.
    setIdTyped(value !== "")
    clearError("id")
  }

  const typeIds = () => {
    // Start from what the checklist picked, so adding one id is one line.
    if (!typed().trim())
      setTyped(
        listed()
          .filter((m) => checked().has(m.id))
          .map((m) => m.id)
          .join("\n"),
      )
    setManual(true)
  }
  const pickFromList = () => {
    setManual(false)
    setModelsError("")
  }
  const toggle = (modelId: string, on: boolean) => {
    const next = new Set(checked())
    if (on) next.add(modelId)
    else next.delete(modelId)
    setChecked(next)
    setModelsError("")
  }
  const allOn = () => listed().every((m) => checked().has(m.id))
  const toggleAll = () => {
    setChecked(allOn() ? new Set<string>() : new Set(listed().map((m) => m.id)))
    setModelsError("")
  }

  const detect = async () => {
    const url = baseURL().trim()
    if (!url || detecting()) return
    const ctl = (detection = new AbortController())
    setDetecting(true)
    setModelsError("")
    setFound("")
    clearError("baseURL")
    try {
      const { models } = await api.discoverModels(
        { baseURL: url, apiKey: key().trim() || undefined, providerID: editing?.id },
        ctl.signal,
      )
      if (disposed) return
      const next = mergeDetected(models, saved, checked())
      setListed(next.models)
      setChecked(next.checked)
      setManual(false)
      setFound(`${models.length} ${models.length === 1 ? "model" : "models"} found`)
    } catch (err) {
      if (disposed || ctl.signal.aborted) return
      const f = failure(err)
      if (f.field && FIELDS.has(f.field)) return fieldError(f.field as Field, f.message)
      // The server couldn't list them: say why, and take the ids by hand.
      setModelsError(f.message)
      typeIds()
    } finally {
      if (!disposed) setDetecting(false)
    }
  }

  const save = async () => {
    const providerID = id().trim()
    const url = baseURL().trim()
    if (!providerID || !url || saving()) return
    setModelsError("")
    if (!editing && props.taken.includes(providerID))
      return fieldError("id", `${providerID} is already a custom provider: edit it from the list, or pick another id.`)
    const picked = modelsToSave({ manual: manual(), typed: typed(), listed: listed(), checked: checked() })
    if (picked.error) {
      setModelsError(picked.error)
      if (manual()) focus(typedId)
      return
    }
    setSaving(true)
    try {
      const result = await api.saveCustomProvider(providerID, {
        name: name().trim() || undefined,
        baseURL: url,
        apiKey: key().trim() || undefined,
        models: picked.models,
      })
      // Saved after the dialog closed still refreshes the list. Success
      // shows in place, on the provider's row.
      props.onSaved(result)
      if (!disposed) props.onClose()
    } catch (err) {
      if (disposed) return
      const f = failure(err)
      if (f.service === "models") {
        // The server couldn't list the models itself: ask for them.
        setModelsError(f.message)
        typeIds()
        focus(typedId)
      } else if (f.field && FIELDS.has(f.field)) fieldError(f.field as Field, f.message)
      else toast(`Could not save: ${f.message}`, "error")
    } finally {
      if (!disposed) setSaving(false)
    }
  }

  const FieldError = (p: { field: Field }) => (
    <Show when={errors()[p.field]}>
      {(message) => (
        <p id={`${ids[p.field]}-err`} class="field-error" role="alert">
          {message()}
        </p>
      )}
    </Show>
  )

  return (
    <Modal
      class="custom-provider"
      labelledBy={title}
      onClose={props.onClose}
      initialFocus={(panel) => panel.querySelector<HTMLElement>(".dialog-body input") ?? undefined}
    >
      <DialogHead id={title} title={editing ? `Edit ${editing.name}` : "Add provider"} onClose={props.onClose} />
      <form
        class="cp-form"
        novalidate
        onSubmit={(e) => {
          e.preventDefault()
          void save()
        }}
      >
        <div class="dialog-body">
          <div class="cp-pair">
            <div class="connect-field">
              <label for={ids.name}>Name</label>
              <input
                id={ids.name}
                class="other-input"
                autocomplete="off"
                placeholder="Local Ollama"
                value={name()}
                aria-invalid={!!errors().name}
                aria-describedby={describedBy("name")}
                onInput={(e) => onName(e.currentTarget.value)}
              />
              <FieldError field="name" />
            </div>
            <div class="connect-field">
              <label for={ids.id}>Id</label>
              <input
                id={ids.id}
                class="other-input mono"
                autocomplete="off"
                spellcheck={false}
                placeholder="local-ollama"
                readOnly={!!editing}
                value={id()}
                aria-invalid={!!errors().id}
                aria-describedby={describedBy("id")}
                onInput={(e) => onId(e.currentTarget.value)}
              />
              <FieldError field="id" />
            </div>
          </div>

          <div class="connect-field">
            <label for={ids.baseURL}>Base URL</label>
            <input
              id={ids.baseURL}
              class="other-input mono"
              type="url"
              inputmode="url"
              autocomplete="off"
              spellcheck={false}
              placeholder="http://localhost:11434/v1"
              value={baseURL()}
              aria-invalid={!!errors().baseURL}
              aria-describedby={describedBy("baseURL", urlNote)}
              onInput={(e) => {
                setBaseURL(e.currentTarget.value)
                clearError("baseURL")
              }}
            />
            <p id={urlNote} class="connect-note">
              The address before <code>/chat/completions</code>, usually ending in <code>/v1</code>.
            </p>
            <FieldError field="baseURL" />
          </div>

          <div class="connect-field">
            <label for={ids.apiKey}>API key</label>
            <input
              id={ids.apiKey}
              class="other-input"
              type="password"
              autocomplete="off"
              spellcheck={false}
              value={key()}
              aria-invalid={!!errors().apiKey}
              aria-describedby={describedBy("apiKey", keyNote)}
              onInput={(e) => {
                setKey(e.currentTarget.value)
                clearError("apiKey")
              }}
            />
            <p id={keyNote} class="connect-note">
              {editing?.key ? "A key is stored. Leave empty to keep it." : "Optional. Leave empty for local servers."}
            </p>
            <FieldError field="apiKey" />
          </div>

          <section class="cp-models-section">
            <div class="cp-head">
              <h3 id={modelsHead}>Models</h3>
              <Show when={!manual() || listed().length}>
                <button type="button" class="link-btn" onClick={() => (manual() ? pickFromList() : typeIds())}>
                  {manual() ? "Pick from list" : "Type ids"}
                </button>
              </Show>
              <button
                type="button"
                class="link-btn"
                disabled={!baseURL().trim() || detecting()}
                onClick={() => void detect()}
              >
                {detecting() ? "Detecting…" : "Detect models"}
              </button>
            </div>
            <Show when={modelsError()}>
              {(message) => (
                <p class="field-error" role="alert">
                  {message()}
                </p>
              )}
            </Show>
            <Switch
              fallback={
                <p class="connect-note">Save adds every model the server lists. Detect them first to pick some.</p>
              }
            >
              <Match when={manual()}>
                <div class="connect-field">
                  <label for={typedId}>Model ids</label>
                  <textarea
                    id={typedId}
                    class="other-input mono"
                    rows={4}
                    spellcheck={false}
                    placeholder={"llama3.1:8b\nqwen2.5-coder:7b"}
                    value={typed()}
                    onInput={(e) => {
                      setTyped(e.currentTarget.value)
                      setModelsError("")
                    }}
                  />
                  <p class="connect-note">Comma or newline separated, as the server names them.</p>
                </div>
              </Match>
              <Match when={listed().length}>
                <div class="cp-models" role="group" aria-labelledby={modelsHead}>
                  <For each={listed()}>
                    {(m) => (
                      <label class="cp-model" title={m.name && m.name !== m.id ? `${m.name} (${m.id})` : m.id}>
                        <input
                          type="checkbox"
                          checked={checked().has(m.id)}
                          onChange={(e) => toggle(m.id, e.currentTarget.checked)}
                        />
                        <span class="id">{m.id}</span>
                        <Show when={m.context}>
                          {(context) => <span class="ctx">{contextSize(context())} ctx</span>}
                        </Show>
                      </label>
                    )}
                  </For>
                </div>
                <div class="cp-models-foot">
                  <span>
                    {listed().filter((m) => checked().has(m.id)).length} of {listed().length} selected
                  </span>
                  <button type="button" class="link-btn" onClick={toggleAll}>
                    {allOn() ? "Select none" : "Select all"}
                  </button>
                </div>
              </Match>
            </Switch>
            <p class="sr-only" role="status">
              {found()}
            </p>
          </section>
        </div>
        <footer class="cp-foot">
          <p class="connect-note">Saving reloads every project on this server.</p>
          <button type="button" class="link-btn" onClick={props.onClose}>
            Cancel
          </button>
          <button type="submit" class="stamp primary" disabled={!id().trim() || !baseURL().trim() || saving()}>
            {saving() ? "Saving…" : "Save"}
          </button>
        </footer>
      </form>
    </Modal>
  )
}
