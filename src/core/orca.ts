import { execFile, spawnSync } from 'child_process'
import { existsSync, mkdtempSync, realpathSync, writeFileSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import { consola } from 'consola'
import type { AllData, Block, SessionStatus, Workspace, WorkspaceData } from '../types/index.js'
import type { PromptDelivery, TerminalAdapter } from './adapter.js'
import { readInputDraft, type DraftState } from './input-draft.js'
import { classifyTerminalBuffer } from './session-status.js'
import { shellQuoteArg } from './shell.js'
import { matchTabsByName, normalizeTabName, type TabMatchOptions } from './tab-match.js'
import { walkAncestorPids } from './tabby.js'
import { pidAlive } from './tab-exit.js'

/**
 * cctabs adapter for Orca (https://onorca.dev), driven entirely through its own
 * `orca` CLI and the JSON envelope every command returns with `--json`. Nothing
 * of ours runs inside Orca: unlike Tabby there is no plugin to install, and no
 * capability here depends on one.
 *
 * Model mapping:
 *   - a cctabs block/tab is one Orca terminal PANE, addressed by its runtime
 *     handle (`term_…`). Orca tabs can be split, and each pane runs its own
 *     agent, so the pane is the unit a Claude session lives in.
 *   - a cctabs workspace is an Orca workspace (worktree or folder). Orca only
 *     opens terminals inside one, so a new tab goes into the workspace that
 *     contains its directory and `cd`s the rest of the way.
 *
 * Where Orca knows more than the screen does, it is asked instead:
 *   - the shell pid comes from `terminal create` / `diagnostics memory`, which
 *     is what makes `stable-pid` true here without any plugin;
 *   - session status comes from Orca's agent hooks (`worktree ps`), with the
 *     buffer heuristics only as a fallback;
 *   - a prompt is delivered with Orca's agent-aware `terminal send --enter`,
 *     which bracket-pastes it and reports whether the turn started;
 *   - "which tab am I in" is `ORCA_TERMINAL_HANDLE`, checked against our own
 *     ancestry so an inherited variable can't mislead.
 */

/** The `{ok, result, error}` envelope of `orca … --json`. */
interface Envelope<T> {
  ok: boolean
  result?: T
  error?: { code?: string; message?: string; data?: { nextSteps?: string[] } }
}

export class OrcaCommandError extends Error {
  constructor(public what: string, public code: string | undefined, reason: string) {
    super(`${what}: ${reason}`)
    this.name = 'OrcaCommandError'
  }
}

/** Parse an `orca --json` reply, throwing on `ok: false` or on no JSON at all. */
export function parseEnvelope<T>(what: string, stdout: string, stderr = '', exit: number | null = 0): T {
  let env: Envelope<T> | null = null
  try {
    env = JSON.parse(stdout) as Envelope<T>
  } catch {
    const reason = (stderr || stdout).trim().split('\n').slice(0, 3).join(' ') || `orca exited ${exit}`
    throw new OrcaCommandError(what, undefined, reason)
  }
  if (!env.ok) {
    const e = env.error ?? {}
    const next = e.data?.nextSteps?.[0]
    throw new OrcaCommandError(what, e.code, `${e.message ?? e.code ?? 'failed'}${next ? ` — ${next}` : ''}`)
  }
  return env.result as T
}

/**
 * The `orca` CLI to run. Read per call, so a test can point it elsewhere.
 *
 * PATH comes last, not first. Orca puts its CLI on PATH only inside its own
 * terminals (`ORCA_CLI_BIN_DIR` says where), so from anywhere else — an SSH
 * session, a script, the restart worker after Orca was relaunched — a bare
 * `orca` is not found; and on Linux a bare `orca` is as likely to be GNOME's
 * screen reader. The app's own copy is the one that talks to its runtime.
 */
export function orcaBinCandidates(env: Record<string, string | undefined>, platform: NodeJS.Platform): string[] {
  const exe = platform === 'win32' ? 'orca.exe' : 'orca'
  const sep = platform === 'win32' ? '\\' : '/'
  const out: string[] = []
  if (env.CCTABS_ORCA_BIN) out.push(env.CCTABS_ORCA_BIN)
  if (env.ORCA_CLI_BIN_DIR) out.push(`${env.ORCA_CLI_BIN_DIR.replace(/[\\/]+$/, '')}${sep}${exe}`)
  // Where the installers put it (Windows measured 2026-11-04, Orca 1.4.248, per-user NSIS install).
  if (platform === 'win32' && env.LOCALAPPDATA) out.push(`${env.LOCALAPPDATA}\\Programs\\orca\\resources\\bin\\orca.exe`)
  if (platform === 'darwin') out.push('/Applications/Orca.app/Contents/Resources/bin/orca')
  return out
}

let resolvedBin: { key: string; bin: string } | null = null
/** The `orca` this process runs (see orcaBinCandidates). */
export function orcaBinPath(): string {
  return orcaBin()
}
const orcaBin = (): string => {
  const key = `${process.env.CCTABS_ORCA_BIN}|${process.env.ORCA_CLI_BIN_DIR}`
  if (resolvedBin?.key === key) return resolvedBin.bin
  const found = orcaBinCandidates(process.env, process.platform).find((p, i) => i === 0 && process.env.CCTABS_ORCA_BIN ? true : existsSync(p))
  resolvedBin = { key, bin: found ?? 'orca' }
  return resolvedBin.bin
}
const TIMEOUT_MS = 60_000

function orcaSync<T>(what: string, args: string[], timeoutMs = TIMEOUT_MS): T {
  const r = spawnSync(orcaBin(), [...args, '--json'], { encoding: 'utf-8', timeout: timeoutMs, maxBuffer: 64 * 1024 * 1024 })
  if (r.error) throw new OrcaCommandError(what, undefined, (r.error as Error).message)
  return parseEnvelope<T>(what, r.stdout ?? '', r.stderr ?? '', r.status)
}

function orcaAsync<T>(what: string, args: string[], timeoutMs = TIMEOUT_MS): Promise<T> {
  return new Promise((resolve, reject) => {
    execFile(orcaBin(), [...args, '--json'], { encoding: 'utf-8', timeout: timeoutMs, maxBuffer: 64 * 1024 * 1024 }, (err, stdout, stderr) => {
      // A non-zero exit still prints the envelope, and its error is the useful one.
      try {
        resolve(parseEnvelope<T>(what, stdout ?? '', stderr ?? '', err ? (err as { code?: number }).code ?? 1 : 0))
      } catch (e) {
        reject(e)
      }
    })
  })
}

/** True when an Orca runtime answers on this machine. Cheap enough for detection fallbacks. */
export function orcaRuntimeResponds(): boolean {
  try {
    const r = orcaSync<{ runtime?: { reachable?: boolean } }>('Checking Orca', ['status'], 5000)
    return Boolean(r.runtime?.reachable)
  } catch {
    return false
  }
}

/**
 * Orca is up enough to take a new tab: the runtime answers AND the desktop
 * window exists. The runtime alone is not enough after a relaunch — without a
 * window, `terminal create` "falls back to a background handle" (its own
 * help), a terminal no tab bar shows.
 */
export function orcaAppUp(): boolean {
  try {
    const r = orcaSync<{ app?: { running?: boolean; desktopWindowStatus?: string }; runtime?: { reachable?: boolean } }>('Checking Orca', ['status'], 5000)
    return Boolean(r.runtime?.reachable && r.app?.running && r.app?.desktopWindowStatus === 'available')
  } catch {
    return false
  }
}

// ---- wire shapes (only the fields cctabs reads) ----

export interface OrcaTerminal {
  handle: string
  ptyId?: string
  tabId: string
  leafId?: string
  worktreeId?: string
  worktreePath?: string
  title?: string
  /** A title set on this pane alone (`set-pane-title`), when one is. `title` keeps the inherited one. */
  paneTitle?: string
  connected?: boolean
  orphaned?: boolean
  agentIdentity?: string
}

export interface OrcaWorktree {
  id: string
  path: string
  displayName?: string
  isArchived?: boolean
}

interface OrcaAgentRow {
  paneKey: string
  state?: string
  agentType?: string
  hasLivePty?: boolean
}

interface MemorySnapshot {
  worktrees?: Array<{ sessions?: Array<{ sessionId?: string; paneKey?: string; pid?: number }> }>
}

// ---- pure helpers (unit-tested) ----

/**
 * cctabs ids are the handle's uuid, without Orca's `term_` prefix, so the
 * 8-character short ids cctabs prints are distinct (every handle starts
 * `term_`). {@link handleOf} puts it back for each call into Orca.
 */
export function blockIdOf(handle: string): string {
  return handle.replace(/^term_/, '')
}
export function handleOf(blockId: string): string {
  return blockId.startsWith('term_') ? blockId : `term_${blockId}`
}

/** `tabId:leafId`, the key Orca's agent rows and memory snapshot use for a pane. */
export function paneKeyOf(t: Pick<OrcaTerminal, 'tabId' | 'leafId'>): string {
  return `${t.tabId}:${t.leafId ?? ''}`
}

/**
 * Orca's pid for a pane is `/usr/bin/login`, which FORKS the shell and stays
 * as its parent (it does not exec). The shell is what cctabs means by a tab's
 * shell pid — it is what a launch `exec`s into, so its argv is the launch's —
 * so map each login pid to its only child. A login with no child yet, or more
 * than one, keeps its own pid: still an ancestor of everything in the pane.
 */
export function shellsUnderLogins(logins: Iterable<number>, rows: Array<{ pid: number; ppid: number }>): Map<number, number> {
  const out = new Map<number, number>()
  for (const login of logins) {
    const kids = rows.filter((r) => r.ppid === login)
    out.set(login, kids.length === 1 ? kids[0].pid : login)
  }
  return out
}

export function blocksFromTerminals(
  terminals: OrcaTerminal[],
  pidByPty: Map<string, number>,
  shellOf: (loginPid: number) => number = (p) => p,
  alive: (pid: number) => boolean = () => true,
): Block[] {
  const pidOf = (t: OrcaTerminal): number | undefined => {
    const login = t.ptyId ? pidByPty.get(t.ptyId) : undefined
    return login !== undefined ? shellOf(login) : undefined
  }
  return terminals
    .filter((t) => t.connected !== false && !t.orphaned)
    // `terminal list` goes on listing a closed pane for a few seconds (seen
    // after `cctabs close` reported it closed). A pane whose shell is gone is
    // closed whatever the list says. A pane with no known pid is kept.
    .filter((t) => { const p = pidOf(t); return p === undefined || alive(p) })
    .map((t) => {
      const pid = pidOf(t)
      const meta: Record<string, string> = { 'orca:tabId': t.tabId, 'orca:paneKey': paneKeyOf(t) }
      if (t.worktreePath) meta['cmd:cwd'] = t.worktreePath
      if (t.worktreeId) meta['orca:worktreeId'] = t.worktreeId
      if (t.agentIdentity) meta['orca:agent'] = t.agentIdentity
      return {
        blockid: blockIdOf(t.handle),
        tabid: blockIdOf(t.handle),
        view: 'term',
        meta,
        // The pane's shell (see shellsUnderLogins), which lives exactly as long
        // as the pane does — the `stable-pid` semantics.
        pid,
        shellPid: pid,
      }
    })
}

/**
 * tabId → the title on the tab bar, from `terminal list --include-visual-layouts`.
 * The layout is a tree of groups and splits whose exact nesting is Orca's
 * business, so any node carrying `tabId` + `title` + `panes` is taken as a tab.
 */
export function tabTitlesFromLayouts(layouts: unknown): Map<string, string> {
  const out = new Map<string, string>()
  const walk = (n: unknown): void => {
    if (Array.isArray(n)) { n.forEach(walk); return }
    if (!n || typeof n !== 'object') return
    const o = n as Record<string, unknown>
    if (typeof o.tabId === 'string' && typeof o.title === 'string' && 'panes' in o) out.set(o.tabId, o.title)
    for (const v of Object.values(o)) if (v && typeof v === 'object') walk(v)
  }
  walk(layouts)
  return out
}

/**
 * The name cctabs knows a pane by: its tab's title, which is what the tab bar
 * shows and what `terminal rename` sets. A terminal row's own `title` is the
 * PANE title, which follows the program's OSC title (Claude writes its session
 * name there) — so after a rename it still shows the old name. In a split tab
 * the panes share one tab title, and a pane's own title is the only one that
 * tells them apart: `paneTitle` when one was set (`set-pane-title` writes that
 * field and leaves `title` as it was — measured), else `title`.
 */
export function paneName(t: OrcaTerminal, tabTitles: Map<string, string>, panesInTab: number): string {
  const tab = tabTitles.get(t.tabId)
  return (panesInTab > 1 ? t.paneTitle || t.title : tab ?? t.paneTitle ?? t.title) ?? ''
}

/**
 * Names for every pane, unique within each tab. A pane opened by a split
 * starts with the tab's title as its own (measured: both panes of a split
 * `orca-split` tab read `orca-split`), which would make one name address two
 * panes. Within a tab, the pane running an agent keeps a shared name — it is
 * the one cctabs opened and the one a name means — and the others get their
 * short id appended. Panes in DIFFERENT tabs sharing a name are left alone:
 * that is a real duplicate, and the usual ambiguity handling applies.
 */
export function paneNames(terminals: OrcaTerminal[], tabTitles: Map<string, string>): Map<string, string> {
  const out = new Map<string, string>()
  const byTab = new Map<string, OrcaTerminal[]>()
  for (const t of terminals) byTab.set(t.tabId, [...(byTab.get(t.tabId) ?? []), t])
  for (const panes of byTab.values()) {
    const named = panes.map((t) => ({ t, name: normalizeTabName(paneName(t, tabTitles, panes.length)) }))
    const groups = new Map<string, typeof named>()
    for (const n of named) groups.set(n.name, [...(groups.get(n.name) ?? []), n])
    for (const [name, group] of groups) {
      const keeper = group.find((n) => n.t.agentIdentity) ?? group[0]
      for (const n of group) {
        const id = blockIdOf(n.t.handle)
        out.set(id, !name ? id.slice(0, 8) : n === keeper ? name : `${name} [${id.slice(0, 8)}]`)
      }
    }
  }
  return out
}

/** ptyId → pid from `orca diagnostics memory`. */
export function pidsFromMemory(snap: MemorySnapshot): Map<string, number> {
  const out = new Map<string, number>()
  for (const w of snap.worktrees ?? []) {
    for (const s of w.sessions ?? []) {
      if (s.sessionId && typeof s.pid === 'number') out.set(s.sessionId, s.pid)
    }
  }
  return out
}

/**
 * The Orca workspace a directory belongs to: the deepest live one whose path
 * is the directory or an ancestor of it. Paths are compared as given, so pass
 * both through realpath (macOS `/tmp` is `/private/tmp`).
 */
export function enclosingWorkspace(dir: string, worktrees: OrcaWorktree[], platform: NodeJS.Platform = process.platform): OrcaWorktree | null {
  const d = pathKey(dir, platform)
  let best: OrcaWorktree | null = null
  let bestLen = -1
  for (const w of worktrees) {
    if (w.isArchived) continue
    const p = pathKey(w.path, platform)
    if ((d === p || d.startsWith(p + '/')) && p.length > bestLen) { best = w; bestLen = p.length }
  }
  return best
}

/**
 * A path in a form two spellings of the same folder agree on: forward
 * slashes, no trailing slash, and on Windows case-folded — `C:\Users\dev\x`,
 * `c:/users/dev/x/` and git's `C:/Users/dev/x` are one folder there.
 */
export function pathKey(p: string, platform: NodeJS.Platform = process.platform): string {
  const fwd = platform === 'win32' ? p.replace(/\\/g, '/') : p
  const trimmed = fwd.length > 1 ? fwd.replace(/\/+$/, '') : fwd
  return platform === 'win32' ? trimmed.toLowerCase() : trimmed
}

/**
 * Orca's agent state for a pane, as a cctabs status. `null` when Orca's state
 * isn't enough on its own and the buffer should decide: no agent row, a pane
 * whose pty is gone, or a state this code has not seen.
 */
export function statusFromAgentState(state: string | undefined): SessionStatus | null {
  if (state === 'working') return 'active'
  if (state === 'done' || state === 'idle' || state === 'waiting' || state === 'blocked' || state === 'permission') return 'idle'
  return null
}

/**
 * The empty-box placeholders, matched whole. Claude's welcome hint varies
 * (`Try "how does index.ts work?"`); Codex 0.164 has one fixed string (checked
 * against its binary — no rotating examples in this build).
 */
const PLACEHOLDERS = [/^Try ["“].*["”]$/, /^Ask Codex to do anything$/]

/**
 * Claude's or Codex's input box from an Orca screen read. Orca's rows are plain text — no
 * dim attribute — so the empty box's dim placeholder (`❯ Try "…"`) reads as
 * text. It is recognised by shape here instead; a draft that happens to look
 * exactly like it is the cost of not having the attribute.
 */
export function draftFromScreen(rows: string[]): DraftState {
  const state = readInputDraft(rows.map((text) => ({ text, dim: [] })))
  if (state.state === 'draft' && PLACEHOLDERS.some((re) => re.test(state.text))) return { state: 'empty' }
  return state
}

/**
 * The screen's verdict on the input box, corrected by Orca's own `draft`.
 *
 * Text typed into an agent's box does not show on Orca's screen read, on
 * macOS (measured 2026-12-06, Orca 1.4.247: `draft two` typed, screen `❯` and
 * empty, `draft` = "draft two", and a later send was appended to it) as on
 * Windows (2026-11-04, Orca 1.4.248). Orca's `draft` holds it. The same field
 * also holds Claude's prompt suggestion (`Reply with exactly RW-4`, typed by
 * nobody), so a `draft` from here is only a candidate: the draft guard asks
 * OrcaAdapter.confirmDraft before it waits on one. Passive views (`sessions`,
 * `scrollback`) show it unconfirmed.
 */
export function draftWithOrca(screen: DraftState, orcaDraft: string | undefined): DraftState {
  const d = orcaDraft?.trim()
  if (screen.state === 'empty' && d) return { state: 'draft', text: d }
  return screen
}

/** The letter OrcaAdapter.confirmDraft types to test a draft. */
export const DRAFT_PROBE = 'x'

/**
 * What the probe showed. Pure. The box read `draft` before the probe letter
 * and `after` with it: only the letter alone means the text before was not
 * typed (a prompt suggestion, which typing replaces). Anything else — the
 * letter on the end, a box that didn't change (Windows, where typed text
 * never renders on Orca's screen), an unreadable box — keeps the draft, as
 * the guard did before.
 */
export function probeVerdict(draft: Extract<DraftState, { state: 'draft' }>, after: DraftState): DraftState {
  if (after.state === 'draft' && after.text === DRAFT_PROBE) return { state: 'empty', suggestion: draft.text }
  return draft
}

/** Turn a `terminal send --enter` receipt into a PromptDelivery. */
export function deliveryFromReceipt(r: {
  send?: { accepted?: boolean; prompt?: { stages?: string[]; observation?: string; provider?: string } }
  warnings?: string[]
}): PromptDelivery {
  const stages = r.send?.prompt?.stages ?? []
  const observed = r.send?.prompt?.observation === 'supported'
  const submitted = stages.some((s) => s !== 'input_accepted')
  const warn = r.warnings?.[0]
  return {
    accepted: Boolean(r.send?.accepted),
    submitted,
    observed,
    detail: `Orca: ${stages.join(' → ') || 'no stages'}${warn ? ` (${warn})` : ''}`,
  }
}

/** See OrcaAdapter.scrollback. Pure, with the stream read injected. */
export function composeScrollback(
  screen: { tail: string[]; source?: string },
  lastN: number,
  readStream: () => string[],
): string {
  if (screen.source !== 'screen') return screen.tail.slice(-lastN).join('\n')
  const rows = screen.tail
  while (rows.length && !rows[rows.length - 1].trim()) rows.pop()
  if (rows.length >= lastN) return rows.slice(-lastN).join('\n')
  const before = readStream().slice(0, -rows.length || undefined).slice(-(lastN - rows.length))
  return [...before, ...rows].join('\n')
}

/** A Windows launch body longer than this is moved into a script (see orcaLaunchLine). */
export const ORCA_INLINE_MAX = 120

/**
 * A script for one launch body, in the temp folder, that deletes itself as it
 * starts — sourced, so the body runs in the very shell the tab's process is.
 */
function writeLaunchScript(body: string): string {
  const dir = mkdtempSync(join(tmpdir(), 'cctabs-launch-'))
  const file = join(dir, 'launch.sh').replace(/\\/g, '/')
  writeFileSync(file, `rm -rf ${shellQuoteArg(dir.replace(/\\/g, '/'))}\n${body}\n`)
  return file
}

/**
 * What to type into a new Orca pane to run `command args` in `cwd`, and which
 * shell to ask Orca for. Pure.
 *
 * POSIX: `cd <dir> && exec <argv>`, so the pane's shell becomes the launch (see
 * openTabDirect). Windows: Orca's own default is PowerShell, which speaks
 * neither of cctabs' Windows launch lines, so it is asked for the shell the
 * launch was built for — Git Bash (`--shell git-bash`, which Orca maps to Git's
 * `bin\bash.exe`) or cmd (`--shell cmd.exe`, which Orca runs as
 * `cmd.exe /K "chcp 65001 > nul & <command>"`, measured). Git Bash gets the
 * directory with forward slashes; cmd gets `cd /d`, which also changes drive.
 */
export function orcaLaunchLine(
  cwd: string,
  command: string,
  args: string[],
  platform: NodeJS.Platform,
  /** Where a long Windows launch body is written; returns the path (forward slashes). */
  writeScript?: (body: string) => string,
): { line: string; shell?: 'git-bash' | 'cmd.exe' } {
  if (platform !== 'win32') {
    return { line: `cd ${shellQuoteArg(cwd)} && exec ${[command, ...args].map(shellQuoteArg).join(' ')}` }
  }
  if (/(^|[\\/])bash(\.exe)?$/i.test(command)) {
    const dir = cwd.replace(/\\/g, '/')
    const bash = command.replace(/\\/g, '/')
    // Orca types --command into the pane at a pace proportional to its
    // length — on Windows slowly enough to matter: ~5-10s for 250 characters,
    // and a 1,100-character placeholder line started two minutes after it was
    // asked for (measured 2026-11-04, Orca 1.4.248, Windows 11 ARM64). So a long
    // `-c` body goes into a script the short line sources. A leading
    // `true <marker>;` statement stays on the command line: that is how the
    // process table recognises a placeholder (`true cctabs-suspended <id>`).
    if (writeScript && args.length === 4 && args[2] === '-c' && args[3].length > ORCA_INLINE_MAX) {
      const body = args[3]
      const m = /^(true [^;']*;\s*)/.exec(body)
      const marker = m ? m[1] : ''
      const file = writeScript(body.slice(marker.length))
      const inner = `${marker}. ${shellQuoteArg(file)}`
      return { line: `cd ${shellQuoteArg(dir)} && exec ${[bash, ...args.slice(0, 3), inner].map(shellQuoteArg).join(' ')}`, shell: 'git-bash' }
    }
    return { line: `cd ${shellQuoteArg(dir)} && exec ${[bash, ...args].map(shellQuoteArg).join(' ')}`, shell: 'git-bash' }
  }
  // cmd.exe: tabLaunchArgv's cmd form is ['/k', body], body already in cmd
  // syntax. A nested `cmd /k` keeps the body on a process's own argv, which is
  // what the process table is read for.
  const exe = /\s/.test(command) ? `"${command}"` : command
  return { line: `cd /d "${cwd}" && ${exe} ${args.join(' ')}`, shell: 'cmd.exe' }
}

// ---- the adapter ----

export class OrcaAdapter implements TerminalAdapter {
  private pidByPty = new Map<string, number>()
  private lastTerminals: OrcaTerminal[] = []
  private tabTitles = new Map<string, string>()
  /** login pid → shell pid. A shell's pid survives its execs, so this never goes stale. */
  private shellByLogin = new Map<number, number>()
  private agentRows: { at: number; byPane: Map<string, OrcaAgentRow> } | null = null
  private selfHandle: string | null = null

  private terminals(): OrcaTerminal[] {
    const r = orcaSync<{ terminals: OrcaTerminal[]; visualLayouts?: unknown }>('Reading Orca terminals', ['terminal', 'list', '--limit', '10000', '--include-visual-layouts'])
    if (!Array.isArray(r?.terminals)) throw new OrcaCommandError('Reading Orca terminals', undefined, 'the answer has no `terminals` list')
    this.lastTerminals = r.terminals
    this.tabTitles = tabTitlesFromLayouts(r.visualLayouts)
    // Pids are fixed for a pane's life, so the memory snapshot is only re-read
    // when a pane we have no pid for shows up.
    if (r.terminals.some((t) => t.ptyId && !this.pidByPty.has(t.ptyId))) {
      try {
        for (const [k, v] of pidsFromMemory(orcaSync<MemorySnapshot>('Reading Orca terminal pids', ['diagnostics', 'memory']))) this.pidByPty.set(k, v)
      } catch {
        // Without pids cctabs falls back to argv matching, as on a stock Tabby.
      }
    }
    // On Windows the pid Orca reports IS the pane's shell, a direct child of
    // Orca.exe (measured 2026-11-04: powershell.exe / cmd.exe / Git's
    // bash.exe launcher) — there is no login process to see past, and no `ps`.
    const unmapped = process.platform === 'win32' ? [] : [...this.pidByPty.values()].filter((p) => !this.shellByLogin.has(p) || this.shellByLogin.get(p) === p)
    if (unmapped.length) {
      const ps = spawnSync('ps', ['-axo', 'pid=,ppid='], { encoding: 'utf-8' })
      if (ps.status === 0) {
        const rows = ps.stdout.trim().split('\n').map((l) => l.trim().split(/\s+/).map(Number)).map(([pid, ppid]) => ({ pid, ppid }))
        for (const [login, shell] of shellsUnderLogins(unmapped, rows)) this.shellByLogin.set(login, shell)
      }
    }
    return r.terminals
  }

  private shellOf = (login: number): number => this.shellByLogin.get(login) ?? login

  private terminalOf(blockId: string): OrcaTerminal | undefined {
    const h = handleOf(blockId)
    return this.lastTerminals.find((t) => t.handle === h) ?? this.terminals().find((t) => t.handle === h)
  }

  closeSocket(): void {}

  blocksList(): Block[] {
    return blocksFromTerminals(this.terminals(), this.pidByPty, this.shellOf, pidAlive)
  }

  private read(handle: string, opts: { lines?: number; screen?: boolean }): { status?: string; tail: string[]; source?: string; draft?: string } {
    const args = ['terminal', 'read', '--terminal', handleOf(handle)]
    if (opts.screen) args.push('--screen')
    if (opts.lines) args.push('--limit', String(opts.lines))
    const r = orcaSync<{ terminal: { status?: string; tail?: string[]; source?: string; draft?: string } }>('Reading an Orca terminal', args, 15_000)
    return { status: r.terminal?.status, tail: r.terminal?.tail ?? [], source: r.terminal?.source, draft: r.terminal?.draft }
  }

  /**
   * The last `lastN` lines as they READ, which in Orca means the rendered
   * screen. Orca's default read is the output stream with escapes stripped,
   * and a TUI that repaints by cursor movement — Claude does — leaves that
   * stream ending in blank rows and fragments (`Bine 114` for `line 114`,
   * measured on a resumed tab), so every readiness check reading it waited out
   * its timeout. Only when more than a screenful is asked for are older stream
   * lines put in front, minus the stream's own last screenful, which is the
   * same moment the screen shows.
   */
  scrollback(blockId: string, lastN = 50): string {
    // '' on failure, as on Tabby: an empty capture means "unreadable", and
    // liveness never comes from scrollback.
    try {
      return composeScrollback(this.read(blockId, { screen: true }), lastN, () => this.read(blockId, { lines: lastN }).tail)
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

  private agentRow(blockId: string): OrcaAgentRow | undefined {
    // One `worktree ps` answers for every pane; a fleet command asks per tab.
    if (!this.agentRows || Date.now() - this.agentRows.at > 2000) {
      const byPane = new Map<string, OrcaAgentRow>()
      try {
        const r = orcaSync<{ worktrees: Array<{ agents?: OrcaAgentRow[] }> }>('Reading Orca agent status', ['worktree', 'ps', '--limit', '10000'])
        for (const w of r.worktrees ?? []) for (const a of w.agents ?? []) byPane.set(a.paneKey, a)
      } catch {
        // fall back to the buffer below
      }
      this.agentRows = { at: Date.now(), byPane }
    }
    const t = this.terminalOf(blockId)
    return t ? this.agentRows.byPane.get(paneKeyOf(t)) : undefined
  }

  detectSessionStatus(blockId: string): SessionStatus {
    const buffer = classifyTerminalBuffer(this.scrollback(blockId, 200))
    const row = this.agentRow(blockId)
    const native = row && row.hasLivePty !== false ? statusFromAgentState(row.state) : null
    // Orca's hooks know whether a turn is running far better than a spinner
    // glyph does — but its row outlives the agent (a Claude that exited still
    // reads `done`), so the buffer still decides "no agent here any more".
    if (native === null || buffer === 'terminal' || buffer === 'unreadable' || buffer === 'suspended') return buffer
    return native
  }

  deleteBlock(blockId: string): void {
    const t = this.terminalOf(blockId)
    if (!t) return // already gone, which is what closing wanted
    // `--tab` closes every pane in the tab, so only for a pane that is alone in it.
    const alone = this.lastTerminals.filter((x) => x.tabId === t.tabId).length <= 1
    try {
      orcaSync('Closing an Orca terminal', ['terminal', 'close', '--terminal', handleOf(blockId), ...(alone ? ['--tab'] : [])])
    } catch (err) {
      // A handle that went stale between the list and the close is a pane
      // that closed on its own — what closing wanted, like Tabby's 404.
      if (err instanceof OrcaCommandError && err.code && /stale|not_found|unknown_terminal/.test(err.code)) return
      throw err
    }
  }

  async newTab(_focusWindowId?: string): Promise<boolean> {
    await orcaAsync('Opening an Orca terminal', ['terminal', 'create', '--worktree', 'active', '--focus'])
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
    const t = this.terminalOf(tabId)
    // A split tab has one title for all its panes; name the pane instead.
    const split = t && this.lastTerminals.filter((x) => x.tabId === t.tabId).length > 1
    await orcaAsync('Renaming an Orca terminal', ['terminal', split ? 'set-pane-title' : 'rename', '--terminal', handleOf(tabId), '--title', name])
  }

  private workspaceFor(dir: string): OrcaWorktree {
    const real = realOr(dir)
    const list = (): OrcaWorktree[] =>
      orcaSync<{ worktrees: OrcaWorktree[] }>('Reading Orca workspaces', ['worktree', 'list', '--limit', '10000']).worktrees
        .map((w) => ({ ...w, path: realOr(w.path) }))
    let ws = enclosingWorkspace(real, list())
    if (ws) return ws
    // Orca opens terminals only inside a workspace it knows, so introduce the
    // folder the way its own "Add project" does: the git root if there is one.
    const top = spawnSync('git', ['-C', real, 'rev-parse', '--show-toplevel'], { encoding: 'utf-8' })
    const inGit = top.status === 0 && Boolean(top.stdout.trim())
    const root = inGit ? realOr(top.stdout.trim()) : real
    // Orca adds a git project by default and refuses a plain folder unless told
    // `--kind folder` (measured 2026-12-06, Orca 1.4.247).
    orcaSync('Adding the folder to Orca', ['repo', 'add', '--path', root, '--kind', inGit ? 'git' : 'folder'])
    ws = enclosingWorkspace(real, list())
    if (!ws) throw new OrcaCommandError('Opening an Orca terminal', undefined, `Orca has no workspace containing ${real}, even after adding ${root}`)
    // A project's setup id is its repo id, the part of a workspace id before
    // `::`. setup-delete refuses while the project has saved workspace details
    // (it always does once a tab has been opened), hence --force; it also
    // refuses while terminals are open, which --force does not override.
    consola.info(`Added ${root} to Orca as a project — Orca only opens terminals inside its projects. Undo, once its tabs are closed: orca project setup-delete --setup ${ws.id.split('::')[0]} --force`)
    return ws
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
    const ws = this.workspaceFor(opts.cwd)
    // Orca types --command into the interactive shell it starts for the pane.
    // `exec` the launch argv from there, so the pane's shell process BECOMES
    // the launch process — the same tree a Tabby tab has. That matters beyond
    // tidiness: a suspended tab is recognised by its shell's argv
    // (`true cctabs-suspended <id>`), and typed into the shell instead it runs
    // inside zsh with no process carrying the tag — restore then waited 20s for
    // a placeholder that could never appear. tabLaunchArgv's own trailing
    // `exec $SHELL -l -i` keeps the pane alive once Claude exits.
    const { line, shell } = orcaLaunchLine(realOr(opts.cwd), opts.command, opts.args, process.platform, writeLaunchScript)
    const args = ['terminal', 'create', '--worktree', `id:${ws.id}`, '--title', opts.title, '--command', line, ...(shell ? ['--shell', shell] : [])]
    // Orca creates without switching by default; cctabs' default is to show the new tab.
    if (!opts.background) args.push('--focus')
    const r = await orcaAsync<{ terminal: { handle?: string; processId?: number; ptyId?: string } }>('Opening an Orca terminal', args)
    const handle = r.terminal?.handle
    if (!handle) throw new OrcaCommandError('Opening an Orca terminal', undefined, 'Orca returned no terminal handle')
    if (r.terminal.ptyId && typeof r.terminal.processId === 'number') this.pidByPty.set(r.terminal.ptyId, r.terminal.processId)
    // Pin the title. `create --title` names the tab only until a program sets
    // its own: on Windows the Git Bash prompt's OSC title (`CLANGARM64:C:/…`)
    // replaced it the moment Claude exited (measured 2026-11-04), and a cctabs
    // tab is found by its name. An explicit rename is the tab's own title.
    try {
      await orcaAsync('Naming an Orca terminal', ['terminal', 'rename', '--terminal', handle, '--title', opts.title])
    } catch { /* the create's title stands */ }
    return { blockId: blockIdOf(handle), tabId: blockIdOf(handle) }
  }

  async backendCapabilities(): Promise<string[]> {
    // Orca has no tab colours and no tab reordering in its CLI, so `tab-color`
    // is absent and setTabColor/reorderTabs stay undefined. Everything else is
    // native: pids from Orca itself, a rendered screen, creates that return
    // only once the process exists (and don't depend on focus to spawn), and
    // switching tabs.
    // On Windows, also `suspend-by-new-tab` (CAP_SUSPEND_BY_NEW_TAB in
    // suspend-ops.ts; a literal here to keep this module free of that import):
    // typing into a pane while its processes change is not dependable there.
    return ['stable-pid', 'screen', 'spawn-waits-for-pty', 'tab-focus', 'native-prompt', ...(process.platform === 'win32' ? ['suspend-by-new-tab'] : [])]
  }

  async screenText(blockId: string): Promise<string | null> {
    try {
      const r = this.read(blockId, { screen: true })
      if (r.source !== 'screen') return null
      // Typed-but-unsent input that the screen does not show (see
      // draftWithOrca), as one extra line so a check for "did my text land"
      // can find it. No `❯` on it: readiness checks look for that glyph.
      const draft = r.draft?.trim()
      return draft ? [...r.tail, `(typed, not yet sent: ${draft})`].join('\n') : r.tail.join('\n')
    } catch {
      return null
    }
  }

  async inputDraft(blockId: string): Promise<DraftState> {
    try {
      const r = this.read(blockId, { screen: true })
      if (r.source !== 'screen') return { state: 'unknown', why: 'Orca could not render this terminal\'s screen' }
      // Typed text lives in Orca's own `draft`, not on the screen (see
      // draftWithOrca); a prompt suggestion lands there too, and the draft
      // guard tells the two apart with confirmDraft.
      return draftWithOrca(draftFromScreen(r.tail), r.draft)
    } catch (err) {
      return { state: 'unknown', why: `could not read the screen: ${(err as Error).message}` }
    }
  }

  /**
   * Orca's screen has no dimming, so Claude's dim prompt suggestion reads as
   * typed text. Type one probe letter and look: a suggestion is replaced by
   * it, a draft keeps its text with the letter on the end. Then Backspace
   * takes the letter back. See probeVerdict.
   */
  async confirmDraft(blockId: string, draft: Extract<DraftState, { state: 'draft' }>): Promise<DraftState> {
    await this.sendInput(blockId, DRAFT_PROBE)
    await new Promise((r) => setTimeout(r, 400))
    const after = await this.inputDraft(blockId)
    await this.sendInput(blockId, '\x7f')
    return probeVerdict(draft, after)
  }

  async submitPrompt(blockId: string, text: string, opts: { waitSec?: number } = {}): Promise<PromptDelivery | null> {
    // Only for a pane Orca knows runs an agent: for anything else `--enter`
    // is a raw write with no observation, and cctabs' own path is better.
    const t = orcaSync<{ terminal: { agentIdentity?: string } }>('Reading an Orca terminal', ['terminal', 'show', '--terminal', handleOf(blockId)])
    if (!t.terminal?.agentIdentity) return null
    const r = await orcaAsync<Parameters<typeof deliveryFromReceipt>[0]>(
      'Sending to an Orca terminal',
      ['terminal', 'send', '--terminal', handleOf(blockId), '--text', text, '--enter', '--wait-submit', String(opts.waitSec ?? 20)],
      ((opts.waitSec ?? 20) + 30) * 1000,
    )
    return deliveryFromReceipt(r)
  }

  async sendInput(blockId: string, text: string): Promise<unknown> {
    // Verbatim to the PTY (no --enter): control bytes and `\r` pass through.
    return orcaAsync('Sending to an Orca terminal', ['terminal', 'send', '--terminal', handleOf(blockId), '--text', text])
  }

  /** Bring a pane's tab to the front. */
  async focus(blockId: string): Promise<void> {
    await orcaAsync('Switching Orca terminal', ['terminal', 'switch', '--terminal', handleOf(blockId)])
  }

  async getAllData(): Promise<AllData> {
    const terminals = this.terminals()
    const blocks = blocksFromTerminals(terminals, this.pidByPty, this.shellOf, pidAlive)
    const tabsById = new Map<string, Block[]>()
    const tabNames = new Map<string, string>()
    for (const b of blocks) tabsById.set(b.tabid, [b])
    for (const [id, name] of paneNames(terminals, this.tabTitles)) if (tabsById.has(id)) tabNames.set(id, name)
    const byWs = new Map<string, WorkspaceData>()
    for (const t of terminals) {
      if (!tabsById.has(blockIdOf(t.handle))) continue
      const id = t.worktreeId ?? 'orca'
      const ws = byWs.get(id) ?? { oid: id, name: (t.worktreePath ?? id).split('/').pop() || id, tabids: [] }
      ws.tabids.push(blockIdOf(t.handle))
      byWs.set(id, ws)
    }
    // windowid is the workspace id: Orca has one window, and the field only
    // has to be non-empty for a workspace to count as open.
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
    const hits = workspaces.filter((w) => {
      const d = w.workspacedata
      return d.oid === query || d.name.toLowerCase() === q || d.oid.toLowerCase().endsWith(`::${q}`) || d.oid.toLowerCase().endsWith(`/${q}`)
    })
    return hits.map((w) => ({ data: w.workspacedata, windowId: w.windowid }))
  }

  /**
   * The pane cctabs runs in.
   *
   * By pid first: the pane whose shell is one of our ancestors. An environment
   * variable is inherited by anything started from a pane — another terminal
   * app launched from one included — while ancestry cannot be.
   *
   * Then `ORCA_TERMINAL_HANDLE`, which Orca exports into every pane, when that
   * pane is in Orca's own list. On Windows this is the route that answers:
   * Git Bash's fork-then-exec leaves a process whose Windows parent has
   * already exited (measured 2026-11-04: `sh.exe` running a shim reported a
   * ppid that was in no process table), so a walk up from cctabs stops a few
   * levels short of the pane. The handle is not a guess either — Orca set it
   * for this pane, and nothing cctabs starts re-exports it into another.
   */
  currentTabId(): string {
    if (this.selfHandle !== null) return this.selfHandle
    const ancestors = new Set(walkAncestorPids(process.pid))
    const blocks = this.blocksList()
    const env = process.env.ORCA_TERMINAL_HANDLE
    const byEnv = env ? blocks.find((b) => b.blockid === blockIdOf(env)) : undefined
    const byPid = blocks.find((b) => b.shellPid !== undefined && ancestors.has(b.shellPid))
    this.selfHandle = byPid?.blockid ?? byEnv?.blockid ?? ''
    return this.selfHandle
  }

  currentBlockId(): string {
    return this.currentTabId()
  }

  currentWorkspaceId(): string {
    const self = this.currentTabId()
    return (self && this.terminalOf(self)?.worktreeId) || process.env.ORCA_WORKTREE_ID || ''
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
