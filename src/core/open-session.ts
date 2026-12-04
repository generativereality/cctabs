import { resolve } from 'path'
import { existsSync, readFileSync } from 'fs'
import { homedir } from 'os'
import { consola } from 'consola'
import { loadConfig } from './config.js'
import { requireAdapter, type TerminalAdapter } from './adapter.js'
import { shellQuoteArg, resolveTabShell, tabLaunchArgv, envPrefixFor } from './shell.js'
import { autoModeDialogVisible, bypassAcceptVisible, trustDialogState, trustDialogVisible } from './session-status.js'
import { hasPriorSessions } from './session.js'
import { applyTabColor, supportsTabColor } from './colors.js'
import { countPayloadLines, judgePaste, readPasteEvidence, type PasteVerdict } from './paste-confirm.js'

interface OpenSessionOptions {
  tabName: string
  dir: string
  claudeCmd: string // e.g. "claude", "claude --continue", "claude --resume <id> --fork-session"
  workspaceQuery?: string
  /** If set, poll for Claude's ready prompt then send this file's content as the initial task */
  initialPromptFile?: string
  /** Env vars to prepend to the shell command (e.g. ANTHROPIC_BASE_URL for Ollama) */
  envVars?: Record<string, string>
  /** If set, append `--model <name>` to the claude command */
  modelOverride?: string
  /**
   * Insert the new tab right after the currently-active tab instead of at the
   * end of the bar (Tabby openTabDirect path only). Used by single-tab opens
   * (`new`/`fork`/`resume`) for browser-style "open next to me"; restore leaves
   * it off and reorders the whole bar afterwards.
   */
  afterActive?: boolean
  /**
   * Settle delay after the tab is created and the command sent, before
   * returning. Guards rapid back-to-back calls from racing on waitForNewBlock.
   * Defaults to 2000ms. Batch callers (e.g. restore) can lower this: by the
   * time we return, waitForNewBlock has already confirmed the new block is
   * visible in `blocks list`, so the next call's beforeIds snapshot is complete
   * regardless — a short settle is enough to let the tab animation finish.
   */
  tailDelayMs?: number
  /**
   * Tab colour to apply, already resolved to a CSS colour string (or null to
   * clear it) by `resolveColorPreference`. Leave `undefined` to not touch the
   * colour at all — that's the common case, and it skips the capability probe.
   */
  color?: string | null
  /** Keep the calling tab in front (see `openTabDirect`'s `background`). */
  background?: boolean
}

function shellQuoteEnv(env: Record<string, string>): string {
  const entries = Object.entries(env)
  if (!entries.length) return ''
  return (
    entries
      .map(([k, v]) => `${k}=${JSON.stringify(v)}`)
      .join(' ') + ' '
  )
}

/** Poll scrollback until a pattern is visible, then return. Rejects on timeout. */
/**
 * What a tab shows right now: its SCREEN when the plugin can report it, else
 * the tail of its output stream.
 *
 * The stream is a log of every redraw, which the dialog readers below parse by
 * taking the last occurrence of each line. On Windows that failed: ConPTY
 * repaints a dialog in fragments, the folder-trust dialog's cursor was never
 * readable, and the dialog was left unanswered (measured 2026-10-15, Windows
 * 11 ARM64). The screen is the current render and nothing else.
 */
export async function readTab(adapter: TerminalAdapter, blockId: string, lines: number): Promise<string> {
  if (adapter.screenText) {
    const screen = await adapter.screenText(blockId)
    if (screen !== null) return screen
  }
  return adapter.scrollback(blockId, lines)
}

async function waitForScrollbackMatch(
  adapter: TerminalAdapter,
  blockId: string,
  pattern: string | RegExp,
  label: string,
  timeoutMs: number,
  pollInterval = 1000,
): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, pollInterval))
    try {
      const lines = await readTab(adapter, blockId, 10)
      if (!lines) continue
      const match = typeof pattern === 'string'
        ? lines.includes(pattern)
        : pattern.test(lines)
      if (match) return
    } catch {
      // scrollback not yet available — keep polling
    }
  }
  throw new Error(`Timed out waiting for ${label}`)
}

const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms))

