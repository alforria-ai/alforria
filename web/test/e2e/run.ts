// `bun run e2e`: the end-to-end gate. Starts its own isolated alforria server
// with the seeded demo fleet (script/dev-server.ts, on its own ports and state
// dir so a running `bun run server` is untouched), serves the production build
// with `vite preview`, and drives it in Chromium: desktop flows and the phone
// navigation contract. Exits non-zero on any failed check or page error.
import { chromium, type Page } from "playwright"
import { join } from "node:path"
import { mkdtempSync, readFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { DEV_AUTH, DEV_PASSWORD, DEV_USERNAME } from "../../script/lib/alforria"

const WEB = join(import.meta.dir, "../..")
const API_PORT = Number(process.env.E2E_API_PORT ?? 4797)
const UI_PORT = Number(process.env.E2E_UI_PORT ?? 4711)
// E2E_EMBEDDED=1 tests the UI as `alforria serve` embeds it (after `bun run
// pack` + `cargo build -p alforria`): real CSP, real SPA fallback, no proxy.
const EMBEDDED = process.env.E2E_EMBEDDED === "1"
const UI = EMBEDDED ? `http://127.0.0.1:${API_PORT}` : `http://127.0.0.1:${UI_PORT}`
// The server wants the dev password; vite preview's proxy injects it, the
// embedded UI gets it the way a browser does after the Basic-auth prompt.
const credentials = EMBEDDED ? { httpCredentials: { username: DEV_USERNAME, password: DEV_PASSWORD } } : {}
const authed = { headers: { authorization: DEV_AUTH } }

let pass = 0
let fail = 0
const errors: string[] = []
function check(ok: unknown, what: string) {
  if (ok) {
    pass++
    console.log(`  ✓ ${what}`)
  } else {
    fail++
    console.log(`  ✗ ${what}`)
  }
}

async function waitFor(url: string, ms = 60_000) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    try {
      if ((await fetch(url, authed)).ok) return
    } catch {
      /* not up yet */
    }
    await Bun.sleep(250)
  }
  throw new Error(`timed out waiting for ${url}`)
}

async function waitForLine(stream: ReadableStream<Uint8Array>, needle: string, ms = 120_000) {
  const reader = stream.getReader()
  const decoder = new TextDecoder()
  let text = ""
  const end = Date.now() + ms
  while (Date.now() < end) {
    const { value, done } = await reader.read()
    if (done) break
    text += decoder.decode(value)
    if (text.includes(needle)) {
      reader.releaseLock()
      return text
    }
  }
  throw new Error(`server never printed "${needle}":\n${text}`)
}

if (!EMBEDDED) {
  const build = Bun.spawnSync(["bun", "run", "build"], { cwd: WEB, stdout: "pipe", stderr: "pipe" })
  if (build.exitCode !== 0) throw new Error(`build failed:\n${build.stderr.toString()}`)
}

const devDir = mkdtempSync(join(tmpdir(), "alforria-e2e-"))
const server = Bun.spawn(["bun", "script/dev-server.ts", "--busy-seconds", "300"], {
  cwd: WEB,
  env: { ...process.env, ALFORRIA_PORT: String(API_PORT), ALFORRIA_DEV_DIR: devDir },
  stdout: "pipe",
  stderr: "inherit",
})
const preview = EMBEDDED
  ? undefined
  : Bun.spawn(["bunx", "vite", "preview", "--port", String(UI_PORT), "--strictPort"], {
      cwd: WEB,
      env: { ...process.env, ALFORRIA_URL: `http://127.0.0.1:${API_PORT}` },
      stdout: "ignore",
      stderr: "inherit",
    })

const AXE = readFileSync(join(WEB, "node_modules/axe-core/axe.min.js"), "utf8")
/** Serious and critical axe-core violations on the current page. */
async function a11y(p: Page) {
  await p.addScriptTag({ content: AXE })
  return p.evaluate(async () => {
    const r = await (
      window as unknown as {
        axe: { run(d: Document): Promise<{ violations: { id: string; impact: string; nodes: { html: string }[] }[] }> }
      }
    ).axe.run(document)
    return r.violations
      .filter((v) => v.impact === "serious" || v.impact === "critical")
      .map((v) => `${v.id}: ${v.nodes.map((n) => n.html.slice(0, 160)).join(" ")}`)
  })
}

