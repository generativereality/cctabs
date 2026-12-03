import { codexResumeId, matchCodexTabs, readCodexSessions } from './codex-sessions.js'
import type { Engine } from './codex.js'
import type { TerminalAdapter } from './adapter.js'
import { resolveTabSession } from './session.js'
import { classifyTerminalBuffer, parsePermissionMode } from './session-status.js'
import { countSessionsInDir, locateTranscriptFile } from './transcript.js'
import { classifySessionLookup, type SessionLookup } from './session-lookup.js'
import {
  liveSessionOf,
  matchTabsToClaude,
  type ProcMatchVia,
  type ProcRow,
} from './claude-procs.js'
import { suspendedTabsIn } from './suspend-ops.js'
import { claudeContextUsage, codexContextUsage, type ContextUsage } from './context-usage.js'
import { sessionDirFromTranscript } from './session-dir.js'

/**
 * Rows of captured output to read per tab.
 *
 * One read serves everything: the status classification, the mode pill, and
 * the last line. 200 rows covers Claude Code's full footer, which renders with
 * blank padding below the prompt.
 */
const BUFFER_ROWS = 200

/** One tab, as `cctabs sessions --json` reports it. */
export interface SessionRow {
  engine?: Engine
  codex_pid?: number
  block_id: string
  tab_id: string
  name: string
  cwd: string
  current: boolean
  status: string
  last_line: string
  session_id: string | null
  /**
   * Whether `session_id` is absent because we looked and found nothing,
   * or because we couldn't look — see {@link SessionLookup}. Always
   * present, so a caller never has to infer it from a bare null.
   */
  session_lookup: SessionLookup
  /**
   * Where `session_id` came from: the by-title transcript search, or — only
   * when that found nothing — the Claude running in this tab: Claude Code's
   * own registry of live processes (`registry`), else its `--resume` argv
   * (`argv`). Absent when there is no id.
   */
  session_source?: 'transcript' | 'registry' | 'argv' | 'suspended'
  /**
   * For `session_lookup: "not-found"`: how many transcripts exist for
   * this tab's directory under any title. `> 0` means the tab was
   * renamed out from under a live session rather than having none.
   */
  sessions_in_dir?: number
  /** For `session_lookup: "lookup-failed"`: what went wrong. */
  session_lookup_error?: string
  /**
   * Permission mode read from the session's own footer, so `restore` can
   * put the tab back the way it was instead of in whatever the global
   * `claude.flags` dictate. Omitted when the tab couldn't be read.
   */
  permission_mode?: string
  /**
   * The tab's colour, so `restore --manifest` can put it back. Restore
   * recreates a dead tab rather than reviving it, and a fresh tab starts
   * uncoloured — so unlike Tabby's own tab recovery, this has to be
   * carried explicitly. Omitted when the plugin doesn't report colours.
   */
  color?: string | null
  /** Backend preset owning this session's Claude config dir, if any. */
  backend?: string
  /** Non-default CLAUDE_CONFIG_DIR the session lives in, if any. */
  config_dir?: string
  /** The Claude process running in this tab, when one could be matched. */
  claude_pid?: number
  /** How `claude_pid` was matched — see {@link ProcMatchVia}. */
  claude_pid_via?: ProcMatchVia
  /**
   * For `status: "suspended"`: when it was suspended, and whether it is
   * dormant — registered, but with no placeholder process running, which is
   * what a Tabby restart leaves. A dormant tab still wakes on `send`/`resume`
   * (cctabs puts the placeholder back first), just not on a bare Enter.
   */
  suspended_at?: string
  suspended_dormant?: boolean
  /**
   * How full the session's context window is, from the last turn recorded in
   * its transcript (see context-usage.ts). A suspended tab reports the size
   * it will wake with. Omitted when no transcript or no turn was found.
   */
  context?: ContextUsage
  /**
   * What is in the input box, read off the screen: `typed` is a draft that
   * Enter would send, `suggestion` is Claude's dim prompt suggestion (ghost
   * text Tab accepts), which is NOT a draft. Omitted when the box can't be
   * read — an older plugin without `screen`, a never-shown tab, a picker.
   */
  prompt?: { typed: string; suggestion: string | null }
  /**
   * The tab's own cwd, when it disagrees with where the session's transcript
   * says the conversation ran. `cwd` is then the transcript's, so a manifest
   * built from this resumes the session in its own repo, not the tab's.
   */
  tab_cwd_mismatch?: string
}

