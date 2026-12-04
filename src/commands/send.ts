import { tabAgent } from '../core/tab-agent.js'
import { codexUserMessages } from '../core/codex-history.js'
import { define } from 'gunshi'
import { consola } from 'consola'
import { readFileSync, existsSync } from 'fs'
import { resolve } from 'path'
import { buildPathHandoff } from '../core/handoff.js'
import { requireAdapter } from '../core/adapter.js'
import { sendTextWithConfirmation, readTab } from '../core/open-session.js'
import { resolveTabTarget } from '../core/tab-target.js'
import { classifyTerminalBuffer, promptIsReady } from '../core/session-status.js'
import { judgeDelivery } from '../core/paste-confirm.js'
import { resetTitleIndexCache, resolveTabSession } from '../core/session.js'
import { locateTranscriptFile, readUserMessages } from '../core/transcript.js'
import { parseSendArgv, enterDisabledByValue } from '../core/send-argv.js'
import { waitOutDraft, draftPreview, submitAndConfirm, clearOwnText, DRAFT_WAIT_SECONDS } from '../core/draft-guard.js'
import type { PromptDelivery } from '../core/adapter.js'
import { readProcessTable } from '../core/claude-procs.js'
import { liveTabSession, procTabsOf } from '../core/tab-session.js'
import { reviveDormant, suspendedTabsIn, wakeSuspendedTab, reportWake, type WakeTarget } from '../core/suspend-ops.js'

function readStdin(): Promise<string> {
  return new Promise((resolve) => {
    const chunks: Buffer[] = []
    process.stdin.on('data', (c) => chunks.push(c))
    process.stdin.on('end', () => resolve(Buffer.concat(chunks).toString()))
  })
}

/**
 * Payload size above which sending into a busy tab is refused outright.
 *
 * Short replies are the whole point of sending into an active tab — `yes` to a
 * tool call, `2` to a picker — and refusing those would break the flow this
 * command exists for. A multi-kilobyte brief is a different act, and pushing
 * one into a tab mid-turn is what produced the measured clipping. So the guard
 * is on size, not merely on busyness.
 */
export const CLIP_RISK_BYTES = 1024


/** Report a usage failure and exit, before any terminal has been touched. */
function adapterlessExit(message: string): never {
  consola.error(message)
  process.exit(1)
}

