import { codexStatus } from '../core/codex.js'
import { matchCodexTabs, readCodexSessions } from '../core/codex-sessions.js'
import { contextByTab, contextOfSession, formatContext } from '../core/context-usage.js'
import { define } from 'gunshi'
import { requireAdapter } from '../core/adapter.js'
import { classifyTerminalBuffer, parsePermissionMode } from '../core/session-status.js'
import { collectSessionRows } from '../core/session-rows.js'
import { readProcessTable } from '../core/claude-procs.js'
import { suspendedTabsIn } from '../core/suspend-ops.js'
import { draftPreview } from '../core/draft-guard.js'

/** Rows of captured output to read per tab — see session-rows.ts. */
const BUFFER_ROWS = 200

export const sessionsCommand = define({
  name: 'sessions',
  description: 'List tabs with active/idle session status',
  args: {
    json: { type: 'boolean', short: 'j', description: 'Emit machine-readable JSON. Output can be piped to `cctabs restore --manifest -` on another machine.' },
  },
  async run(ctx) {
    const adapter = requireAdapter()
    const asJson = (ctx.values.json as boolean | undefined) ?? false

    if (asJson) {
      const workspaceRows = await collectSessionRows(adapter, readProcessTable())
      adapter.closeSocket?.()
      console.log(JSON.stringify({ workspaces: workspaceRows }, null, 2))
      return
    }

    const { tabsById, workspaces, tabNames } = await adapter.getAllData()
    const currentTab = adapter.currentTabId()
    const currentWs = adapter.currentWorkspaceId()
    const procRows = readProcessTable()
    const suspended = suspendedTabsIn(adapter, { tabsById, tabNames }, procRows)
    const codex = matchCodexTabs([...tabsById].flatMap(([tabId, blocks]) => { const b = blocks.find((b) => b.view === 'term'); return b ? [{ tabId, name: '', shellPid: b.shellPid }] : [] }), procRows ?? [], [])
    const codexSessions = readCodexSessions()
    const context = contextByTab(tabsById, tabNames, procRows, codexSessions)

    console.log('Sessions')
    console.log('='.repeat(50))

    for (const wsp of workspaces) {
      const { oid, name, tabids } = wsp.workspacedata
      const wsMarker = oid === currentWs ? ' (current)' : ''
      const tabIds = tabids.filter((t) => tabsById.has(t))
      if (!tabIds.length) continue

      console.log(`\nWorkspace: ${name}${wsMarker}`)

      for (const tabId of tabIds) {
        const termBlocks = (tabsById.get(tabId) ?? []).filter((b) => b.view === 'term')
        if (!termBlocks.length) continue

        const name = tabNames.get(tabId) ?? tabId.slice(0, 8)
        const cur = tabId === currentTab ? ' ◄' : ''
        const b = termBlocks[0]
        const cwd = (b.meta?.['cmd:cwd'] ?? '').replace(process.env.HOME ?? '', '~')

        let buffer = adapter.scrollback(b.blockid, BUFFER_ROWS)
        if ((codex.has(tabId) || codexStatus(buffer)) && adapter.screenText) { try { buffer = await adapter.screenText(b.blockid) || buffer } catch { /* retain stream evidence */ } }
        const susp = suspended.get(tabId)
        const onScreen = classifyTerminalBuffer(buffer)
        const status = susp ? 'suspended' : onScreen === 'suspended' && procRows ? 'terminal' : onScreen
        const permissionMode = susp ? susp.record.permissionMode : parsePermissionMode(buffer)

        const statusLabel =
          status === 'suspended' ? `⏸ suspended${susp?.dormant ? ' (dormant — wakes via send/resume, not Enter)' : ''}`
          : status === 'active' ? '● active (turn in flight)'
          : status === 'idle' ? '○ idle (waiting for input)'
          : status === 'unreadable' ? '? unreadable'
          : '  terminal'

        console.log(`  [${tabId.slice(0, 8)}] "${name}"${cur}  ${cwd}`)
        // A suspended tab has no process to ask, but its registry names the session.
        const ctxUsage = susp?.record.sessionId ? contextOfSession(susp.record.sessionId, susp.record.engine, codexSessions) : context.get(tabId)
        console.log(`    ${statusLabel}${permissionMode ? `  ·  ${permissionMode}` : ''}${ctxUsage ? `  ·  ${formatContext(ctxUsage)}` : ''}`)
        // What is in the input box. A suggestion is said to be one, because in
        // scrollback it reads exactly like a draft someone never sent.
        const draft = (status === 'idle' || status === 'active') && adapter.inputDraft
          ? await adapter.inputDraft(b.blockid).catch(() => null)
          : null
        if (draft?.state === 'draft') console.log(`    draft in input box: ${draftPreview(draft.text)}${draft.suggestion ? ` (+ suggested ${draftPreview(draft.suggestion)})` : ''}`)
        else if (draft?.state === 'empty' && draft.suggestion) console.log(`    input box empty · suggestion ${draftPreview(draft.suggestion)} (dim, not typed)`)
        if (susp?.record.sessionId) console.log(`    session ${susp.record.sessionId.slice(0, 8)}… · ${susp.record.dir.replace(process.env.HOME ?? '', '~')}`)
        // An unreadable tab is the one case where the status line alone would
        // mislead, so say what we do know: whether a process is running in it.
        if (status === 'unreadable') {
          console.log(
            b.pid
              ? `    no output captured, but pid ${b.pid} is running — open it to see`
              : '    no output captured and no process — the shell is gone',
          )
        }
        if (status === 'terminal') {
          const lastLine = buffer.split('\n').map((l) => l.trim()).filter(Boolean).at(-1) ?? ''
          if (lastLine) console.log(`    last: ${lastLine.slice(0, 80)}`)
        }
      }
    }
  },
})
