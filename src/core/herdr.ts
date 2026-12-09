import { execFile, spawnSync } from 'child_process'
import { mkdtempSync, realpathSync, writeFileSync } from 'fs'
import { tmpdir } from 'os'
import { basename, join } from 'path'
import type { AllData, Block, SessionStatus, Workspace, WorkspaceData } from '../types/index.js'
import type { PromptDelivery, TerminalAdapter } from './adapter.js'
import { readInputDraft, type DraftState, type ScreenRow } from './input-draft.js'
import { classifyTerminalBuffer } from './session-status.js'
import { shellQuoteArg } from './shell.js'
import { pathKey } from './orca.js'
import { matchTabsByName, normalizeTabName, type TabMatchOptions } from './tab-match.js'
import { walkAncestorPids } from './tabby.js'
import { pidAlive } from './tab-exit.js'

/**
 * cctabs adapter for Herdr (https://herdr.dev), the terminal multiplexer for
 * coding agents, driven through its own `herdr` CLI. Nothing of ours runs
 * inside Herdr.
 *
 * Model mapping:
 *   - a cctabs block/tab is one Herdr PANE, addressed by its terminal id
 *     (`term_…`, minus the prefix). Herdr's pane ids (`w1:p2`) change when a
 *     pane moves to another workspace; the terminal id does not.
 *   - a pane's name is its tab's label, or the pane's own label in a split tab.
 *   - a cctabs workspace is a Herdr workspace.
 *
 * Which Herdr server: the one `herdr` itself picks — inside a Herdr pane that
 * is the pane's own (HERDR_SESSION / HERDR_SOCKET_PATH, which Herdr exports),
 * outside the default session, or the named one in HERDR_SESSION.
 *
 * Where Herdr knows more than the screen, it is asked: the shell pid from
 * `pane process-info`, busy/idle from Herdr's own agent detection, prompts
 * through `agent prompt` (bracketed paste + Enter, and it says whether the
 * agent started working). Its screen read keeps SGR attributes
 * (`--format ansi`), so Claude's dim prompt suggestion is told from a typed
 * draft exactly as in Tabby.
 */

export class HerdrCommandError extends Error {
  constructor(public what: string, public code: string | undefined, reason: string) {
    super(`${what}: ${reason}`)
    this.name = 'HerdrCommandError'
  }
}

/** Parse a `herdr` JSON reply (`{id, result}` or `{id, error}`). */
export function parseReply<T>(what: string, stdout: string, stderr = '', exit: number | null = 0): T {
  for (const text of [stdout, stderr]) {
    const t = text.trim()
    if (!t.startsWith('{')) continue
    let r: { result?: T; error?: { code?: string; message?: string } }
    try {
      r = JSON.parse(t)
    } catch {
      continue
    }
    if (r.error) throw new HerdrCommandError(what, r.error.code, r.error.message ?? r.error.code ?? 'failed')
    if ('result' in r) return r.result as T
  }
  const reason = (stderr || stdout).trim().split('\n').slice(0, 3).join(' ') || `herdr exited ${exit}`
  throw new HerdrCommandError(what, undefined, reason)
}

/** The `herdr` to run: CCTABS_HERDR_BIN, else the one Herdr names in its panes, else PATH. */
export function herdrBin(env: Record<string, string | undefined> = process.env): string {
  return env.CCTABS_HERDR_BIN || env.HERDR_BIN_PATH || 'herdr'
}

const TIMEOUT_MS = 60_000

function run(args: string[], timeoutMs: number): { stdout: string; stderr: string; status: number | null; error?: Error } {
  const r = spawnSync(herdrBin(), args, { encoding: 'utf-8', timeout: timeoutMs, maxBuffer: 64 * 1024 * 1024 })
  return { stdout: r.stdout ?? '', stderr: r.stderr ?? '', status: r.status, error: r.error }
}

function herdrSync<T>(what: string, args: string[], timeoutMs = TIMEOUT_MS): T {
  const r = run(args, timeoutMs)
  if (r.error) throw new HerdrCommandError(what, undefined, r.error.message)
  return parseReply<T>(what, r.stdout, r.stderr, r.status)
}

