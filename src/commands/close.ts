import { define } from 'gunshi'
import { consola } from 'consola'
import { waitForTabExit } from '../core/tab-exit.js'
import { requireAdapter } from '../core/adapter.js'
import { readProcessTable } from '../core/claude-procs.js'
import { removeRecord } from '../core/suspend.js'
import { suspendedTabsIn } from '../core/suspend-ops.js'

export const closeCommand = define({
  name: 'close',
  description: 'Close a tab by name or ID prefix',
  args: {
    tab: { type: 'positional', description: 'Tab name or ID prefix' },
  },
  async run(ctx) {
    const query = ctx.positionals[1]
    if (!query) { consola.error('Tab name or ID is required'); process.exit(1) }
    const adapter = requireAdapter()
    const { tabsById, tabNames } = await adapter.getAllData()
    const matches = adapter.resolveTab(query, tabsById, tabNames)
    if (!matches.length) { consola.error(`No tab matching '${query}' (tabs in workspaces with no open window are not visible — open that workspace first)`); process.exit(1) }
    if (matches.length > 1) {
      consola.error(`Multiple tabs match '${query}':`)
      for (const tid of matches) consola.log(`  "${tabNames.get(tid)}"  [${tid.slice(0, 8)}]`)
      process.exit(1)
    }
    const tabId = matches[0]
    const name = tabNames.get(tabId) ?? tabId.slice(0, 8)
    // Closing a suspended tab is putting that session down, not moving it:
    // forget it, or a later tab that happens to take the name would inherit it.
    const susp = suspendedTabsIn(adapter, { tabsById, tabNames }, readProcessTable()).get(tabId)
    const blocks = tabsById.get(tabId) ?? []
    for (const b of blocks) adapter.deleteBlock(b.blockid)
    if (susp?.record.sessionId) removeRecord(susp.record.sessionId)
    // The close request returning is not the tab being gone: Orca answers at
    // once and drops the pane ~1.5s later (measured), so a `list` right after
    // still showed it. Wait for the tab and its shell, as fleet commands do.
    const exit = await waitForTabExit(adapter, tabId, blocks[0]?.shellPid, 10_000)
    adapter.closeSocket()
    if (!exit.tabGone) consola.warn(`Asked to close "${name}" [${tabId.slice(0, 8)}], but it is still in the tab list after 10s.`)
    else if (!exit.processGone) consola.warn(`Closed "${name}" [${tabId.slice(0, 8)}], but its shell (pid ${blocks[0]?.shellPid}) is still running.`)
    else consola.success(`Closed "${name}" [${tabId.slice(0, 8)}]`)
  },
})
