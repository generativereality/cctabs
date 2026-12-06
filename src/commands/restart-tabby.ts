import { spawn, spawnSync } from 'child_process'
import { closeSync, mkdirSync, openSync, readlinkSync, writeFileSync } from 'fs'
import { homedir } from 'os'
import { join } from 'path'
import { define } from 'gunshi'
import { consola } from 'consola'
import { requireAdapter, type TerminalAdapter } from '../core/adapter.js'
import { detectTerminal } from '../core/terminal.js'
import { readOwnProcessTable } from '../core/claude-procs.js'
import { resolveTabShell, tabLaunchArgv, shellQuoteArg } from '../core/shell.js'
import { gatherManifest, manifestJson, reportManifest } from './manifest.js'
import { withoutInvalid } from '../core/fleet-manifest.js'
import {
  checkCapture, defaultSuspendAge, restorableEntries, fleetDir, readPending, stampedManifestPath, appLifecycle,
  bringAppToFront, appLaunchEnv, appMainPids, tasklistShows, appLabel, appWinImage, winMainProcs, writePending,
  type PendingReason, type Platform, type RestartableApp,
} from '../core/fleet-state.js'
import { OrcaAdapter, orcaAppUp } from '../core/orca.js'

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms))

function platformOrExit(): Platform {
  const p = process.platform
  if (p === 'darwin' || p === 'linux' || p === 'win32') return p
  consola.error(`Restarting the terminal app isn't supported on ${p}.`)
  process.exit(1)
}

/**
 * Save the fleet, check the save, and close every tab but this one.
 * Shared by `restart-tabby` and `prepare-reboot`; returns the caller's tab id.
 */
export async function saveAndClose(
  adapter: TerminalAdapter,
  opts: { reason: PendingReason; yes: boolean; suspendOlderThan?: string; allRunning?: boolean; then: string },
): Promise<string> {
  const selfTab = adapter.currentTabId()
  if (!selfTab) {
    consola.error('cctabs could not tell which tab it is running in, so it cannot keep this one open. Run it from inside a Tabby or Orca tab.')
    process.exit(1)
  }

  // -- save --
  // The calling session is kept in: it ends with Tabby too, and comes back in
  // the restore like every other.
  const { result, rows } = await gatherManifest(adapter, { includeSelf: true })
  const liveTabIds = adapter.blocksList().filter((b) => b.view === 'term').map((b) => b.tabid)
  const errors = result.problems.filter((p) => p.severity === 'error').map((p) => `${p.name}: ${p.message}`)
  const check = checkCapture({ capturedTabIds: rows.map((r) => r.tab_id), liveTabIds, errors })
  reportManifest(result)
  if (!check.ok) {
    consola.error(check.message)
    process.exit(1)
  }
  const entries = restorableEntries(withoutInvalid(result))
  const noSession = result.problems.filter((p) => p.code === 'no-session').map((p) => p.name)
  const manifestPath = stampedManifestPath(new Date())
  mkdirSync(fleetDir(), { recursive: true })
  writeFileSync(manifestPath, manifestJson(entries))
  const withSession = entries.length
  const suspendAge = opts.allRunning ? undefined : (opts.suspendOlderThan ?? defaultSuspendAge(withSession))

  const others = [...new Set(liveTabIds)].filter((t) => t !== selfTab)
  consola.success(`Saved ${withSession} session(s) → ${manifestPath}`)
  if (noSession.length) consola.warn(`${noSession.length} tab(s) have no Claude session and won't come back: ${noSession.join(', ')}`)
  consola.info(
    `Then: close the ${others.length} other tab(s) by id, ${opts.then}` +
    (suspendAge ? ` Sessions idle for more than ${suspendAge} come back suspended (they wake on Enter or \`cctabs send\`); --all-running to start every one.` : ''),
  )

  if (!opts.yes) {
    if (!process.stdin.isTTY) {
      // An agent, most likely. The question is the user's to answer.
      consola.error(`Not closing anything without a confirmation, and there is no terminal to ask in. Confirm with the user, then run again with --yes. The save is kept at ${manifestPath}.`)
      process.exit(1)
    }
    const ok = await consola.prompt('Proceed?', { type: 'confirm', initial: false })
    if (ok !== true) {
      consola.info(`Nothing closed. The save is kept at ${manifestPath}.`)
      process.exit(0)
    }
  }

  writePending({
    manifest: manifestPath,
    savedAt: new Date().toISOString(),
    reason: opts.reason,
    sessions: withSession,
    ...(suspendAge ? { suspendOlderThan: suspendAge } : {}),
    noSession,
  })

  // -- close, by id --
  for (const tabId of others) {
    try { adapter.deleteBlock(tabId) } catch (err) { consola.warn(`Closing ${tabId.slice(0, 8)}: ${(err as Error).message}`) }
  }
  // Checked against the terminal's own list, not taken on trust.
  const deadline = Date.now() + 60_000
  let left = others
  while (Date.now() < deadline) {
    try {
      const now = new Set(adapter.blocksList().map((b) => b.tabid))
      left = others.filter((t) => now.has(t))
      if (!left.length) break
    } catch { /* a slow read is not an answer; keep waiting */ }
    await sleep(1000)
  }
  if (left.length) {
    consola.error(`${left.length} tab(s) are still open: ${left.map((t) => t.slice(0, 8)).join(', ')}. The fleet is saved and marked pending; close them, then carry on.`)
    process.exit(1)
  }
  consola.success(`Closed ${others.length} tab(s). Only this one is left.`)
  return selfTab
}