export interface ConfirmedSendOptions {
  /**
   * Wrap the text in bracketed-paste markers (`\x1b[200~…\x1b[201~`) before
   * sending. Claude's TUI and any readline-backed shell strip the markers and
   * insert the text as one atomic paste; a target that doesn't understand
   * bracketed paste would see the raw escape bytes, so this defaults to off
   * for a generic send and is turned on explicitly for Claude's input box.
   */
  bracketedPaste?: boolean
  attempts?: number
  pollCount?: number
  pollIntervalMs?: number
  sleep?: (ms: number) => Promise<void>
}

/** The outcome of a confirmed send, with the evidence behind it. */
export interface ConfirmedSendResult {
  /** Something from the payload reached the tab. */
  landed: boolean
  /** We could establish that ALL of it reached the tab — see judgePaste. */
  confirmed: boolean
  /** Why we concluded that — surfaced verbatim to the operator. */
  detail: string
  /** True when the text was too short to fingerprint, so nothing was checked. */
  unchecked?: boolean
}

/**
 * Send `text`, confirm it actually landed in the input box, and re-send
 * (clearing the line first) if not.
 *
 * The naive "just send it" is unreliable in three distinct ways, and the third
 * is the one that cost real work:
 *
 *   1. The paste can be dropped entirely by a not-yet-ready input handler.
 *   2. It can lose its FRONT, which reads as a message whose lead-in was
 *      trimmed rather than as a failure. A fingerprint of the front doubles as
 *      the detector, so a front-clip is caught exactly like a full drop.
 *   3. It can lose most of itself and still LOOK delivered. Claude collapses a
 *      large paste into a `[Pasted text #N +M lines]` chip, and the chip
 *      renders no matter how little arrived — so "a chip is on screen" was
 *      accepted as proof while 89% of a measured 6,835-byte payload was gone.
 *      The chip's own line count is now compared against what was sent (see
 *      paste-confirm.ts), which is the only quantitative handle a collapsed
 *      paste offers.
 *
 * Text too short to fingerprint reliably (under 4 non-whitespace chars, e.g.
 * a bare "y" answering a prompt) is sent once, unconfirmed, rather than
 * looping against ambiguous scrollback noise — reported as `unchecked` so a
 * caller doesn't present "not verified" as "verified".
 */
export async function sendTextWithConfirmation(
  adapter: TerminalAdapter,
  blockId: string,
  text: string,
  opts: ConfirmedSendOptions = {},
): Promise<ConfirmedSendResult> {
  const sleepFn = opts.sleep ?? sleep
  const payload = opts.bracketedPaste ? `\x1b[200~${text}\x1b[201~` : text
  const sentinel = text.replace(/\s+/g, '').slice(0, 24)
  const expectedLines = countPayloadLines(text)

  if (sentinel.length < 4) {
    await adapter.sendInput(blockId, payload)
    return { landed: true, confirmed: false, unchecked: true, detail: 'too short to fingerprint — sent without confirmation' }
  }

  const attempts = opts.attempts ?? 3
  const pollCount = opts.pollCount ?? 8
  const pollIntervalMs = opts.pollIntervalMs ?? 300
  // The scrollback first, as always. The rendered screen is a second witness,
  // consulted only when the scrollback saw nothing — so it can turn a missed
  // landing into a seen one, never the reverse. It matters where the backend's
  // scrollback is the raw output stream (Orca): Claude redraws its input line
  // by diffs, so typed text reaches the stream in fragments no fingerprint
  // matches, while the screen shows it whole.
  const check = async (): Promise<PasteVerdict> => {
    const fromBuffer = judgePaste(readPasteEvidence(adapter.scrollback(blockId, 60), sentinel), expectedLines)
    if (fromBuffer.landed || !adapter.screenText) return fromBuffer
    const screen = await adapter.screenText(blockId)
    if (!screen) return fromBuffer
    const fromScreen = judgePaste(readPasteEvidence(screen, sentinel), expectedLines)
    return fromScreen.landed ? fromScreen : fromBuffer
  }

  let verdict: PasteVerdict = { landed: false, confirmed: false, detail: 'the send was never attempted' }
  for (let attempt = 0; attempt < attempts && !verdict.landed; attempt++) {
    // Clear first on retries so a re-send never stacks a second copy. This also
    // clears a TRUNCATED previous attempt, which is why a short-chip verdict
    // must be a retry rather than an accepted success.
    if (attempt > 0) { await adapter.sendInput(blockId, '\x15'); await sleepFn(200) }
    await adapter.sendInput(blockId, payload)
    for (let i = 0; i < pollCount; i++) {
      await sleepFn(pollIntervalMs)
      verdict = await check()
      if (verdict.landed) break
    }
  }
  return verdict
}