export interface WorkspaceRow {
  id: string
  name: string
  current: boolean
  sessions: SessionRow[]
}

/**
 * Build the `sessions --json` view of every terminal tab.
 *
 * `procRows` is the process table, or null when there is none to read (then
 * no argv fallback happens and no pids are reported — the transcript answers
 * alone, exactly as before).
 */
export async function collectSessionRows(
  adapter: TerminalAdapter,
  procRows: ProcRow[] | null,
): Promise<WorkspaceRow[]> {
  const { tabsById, workspaces, tabNames } = await adapter.getAllData()
  const currentTab = adapter.currentTabId()
  const currentWs = adapter.currentWorkspaceId()

  const procsByTab = procRows
    ? matchTabsToClaude(
        [...tabsById.entries()].flatMap(([tabId, blocks]) => {
          const term = blocks.find((b) => b.view === 'term')
          return term ? [{ tabId, name: tabNames.get(tabId) ?? tabId.slice(0, 8), shellPid: term.shellPid }] : []
        }),
        procRows,
      )
    : new Map()
  const codexSessions = readCodexSessions()
  const codex = matchCodexTabs([...tabsById].flatMap(([tabId, blocks]) => {
    const b = blocks.find((b) => b.view === 'term')
    return b ? [{ tabId, name: tabNames.get(tabId) ?? '', shellPid: b.shellPid, cwd: b.meta?.['cmd:cwd'] }] : []
  }), procRows ?? [], codexSessions)
  const suspended = suspendedTabsIn(adapter, { tabsById, tabNames }, procRows)

  const out: WorkspaceRow[] = []

  for (const wsp of workspaces) {
    const { oid, name: wsName, tabids } = wsp.workspacedata
    const tabIds = tabids.filter((t) => tabsById.has(t))
    if (!tabIds.length) continue

    const wsRow: WorkspaceRow = { id: oid, name: wsName, current: oid === currentWs, sessions: [] }

    for (const tabId of tabIds) {
      const termBlocks = (tabsById.get(tabId) ?? []).filter((b) => b.view === 'term')
      if (!termBlocks.length) continue
      const tabName = tabNames.get(tabId) ?? tabId.slice(0, 8)
      const b = termBlocks[0]
      const cwd = b.meta?.['cmd:cwd'] ?? ''
      // One read, three answers — see BUFFER_ROWS.
      let buffer = adapter.scrollback(b.blockid, BUFFER_ROWS)
      const susp = suspended.get(tabId)
      const cx = codex.get(tabId)
      const engine: Engine = susp?.record.engine ?? (cx ? 'codex' : 'claude')
      if (engine === 'codex' && !susp && adapter.screenText) { try { buffer = await adapter.screenText(b.blockid) || buffer } catch { /* retain stream evidence */ } }
      const onScreen = classifyTerminalBuffer(buffer)
      // The registry/process verdict wins. A marker on screen that they
      // contradict is a stale screen: the tab is the shell it now is.
      const status = susp ? 'suspended' : onScreen === 'suspended' && procRows ? 'terminal' : onScreen
      const permissionMode = susp ? susp.record.permissionMode : parsePermissionMode(buffer)
      const lastLine = buffer.split('\n').map((l) => l.trim()).filter(Boolean).at(-1) ?? ''

      // Worktree-aware resolution: returns the session id AND the directory
      // Claude must launch from to resume it. For a --worktree tab that dir
      // is the worktree path (not the repo-root shell cwd), so the emitted
      // manifest round-trips through `restore` and resumes the right session.
      let sessionId: string | null = null
      let sessionDir = cwd
      let source: SessionRow['session_source']
      // Which Claude account the session belongs to. Emitted so the
      // manifest round-trips: a session living in a backend's own
      // CLAUDE_CONFIG_DIR can't be resumed without it.
      let backend: string | undefined
      let configDir: string | undefined
      // The failure is captured rather than swallowed: a lookup that threw
      // is reported as `lookup-failed`, which is not the same answer as
      // "this tab has no session" and must not be flattened into it.
      let lookupError: Error | undefined
      // The tab's own cwd, when the session's transcript places it elsewhere.
      let tabCwdMismatch: string | undefined
      if (susp?.record.sessionId) {
        // The registry names the session exactly; no title search needed, and
        // the placeholder's cwd may not be where the session resumes.
        sessionId = susp.record.sessionId
        sessionDir = susp.record.dir || cwd
        backend = susp.record.backend
        configDir = susp.record.configDir
        source = 'suspended'
      } else if (engine === 'codex') {
        sessionId = cx?.id ?? null
        sessionDir = cx?.proc.cwd || cwd || cx?.session?.cwd || ''
        if (sessionId) source = cx?.session && !codexResumeId(cx.proc.command) ? 'transcript' : 'argv'
      } else if (cwd) {
        try {
          const resolved = resolveTabSession(cwd, tabName)
          if (resolved) {
            sessionId = resolved.id
            sessionDir = resolved.dir
            backend = resolved.backend
            configDir = resolved.configDir
            source = 'transcript'
          }
        } catch (err) {
          lookupError = err as Error
        }
      }

      // Before reporting "no session": ask the process. A live Claude names its
      // session exactly — in Claude Code's registry, or in its `--resume` — and
      // the title search has two measured blind spots: a renamed worktree (the
      // transcript sits under the old slug) and an on-disk title that no longer
      // matches the tab. Only the id is taken; the name stays the tab's.
      const tabProc = procsByTab.get(tabId)
      if (!sessionId && tabProc) {
        const live = liveSessionOf(tabProc.proc)
        if (live) {
          sessionId = live.id
          source = live.via
          const located = locateTranscriptFile(live.id)
          backend = located?.backend
          configDir = located?.configDir
          lookupError = undefined
          // The id no longer came from this tab's directory, so neither should
          // the dir: take the transcript's, and say so when the tab disagrees.
          const where = sessionDirFromTranscript(located?.file, cwd)
          if (where) {
            sessionDir = where.dir
            if (where.overruled) tabCwdMismatch = where.overruled
          }
        }
      }

      let context: ContextUsage | null = null
      if (sessionId) {
        try {
          const file = engine === 'codex'
            ? (cx?.session ?? codexSessions.find((s) => s.id === sessionId))?.file
            : locateTranscriptFile(sessionId)?.file
          if (file) context = engine === 'codex' ? codexContextUsage(file) : claudeContextUsage(file)
        } catch { /* a listing must not fail on one unreadable transcript */ }
      }

      const lookup = classifySessionLookup({
        cwd,
        found: sessionId !== null,
        error: lookupError,
        countInDir: () => engine === 'codex' ? codexSessions.filter((s) => s.cwd === sessionDir).length : countSessionsInDir(cwd),
      })

      // Only where an agent's input box can be on screen: one screen read per
      // tab, and a shell or a suspended tab has no box to read.
      const draft = (status === 'idle' || status === 'active') && adapter.inputDraft
        ? await adapter.inputDraft(b.blockid).catch(() => null)
        : null
      const prompt = draft && draft.state !== 'unknown'
        ? { typed: draft.state === 'draft' ? draft.text : '', suggestion: draft.suggestion ?? null }
        : undefined

      wsRow.sessions.push({
        engine,
        ...(cx ? { codex_pid: cx.proc.pid } : {}),
        block_id: b.blockid,
        tab_id: tabId,
        name: tabName,
        cwd: sessionDir,
        current: tabId === currentTab,
        status,
        last_line: lastLine.slice(0, 200),
        session_id: sessionId,
        session_lookup: lookup.status,
        ...(source ? { session_source: source } : {}),
        ...(lookup.sessionsInDir !== undefined ? { sessions_in_dir: lookup.sessionsInDir } : {}),
        ...(lookup.detail ? { session_lookup_error: lookup.detail } : {}),
        ...(b.color !== undefined ? { color: b.color } : {}),
        ...(permissionMode ? { permission_mode: permissionMode } : {}),
        ...(backend ? { backend } : {}),
        ...(configDir ? { config_dir: configDir } : {}),
        ...(tabProc ? { claude_pid: tabProc.proc.pid, claude_pid_via: tabProc.via } : {}),
        ...(susp?.record.suspendedAt ? { suspended_at: susp.record.suspendedAt } : {}),
        ...(susp?.dormant ? { suspended_dormant: true } : {}),
        ...(context ? { context } : {}),
        ...(prompt ? { prompt } : {}),
        ...(tabCwdMismatch ? { tab_cwd_mismatch: tabCwdMismatch } : {}),
      })
    }

    out.push(wsRow)
  }

  return out
}