/** The app a restart is for: the terminal this runs in, when it is one we can restart. */
function restartableHere(): RestartableApp | null {
  const t = detectTerminal()
  return t === 'tabby' || t === 'orca' ? t : null
}

const RESTART_ARGS = {
  yes: { type: 'boolean', short: 'y', description: 'Skip the confirmation' },
  'suspend-older-than': { type: 'string', description: 'Bring back sessions idle for longer than this suspended (90m, 12h, 3d, 2w). Default: 3d when there are more than 30 sessions.' },
  'all-running': { type: 'boolean', description: 'Bring every session back running, however many' },
} as const

async function runRestartApp(values: { yes?: boolean; 'suspend-older-than'?: string; 'all-running'?: boolean }): Promise<void> {
  const platform = platformOrExit()
  const app = restartableHere()
  if (!app && detectTerminal() === 'herdr') {
    // Herdr's server outlives its window: closing the client (ctrl+b q) and
    // running `herdr` again reattaches with every pane still running, so there
    // is no app restart to protect tabs from.
    consola.error('Herdr needs no restart-app: detach with ctrl+b q and run `herdr` again; your panes keep running. To restart its server, use `cctabs prepare-reboot` first.')
    process.exit(1)
  }
  if (!app) { consola.error('Run this from inside a Tabby or Orca tab.'); process.exit(1) }
  const label = appLabel(app)
  if (platform === 'win32') consola.warn(`Restarting ${label} on Windows is less tested than on macOS. If ${label} does not come back, start it yourself and run \`cctabs restore --pending\`.`)
  const adapter = requireAdapter()
  // Orca opens a terminal only inside one of its projects, so the restore tab
  // goes where this one is rather than into the home folder.
  const selfCwd = app === 'orca' ? adapter.blocksList().find((b) => b.tabid === adapter.currentTabId())?.meta?.['cmd:cwd'] : undefined
  const selfTab = await saveAndClose(adapter, {
    reason: app === 'orca' ? 'orca-restart' : 'tabby-restart',
    yes: !!values.yes,
    suspendOlderThan: values['suspend-older-than'],
    allRunning: !!values['all-running'],
    then: `close this tab, quit ${label}, reopen it, and restore everything in a new tab.`,
  })
  startRestartWorker(selfTab, app, selfCwd)
}

export const restartAppCommand = define({
  name: 'restart-app',
  description: 'Restart the terminal app (Tabby or Orca) without losing tabs: save every session, close the other tabs, quit and reopen the app, then restore them all in a new tab',
  args: RESTART_ARGS,
  async run(ctx) {
    await runRestartApp(ctx.values)
  },
})