function herdrAsync<T>(what: string, args: string[], timeoutMs = TIMEOUT_MS): Promise<T> {
  return new Promise((resolve, reject) => {
    execFile(herdrBin(), args, { encoding: 'utf-8', timeout: timeoutMs, maxBuffer: 64 * 1024 * 1024 }, (err, stdout, stderr) => {
      try {
        resolve(parseReply<T>(what, stdout ?? '', stderr ?? '', err ? (err as { code?: number }).code ?? 1 : 0))
      } catch (e) {
        reject(e)
      }
    })
  })
}

/** A command that prints nothing on success (`pane run`, `pane send-text`). */
function herdrQuietAsync(what: string, args: string[], timeoutMs = TIMEOUT_MS): Promise<void> {
  return new Promise((resolve, reject) => {
    execFile(herdrBin(), args, { encoding: 'utf-8', timeout: timeoutMs }, (err, stdout, stderr) => {
      if (!err) { resolve(); return }
      try {
        parseReply(what, stdout ?? '', stderr ?? '', (err as { code?: number }).code ?? 1)
        reject(new HerdrCommandError(what, undefined, (err as Error).message))
      } catch (e) {
        reject(e)
      }
    })
  })
}

/** `pane read` answers in plain text, not JSON. */
function herdrText(what: string, args: string[], timeoutMs = 15_000): string {
  const r = run(args, timeoutMs)
  if (r.error) throw new HerdrCommandError(what, undefined, r.error.message)
  if (r.status !== 0) parseReply(what, r.stdout, r.stderr, r.status) // throws with Herdr's own error
  return r.stdout
}

/** True when a Herdr server answers for this environment. Cheap enough for detection fallbacks. */
export function herdrServerResponds(): boolean {
  try {
    herdrSync('Checking Herdr', ['workspace', 'list'], 5000)
    return true
  } catch {
    return false
  }
}

// ---- wire shapes (only the fields cctabs reads) ----

export interface HerdrPane {
  pane_id: string
  tab_id: string
  workspace_id: string
  terminal_id: string
  cwd?: string
  foreground_cwd?: string
  agent_status?: string
  label?: string
  focused?: boolean
}

export interface HerdrTab {
  tab_id: string
  workspace_id: string
  label?: string
  pane_count?: number
}

export interface HerdrWorkspace {
  workspace_id: string
  label?: string
}

interface HerdrAgent {
  pane_id: string
  terminal_id?: string
  agent?: string
  agent_status?: string
}

// ---- pure helpers (unit-tested) ----

/** cctabs ids are the terminal id without `term_`, so short ids stay distinct. */
export function blockIdOf(terminalId: string): string {
  return terminalId.replace(/^term_/, '')
}
export function terminalIdOf(blockId: string): string {
  return blockId.startsWith('term_') ? blockId : `term_${blockId}`
}

/**
 * One row of a `pane read --format ansi` screen as text plus its dim ranges,
 * the shape readInputDraft takes. Only SGR 2 (dim, faint) and what ends it
 * (22, 0, a bare `m`) matter; every other escape is dropped. Pure.
 */