/**
 * Wait for Claude's input prompt, then send the initial task and reliably
 * submit it.
 *
 * The naive "send text, then send \r" is unreliable for two distinct reasons,
 * each handled by its own verify-and-retry stage:
 *
 *   1. The paste can be *dropped*. The welcome-screen placeholder (`❯ Try "…"`)
 *      renders several seconds before the input handler is fully attached, so
 *      input sent the instant `❯` appears lands in a not-ready terminal and is
 *      silently lost — the box stays empty and a later Enter does nothing.
 *      Fix: after pasting, confirm the text actually landed in the box and
 *      re-paste if not (clearing first so a retry never duplicates).
 *
 *   2. The Enter can be *swallowed*. A burst of "text then \r" is seen as one
 *      bracketed paste and the \r is absorbed as a newline rather than a
 *      submit. Fix: wrap the prompt in explicit bracketed-paste markers so the
 *      Enter lands outside the paste, then confirm a turn actually started
 *      (spinner / "esc to interrupt" appear only while Claude is processing)
 *      and re-send Enter a few times if not.
 *
 * Landed-detection handles both render shapes observed empirically: a short
 * prompt is echoed inline (so a distinctive prompt substring appears), while a
 * long / multi-line prompt collapses to a "[Pasted text #N +M lines]" chip.
 */