/** The old name, kept: scripts and the skill text in users' caches use it. */
export const restartTabbyCommand = define({
  name: 'restart-tabby',
  description: 'Same as `restart-app` (kept under its old name). Restarts the terminal app — Tabby or Orca — without losing tabs',
  args: RESTART_ARGS,
  async run(ctx) {
    await runRestartApp(ctx.values)
  },
})

/**
 * Hand the rest to a detached worker: this process, the Claude that ran it and
 * this tab are all about to go. Detached = its own session (POSIX) / process
 * group (Windows), so the hangup that ends this tab's processes misses it.
 */
export function startRestartWorker(selfTab: string, app: RestartableApp = 'tabby', cwd?: string): void {
  mkdirSync(fleetDir(), { recursive: true })
  const log = join(fleetDir(), `restart-${Date.now()}.log`)
  const args = [process.argv[1], 'restart-app-worker', '--app', app, '--self-tab', selfTab, ...(cwd ? ['--cwd', cwd] : [])]
  if (process.platform === 'win32' && app === 'orca') {
    startOutsideThePane(log, args)
  } else {
    const fd = openSync(log, 'a')
    const child = spawn(process.execPath, args, {
      detached: true,
      stdio: ['ignore', fd, fd],
      windowsHide: true,
    })
    child.unref()
    closeSync(fd)
  }
  consola.success(`Handed over to the restart worker. This tab closes in a few seconds; ${appLabel(app)} reopens with a tab running the restore.`)
  consola.info(`Log: ${log}`)
}

/**
 * Start the worker so that closing this pane cannot take it down (Orca on
 * Windows). Orca kills a pane's whole process tree when the pane closes —
 * DETACHED children included: measured 2026-11-04, a detached Node child
 * stopped at the moment its pane was closed, while the same child outlived its
 * parent exiting. The worker closes this very pane, so started the usual way
 * it would kill itself before quitting Orca.
 *
 * Explorer starts it instead: `explorer.exe <file>.vbs` opens the script with
 * the user's script host as EXPLORER's child — outside the pane, in the same
 * desktop session (the worker relaunches Orca there, so it has to be). The
 * script runs the worker hidden, its output into the log. Explorer's
 * environment is the user's, not ours, so what the worker needs from this one
 * goes on its command line or into the script.
 */
function startOutsideThePane(log: string, args: string[]): void {
  const q = (s: string) => `"${s.replace(/"/g, '""')}"`
  // cmd /c "<node> <args…> >> <log> 2>&1", every word quoted for cmd; then each
  // `"` doubled once more for the VBScript string literal around it.
  const inner = [process.execPath, ...args].map((a) => `"${a}"`).join(' ') + ` >> "${log}" 2>&1`
  const run = `cmd.exe /d /s /c "${inner}"`
  const env = ['CCTABS_FLEET_DIR', 'CCTABS_ORCA_BIN'].filter((k) => process.env[k])
    .map((k) => `sh.Environment("Process")(${q(k)}) = ${q(process.env[k]!)}`)
  const vbs = [
    'Set sh = CreateObject("WScript.Shell")',
    ...env,
    `sh.Run ${q(run)}, 0, False`,
  ].join('\r\n') + '\r\n'
  const path = log.replace(/\.log$/, '.vbs')
  writeFileSync(path, vbs)
  spawn('explorer.exe', [path], { detached: true, stdio: 'ignore' }).unref()
}

export const prepareRebootCommand = define({
  name: 'prepare-reboot',
  description: 'Get ready to restart the computer: save every session and close the other tabs. After the reboot, run `cctabs restore --pending`',
  args: {
    yes: { type: 'boolean', short: 'y', description: 'Skip the confirmation' },
    'suspend-older-than': { type: 'string', description: 'When restoring, bring back sessions idle for longer than this suspended (90m, 12h, 3d, 2w). Default: 3d when there are more than 30 sessions.' },
    'all-running': { type: 'boolean', description: 'When restoring, bring every session back running' },
  },
  async run(ctx) {
    platformOrExit()
    const terminal = detectTerminal()
    if (terminal !== 'tabby' && terminal !== 'orca' && terminal !== 'herdr') { consola.error('Run this from inside a Tabby, Orca or Herdr tab.'); process.exit(1) }
    await saveAndClose(requireAdapter(), {
      reason: 'reboot',
      yes: !!ctx.values.yes,
      suspendOlderThan: ctx.values['suspend-older-than'] as string | undefined,
      allRunning: !!ctx.values['all-running'],
      then: 'and leave this one for you.',
    })
    consola.success(`Ready. Restart the computer now. Afterwards, open ${terminal === 'orca' ? 'Orca' : terminal === 'herdr' ? 'Herdr' : 'Tabby'} and run: cctabs restore --pending`)
  },
})