export const sendCommand = define({
  name: 'send',
  description: 'Send input to a tab or block (text arg, --file, --path, or stdin pipe)',
  args: {
    target: { type: 'positional', description: 'Tab name, tab ID prefix, or block ID prefix' },
    file: { type: 'string', short: 'f', description: 'Read the text to send from a file' },
    path: { type: 'string', short: 'p', description: "Hand the tab this file PATH and let the receiving session read it, instead of pasting the contents. The robust way to deliver anything large: only the path crosses the prompt line, so there is no truncation surface. Note the receiving session then READS the file, so its transcript will contain the contents as a tool result — that is the handoff working, not a paste." },
    submit: { type: 'boolean', description: 'Send Enter only, submitting whatever is already parked in the tab\'s input box. Explicit alternative to guessing at an empty send.' },
    enter: { type: 'boolean', short: 'e', negatable: true, description: 'Press Enter after the text (default). --no-enter leaves it in the input box unsent.' },
    force: { type: 'boolean', description: `Send even when the target has a turn in flight. Without this, payloads over ${CLIP_RISK_BYTES} bytes are refused for a busy tab, because that is when text gets silently clipped.` },
    'no-confirm': { type: 'boolean', description: 'Skip the did-it-land check and report only that the bytes were handed over. Faster, and honest about knowing less.' },
    verify: { type: 'boolean', description: "After submitting, read the target session's own transcript and check that what it RECEIVED matches what was sent, front and tail. The only reliable completeness check: a collapsed paste chip cannot be read for it. Fails loudly on a mismatch." },
    'verify-timeout': { type: 'number', description: 'Seconds to wait for the target to record the message when using --verify (default: 30)' },
    'allow-draft': { type: 'boolean', description: 'Type even when the input box already holds an unsent draft (someone half-way through writing). Without this, send waits for the box to clear, then refuses — because the text would be appended to the draft and submitted with it.' },
    'draft-wait': { type: 'number', description: `Seconds to wait for an unsent draft to clear, re-checking on a backoff, before refusing (default: ${DRAFT_WAIT_SECONDS}). 0 refuses at once.` },
    'wait-for-prompt': { type: 'boolean', short: 'w', description: 'Poll the buffer until a ready prompt is visible before sending — a shell prompt ($, %, >) or a ready Claude TUI (❯ input line / "auto mode" footer). Useful for freshly-spawned tabs.' },
    'wait-timeout': { type: 'number', description: 'Timeout in seconds for --wait-for-prompt (default: 10)' },
  },
  async run(ctx) {
    // Positionals come from the RAW command line, not from the option parser.
    // The parser drops any argv element containing `--`, which silently ate the
    // payload of any message that quoted a flag name and left `send` reporting
    // success for a delivery of nothing. See core/send-argv.ts.
    const rawArgv = process.argv.slice(2)
    const cliArgs = parseSendArgv(rawArgv[0] === 'send' ? rawArgv.slice(1) : rawArgv)
    const query = cliArgs.target
    const inlineText = cliArgs.text
    const filePath = ctx.values.file as string | undefined
    const handoffPath = ctx.values.path as string | undefined
    const submitOnly = (ctx.values.submit as boolean | undefined) ?? false
    const appendEnter = enterDisabledByValue(rawArgv) ? false : ((ctx.values.enter as boolean | undefined) ?? true)
    const force = (ctx.values.force as boolean | undefined) ?? false
    const skipConfirm = (ctx.values['no-confirm'] as boolean | undefined) ?? false
    let verify = (ctx.values.verify as boolean | undefined) ?? false
    const verifyTimeoutSec = (ctx.values['verify-timeout'] as number | undefined) ?? 30
    const waitForPrompt = (ctx.values['wait-for-prompt'] as boolean | undefined) ?? false
    const waitTimeoutSec = (ctx.values['wait-timeout'] as number | undefined) ?? 10
    const allowDraft = (ctx.values['allow-draft'] as boolean | undefined) ?? false
    const draftWaitSec = (ctx.values['draft-wait'] as number | undefined) ?? DRAFT_WAIT_SECONDS

    if (!query) { consola.error('Usage: cctabs send <tab-or-block> [text]'); process.exit(1) }

    // Reject contradictory sources up front rather than silently preferring
    // one: "I passed --path and it sent the file contents" is the kind of
    // surprise this command can't afford any more of.
    const sources = [
      inlineText !== undefined && 'inline text',
      filePath !== undefined && '--file',
      handoffPath !== undefined && '--path',
      submitOnly && '--submit',
    ].filter(Boolean) as string[]
    if (sources.length > 1) {
      consola.error(`Pick one text source — ${sources.join(', ')} were all given.`)
      process.exit(1)
    }

    // Resolve text source: --submit > inline arg > --path > --file > stdin
    let rawText: string
    if (submitOnly) {
      rawText = ''
    } else if (inlineText !== undefined) {
      rawText = inlineText.replace(/\\n/g, '\r').replace(/\\r/g, '\r').replace(/\\t/g, '\t')
    } else if (handoffPath !== undefined) {
      const abs = resolve(handoffPath)
      if (!existsSync(abs)) {
        consola.error(`--path ${abs} does not exist. The receiving session would be sent a path to nothing.`)
        process.exit(1)
      }
      rawText = buildPathHandoff(abs)
    } else if (filePath) {
      rawText = readFileSync(filePath, 'utf-8').replace(/\n/g, '\r')
    } else {
      rawText = (await readStdin()).replace(/\n/g, '\r')
    }

    // The submit Enter is sent as its OWN event, separate from the body (see
    // the send below). So strip any trailing CR off the body here and track
    // whether to fire an Enter afterwards.
    let sendEnter = appendEnter
    if (rawText.endsWith('\r')) { rawText = rawText.replace(/\r+$/, ''); sendEnter = true }
    if (submitOnly) sendEnter = true

    // An empty body that nobody asked for is a FAILURE, not a warning.
    //
    // This is the tell the operator spotted: `✔ Sent to 5f3e853e: ⏎` with an
    // empty preview, for a ~900-byte report that arrived nowhere. Pressing
    // Enter and reporting success is the worst possible response to "I ended up
    // with no payload" — it looks like a delivery. An explicit empty is still
    // honoured: `--submit`, or a literal `""` argument, both mean "just submit".
    const explicitlyEmpty = submitOnly || inlineText === '' || cliArgs.explicitText
    if (!explicitlyEmpty && rawText.length === 0) {
      adapterlessExit(
        filePath
          ? `${filePath} is empty, so there is nothing to send. Pass --submit if you meant to press Enter on a prompt already in the box.`
          : handoffPath !== undefined
            ? `${handoffPath} produced no message to send.`
            : inlineText === undefined
              ? `No text to send: no inline argument, no --file, no --path, and stdin was empty. If your text contains \`--\`, put it after a \`--\` terminator: cctabs send ${query ?? '<tab>'} -- <your text>`
              : 'Nothing to send.',
      )
    }

    const adapter = requireAdapter()
    const data = await adapter.getAllData()
    const { tabsById, tabNames, workspaces } = data

    const resolved = resolveTabTarget(adapter, query, tabsById, tabNames)
    if (!resolved.ok) {
      adapter.closeSocket()
      // Candidates first, the error last: a caller reading only the end of the
      // output must still see that nothing was sent.
      for (const line of resolved.lines ?? []) consola.log(line)
      consola.error(resolved.message)
      process.exit(1)
    }
    let { blockId } = resolved.target
    const { tabId: targetTabId, name: tabName, cwd: tabCwd } = resolved.target

    const agent = targetTabId ? tabAgent(adapter, data, targetTabId) : { engine: 'unknown' as const }
    const codexSessionId = agent.engine === 'codex' ? agent.id : undefined

    // A suspended target is woken first, and the sender never has to know it
    // was asleep. The wake does not return until Claude is at a ready prompt —
    // past the trust dialog, the resume picker and the rest — because text sent
    // into a tab that is still starting up is silently dropped.
    let wokenSessionId: string | undefined
    if (targetTabId) {
      const susp = suspendedTabsIn(adapter, { tabsById, tabNames }, readProcessTable()).get(targetTabId)
      if (susp) {
        if (!susp.record.sessionId) {
          adapter.closeSocket()
          consola.error(`"${tabName}" shows the suspended marker, but cctabs has no record of which session it holds (and no process table to ask). Press Enter in the tab to wake it, then send again.`)
          process.exit(1)
        }
        consola.info(`"${tabName}" is suspended — waking it first…`)
        let target: WakeTarget = { blockId, tabId: targetTabId, name: tabName ?? query, record: susp.record }
        try {
          if (susp.dormant) target = await reviveDormant(adapter, target, { workspaces, tabsById })
        } catch (err) {
          adapter.closeSocket()
          consola.error(`Could not wake "${tabName}": ${(err as Error).message}`)
          process.exit(1)
        }
        const woke = await wakeSuspendedTab(adapter, target)
        if (!woke.ok) {
          adapter.closeSocket()
          consola.error(`Could not wake "${tabName}", so nothing was sent: ${woke.detail}`)
          process.exit(1)
        }
        reportWake(tabName ?? query, woke)
        blockId = target.blockId
        wokenSessionId = susp.record.sessionId
        // The screen of a tab that has just repainted a whole conversation is
        // the least trustworthy evidence there is, so a message sent on a
        // wake is checked against the session's own transcript by default.
        if (!skipConfirm && sendEnter && rawText.length > 0) verify = true
      }
    }

    if (verify && !wokenSessionId && (!tabName || !tabCwd)) {
      adapter.closeSocket()
      consola.error('--verify needs a named tab: it reads the target session\'s transcript, and a bare block has no session to read.')
      process.exit(1)
    }

    if (waitForPrompt) {
      const deadline = Date.now() + waitTimeoutSec * 1000
      let ready = false
      while (Date.now() < deadline) {
        // 20 rows, not 8: Claude renders notices (`Restart to update`) BELOW
        // the input line, and a short window plus a last-line-only test is
        // what made this time out against tabs that were ready.
        if (promptIsReady(agent.engine === 'codex' ? await readTab(adapter, blockId, 60) : adapter.scrollback(blockId, 20))) { ready = true; break }
        await new Promise((r) => setTimeout(r, 250))
      }
      if (!ready) {
        adapter.closeSocket()
        consola.error(`Timed out after ${waitTimeoutSec}s waiting for a ready prompt in ${blockId.slice(0, 8)}`)
        process.exit(1)
      }
    }

    // Shown in every refusal below. The tab's name, not just its id, because
    // the refusal is often read by an agent that addressed the tab by name.
    const who = tabName ? `"${tabName}" (${blockId.slice(0, 8)})` : blockId.slice(0, 8)

    // Don't type into someone's unsent draft. The text would land at the end of
    // it and Enter would submit both — and a retry's Ctrl-U would wipe the
    // draft. `--submit` is exempt: submitting what is parked is its job.
    //
    // Whether the box was seen EMPTY is kept: only then is everything in it
    // after typing ours, and safe to take back if it can't be submitted.
    let boxWasEmpty = false
    if (rawText.length > 0 && !allowDraft) {
      const guard = await waitOutDraft(adapter, blockId, {
        totalMs: draftWaitSec * 1000,
        onWaiting: (text, totalMs) => consola.info(
          `${blockId.slice(0, 8)} has an unsent draft in its input box (${draftPreview(text)}) — waiting up to ${Math.round(totalMs / 1000)}s for it to clear…`,
        ),
      })
      if (!guard.ok) {
        adapter.closeSocket()
        consola.error(
          `NOT SENT to ${who}: its input box still holds an unsent draft (${draftPreview(guard.text)}) after ${Math.round(guard.waitedMs / 1000)}s, and typing would append to it and submit both. ` +
          `Send again once it is sent or cleared, wait longer with --draft-wait <sec>, or pass --allow-draft to type into it anyway.`,
        )
        process.exit(1)
      }
      boxWasEmpty = guard.state.state === 'empty'
    }

    // Refuse to push a large payload into a tab with a turn in flight. This is
    // one of the two ways a send gets clipped, and unlike the other it is
    // knowable beforehand.
    if (!force && rawText.length > 0) {
      const status = classifyTerminalBuffer(agent.engine === 'codex' ? await readTab(adapter, blockId, 200) : adapter.scrollback(blockId, 200))
      if (status === 'active') {
        if (rawText.length > CLIP_RISK_BYTES) {
          adapter.closeSocket()
          consola.error(
            `${blockId.slice(0, 8)} has a turn in flight, and ${rawText.length} bytes sent into a busy input handler is how text gets silently clipped. ` +
            `Wait for it to finish, hand it a file with \`--path\` (no truncation surface), or pass --force if you accept the risk.`,
          )
          process.exit(1)
        }
        consola.warn(`${blockId.slice(0, 8)} has a turn in flight — sending anyway, as this is short enough to be a reply rather than a brief.`)
      }
    }

    const verifyBody = verify && sendEnter && rawText.length > 0
    if (verifyBody && agent.engine === 'unknown') { consola.error('Cannot verify an unknown engine; no transcript was selected by name.'); process.exit(1) }
    if (verifyBody && agent.engine === 'codex' && !codexSessionId) { consola.error('Cannot verify an unresolved Codex session; wait for its session ID and retry.'); process.exit(1) }
    const codexBaseline = verifyBody && codexSessionId ? codexUserMessages(codexSessionId).length : 0

    // Send the body — confirming it actually landed and re-sending if not, since
    // text sent into a not-yet-ready input handler can be silently lost, front
    // first, or arrive as a fraction of itself behind a paste chip that looks
    // identical to a complete one (see sendTextWithConfirmation) — then the
    // submit Enter as a SEPARATE event. A Claude TUI treats a "text + \r" burst
    // as one paste and absorbs the \r as a newline in the input box instead of
    // submitting; a lone \r a beat later lands as a real Enter keypress.
    // (Harmless for a plain shell — same as typing then pressing return.)
    let landed = true
    let confirmed = false
    let unchecked = skipConfirm
    let detail = 'not checked (--no-confirm)'

    // The backend's own delivery, when it has one for this tab (Orca, for a pane
    // it knows runs an agent): it bracket-pastes the text and reports whether
    // the turn started, which is the question the fingerprint loop below and
    // submitAndConfirm only answer indirectly. `null` means it typed nothing
    // and the keystroke path runs as before.
    let native: PromptDelivery | null = null
    if (rawText.length > 0 && sendEnter && !skipConfirm && adapter.submitPrompt) {
      native = await adapter.submitPrompt(blockId, rawText)
      if (native && !native.accepted) {
        adapter.closeSocket()
        consola.error(`NOT SENT to ${who}: ${native.detail}`)
        process.exit(1)
      }
      if (native) {
        confirmed = native.observed && native.submitted
        unchecked = !native.observed
        detail = native.detail
      }
    }

    if (rawText.length > 0 && !native) {
      if (skipConfirm) {
        await adapter.sendInput(blockId, rawText)
      } else {
        const result = await sendTextWithConfirmation(adapter, blockId, rawText)
        landed = result.landed
        confirmed = result.confirmed
        unchecked = !!result.unchecked
        detail = result.detail
      }
    }

    // A body that did not land must NOT be submitted. Pressing Enter now would
    // send whatever fraction arrived as though it were the whole message, and a
    // truncated brief reads as a complete one to whoever receives it — which is
    // exactly the failure being fixed, with the retry moved one step later.
    //
    // Nor may it be LEFT there, when the box was empty before this send typed:
    // text abandoned in a box is indistinguishable from someone's draft, and
    // every later send to the tab refuses on it (see takeBack).
    if (!landed) {
      const fate = await takeBack(adapter, blockId, boxWasEmpty)
      adapter.closeSocket()
      consola.error(
        `NOT SENT to ${who}: delivery could not be confirmed (${detail}), so it was not submitted — a partial message looks like a whole one. ${fate} ` +
        `For anything large, \`cctabs send ${query} --path <file>\` avoids the prompt line entirely.`,
      )
      process.exit(1)
    }

    // The submit. Checked, not assumed: an Enter can be swallowed, and a send
    // that typed its text, lost its Enter and printed ✔ is how one tab's
    // message came to block another tab's input box for hours (2026-10-17).
    let submitUnchecked = false
    if (native && native.observed && !native.submitted) {
      // Accepted, watched, and no turn started within the wait: the text may be
      // sitting in the box. Say so rather than print a success.
      adapter.closeSocket()
      consola.error(`${who}: the text was accepted but Orca saw no turn start (${native.detail}). Check the tab before re-sending — it may be in the input box.`)
      process.exit(1)
    }
    if (sendEnter && !native) {
      // 350ms, not 200: Codex swallows an Enter that follows the text by less
      // than ~300ms (measured by codex-support, 2026-10-15). Claude is unaffected.
      if (rawText.length > 0) await new Promise((r) => setTimeout(r, 350))
      if (skipConfirm) {
        const resp = await adapter.sendInput(blockId, '\r')
        if (resp && (resp as Record<string, unknown>).error) {
          adapter.closeSocket()
          consola.error(`NOT SENT to ${who}: Enter could not be delivered: ${String((resp as Record<string, unknown>).error)}`)
          process.exit(1)
        }
      } else {
        const submit = await submitAndConfirm(adapter, blockId)
        if (!submit.submitted) {
          const fate = rawText.length > 0
            ? await takeBack(adapter, blockId, boxWasEmpty)
            : 'What was parked in the box is still there.'
          adapter.closeSocket()
          consola.error(
            `NOT SENT to ${who}: the text was typed, but ${submit.enters} Enter presses did not submit it (${draftPreview(submit.text)} is still in its input box). ${fate}`,
          )
          process.exit(1)
        }
        submitUnchecked = !submit.checked
        if (submit.enters > 1) detail = `${detail}; Enter took ${submit.enters} presses`
      }
    }
    adapter.closeSocket()

    const preview = rawText.slice(0, 80).replace(/\n/g, '↵').replace(/\t/g, '→')
    const label = rawText.length > 0 ? `${JSON.stringify(preview)}${rawText.length > 80 ? '…' : ''}${sendEnter ? ' ⏎' : ''}` : '⏎'

    // --verify: ask the RECEIVING session what it got. The screen cannot answer
    // this for a collapsed paste (see paste-confirm.ts), and the transcript can
    // — it records the user message as received, so the payload's front and
    // tail are checkable against ground truth.
    if (verify && rawText.length > 0 && sendEnter) {
      // The running Claude's own session, for a tab the title search can't
      // place (renamed after Claude started). Asked once: it doesn't change.
      const liveId = wokenSessionId ?? (targetTabId && !codexSessionId ? liveTabSession(targetTabId, procTabsOf(tabsById, tabNames), readProcessTable())?.id : undefined)
      const outcome = await verifyDelivered(tabName ?? query, tabCwd ?? '', rawText, verifyTimeoutSec, wokenSessionId, codexSessionId, codexBaseline, liveId)
      if (!outcome.delivered) {
        consola.error(`Sent to ${blockId.slice(0, 8)}, but delivery does NOT check out: ${outcome.detail}`)
        process.exit(1)
      }
      consola.success(`Sent to ${blockId.slice(0, 8)} and verified: ${outcome.detail}`)
      return
    }
    if (verify && rawText.length > 0 && !sendEnter) {
      consola.warn('--verify has nothing to check without a submit: the message is only recorded once the turn starts.')
    }

    // "Sent", "landed", and "verified to have arrived whole" are three
    // different claims. They used to be one ✔ line, which is how a partial
    // delivery came to look like a success.
    if (rawText.length === 0) {
      // Named, not shown as an empty preview. An empty preview after a ✔ was
      // the tell that a ~900-byte payload had been eaten by the arg parser, so
      // that shape must never appear for anything but a deliberate bare Enter.
      consola.success(`Submitted Enter only (no body) to ${blockId.slice(0, 8)}`)
    } else if (unchecked) {
      consola.info(`Sent to ${blockId.slice(0, 8)} (unconfirmed — ${detail}): ${label}`)
    } else if (submitUnchecked && sendEnter) {
      consola.info(`Sent to ${blockId.slice(0, 8)} (submit unconfirmed — the input box could not be read after Enter): ${label}`)
    } else if (!confirmed) {
      consola.warn(`Sent to ${blockId.slice(0, 8)} — arrived, but completeness UNVERIFIED: ${detail}. ${label}`)
    } else if (native) {
      consola.success(`Sent to ${blockId.slice(0, 8)} (${native.detail}): ${label}`)
    } else {
      consola.success(`Sent to ${blockId.slice(0, 8)}: ${label}`)
    }
  },
})