export function rowFromAnsi(line: string): ScreenRow {
  let text = ''
  const dim: Array<[number, number]> = []
  let dimFrom = -1
  let i = 0
  const setDim = (on: boolean): void => {
    if (on && dimFrom < 0) dimFrom = text.length
    if (!on && dimFrom >= 0) { if (text.length > dimFrom) dim.push([dimFrom, text.length]); dimFrom = -1 }
  }
  while (i < line.length) {
    const c = line[i]
    if (c === '\x1b') {
      const next = line[i + 1]
      if (next === '[') {
        // CSI: parameters, then one final byte in @-~
        let j = i + 2
        while (j < line.length && !/[@-~]/.test(line[j])) j++
        if (line[j] === 'm') {
          const params = line.slice(i + 2, j).split(';')
          // Walk the list, skipping the arguments of 38/48/58 colours.
          for (let k = 0; k < params.length; k++) {
            const p = params[k] === '' ? 0 : Number(params[k])
            if (p === 38 || p === 48 || p === 58) { k += params[k + 1] === '5' ? 2 : params[k + 1] === '2' ? 4 : 0; continue }
            if (p === 0 || p === 22) setDim(false)
            else if (p === 2) setDim(true)
          }
        }
        i = j + 1
        continue
      }
      if (next === ']') {
        // OSC: up to BEL or ST
        let j = i + 2
        while (j < line.length && line[j] !== '\x07' && !(line[j] === '\x1b' && line[j + 1] === '\\')) j++
        i = line[j] === '\x07' ? j + 1 : j + 2
        continue
      }
      i += 2
      continue
    }
    if (c === '\r') { i++; continue }
    text += c
    i++
  }
  setDim(false)
  return { text, dim }
}

/** A whole ANSI screen as rows. Pure. */
export function rowsFromAnsi(screen: string): ScreenRow[] {
  const lines = screen.replace(/\n$/, '').split('\n')
  return lines.map(rowFromAnsi)
}

/** Herdr's agent status as a cctabs status; `null` when the buffer should decide. */
export function statusFromAgentStatus(s: string | undefined): SessionStatus | null {
  if (s === 'working') return 'active'
  if (s === 'idle' || s === 'done' || s === 'blocked') return 'idle'
  return null
}

/**
 * Names for every pane. A pane alone in its tab is called by the tab's label
 * (what the tab bar shows, and what `tab rename` sets). In a split tab the
 * panes share that label, so a pane's own label (`pane rename`) names it when
 * it has one, and the rest get their short id after the tab's label. A tab
 * Herdr numbered itself (label = its number) counts as unnamed.
 */
export function paneNames(panes: HerdrPane[], tabs: HerdrTab[]): Map<string, string> {
  const out = new Map<string, string>()
  const tabById = new Map(tabs.map((t) => [t.tab_id, t]))
  const byTab = new Map<string, HerdrPane[]>()
  for (const p of panes) byTab.set(p.tab_id, [...(byTab.get(p.tab_id) ?? []), p])
  for (const [tabId, group] of byTab) {
    const label = normalizeTabName(tabById.get(tabId)?.label ?? '')
    for (const p of group) {
      const id = blockIdOf(p.terminal_id)
      const own = normalizeTabName(p.label ?? '')
      if (group.length === 1) out.set(id, label || id.slice(0, 8))
      else out.set(id, own || (label ? `${label} [${id.slice(0, 8)}]` : id.slice(0, 8)))
    }
  }
  return out
}

/** The Herdr workspace whose panes sit deepest at or above `dir`. Pure. */
export function workspaceForDir(dir: string, panes: HerdrPane[], platform: NodeJS.Platform = process.platform): string | null {
  // On Windows Herdr reports `C:\Users\…`; compare in pathKey's form there.
  const d = pathKey(dir, platform)
  let best: string | null = null
  let bestLen = -1
  for (const p of panes) {
    if (!p.cwd) continue
    const c = pathKey(p.cwd, platform)
    if (!c) continue
    if ((d === c || d.startsWith(c.endsWith('/') ? c : c + '/')) && c.length > bestLen) { best = p.workspace_id; bestLen = c.length }
  }
  return best
}

/** A launch body longer than this goes into a script (see herdrLaunchLine). */
export const HERDR_INLINE_MAX = 600

/**
 * What to run in a new Herdr pane to launch `command args` in `cwd`. Pure.
 * `cd <dir> && exec <argv>`, so the pane's shell becomes the launch, as in a
 * Tabby tab. `pane run` refuses a line longer than the terminal's canonical
 * input limit (macOS: 1024 bytes), so a long `-c` body goes into a script the
 * line sources; a leading `true <marker>;` stays on the command line, which is
 * how the process table recognises a suspended placeholder.
 */