// ---- the detached worker ----

function log(msg: string): void {
  console.log(`[${new Date().toISOString()}] ${msg}`)
}

/** The app's main processes on Windows, by executable path (see winMainProcs). */
function winAppProcs(app: RestartableApp): Array<{ pid: number; path?: string }> {
  const r = spawnSync('powershell', ['-NoProfile', '-NonInteractive', '-Command',
    `@(Get-CimInstance Win32_Process -Filter "Name='${appWinImage(app)}'" | ForEach-Object { [pscustomobject]@{ pid = $_.ProcessId; ppid = $_.ParentProcessId; path = $_.ExecutablePath; command = $_.CommandLine } }) | ConvertTo-Json -Compress`,
  ], { encoding: 'utf-8', timeout: 20000 })
  try {
    const parsed = JSON.parse(r.stdout || '[]') as unknown
    const rows = (Array.isArray(parsed) ? parsed : [parsed]) as Array<{ pid: number; ppid?: number; path?: string; command?: string }>
    return winMainProcs(rows.filter((x) => x && typeof x.pid === 'number'))
  } catch {
    // Can't read CIM: fall back to the image name, as before.
    const t = spawnSync('tasklist', ['/FI', `IMAGENAME eq ${appWinImage(app)}`, '/NH'], { encoding: 'utf-8' })
    return tasklistShows(app, t.stdout ?? '') ? [{ pid: -1 }] : []
  }
}

function appRunning(app: RestartableApp, platform: Platform): boolean {
  if (platform === 'win32') return winAppProcs(app).length > 0
  // Only this user's app: another account's must not hold the reopen.
  return appMainPids(app, readOwnProcessTable() ?? [], platform).length > 0
}

/** Where to start the app again from, read off the running process. macOS reopens by app name. */
function appExePath(app: RestartableApp, platform: Platform): string | undefined {
  try {
    if (platform === 'win32') return winAppProcs(app).find((p) => p.path)?.path
    if (platform === 'linux') {
      const pid = appMainPids(app, readOwnProcessTable() ?? [], platform)[0]
      return pid ? readlinkSync(`/proc/${pid}/exe`) : undefined
    }
  } catch { /* fall back to the name on PATH */ }
  return undefined
}

async function pluginAnswers(port: string): Promise<boolean> {
  try {
    const r = await fetch(`http://127.0.0.1:${port}/api/health`, { headers: { connection: 'close' }, signal: AbortSignal.timeout(5000) })
    return r.ok
  } catch {
    return false
  }
}

/** Ready to take a new tab: Tabby's plugin answers, or Orca's runtime and window are up. */
async function appReady(app: RestartableApp): Promise<boolean> {
  return app === 'orca' ? orcaAppUp() : pluginAnswers(process.env.CCTABS_TABBY_PORT ?? '3300')
}

const WORKER_ARGS = {
  app: { type: 'string', description: 'tabby or orca' },
  'self-tab': { type: 'string', description: 'The tab restart-app ran in' },
  cwd: { type: 'string', description: 'Where to open the restore tab (Orca: a folder Orca knows)' },
} as const