/**
 * Take back text this send typed and could not submit, and say what became of
 * it, as the tail of the refusal message.
 *
 * Leaving it was the old behaviour ("left in the box for you to inspect"), and
 * it is a trap in a fleet: the next agent to send there finds what looks like
 * a human's half-written draft, and refuses — correctly, by its lights — for
 * as long as the text sits there. Only cleared when the box was seen empty
 * before typing; otherwise someone's draft is in there too, and it stays.
 */
async function takeBack(adapter: Parameters<typeof clearOwnText>[0], blockId: string, boxWasEmpty: boolean): Promise<string> {
  if (!boxWasEmpty) return 'The text was left in the input box, which also held text before this send (ctrl+u in the tab clears it).'
  return (await clearOwnText(adapter, blockId))
    ? 'It was cleared from the input box, so it is not left there looking like a draft. Send again.'
    : 'Clearing it from the input box failed too, so it is still there: clear it in the tab (ctrl+u) before sending again.'
}

/**
 * Poll the target's transcript until it records the message, then compare.
 *
 * Everything here retries until the deadline, including finding the session.
 * Resolving it once up front was a real defect: a freshly spawned tab has no
 * transcript on disk for a second or two, so `--verify` failed instantly with
 * "no session resolved for tab" against a tab that was perfectly fine and about
 * to record the message. The title index is dropped each round for the same
 * reason — it is cached per process, and the session we are waiting for is
 * precisely the one that appears after the cache was built.
 *
 * A timeout is reported as a failed verification rather than a pass, because
 * "I could not check" must not read as "it arrived".
 */