async function sendInitialPrompt(
  adapter: TerminalAdapter,
  blockId: string,
  initialPromptFile: string,
): Promise<void> {
  // The first ready signal only means the UI has rendered — treat it as a
  // starting gun and verify the paste below rather than trusting the input is
  // ready. Accept any of Claude's ready shapes: the prompt glyph, the welcome
  // placeholder, or the input footer. Be patient: under heavy load (e.g. right
  // after a large `restore`) Tabby's buffer-read for a brand-new tab can lag
  // well past the old 30s window even though the tab is perfectly fine.
  const readySignal = /❯|auto mode|for agents|Try ["'“]/
  try {
    await waitForScrollbackMatch(adapter, blockId, readySignal, 'Claude prompt', 45_000)
  } catch {
    // Do NOT abort. The tab IS created and usable, and the readiness signal can
    // simply be slow to surface rather than absent. Attempt the paste anyway —
    // stage 1 below confirms the text actually landed (re-pasting if dropped)
    // and degrades to a warning if it truly never does. Throwing here would
    // fail the whole `cctabs new` (exit 1) and force the user to send the
    // prompt by hand even though the session started fine.
    consola.warn('Could not confirm Claude was ready within 45s — sending the prompt anyway (will verify it lands).')
  }

  // Clear either startup dialog before pasting. Both reuse the ❯ glyph, so the
  // wait above matches the dialog rather than the chat input, and a paste here
  // would be lost into the menu.
  //
  // `trusted: true` on this path, unconditionally, and that is deliberate: an
  // explicit `cctabs new <name> <dir>` names the directory the caller wants,
  // and requiring a prior session would hang the one case this most needs to
  // work — opening a session in a repo that was just created. The
  // prior-session rule belongs to restore, which is re-opening directories
  // rather than choosing them.
  //
  // And if a dialog is still up, STOP. Pasting the prompt and pressing Enter
  // would answer it with its default — "No, exit" on both the trust and the
  // bypass dialogs — and quit the session the prompt was for (which is what
  // happened on Windows, 2026-10-15).
  if (!(await clearStartupDialogs(adapter, blockId, { trusted: true }))) {
    consola.warn(`Not sending the initial prompt: a dialog is still open in the tab, and Enter would answer it. Answer it there, then send the prompt: cctabs send <tab> --path ${initialPromptFile}`)
    return
  }

  const prompt = readFileSync(initialPromptFile, 'utf-8').trimEnd()

  // The backend's own agent-aware delivery, when it has one for this tab
  // (Orca): one call that pastes, submits, and reports the turn starting.
  // `null` means it recognised no agent here and typed nothing.
  if (adapter.submitPrompt) {
    const native = await adapter.submitPrompt(blockId, prompt, { waitSec: 30 })
    if (native) {
      if (!native.accepted) consola.warn(`Initial prompt was not accepted (${native.detail}). Send it yourself: cctabs send <tab> --path ${initialPromptFile}`)
      else if (native.observed && !native.submitted) consola.warn(`Initial prompt was typed but no turn started (${native.detail}) — switch to the tab and press Enter.`)
      return
    }
  }

  // Stage 1: paste, confirm it landed, re-paste if dropped.
  const sent = await sendTextWithConfirmation(adapter, blockId, prompt, { bracketedPaste: true })
  if (!sent.landed) {
    // Do not press Enter. Submitting now would send whatever fraction DID
    // arrive as though it were the whole prompt, which is worse than not
    // sending it: a truncated brief reads as a complete one.
    consola.warn(`Initial prompt did not land in the input box (${sent.detail}) — NOT submitting it, since a partial prompt would look like the whole one. Switch to the tab, clear the box (ctrl+u) and paste it yourself: ${initialPromptFile}`)
    return
  }

  // Stage 2: submit, confirm the turn started, re-send Enter if not. The input
  // handler can still be settling right as the prompt lands, so the first
  // Enter(s) get dropped — keep nudging for a few seconds. Re-pressing Enter is
  // safe: once the turn starts we return immediately, and an extra Enter on an
  // empty input box is a no-op in Claude.
  for (let attempt = 0; attempt < 8; attempt++) {
    await adapter.sendInput(blockId, '\r')
    await sleep(700)
    const tail = adapter.scrollback(blockId, 40)
    // Tabby's buffer can drop spaces between glyphs, so also check a
    // whitespace-stripped copy for the text hint.
    if (/[✻✽✶✳✢]/.test(tail) || /esctointerrupt/i.test(tail.replace(/\s+/g, ''))) return
  }

  consola.warn('Could not confirm the initial prompt was submitted — switch to the tab and press Enter to send it.')
}

/**
 * Clear Claude's two blocking startup dialogs, if either is on screen.
 *
 * Both appear after the process starts and before the session is usable, so a
 * tab sitting on one is indistinguishable from a healthy launch unless you read
 * its output: the process is alive, `restore` reported success, and the
 * conversation never loaded. Measured on a real 65-tab restore — 8 tabs on the
 * trust dialog, 2 on the auto-mode dialog, all reported as restored.
 *
 * The two are answered differently, and getting that backwards is the hazard:
 *
 *   - Trust dialog — answered "Yes, I trust this folder", located by text and
 *     navigated to, never by pressing Enter on the default: current Claude
 *     Code lists "No, exit" FIRST and highlighted, so the old bare-Enter answer
 *     quit the session (see answerTrustDialog). Only answered when `trusted`
 *     says the directory already holds transcripts from earlier sessions;
 *     otherwise the dialog is doing its job and we leave it.
 *   - Auto-mode dialog — the default is "Set it up", which would kick off an
 *     interactive environment review. We need option 2 ("Not now"), so: ↓ once,
 *     then Enter. Never option 3 ("Don't show again") — permanently suppressing
 *     a prompt is the user's decision, the same reasoning as the resume
 *     picker's option 3.
 *
 * Dismissal is detected by a FORWARD signal, never by the dialog text
 * disappearing: the captured buffer is append-only, so the prose stays visible
 * forever and "is it still there?" always answers yes. (That trap cost a real
 * debugging session — the dialogs read as still-stuck after they had cleared.)
 *
 * Returns false when a dialog was left unanswered (the caller decides whether
 * that is a warning or a failure); true otherwise.
 */
export async function clearStartupDialogs(
  adapter: TerminalAdapter,
  blockId: string,
  opts: { sleep?: (ms: number) => Promise<void>; trusted?: boolean; dir?: string } = {},
): Promise<boolean> {
  const nap = opts.sleep ?? sleep
  const read = (n: number) => readTab(adapter, blockId, n)
  // The live input footer — proof we are past every dialog. The dialogs draw ❯
  // too, so a bare prompt glyph proves nothing.
  const pastDialogs = async () => /automode|foragents|Try["'“]/i.test((await read(14)).replace(/\s+/g, ''))

  if (bypassAcceptVisible(await read(40))) {
    consola.warn('Claude is asking, once for this machine, to accept running in Bypass Permissions mode. cctabs does not answer that for you — choose in the tab.')
    return false
  }

  if (autoModeDialogVisible(await read(40))) {
    // Let the dialog's key handler attach before the single navigation press —
    // it has the same not-ready window as the resume picker.
    await nap(1200)
    await adapter.sendInput(blockId, '\x1b[B') // ↓ once → option 2, "Not now"
    await nap(250)
    let cleared = false
    for (let attempt = 0; attempt < 12; attempt++) {
      await adapter.sendInput(blockId, '\r')
      await nap(800)
      if (await pastDialogs()) { cleared = true; break }
    }
    if (!cleared) {
      consola.warn('Could not confirm the auto-mode dialog was dismissed — switch to the tab and choose "Not now".')
    }
  }

  if (!trustDialogVisible(await read(40))) return true
  if (!opts.trusted) {
    consola.warn(
      `Tab is waiting on the folder-trust dialog${opts.dir ? ` for ${opts.dir}` : ''}, and Claude has no earlier session there — leaving it for you to answer.`,
    )
    return false
  }
  // Answered means the dialog has GONE — the next screen may be the input or
  // another dialog. Waiting for the input footer alone reported a trust dialog
  // that had been answered as unanswered whenever the bypass dialog came next.
  const trustGone = async () => (await pastDialogs()) || (bypassAcceptVisible(await read(40)) || !trustDialogVisible(await read(40)))
  if (!(await answerTrustDialog(adapter, blockId, { sleep: nap, pastDialogs: trustGone }))) {
    consola.warn('Could not confirm the folder-trust dialog was answered — switch to the tab and choose "Yes, I trust this folder" (NOT the first option on newer Claude Code, which is "No, exit").')
    return false
  }
  // The bypass acceptance renders AFTER the trust dialog on a machine that has
  // never accepted it. Give it a moment to appear before calling the tab clear.
  for (let i = 0; i < 8; i++) {
    if (await pastDialogs()) return true
    if (bypassAcceptVisible(await read(40))) {
      consola.warn('Folder trusted. Claude is now asking, once for this machine, to accept running in Bypass Permissions mode. cctabs does not answer that for you — choose in the tab.')
      return false
    }
    await nap(700)
  }
  return true
}

/**
 * Select "Yes, I trust this folder" on the trust dialog, whichever position it
 * is in, and confirm it landed.
 *
 * Enter is pressed only once the cursor has been SEEN on the Yes option. The
 * sequence per attempt: read the layout, move the cursor by the difference
 * between it and Yes (↓ or ↑), re-read, and only then Enter. An unreadable
 * cursor means no Enter at all — on this dialog a wrong guess quits the
 * session, and an unanswered dialog is recoverable by hand while a quit one
 * is not.
 *
 * Exported for tests; production callers go through clearStartupDialogs.
 */
export async function answerTrustDialog(
  adapter: TerminalAdapter,
  blockId: string,
  opts: { sleep?: (ms: number) => Promise<void>; pastDialogs?: () => boolean | Promise<boolean>; attempts?: number } = {},
): Promise<boolean> {
  const nap = opts.sleep ?? sleep
  const read = () => readTab(adapter, blockId, 40)
  const past = opts.pastDialogs ?? (async () => /automode|foragents|Try["'“]/i.test((await readTab(adapter, blockId, 14)).replace(/\s+/g, '')))

  // Same not-ready window as every other dialog: let its key handler attach.
  await nap(1200)
  for (let attempt = 0; attempt < (opts.attempts ?? 4); attempt++) {
    if (await past()) return true
    const state = trustDialogState(await read())
    if (state.yes === undefined || state.cursor === undefined) { await nap(600); continue }

    const delta = state.yes - state.cursor
    for (let i = 0; i < Math.abs(delta); i++) {
      await adapter.sendInput(blockId, delta > 0 ? '\x1b[B' : '\x1b[A')
      await nap(200)
    }
    if (delta !== 0) await nap(400)

    // Verify before committing. If the cursor isn't visibly on Yes, go round
    // again from whatever the screen now says rather than pressing Enter.
    const after = trustDialogState(await read())
    if (after.cursor !== after.yes || after.yes === undefined) continue

    await adapter.sendInput(blockId, '\r')
    for (let i = 0; i < 12; i++) {
      await nap(700)
      if (await past()) return true
    }
  }
  return await past()
}

/**
 * Auto-advance Claude's "resume" picker that appears when `claude --resume <id>`
 * reattaches a large/old session:
 *
 *   ❯ 1. Resume from summary (recommended)
 *     2. Resume full session as-is
 *     3. Don't ask me again
 *
 * It blocks the tab until you choose, which is why a plain `restore` leaves
 * such tabs stuck. cctabs always wants the FULL session — the whole point of
 * restore is to bring the conversation back intact, not a lossy summary — so we
 * select option 2.
 *
 * Like the trust dialog, the picker has a brief not-ready window as it paints,
 * so we poll for it to appear, settle, then navigate. The default highlight is
 * option 1, so we move the cursor DOWN exactly once to reach option 2. We send
 * ↓ only once on purpose: spamming it across retries could land on option 3
 * ("Don't ask me again"), which permanently changes the user's config. The
 * confirm is the part we retry — re-pressing Enter on the same row is safe, and
 * if the single ↓ was ever dropped the worst case is a (still-usable) summary
 * resume, never option 3.
 *
 * Two robustness properties, both learned from a real 47-session restore where
 * one tab hung on the picker and another landed on a stray info overlay:
 *
 *   - Adaptive appear-poll. Under heavy load (right after a large `restore`)
 *     the picker can be slow to paint, so we stay patient the same way
 *     sendInitialPrompt waits up to 45s for Claude's prompt. But we early-exit
 *     the wait the instant a FORWARD signal proves the session already loaded
 *     WITHOUT a picker — the input footer ("auto mode" / "for agents" / the
 *     `Try "…"` placeholder) or the mobile-app overlay below. That keeps the
 *     common no-picker resume fast instead of always burning the full window.
 *
 *   - Mobile-app overlay sweep. After the session loads, Claude can paint a
 *     remote-control info overlay ("Continue coding in the Claude mobile app …
 *     Enter/Esc to close") that steals the keypress focus and leaves the tab on
 *     an overlay rather than a clean prompt. We detect it (whitespace-stripped,
 *     because Tabby's buffer drops spaces between glyphs) and Esc it closed.
 *     Idempotent: when the overlay never appears the poll simply expires as a
 *     no-op. It can appear on a direct resume too, so the sweep runs even when
 *     no picker was seen.
 */
export async function confirmResumePicker(
  adapter: TerminalAdapter,
  blockId: string,
  deps: { sleep?: (ms: number) => Promise<void>; dir?: string; trusted?: boolean } = {},
): Promise<void> {
  const nap = deps.sleep ?? sleep
  const stripped = (n: number) => adapter.scrollback(blockId, n).replace(/\s+/g, '')

  // Both startup dialogs render BEFORE the resume picker and block the tab, so
  // they have to clear first or nothing below ever appears. They were handled
  // only on the `cctabs new` path; a restore hit neither, which is how a 65-tab
  // restore left 10 tabs stranded on a dialog while reporting success.
  await clearStartupDialogs(adapter, blockId, {
    sleep: nap,
    trusted: deps.trusted ?? (deps.dir ? hasPriorSessions(deps.dir) : false),
    dir: deps.dir,
  })
  const pickerVisible = (n: number) => {
    const c = stripped(n)
    return /Resumefromsummary/i.test(c) && /Resumefullsession/i.test(c)
  }
  const rcOverlayVisible = (n: number) => {
    const c = stripped(n)
    return /Continuecoding.*mobileapp/i.test(c) || /Enter\/Esctoclose/i.test(c)
  }
  // A forward signal that the session has finished loading (so no picker will
  // come). Deliberately the input footer / placeholder rather than a bare ❯:
  // the picker and trust menu also draw ❯, whereas these strings appear only on
  // the live chat input. The RC overlay counts too — it only shows post-load.
  const sessionLoaded = (n: number) =>
    /automode|foragents|Try["'“]/i.test(stripped(n)) || rcOverlayVisible(n)

  // The picker renders before the session loads. Stay patient (~45s) for it to
  // appear under heavy load, but bail early once the session is demonstrably
  // loaded without one — nothing to confirm on the picker in that case.
  let appeared = false
  for (let i = 0; i < 45; i++) {
    if (pickerVisible(30)) { appeared = true; break }
    if (sessionLoaded(30)) break
    await nap(1000)
  }

  if (appeared) {
    // Let the picker's key handler attach before the one navigation press.
    await nap(1200)
    await adapter.sendInput(blockId, '\x1b[B') // ↓ once → option 2 (full session)
    await nap(250)

    // Confirm, retrying Enter only, until the picker scrolls out of the tail
    // (the loaded session pushes new content past it). More attempts than the
    // original 8 so a slow load under heavy restore load still clears.
    let dismissed = false
    for (let attempt = 0; attempt < 15; attempt++) {
      await adapter.sendInput(blockId, '\r')
      await nap(900)
      if (!pickerVisible(8)) { dismissed = true; break }
    }
    if (!dismissed) {
      consola.warn('Could not confirm the resume picker was dismissed — switch to the tab and pick "Resume full session as-is".')
      return
    }
  }

  // Sweep for the mobile-app info overlay and Esc it closed. Runs whether we
  // came through the picker or resumed directly; a no-op when absent.
  let sawOverlay = false
  for (let i = 0; i < 8; i++) {
    if (rcOverlayVisible(20)) { sawOverlay = true; break }
    await nap(400)
  }
  if (!sawOverlay) return

  for (let attempt = 0; attempt < 6; attempt++) {
    await adapter.sendInput(blockId, '\x1b') // Esc closes the overlay
    await nap(500)
    if (!rcOverlayVisible(20)) return
  }
  consola.warn('Could not confirm the mobile-app info overlay was dismissed — switch to the tab and press Esc.')
}

export async function openSession(opts: OpenSessionOptions): Promise<string> {
  const { tabName, claudeCmd, workspaceQuery, initialPromptFile, envVars, modelOverride, afterActive } = opts
  const tailDelayMs = opts.tailDelayMs ?? 2000
  // Resuming an existing session can pop the "Resume from summary / full
  // session" picker, which blocks the tab until answered — auto-advance it.
  const isResume = /--resume\b/.test(claudeCmd)
  const dir = resolve(opts.dir.replace(/^~/, homedir()))

  if (!existsSync(dir)) {
    throw new Error(`Directory does not exist: ${dir}`)
  }

  const config = loadConfig()

  const adapter = requireAdapter()

  // Optional per-phase timing diagnostics (CCTABS_TIMING=1). Helps profile
  // where the per-tab cost goes during a large `restore`.
  const timing = !!process.env.CCTABS_TIMING
  let tPhase = Date.now()
  const mark = (label: string) => {
    if (!timing) return
    const now = Date.now()
    consola.log(`    ⏱ ${tabName} ${label}: ${now - tPhase}ms`)
    tPhase = now
  }

  // Fast path: adapters that can launch a command in a fresh tab and return
  // its id directly (Tabby's plugin) skip the newTab → waitForNewBlock →
  // rename → wait-for-shell-prompt dance entirely. We run claude inside a login
  // *interactive* shell so the user's profile (PATH, nvm, pyenv, …) is sourced
  // — claude and its npx-based MCP servers need it. When claude exits we hand
  // control to a fresh interactive login shell (`; exec $SHELL -l -i`) rather
  // than `exec`-ing claude as the tab's pid: an exec'd claude leaves the tab
  // dead at "[process completed]" — a hung tab with no prompt — the moment you
  // quit claude or Ctrl-C out of it. `;` (not `&&`) so the shell appears even
  // when claude exits non-zero or via signal, and the launch shell's own `-i`
  // keeps it alive through the SIGINT that interrupts claude.
  //
  // Why both -l and -i: `-l -c` alone is a non-interactive login shell, which
  // sources `~/.zprofile` (path_helper → /opt/homebrew/bin etc.) but NOT
  // `~/.zshrc`. Users who add tooling to PATH from `.zshrc` (the macOS
  // convention for things like ~/.local/bin, pnpm/npm-global, mise/asdf
  // shims) end up with "command not found: claude" in the spawned tab.
  // Adding `-i` makes zsh source `.zshrc` even with `-c`, matching what an
  // interactive Terminal/Tabby tab would see. Same logic applies to bash
  // (`-l -i -c` sources both ~/.profile and ~/.bashrc on Linux).
  // Resolve colour support up front so the colour can ride along with the
  // create and the tab never renders uncoloured first. An older plugin drops an
  // unknown `color` field without complaint, so the probe is what turns that
  // silent no-op into one warning — see supportsTabColor().
  const color = opts.color !== undefined && (await supportsTabColor(adapter))
    ? opts.color
    : undefined

  if (adapter.openTabDirect) {
    const extraFlags = config.claude.flags.map(shellQuoteArg).join(' ')
    // `tabName` is used verbatim for both the tab title and `--name`. Any
    // configured `defaults.prefix` is already baked in by the minting command
    // (`new`/`resume`/`fork`); `restore`/`import` pass the session's existing
    // recorded name and must NOT be re-prefixed, so the prefix lives there, not
    // here.
    const namePart = claudeCmd.includes('--resume') ? '' : ` --name ${JSON.stringify(tabName)}`
    const modelPart = modelOverride ? ` --model ${JSON.stringify(modelOverride)}` : ''
    // The shell is resolved rather than assumed: on Windows `SHELL` is either
    // unset (in a Tabby tab) or PowerShell (over SSH), and handing either of
    // those a POSIX launch line opens a tab containing nothing but parse
    // errors while this command reports success. See resolveTabShell().
    const shell = resolveTabShell()
    const envPrefix = envPrefixFor(shell, envVars)
    const claudeCore = `claude${extraFlags ? ' ' + extraFlags : ''} ${claudeCmd.replace(/^claude\s*/, '')}${namePart}${modelPart}`.replace(/\s+/g, ' ').trim()

    const { blockId, tabId } = await adapter.openTabDirect({
      cwd: dir,
      title: tabName,
      command: shell.command,
      args: tabLaunchArgv(shell, `${envPrefix}${claudeCore}`),
      afterActive,
      color,
      background: opts.background,
    })
    mark('openTabDirect')

    if (isResume) {
      await confirmResumePicker(adapter, blockId, { dir })
      mark('resumePicker')
    }

    if (initialPromptFile) {
      await sendInitialPrompt(adapter, blockId, initialPromptFile)
    }

    adapter.closeSocket()
    return tabId
  }

  let focusWindowId: string | undefined

  if (workspaceQuery) {
    const { workspaces } = await adapter.getAllData()
    const matches = adapter.resolveWorkspace(workspaces, workspaceQuery)
    if (!matches.length) {
      throw new Error(`No workspace matching '${workspaceQuery}'`)
    }
    const { data, windowId } = matches[0]
    if (!windowId) {
      throw new Error(`Workspace '${data.name}' has no open window`)
    }
    focusWindowId = windowId
    consola.info(`Workspace: ${data.name}`)
  }

  const beforeIds = new Set(
    adapter.blocksList().filter((b) => b.view === 'term').map((b) => b.blockid),
  )
  mark('beforeIds')

  await adapter.newTab(focusWindowId)
  mark('newTab')

  const result = await adapter.waitForNewBlock(beforeIds)
  if (!result) {
    throw new Error('Timed out waiting for new terminal block')
  }
  mark('waitForNewBlock')

  const { blockId, tabId } = result
  await adapter.renameTab(tabId, tabName)
  mark('renameTab')

  // Slow path: no create-time colour field, so colour it right after the rename.
  if (color !== undefined) {
    await applyTabColor(adapter, tabId, color)
    mark('setTabColor')
  }

  // Wait for the shell prompt before sending the cd && claude command.
  // Without this, the input can arrive before the shell is ready and get lost.
  // Match common prompt endings: bash ($), zsh (%), fish/other (>)
  try {
    await waitForScrollbackMatch(adapter, blockId, /[$%>]\s*$/, 'shell prompt', 10_000, 250)
  } catch {
    throw new Error('Shell prompt never appeared in new tab — aborting. Check your shell profile (e.g. nvm default alias).')
  }
  mark('shellPrompt')

  const extraFlags = config.claude.flags.map(shellQuoteArg).join(' ')
  const namePart = claudeCmd.includes('--resume') ? '' : ` --name ${JSON.stringify(tabName)}`
  const modelPart = modelOverride ? ` --model ${JSON.stringify(modelOverride)}` : ''
  const envPrefix = envVars ? shellQuoteEnv(envVars) : ''
  const cmd = `cd ${JSON.stringify(dir)} && ${envPrefix}claude${extraFlags ? ' ' + extraFlags : ''} ${claudeCmd.replace(/^claude\s*/, '')}${namePart}${modelPart}\r`
  await adapter.sendInput(blockId, cmd)

  if (isResume) {
    await confirmResumePicker(adapter, blockId, { dir })
    mark('resumePicker')
  }

  if (initialPromptFile) {
    await sendInitialPrompt(adapter, blockId, initialPromptFile)
  }

  // Wait for the terminal to fully process the new tab before returning, so rapid
  // back-to-back `cctabs new` calls don't race on waitForNewBlock.
  if (tailDelayMs > 0) await new Promise((r) => setTimeout(r, tailDelayMs))
  mark('tail')

  adapter.closeSocket()

  return tabId
}