async function runWorker(values: { app?: string; 'self-tab'?: string; cwd?: string }): Promise<void> {
  const platform = platformOrExit()
  const app: RestartableApp = values.app === 'orca' ? 'orca' : 'tabby'
  const label = appLabel(app)
  const selfTab = values['self-tab']
  const pending = readPending()
  if (!pending) { log('No pending restore — nothing to do.'); process.exit(1) }
  log(`Restarting ${label} for a pending restore of ${pending.sessions} session(s) from ${pending.manifest}`)

  // Let restart-app print and exit before its tab goes.
  await sleep(1500)
  const exePath = appExePath(app, platform)

  // Close the last tab ourselves. Its Claude is a running process, and on
  // quit Tabby asks "is still running. Close?" for any such tab — a dialog
  // that would hold the quit until someone clicks it.
  const adapter = app === 'orca' ? new OrcaAdapter() : requireAdapter()
  if (selfTab) {
    try { adapter.deleteBlock(selfTab); log(`Closed tab ${selfTab.slice(0, 8)}`) } catch (err) { log(`Closing ${selfTab.slice(0, 8)} failed: ${(err as Error).message}`) }
  }
  // Tabby saves the tab list it reopens with 1s (debounced) after a change.
  // Quit before that and it brings back the tabs just closed, racing the
  // restore with Claudes of its own. Orca gets the same margin.
  await sleep(3000)

  const { quit: quitByName, open } = appLifecycle(app, platform, exePath)
  // On Windows, close the main process by pid rather than every process of its
  // image name, which for Orca includes its terminal daemon (see winMainProcs).
  const mainPids = platform === 'win32' ? winAppProcs(app).map((p) => p.pid).filter((p) => p > 0) : []
  const quit = mainPids.length ? ['taskkill', ...mainPids.flatMap((p) => ['/PID', String(p)])] : quitByName
  log(`Quitting ${label}: ${quit.join(' ')}`)
  spawnSync(quit[0], quit.slice(1), { stdio: 'ignore' })
  const quitBy = Date.now() + 60_000
  while (Date.now() < quitBy && appRunning(app, platform)) await sleep(500)
  if (appRunning(app, platform)) {
    log(`${label} is still running after 60s — a dialog may be waiting for an answer. Not reopening it. Quit it yourself, start it again, and run: cctabs restore --pending`)
    process.exit(1)
  }
  log(`${label} has exited.`)

  await sleep(1000)
  log(`Starting ${label}: ${open.join(' ')}`)
  // The app gets a clean environment, never this one — see appLaunchEnv.
  spawn(open[0], open.slice(1), { detached: true, stdio: 'ignore', windowsHide: false, env: appLaunchEnv(app, process.env, platform) }).unref()
  const upBy = Date.now() + 120_000
  let up = false
  while (Date.now() < upBy && !(up = await appReady(app))) await sleep(1000)
  if (!up) {
    log(`${label} did not come up within 120s of starting it. Open a tab yourself and run: cctabs restore --pending`)
    process.exit(1)
  }
  log(`${label} is up.`)
  bringAppToFront(app, platform)
  // A moment for the app to finish its own startup before a tab is added.
  await sleep(2000)

  const shell = resolveTabShell()
  const self = [process.execPath, process.argv[1]]
  const body = shell.posix
    ? `${self.map(shellQuoteArg).join(' ')} restore --pending`
    : `${self.map((s) => `"${s}"`).join(' ')} restore --pending`
  try {
    const fresh = app === 'orca' ? new OrcaAdapter() : requireAdapter()
    const cwd = app === 'orca' && values.cwd ? values.cwd : homedir()
    const tab = await fresh.openTabDirect!({ cwd, title: 'cctabs restore', command: shell.command, args: tabLaunchArgv(shell, body) })
    bringAppToFront(app, platform)
    log(`Opened the restore tab ${tab.tabId.slice(0, 8)}. Done here.`)
  } catch (err) {
    log(`Could not open the restore tab: ${(err as Error).message}. Open one yourself and run: cctabs restore --pending`)
    process.exit(1)
  }
}

export const restartAppWorkerCommand = define({
  name: 'restart-app-worker',
  description: '(internal) The detached half of `restart-app`. Not for running by hand.',
  args: WORKER_ARGS,
  async run(ctx) {
    await runWorker(ctx.values)
  },
})

/** The old worker name: a worker started by an older CLI is never this one, but keep the door. */
export const restartTabbyWorkerCommand = define({
  name: 'restart-tabby-worker',
  description: '(internal) The old name of `restart-app-worker`.',
  args: WORKER_ARGS,
  async run(ctx) {
    await runWorker(ctx.values)
  },
})