export function herdrLaunchLine(
  cwd: string,
  command: string,
  args: string[],
  writeScript?: (body: string) => string,
  platform: NodeJS.Platform = process.platform,
): string {
  if (platform === 'win32') return herdrWindowsLaunchLine(cwd, command, args, writeScript)
  if (writeScript && args.length === 4 && args[2] === '-c' && args[3].length > HERDR_INLINE_MAX) {
    const body = args[3]
    const m = /^(true [^;']*;\s*)/.exec(body)
    const marker = m ? m[1] : ''
    const file = writeScript(body.slice(marker.length))
    return `cd ${shellQuoteArg(cwd)} && exec ${[command, ...args.slice(0, 3), `${marker}. ${shellQuoteArg(file)}`].map(shellQuoteArg).join(' ')}`
  }
  return `cd ${shellQuoteArg(cwd)} && exec ${[command, ...args].map(shellQuoteArg).join(' ')}`
}

/** PowerShell's literal string: single quotes, an inner one doubled. */
export function psQuote(arg: string): string {
  return `'${arg.replace(/'/g, "''")}'`
}

/**
 * One argument as the Microsoft C runtime reads a command line back into argv
 * (what Git Bash and Node do): quoted when it has a space, tab or quote, a
 * quote escaped with a backslash, and backslashes doubled only before a quote.
 */
export function msvcrtQuote(arg: string): string {
  if (arg !== '' && !/[\s"]/.test(arg)) return arg
  return `"${arg.replace(/(\\*)"/g, '$1$1\\"').replace(/(\\+)$/, '$1$1')}"`
}

/**
 * The launch line for a Herdr pane on Windows, where panes run PowerShell
 * (`pwsh` when installed, else Windows PowerShell 5.1; Herdr 0.9.5): `cd … &&
 * exec …` means nothing there. `Set-Location` then the call operator with
 * `--%`, PowerShell's stop-parsing token, so the rest of the line reaches the
 * program as written: Windows PowerShell 5.1 strips the double quotes from a
 * native program's arguments otherwise. Git Bash gets its argv MSVCRT-quoted
 * (every `-c` body in a script, the suspended marker kept on the line);
 * cmd.exe gets `/k <body>` raw, as it reads its own command line. No
 * `exec`: the program runs as the pane shell's child, which the ancestor walk
 * that finds a tab's pane already allows for.
 */
export function herdrWindowsLaunchLine(cwd: string, command: string, args: string[], writeScript?: (body: string) => string): string {
  const head = `Set-Location -LiteralPath ${psQuote(cwd)}; & ${psQuote(command)} --%`
  if (/(^|[\\/])bash(\.exe)?$/i.test(command)) {
    let argv = args
    // Every `-c` body goes into a script, not only a long one: PowerShell 7
    // hands an escaped inner quote (`\"`) to Git Bash differently from 5.1, and
    // Git Bash then reads an unfinished string (measured on windows-latest,
    // pwsh 7.4, Herdr 0.9.5). The line left has no inner double quote.
    if (writeScript && args.length === 4 && args[2] === '-c') {
      const body = args[3]
      const m = /^(true [^;'"]*;\s*)/.exec(body)
      const marker = m ? m[1] : ''
      const file = writeScript(body.slice(marker.length)).replace(/\\/g, '/')
      argv = [...args.slice(0, 3), `${marker}. ${shellQuoteArg(file)}`]
    }
    return `${head} ${argv.map(msvcrtQuote).join(' ')}`
  }
  return `${head} ${args.join(' ')}`
}

/** A script for one launch body, in the temp folder, that deletes itself as it starts. */
function writeLaunchScript(body: string): string {
  const dir = mkdtempSync(join(tmpdir(), 'cctabs-launch-'))
  const file = join(dir, 'launch.sh')
  // Git Bash reads the folder with forward slashes (C:/Users/…/Temp/…).
  writeFileSync(file, `rm -rf ${shellQuoteArg(dir.replace(/\\/g, '/'))}\n${body}\n`)
  return file
}

/**
 * What `agent prompt --wait --timeout` said, as a PromptDelivery. Herdr waits
 * up to five seconds for the agent to start working and answers
 * `agent_prompt_stalled` when it doesn't; a timeout after that means it was
 * working. Pure.
 */
export function deliveryFromPrompt(outcome: { ok: true } | { ok: false; code?: string; message: string }): PromptDelivery {
  if (outcome.ok) return { accepted: true, submitted: true, observed: true, detail: 'Herdr: turn started' }
  if (outcome.code === 'timeout') return { accepted: true, submitted: true, observed: true, detail: 'Herdr: turn started (still working)' }
  if (outcome.code === 'agent_prompt_stalled') return { accepted: true, submitted: false, observed: true, detail: 'Herdr: no turn started' }
  return { accepted: false, submitted: false, observed: true, detail: `Herdr: ${outcome.code ?? 'error'} (${outcome.message})` }
}

// ---- the adapter ----

export class HerdrAdapter implements TerminalAdapter {
  private lastPanes: HerdrPane[] = []
  private lastTabs: HerdrTab[] = []
  /** terminal id → shell pid. A shell's pid survives its execs, so this never goes stale. */
  private pidByTerminal = new Map<string, number>()
  private agents: { at: number; byTerminal: Map<string, HerdrAgent> } | null = null
  private selfId: string | null = null

  private panes(): HerdrPane[] {
    const r = herdrSync<{ panes: HerdrPane[] }>('Reading Herdr panes', ['pane', 'list'])
    if (!Array.isArray(r?.panes)) throw new HerdrCommandError('Reading Herdr panes', undefined, 'the answer has no `panes` list')
    this.lastPanes = r.panes
    try {
      this.lastTabs = herdrSync<{ tabs: HerdrTab[] }>('Reading Herdr tabs', ['tab', 'list']).tabs ?? []
    } catch {
      this.lastTabs = []
    }
    for (const p of r.panes) {
      if (this.pidByTerminal.has(p.terminal_id)) continue
      try {
        const info = herdrSync<{ process_info: { shell_pid?: number } }>('Reading a Herdr pane', ['pane', 'process-info', '--pane', p.pane_id], 10_000)
        if (typeof info.process_info?.shell_pid === 'number') this.pidByTerminal.set(p.terminal_id, info.process_info.shell_pid)
      } catch {
        // without a pid cctabs falls back to argv matching
      }
    }
    return r.panes
  }

  private paneOf(blockId: string): HerdrPane | undefined {
    const tid = terminalIdOf(blockId)
    return this.lastPanes.find((p) => p.terminal_id === tid) ?? this.panes().find((p) => p.terminal_id === tid)
  }

  private paneIdOf(blockId: string): string {
    const p = this.paneOf(blockId)
    if (!p) throw new HerdrCommandError('Finding a Herdr pane', 'not_found', `no pane has terminal ${terminalIdOf(blockId)}`)
    return p.pane_id
  }

  private toBlocks(panes: HerdrPane[]): Block[] {
    return panes
      .filter((p) => { const pid = this.pidByTerminal.get(p.terminal_id); return pid === undefined || pidAlive(pid) })
      .map((p) => {
        const pid = this.pidByTerminal.get(p.terminal_id)
        const meta: Record<string, string> = { 'herdr:paneId': p.pane_id, 'herdr:tabId': p.tab_id }
        if (p.foreground_cwd || p.cwd) meta['cmd:cwd'] = (p.foreground_cwd || p.cwd) as string
        const id = blockIdOf(p.terminal_id)
        return { blockid: id, tabid: id, view: 'term', meta, pid, shellPid: pid }
      })
  }

  closeSocket(): void {}

  blocksList(): Block[] {
    return this.toBlocks(this.panes())
  }

  private readScreen(blockId: string, ansi: boolean): string {
    return herdrText('Reading a Herdr pane', ['pane', 'read', this.paneIdOf(blockId), '--source', 'visible', ...(ansi ? ['--format', 'ansi'] : [])])
  }

  scrollback(blockId: string, lastN = 50): string {
    try {
      const out = herdrText('Reading a Herdr pane', ['pane', 'read', this.paneIdOf(blockId), '--source', 'recent', '--lines', String(lastN)])
      const rows = out.replace(/\n$/, '').split('\n')
      while (rows.length && !rows[rows.length - 1].trim()) rows.pop()
      return rows.slice(-lastN).join('\n')
    } catch {
      return ''
    }
  }

  async confirmScrollbackEmpty(blockId: string, attempts = 3, intervalMs = 500): Promise<boolean> {
    for (let i = 0; i < attempts; i++) {
      if (this.scrollback(blockId, 10).trim()) return false
      if (i < attempts - 1) await sleep(intervalMs)
    }
    return true
  }

  private agentOf(blockId: string): HerdrAgent | undefined {
    if (!this.agents || Date.now() - this.agents.at > 2000) {
      const byTerminal = new Map<string, HerdrAgent>()
      try {
        for (const a of herdrSync<{ agents: HerdrAgent[] }>('Reading Herdr agents', ['agent', 'list']).agents ?? []) {
          if (a.terminal_id) byTerminal.set(a.terminal_id, a)
        }
      } catch {
        // fall back to the buffer
      }
      this.agents = { at: Date.now(), byTerminal }
    }
    return this.agents.byTerminal.get(terminalIdOf(blockId))
  }

  detectSessionStatus(blockId: string): SessionStatus {
    const buffer = classifyTerminalBuffer(this.scrollback(blockId, 200))
    const native = statusFromAgentStatus(this.agentOf(blockId)?.agent_status)
    if (native === null || buffer === 'terminal' || buffer === 'unreadable' || buffer === 'suspended') return buffer
    return native
  }

  deleteBlock(blockId: string): void {
    const p = this.paneOf(blockId)
    if (!p) return
    const alone = this.lastPanes.filter((x) => x.tab_id === p.tab_id).length <= 1
    try {
      herdrSync('Closing a Herdr pane', alone ? ['tab', 'close', p.tab_id] : ['pane', 'close', p.pane_id])
    } catch (err) {
      if (err instanceof HerdrCommandError && err.code && /not_found|unknown/.test(err.code)) return
      throw err
    }
  }

  async newTab(_focusWindowId?: string): Promise<boolean> {
    const ws = this.currentWorkspaceId()
    await herdrAsync('Opening a Herdr tab', ['tab', 'create', ...(ws ? ['--workspace', ws] : []), '--focus'])
    return true
  }

  async waitForNewBlock(beforeIds: Set<string>, timeoutMs = 15_000): Promise<{ blockId: string; tabId: string } | null> {
    const deadline = Date.now() + timeoutMs
    while (Date.now() < deadline) {
      await sleep(250)
      for (const b of this.blocksList()) if (!beforeIds.has(b.blockid)) return { blockId: b.blockid, tabId: b.tabid }
    }
    return null
  }

  async renameTab(tabId: string, name: string): Promise<void> {
    const p = this.paneOf(tabId)
    if (!p) throw new HerdrCommandError('Renaming a Herdr tab', 'not_found', `no pane has terminal ${terminalIdOf(tabId)}`)
    const split = this.lastPanes.filter((x) => x.tab_id === p.tab_id).length > 1
    await herdrAsync('Renaming a Herdr tab', split ? ['pane', 'rename', p.pane_id, name] : ['tab', 'rename', p.tab_id, name])
  }

  /**
   * The workspace a new tab for `dir` goes into: the one cctabs runs in, else
   * one already holding panes at or above `dir`, else a new one named after
   * the folder — whose own first tab then becomes the new tab, so it isn't
   * left beside it as an empty shell.
   */
  private workspaceFor(dir: string): { ws: string; fresh?: { tab: HerdrTab; pane: HerdrPane } } {
    const own = this.currentWorkspaceId()
    if (own) return { ws: own }
    const found = workspaceForDir(dir, this.lastPanes.length ? this.lastPanes : this.panes())
    if (found) return { ws: found }
    const r = herdrSync<{ workspace: HerdrWorkspace; tab: HerdrTab; root_pane: HerdrPane }>('Opening a Herdr workspace', ['workspace', 'create', '--cwd', dir, '--label', basename(dir) || dir, '--no-focus'])
    return { ws: r.workspace.workspace_id, fresh: r.tab && r.root_pane ? { tab: r.tab, pane: r.root_pane } : undefined }
  }

  async openTabDirect(opts: {
    cwd: string
    title: string
    command: string
    args: string[]
    afterActive?: boolean
    color?: string | null
    background?: boolean
  }): Promise<{ blockId: string; tabId: string }> {
    const cwd = realOr(opts.cwd)
    const { ws, fresh } = this.workspaceFor(cwd)
    let pane: HerdrPane
    if (fresh) {
      await herdrAsync('Naming a Herdr tab', ['tab', 'rename', fresh.tab.tab_id, opts.title])
      if (!opts.background) await herdrAsync('Switching Herdr tab', ['tab', 'focus', fresh.tab.tab_id]).catch(() => undefined)
      pane = fresh.pane
    } else {
      const r = await herdrAsync<{ tab: HerdrTab; root_pane: HerdrPane }>('Opening a Herdr tab', [
        'tab', 'create', '--workspace', ws, '--cwd', cwd, '--label', opts.title, opts.background ? '--no-focus' : '--focus',
      ])
      pane = r.root_pane
    }
    if (!pane?.terminal_id) throw new HerdrCommandError('Opening a Herdr tab', undefined, 'Herdr returned no pane')
    try {
      const info = herdrSync<{ process_info: { shell_pid?: number } }>('Reading a Herdr pane', ['pane', 'process-info', '--pane', pane.pane_id], 10_000)
      if (typeof info.process_info?.shell_pid === 'number') this.pidByTerminal.set(pane.terminal_id, info.process_info.shell_pid)
    } catch { /* found by argv instead */ }
    // The pane starts the user's shell; `exec` the launch from it, so the
    // shell process BECOMES the launch (see herdrLaunchLine).
    await herdrQuietAsync('Starting the tab', ['pane', 'run', pane.pane_id, herdrLaunchLine(cwd, opts.command, opts.args, writeLaunchScript)])
    return { blockId: blockIdOf(pane.terminal_id), tabId: blockIdOf(pane.terminal_id) }
  }

  async backendCapabilities(): Promise<string[]> {
    // No tab colours or tab reordering in Herdr's CLI.
    return ['stable-pid', 'screen', 'spawn-waits-for-pty', 'tab-focus', 'native-prompt']
  }

  async screenText(blockId: string): Promise<string | null> {
    try {
      return this.readScreen(blockId, false).replace(/\n$/, '')
    } catch {
      return null
    }
  }

  async inputDraft(blockId: string): Promise<DraftState> {
    try {
      return readInputDraft(rowsFromAnsi(this.readScreen(blockId, true)))
    } catch (err) {
      return { state: 'unknown', why: `could not read the screen: ${(err as Error).message}` }
    }
  }

  async submitPrompt(blockId: string, text: string, _opts: { waitSec?: number } = {}): Promise<PromptDelivery | null> {
    // Only for a pane Herdr recognises as an agent; anything else goes the
    // ordinary way (typed, then Enter).
    if (!this.agentOf(blockId)) return null
    const paneId = this.paneIdOf(blockId)
    try {
      // Herdr gives the agent five seconds to start working before it calls
      // the prompt stalled; a timeout just after that means it is working.
      await herdrAsync('Sending to a Herdr agent', ['agent', 'prompt', paneId, text, '--wait', '--timeout', '7000'], 30_000)
      return deliveryFromPrompt({ ok: true })
    } catch (err) {
      const e = err as HerdrCommandError
      return deliveryFromPrompt({ ok: false, code: e.code, message: e.message })
    }
  }

  async sendInput(blockId: string, text: string): Promise<unknown> {
    // Verbatim to the PTY: control bytes and `\r` pass through.
    return herdrQuietAsync('Sending to a Herdr pane', ['pane', 'send-text', this.paneIdOf(blockId), text])
  }

  /** Bring a pane's tab to the front. */
  async focus(blockId: string): Promise<void> {
    const p = this.paneOf(blockId)
    if (p) await herdrAsync('Switching Herdr tab', ['tab', 'focus', p.tab_id])
  }

  async getAllData(): Promise<AllData> {
    const panes = this.panes()
    const blocks = this.toBlocks(panes)
    const tabsById = new Map<string, Block[]>()
    const tabNames = new Map<string, string>()
    for (const b of blocks) tabsById.set(b.tabid, [b])
    for (const [id, name] of paneNames(panes, this.lastTabs)) if (tabsById.has(id)) tabNames.set(id, name)
    let wsLabels = new Map<string, string>()
    try {
      wsLabels = new Map((herdrSync<{ workspaces: HerdrWorkspace[] }>('Reading Herdr workspaces', ['workspace', 'list']).workspaces ?? []).map((w) => [w.workspace_id, w.label ?? w.workspace_id]))
    } catch { /* ids only */ }
    const byWs = new Map<string, WorkspaceData>()
    for (const p of panes) {
      const id = blockIdOf(p.terminal_id)
      if (!tabsById.has(id)) continue
      const ws = byWs.get(p.workspace_id) ?? { oid: p.workspace_id, name: wsLabels.get(p.workspace_id) ?? p.workspace_id, tabids: [] }
      ws.tabids.push(id)
      byWs.set(p.workspace_id, ws)
    }
    const workspaces: Workspace[] = [...byWs.values()].map((w) => ({ workspacedata: w, windowid: w.oid }))
    return { blocks, tabsById, workspaces, tabNames }
  }

  resolveTab(query: string, tabsById: Map<string, Block[]>, tabNames: Map<string, string>, opts?: TabMatchOptions): string[] {
    if (query === '.' || query === 'self') {
      const self = this.currentTabId()
      return self ? [self] : []
    }
    if (tabsById.has(query)) return [query]
    return matchTabsByName(query, [...tabsById.keys()], tabNames, opts)
  }

  resolveBlock(query: string, blocks: Block[]): Block[] {
    const q = blockIdOf(query)
    return blocks.filter((b) => b.blockid.startsWith(q))
  }

  resolveWorkspace(workspaces: Workspace[], query: string): Array<{ data: WorkspaceData; windowId: string }> {
    const q = query.toLowerCase()
    return workspaces
      .filter((w) => w.workspacedata.oid === query || w.workspacedata.name.toLowerCase() === q)
      .map((w) => ({ data: w.workspacedata, windowId: w.windowid }))
  }

  /**
   * The pane cctabs runs in: by pid first (the pane whose shell is one of our
   * ancestors), then HERDR_PANE_ID, which Herdr exports into every pane.
   */
  currentTabId(): string {
    if (this.selfId !== null) return this.selfId
    const ancestors = new Set(walkAncestorPids(process.pid))
    const blocks = this.blocksList()
    const byPid = blocks.find((b) => b.shellPid !== undefined && ancestors.has(b.shellPid))
    const envPane = process.env.HERDR_PANE_ID
    const byEnv = envPane ? this.lastPanes.find((p) => p.pane_id === envPane) : undefined
    this.selfId = byPid?.blockid ?? (byEnv ? blockIdOf(byEnv.terminal_id) : '')
    return this.selfId
  }

  currentBlockId(): string {
    return this.currentTabId()
  }

  currentWorkspaceId(): string {
    if (process.env.HERDR_ENV !== '1') return ''
    const self = this.currentTabId()
    return (self && this.paneOf(self)?.workspace_id) || process.env.HERDR_WORKSPACE_ID || ''
  }
}

function realOr(p: string): string {
  try {
    return realpathSync.native(p)
  } catch {
    return p
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms))
}