async function verifyDelivered(
  tabName: string,
  tabCwd: string,
  payload: string,
  timeoutSec: number,
  /** Known session id (a woken suspended tab) — skips the by-title lookup. */
  knownSessionId?: string,
  codexSessionId?: string,
  codexBaseline = 0,
  /** The running Claude's session, used when the by-title lookup finds none. */
  liveSessionId?: string,
): Promise<{ delivered: boolean; detail: string }> {
  const deadline = Date.now() + timeoutSec * 1000
  let last = judgeDelivery(payload, null)
  let sawSession = false

  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 1000))

    if (codexSessionId) {
      sawSession = true
      try { last = judgeDelivery(payload, codexUserMessages(codexSessionId).slice(codexBaseline)) } catch { continue }
      if (last.delivered) return last
      continue
    }

    resetTitleIndexCache()
    const byTitle = knownSessionId ? null : resolveTabSession(tabCwd, tabName)
    const session = knownSessionId ? { id: knownSessionId } : byTitle ?? (liveSessionId ? { id: liveSessionId } : null)
    if (!session) continue
    sawSession = true

    const located = locateTranscriptFile(session.id)
    if (!located) continue

    let messages: string[]
    try {
      messages = readUserMessages(located.file)
    } catch {
      // A transcript being appended to mid-read; try again.
      continue
    }
    last = judgeDelivery(payload, messages)
    if (last.delivered) return last
  }

  if (!sawSession) {
    return {
      delivered: false,
      detail: `no session for tab "${tabName}" in ${tabCwd} appeared within ${timeoutSec}s, so there was no transcript to check`,
    }
  }
  return last
}

// Re-exported so `send`'s own tests and callers keep one import site for the
// handoff contract, which now lives in core/ because `new --path` shares it.
export { buildPathHandoff }