const watch = (p: Page, tag: string) => {
  p.on("pageerror", (e) => errors.push(`${tag} pageerror: ${e.message}`))
  p.on("console", (m) => m.type() === "error" && errors.push(`${tag} console: ${m.text()}`))
}

try {
  await waitForLine(server.stdout, "Ctrl-C to stop")
  await waitFor(`${UI}/global/health`)
  const browser = await chromium.launch()

  console.log("desktop")
  {
    // bypassCSP only lets the test inject axe-core; the CSP header itself is
    // asserted separately in embedded mode.
    const p = await (
      await browser.newContext({ viewport: { width: 1440, height: 900 }, bypassCSP: true, ...credentials })
    ).newPage()
    watch(p, "desktop")
    const res = await p.goto(`${UI}/#/`)
    if (EMBEDDED) {
      const csp = res?.headers()["content-security-policy"] ?? ""
      check(/script-src 'self' 'wasm-unsafe-eval' 'sha256-/.test(csp), "embedded: CSP hashes the theme-preload script")
      check((await fetch(`${UI}/global/health`)).status === 401, "embedded: the server wants the password")
      const deep = await fetch(`${UI}/some/deep/link`, authed)
      check(deep.ok && (await deep.text()).includes('id="root"'), "embedded: unknown paths fall back to index.html")
    }
    await p.locator("tr.s-row").first().waitFor()
    await p.waitForTimeout(800)
    const waiting = async () => Number(await p.locator(".wait-count .n").textContent())
    check((await p.locator("tr.s-row").count()) === 10, "overview lists the 10 seeded sessions")
    check((await waiting()) === 3, "band counts 3 waiting")
    check((await p.locator(".q-list .slip").count()) === 3, "queue holds 3 slips, oldest open")
    const overviewA11y = await a11y(p)
    check(!overviewA11y.length, `overview has no serious a11y violations ${overviewA11y.join(" ")}`)

    const order = () => p.locator("tr.s-row .title-cell .t").allTextContents()
    const before = await order()

    // Approve with the keyboard: needs the slip to have been readable for a
    // moment. A double-press 100 ms later must not approve the next item,
    // which has just slid in under the same finger.
    await p.keyboard.press("q")
    await p.waitForTimeout(600)
    await p.keyboard.press("a")
    await p.waitForTimeout(100)
    await p.keyboard.press("a")
    await p.waitForTimeout(100)
    check((await p.locator(".verdict-stamp b").first().textContent()) === "Allowed once", "A stamps the verdict")
    await p.waitForTimeout(1500)
    check((await waiting()) === 2, "a double-press approves exactly one item")
    check(
      JSON.stringify(await order()) === JSON.stringify(before),
      "table rows keep their order when a session updates",
    )

    // Answer the question: pick an option and submit.
    await p.locator(".q-list .slip", { hasText: "Question" }).first().click()
    await p.waitForTimeout(700)
    await p.locator(".q-list .slip.is-active .option").first().click()
    await p.locator(".q-list .slip.is-active .stamp.primary").click()
    await p.waitForTimeout(1500)
    check((await waiting()) === 1, "answering the question clears it")

    // Open a session; the URL and the session list follow.
    await p.locator("tr.s-row", { hasText: "Apply pending migrations" }).click()
    await p.locator(".col.is-active .msg-user").first().waitFor()
    check(/#\/focus\/ses_/.test(p.url()), "opening a session gives it a URL")
    check((await p.locator("#queue .rail-row").count()) === 10, "focus shows the live session list")
    const focusA11y = await a11y(p)
    check(!focusA11y.length, `focus has no serious a11y violations ${focusA11y.join(" ")}`)

    // Prompt round-trip through the scripted backend.
    await p.locator(".col.is-active textarea").fill("Summarize what changed.")
    await p.keyboard.press("Enter")
    await p.locator(".col.is-active .msg-user", { hasText: "Summarize what changed." }).waitFor()
    await p.waitForTimeout(2000)
    check((await p.locator(".col.is-active .msg-asst").count()) >= 2, "a sent prompt gets a reply")

    // An attachment travels as a file part and shows in the transcript.
    await p.locator('.col.is-active input[type="file"]').setInputFiles({
      name: "notes.txt",
      mimeType: "text/plain",
      buffer: Buffer.from("remember the milk\n"),
    })
    check((await p.locator(".col.is-active .composer .attach-chip").count()) === 1, "an attached file shows as a chip")
    await p.locator(".col.is-active textarea").fill("See the attached notes.")
    await p.keyboard.press("Enter")
    await p.locator(".col.is-active .msg-user", { hasText: "See the attached notes." }).waitFor()
    await p.waitForTimeout(1200)
    check(
      (await p.locator(".col.is-active .msg-user .attach-chip", { hasText: "notes.txt" }).count()) === 1,
      "the attachment is sent and shown in the transcript",
    )

    // What the agent left running: seen, read and stopped by the person.
    await p.locator(".rail-row", { hasText: "Upgrade the build to Vite 7" }).click()
    const shell = p.locator(".col.is-active .work-row.shell")
    await shell.waitFor()
    check((await shell.textContent())?.includes("sleep 900"), "a background shell shows above the composer")
    await shell.locator(".what").click()
    const output = p.locator(".col.is-active .shell-output")
    await output.filter({ hasText: "vite dev server on" }).waitFor({ timeout: 5000 })
    check(true, "pressing it shows its output")
    if (process.env.E2E_SHOTS) await p.screenshot({ path: join(process.env.E2E_SHOTS, "shell.png") })
    const shellA11y = await a11y(p)
    check(!shellA11y.length, `a background shell has no serious a11y violations ${shellA11y.join(" ")}`)
    await shell.locator(".link-btn").click()
    await shell.waitFor({ state: "detached", timeout: 8000 })
    check(true, "stopping it takes it away")

    // Subagent opens beside its parent.
    await p.locator(".rail-row", { hasText: "Consolidate color tokens" }).click()
    await p.locator(".col.is-active .subtask .link-btn").first().click()
    await p.waitForTimeout(800)
    check((await p.locator(".col").count()) === 2, "a subagent opens beside its parent")

    // History: back returns to the previous columns; Esc to the overview.
    await p.goBack()
    await p.waitForTimeout(400)
    check((await p.locator(".col").count()) === 1, "browser Back restores the previous columns")
    await p.keyboard.press("Escape")
    await p.waitForTimeout(300)
    check((await p.locator("table.reg").count()) === 1, "Esc returns to the overview")

    // A turn that edited a file shows its diff under Changes: the user
    // message's summary.diffs, as in TS.
    await p.locator("tr.s-row", { hasText: "Add cursor pagination" }).click()
    await p.locator(".col.is-active .tabs button", { hasText: "Changes" }).click()
    await p.locator(".col.is-active .change-list button").first().waitFor({ timeout: 10_000 })
    check(
      (await p.locator(".col.is-active .change-source").inputValue()).startsWith("turn:") &&
        (await p.locator(".col.is-active .change-list button").first().textContent())?.includes("src/routes/users.ts"),
      "Changes shows the turn's edited file",
    )
    await p.keyboard.press("Escape")
    await p.waitForTimeout(300)

    // Dialogs own the keyboard: the app behind them is inert, the queue's
    // keys don't leak through, Tab stays inside, Esc closes, focus returns.
    await p.keyboard.press("q")
    await p.waitForTimeout(700)
    const waitingBefore = await waiting()
    await p.keyboard.press("?")
    await p.locator(".keys").waitFor()
    check(
      await p.evaluate(() => document.getElementById("app")!.hasAttribute("inert")),
      "an open dialog makes the app inert",
    )
    await p.keyboard.press("a")
    await p.waitForTimeout(900)
    check((await waiting()) === waitingBefore, "queue keys do nothing while a dialog is open")
    const keysA11y = await a11y(p)
    check(!keysA11y.length, `the keys sheet has no serious a11y violations ${keysA11y.join(" ")}`)
    await p.keyboard.press("Escape")
    await p.waitForTimeout(100)
    check(
      (await p.locator(".keys").count()) === 0 && (await p.evaluate(() => !!document.activeElement?.closest("#queue"))),
      "Esc closes the sheet and focus returns to the queue",
    )
    await p.keyboard.press("Control+k")
    await p.locator(".palette").waitFor()
    for (let i = 0; i < 5; i++) await p.keyboard.press("Tab")
    check(await p.evaluate(() => !!document.activeElement?.closest(".dialog")), "Tab stays inside the palette")
    await p.locator(".scrim").click({ position: { x: 8, y: 8 } })
    check((await p.locator(".palette").count()) === 0, "a press outside closes the palette")

    // A parent's subagents fold away and back; the overview's count keeps them.
    const rowCount = () => p.locator("tr.s-row").count()
    const unfolded = await rowCount()
    const tokens = p.locator("tr.s-row", { hasText: "Consolidate color tokens" })
    await tokens.locator(".fold").click()
    check(
      (await rowCount()) === unfolded - 1 && (await tokens.locator(".fold").getAttribute("aria-expanded")) === "false",
      "a parent's fold toggle hides its subagent",
    )
    check(p.url().endsWith("#/"), "the fold toggle doesn't open the session")
    await tokens.locator(".fold").click()
    check((await rowCount()) === unfolded, "the fold toggle shows it again")

    // Session history: every session however old, by folder and title. A
    // folder row's button opens it on that folder; H opens it on every one.
    await p.locator(".proj", { hasText: "ferrite-cli" }).locator(".add.hist").click()
    await p.locator(".history .res").first().waitFor()
    await p.waitForTimeout(300)
    check((await p.locator(".history .res").count()) === 3, "a folder's history lists its 3 sessions")
    const historyA11y = await a11y(p)
    check(!historyA11y.length, `session history has no serious a11y violations ${historyA11y.join(" ")}`)
    await p.keyboard.press("Escape")
    await p.keyboard.press("h")
    await p.locator(".history .res").first().waitFor()
    await p.waitForTimeout(300)
    check(
      (await p.locator(".history .res").count()) === (await p.locator("tr.s-row:not(.sub)").count()),
      "H opens the history on every folder, subagents left out",
    )
    await p.locator(".history input").fill("trailing slash")
    await p.keyboard.press("Enter")
    await p.locator(".col.is-active .msg-user").first().waitFor()
    check(
      (await p.locator(".col.is-active .col-head h2").textContent())?.includes("Trailing slash") ?? false,
      "a history row opens its session",
    )
    await p.keyboard.press("Escape")
    await p.waitForTimeout(300)

    // The model picker works from the keyboard.
    await p.locator("tr.s-row", { hasText: "Apply pending migrations" }).click()
    await p.locator(".col.is-active .model-btn").click()
    await p.locator(".popover.models").waitFor()
    await p.keyboard.type("mock")
    await p.keyboard.press("Enter")
    check(
      (await p.locator(".popover.models").count()) === 0 &&
        (await p.evaluate(() => document.activeElement?.tagName === "TEXTAREA")),
      "the model picker picks with Enter and hands focus back to the composer",
    )
    await p.locator(".col.is-active .model-btn").click()
    await p.keyboard.press("Escape")
    check(
      await p.evaluate(() => !!document.activeElement?.classList.contains("model-btn")),
      "Esc closes the model picker back to its button",
    )

    // An "always" answer is remembered for the project, and can be taken back.
    await p.goto(`${UI}/#/`)
    const asked = p.locator(".q-list .slip", { hasText: "Audit secrets in .env" })
    await asked.click()
    await p.waitForTimeout(700)
    check((await asked.locator(".pattern-note").textContent())?.includes("in this project"), "the ask says how long")
    await asked.locator('[data-verdict="always"]').click()
    await p.waitForTimeout(1500)
    await p.goto(`${UI}/#/settings/permissions`)
    const approval = p.locator(".spec .row.approval")
    await approval.waitFor()
    check((await approval.textContent())?.includes("ferrite-cli"), "Settings lists the remembered approval")
    if (process.env.E2E_SHOTS) await p.screenshot({ path: join(process.env.E2E_SHOTS, "approval.png"), fullPage: true })
    const approvalA11y = await a11y(p)
    check(!approvalA11y.length, `permission settings have no serious a11y violations ${approvalA11y.join(" ")}`)
    await approval.getByRole("button", { name: /^Forget/ }).click()
    await approval.waitFor({ state: "detached", timeout: 5000 })
    check(true, "forgetting it takes it away")

    // Providers: LibertAI leads and offers a browser sign-in.
    await p.goto(`${UI}/#/settings/providers`)
    const first = p.locator(".spec.providers .row:not(.head)").first()
    await first.waitFor()
    check((await first.locator(".ep").textContent()) === "libertai", "LibertAI leads the provider list")
    await first.locator(".link-btn.st").click()
    await p.locator(".connect").waitFor()
    check(
      (await p.locator(".connect .connect-methods .stamp").textContent())?.includes("Sign in with LibertAI") ?? false,
      "LibertAI's connect dialog offers Sign in with LibertAI",
    )
    const connectA11y = await a11y(p)
    check(!connectA11y.length, `the connect dialog has no serious a11y violations ${connectA11y.join(" ")}`)
    await p.keyboard.press("Escape")
    check((await p.locator(".connect").count()) === 0, "Esc closes the connect dialog")

    // Sign in through the LibertAI stand-in: the tab's redirect reaches the
    // server's loopback and the dialog finishes on its own.
    const libertaiRow = () => p.locator(".spec.providers .row:not(.head)").first()
    await libertaiRow().locator(".link-btn.st").click()
    const [tab] = await Promise.all([
      p.context().waitForEvent("page"),
      p.locator(".connect .connect-methods .stamp").click(),
    ])
    await tab.locator("#approve").click()
    await p.locator(".connect").waitFor({ state: "detached", timeout: 15_000 })
    await p.waitForTimeout(500)
    check(
      (await libertaiRow().locator(".pill-state.on").count()) === 1,
      "Sign in with LibertAI connects through the browser redirect",
    )
    await tab.close()

    // Signed out, then in again by pasting the address a remote browser
    // would have been stuck on.
    await libertaiRow()
      .getByRole("button", { name: /Sign out/ })
      .click()
    await p.waitForTimeout(500)
    await libertaiRow().locator(".link-btn.st").click()
    const [tab2] = await Promise.all([
      p.context().waitForEvent("page"),
      p.locator(".connect .connect-methods .stamp").click(),
    ])
    const landing = await tab2.locator("#approve").getAttribute("href")
    await tab2.close()
    await p.locator(".connect .connect-wait input").fill(landing ?? "")
    await p.locator(".connect .connect-wait button[type=submit]").click()
    await p.locator(".connect").waitFor({ state: "detached", timeout: 15_000 })
    await p.waitForTimeout(500)
    check(
      (await libertaiRow().locator(".pill-state.on").count()) === 1,
      "pasting the landing address finishes the sign-in",
    )
  }

  console.log("phone")
  {
    const ctx = await browser.newContext({
      viewport: { width: 390, height: 844 },
      isMobile: true,
      hasTouch: true,
      ...credentials,
    })
    const p = await ctx.newPage()
    watch(p, "phone")
    const shown = () =>
      p.evaluate(() => {
        const visible = (sel: string) => {
          const el = document.querySelector(sel)
          return !!el && el.getBoundingClientRect().width > 0
        }
        return {
          // The Queue tab carries a waiting badge ("QUEUE 1"); keep the word.
          tab: (document.querySelector('.mobile-tabs [aria-current="true"]') as HTMLElement | null)?.innerText
            .trim()
            .replace(/\d+$/, "")
            .split(/\s/)[0],
          pane: visible(".col") ? "Focus" : visible("table.reg") ? "Sessions" : visible(".q-list") ? "Queue" : "?",
          wide: Math.round(document.querySelector(".col")?.getBoundingClientRect().width ?? 0),
        }
      })
    const agree = async (what: string) => {
      const s = await shown()
      check(s.tab?.toLowerCase() === s.pane.toLowerCase(), `${what}: tab ${s.tab} matches pane ${s.pane}`)
      return s
    }
    await p.goto(`${UI}/#/`)
    await p.locator(".q-list").waitFor()
    await agree("start")
    await p.locator(".mobile-tabs button", { hasText: "Sessions" }).tap()
    await agree("sessions tab")
    await p.locator("tr.s-row").first().tap()
    await p.locator(".col").waitFor()
    const s = await agree("open a session")
    check(s.wide === 390, "a session takes the full phone width")
    await p.locator(".col .back-btn").tap()
    await agree("← back")
    await p.goBack()
    await p.waitForTimeout(300)
    await agree("browser Back")
    await p.locator(".mobile-tabs button", { hasText: "Queue" }).tap()
    await agree("queue tab")
    await ctx.close()
  }

  await browser.close()
} finally {
  server.kill("SIGINT")
  preview?.kill()
  await server.exited
}

for (const e of errors) console.log(`  ! ${e}`)
console.log(`\n${pass} passed, ${fail} failed, ${errors.length} page errors`)
process.exit(fail || errors.length ? 1 : 0)
