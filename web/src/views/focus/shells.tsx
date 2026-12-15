// Background shells (a dev server, a long build) above the composer with the
// rest of the session's work: what runs, its latest output, and a stop.
import { createEffect, createSignal, For, on, onCleanup, Show } from "solid-js"
import { api } from "../../api/client"
import type { Shell } from "../../api/types"
import { state } from "../../store/store"
import { toast } from "../toast"
import { plainOutput } from "./shell-text"

const POLL = 2_000

export function ShellRows(props: { shells: Shell[] }) {
  // Keyed by id: every `shells.changed` brings new objects, and an open
  // output must survive them.
  return (
    <For each={props.shells.map((shell) => shell.id)}>
      {(id) => <ShellRow id={id} shell={() => props.shells.find((shell) => shell.id === id)} />}
    </For>
  )
}

function ShellRow(props: { id: string; shell: () => Shell | undefined }) {
  const [open, setOpen] = createSignal(false)
  const [stopping, setStopping] = createSignal(false)
  return (
    <Show when={props.shell()}>
      {(shell) => {
        const directory = () => state.sessions[shell().sessionID]?.directory ?? shell().cwd
        const stop = () => {
          setStopping(true)
          // `shells.changed` takes the row away.
          api.killShell(shell().sessionID, props.id, directory()).catch((err) => {
            setStopping(false)
            toast(`Could not stop it: ${err instanceof Error ? err.message : err}`, "error")
          })
        }
        return (
          <>
            <div class="work-row shell">
              <span class="lamp working" />
              <span class="code">background</span>
              <button
                class="what"
                aria-expanded={open()}
                title={open() ? "Hide output" : "Show output"}
                onClick={() => setOpen(!open())}
              >
                {shell().command}
              </button>
              <button class="link-btn" disabled={stopping()} onClick={stop}>
                {stopping() ? "Stopping…" : "Stop"}
              </button>
            </div>
            <Show when={open()}>
              <Output sessionID={shell().sessionID} id={props.id} directory={directory()} />
            </Show>
          </>
        )
      }}
    </Show>
  )
}

/** A running shell's latest output, re-read while it is shown. */
function Output(props: { sessionID: string; id: string; directory: string }) {
  const [text, setText] = createSignal<string>()
  let box!: HTMLPreElement
  let live = true
  let timer: ReturnType<typeof setTimeout> | undefined
  const read = async () => {
    const shell = await api.shellOutput(props.sessionID, props.id, props.directory).catch(() => undefined)
    if (!live) return
    if (shell) setText(plainOutput(shell.output))
    timer = setTimeout(read, POLL)
  }
  void read()
  onCleanup(() => {
    live = false
    clearTimeout(timer)
  })
  // Follow the end, unless the person has scrolled up to read.
  let follow = true
  createEffect(on(text, () => follow && (box.scrollTop = box.scrollHeight)))
  return (
    <pre
      class="shell-output"
      ref={box}
      tabindex="0"
      aria-label="Latest output"
      onScroll={() => (follow = box.scrollHeight - box.scrollTop - box.clientHeight < 8)}
    >
      {text() === undefined ? "Loading…" : text() || "No output yet."}
    </pre>
  )
}
