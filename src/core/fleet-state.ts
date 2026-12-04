import { spawnSync } from 'child_process'
import { existsSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'fs'
import { homedir } from 'os'
import { join } from 'path'
import type { ProcRow } from './claude-procs.js'

/**
 * A fleet saved for a restart, and the restart itself, minus the I/O.
 *
 * Two flows share this: `cctabs restart-tabby` (save, close, quit Tabby,
 * reopen it, restore) and `cctabs prepare-reboot` (save and close, then the
 * user reboots and runs `cctabs restore --pending`). What they have in common
 * is a **pending restore**: a saved manifest plus a marker saying it is
 * waiting, so whatever runs next — a restore tab the worker opens, or the user
 * after a reboot — knows there is a fleet to bring back without being told the
 * path.
 *
 * Each rule here is something the hand-run version of this got wrong on
 * 2026-10-15: a manifest of 0 entries reported as saved, a retry loop that
 * nearly overwrote the good save, and closes that had to be done by tab id.
 */

/** Where saved fleets live: `CCTABS_FLEET_DIR`, default `~/.config/cctabs/fleet`. */
export function fleetDir(env: Record<string, string | undefined> = process.env): string {
  return env.CCTABS_FLEET_DIR || join(homedir(), '.config', 'cctabs', 'fleet')
}

export type PendingReason = 'tabby-restart' | 'orca-restart' | 'reboot'

/** "a reboot" / "a Tabby restart" / "an Orca restart", for messages. */
export function pendingReasonText(reason: PendingReason): string {
  return reason === 'reboot' ? 'a reboot' : reason === 'orca-restart' ? 'an Orca restart' : 'a Tabby restart'
}

export interface PendingRestore {
  /** Absolute path of the saved manifest. */
  manifest: string
  /** ISO time it was saved. */
  savedAt: string
  reason: PendingReason
  /** Sessions in the manifest. */
  sessions: number
  /** Passed to `restore --suspend-older-than` when the restore runs. */
  suspendOlderThan?: string
  /** Tabs that had no Claude session, so cannot come back. Named for the report. */
  noSession: string[]
}

export function pendingPath(dir: string = fleetDir()): string {
  return join(dir, 'pending-restore.json')
}

export function readPending(dir: string = fleetDir()): PendingRestore | null {
  const p = pendingPath(dir)
  if (!existsSync(p)) return null
  try {
    const v = JSON.parse(readFileSync(p, 'utf-8')) as PendingRestore
    return v && typeof v.manifest === 'string' && typeof v.savedAt === 'string' ? v : null
  } catch {
    return null
  }
}

/** Atomic: a reader never sees half a marker. */
export function writePending(p: PendingRestore, dir: string = fleetDir()): void {
  mkdirSync(dir, { recursive: true })
  const file = pendingPath(dir)
  const tmp = `${file}.${process.pid}.tmp`
  writeFileSync(tmp, JSON.stringify(p, null, 2) + '\n')
  renameSync(tmp, file)
}

export function clearPending(dir: string = fleetDir()): void {
  try { unlinkSync(pendingPath(dir)) } catch { /* already gone */ }
}

/** A new, never-overwritten path for a save: `manifest-YYYYMMDD-HHMMSS.json`. */
export function stampedManifestPath(now: Date, dir: string = fleetDir()): string {
  const p = (n: number) => String(n).padStart(2, '0')
  const stamp = `${now.getFullYear()}${p(now.getMonth() + 1)}${p(now.getDate())}-${p(now.getHours())}${p(now.getMinutes())}${p(now.getSeconds())}`
  return join(dir, `manifest-${stamp}.json`)
}

/**
 * Is a capture complete enough to close tabs on? Pure.
 *
 * The capture must have seen exactly the tabs the terminal has right after it:
 * a different set means tabs opened or closed mid-capture, or a read came back
 * short. And it must have errors-free entries — a manifest restore can't act on
 * (two tabs sharing a name, say). Either way nothing is closed.
 */
export function checkCapture(o: {
  capturedTabIds: string[]
  liveTabIds: string[]
  errors: string[]
}): { ok: true } | { ok: false; message: string } {
  const captured = new Set(o.capturedTabIds)
  const live = new Set(o.liveTabIds)
  const missed = [...live].filter((t) => !captured.has(t))
  const gone = [...captured].filter((t) => !live.has(t))
  if (missed.length || gone.length) {
    return {
      ok: false,
      message:
        `The tab list changed while saving (${missed.length} tab(s) not captured, ${gone.length} gone since). ` +
        'Nothing was closed. Run it again once tabs have stopped opening and closing.',
    }
  }
  if (o.errors.length) {
    return { ok: false, message: `The saved fleet would not restore cleanly, so nothing was closed:\n  ${o.errors.join('\n  ')}` }
  }
  return { ok: true }
}

/**
 * The entries a restart brings back: only those with a session. Pure.
 *
 * In a manifest, an entry with no session means "start a fresh Claude here".
 * Right for a hand-written manifest, wrong for a restart: a plain shell tab, or
 * the tab that ran the restart, came back as a NEW Claude sitting at the
 * folder-trust dialog, right after the save had said it "won't come back"
 * (measured on Windows, 2026-10-15).
 */
export function restorableEntries<E extends { session_id?: string }>(entries: E[]): E[] {
  return entries.filter((e) => !!e.session_id)
}

/**
 * The suspend age to restore with when the user gave none. Restoring a large
 * fleet all at once is what pushed this machine to load 575 with 96 Claudes;
 * above 30 sessions, sessions idle for 3 days come back suspended (they wake on
 * Enter or `cctabs send`).
 */
export function defaultSuspendAge(sessions: number): string | undefined {
  return sessions > 30 ? '3d' : undefined
}

// ---- the terminal app as a process (Tabby, Orca) ----

export type Platform = 'darwin' | 'linux' | 'win32'

/** A terminal app `restart-app` can quit and reopen. */
export type RestartableApp = 'tabby' | 'orca'

/** What differs between the apps, per platform. Pure data. */
interface AppSpec {
  /** For messages, and the AppleScript application name on macOS. */
  label: string
  /** The main binary inside the macOS bundle: `<label>.app/Contents/MacOS/<this>`. */
  macBinary: string
  /** The image name `tasklist` shows on Windows. */
  winImage: string
  /** The first argv word on Linux. */
  linuxBinary: string
  /**
   * Environment prefixes the app exports into its own terminals. They must not
   * reach the relaunched app: started from inside one of its own panes it
   * would inherit that pane's identity (Orca: `ORCA_TERMINAL_HANDLE`, its
   * agent-hook token) and hand it to every new tab.
   */
  ownEnv: RegExp | null
}

const APPS: Record<RestartableApp, AppSpec> = {
  tabby: { label: 'Tabby', macBinary: 'Tabby', winImage: 'Tabby.exe', linuxBinary: 'tabby', ownEnv: null },
  // Measured on macOS 2026-11-04: `/Applications/Orca.app/Contents/MacOS/Orca`
  // with its helpers under `--type=`, and terminals in a separate
  // `Orca Terminal Host` daemon. The Windows image is checked in the guest.
  orca: { label: 'Orca', macBinary: 'Orca', winImage: 'Orca.exe', linuxBinary: 'orca-ide', ownEnv: /^ORCA_/ },
}

export function appLabel(app: RestartableApp): string {
  return APPS[app].label
}

/**
 * Pids of the app's MAIN process in a `ps` table. Pure.
 *
 * Not "anything named Tabby": macOS helpers live at `…/Tabby Helper.app/…`, so
 * a first-word match finds them too, and Linux Electron helpers are the same
 * binary run with `--type=…`. The same holds for Orca, which is also Electron;
 * its `Orca Terminal Host` daemon lives elsewhere and is not the app.
 */
export function appMainPids(app: RestartableApp, rows: ProcRow[], platform: Platform): number[] {
  const a = APPS[app]
  const esc = (x: string) => x.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  const mac = new RegExp(`(^|/)${esc(a.label)}\\.app/Contents/MacOS/${esc(a.macBinary)}(\\s|$)`)
  const other = new RegExp(`(^|[/\\\\])${esc(a.linuxBinary)}(\\.exe)?(\\s|$)`, 'i')
  return rows
    .filter((r) =>
      platform === 'darwin'
        ? mac.test(r.command) && !/--type=/.test(r.command)
        : other.test(r.command.split(/\s+/, 1)[0] ?? '') && !/--type=/.test(r.command),
    )
    .map((r) => r.pid)
}

export function tabbyMainPids(rows: ProcRow[], platform: Platform): number[] {
  return appMainPids('tabby', rows, platform)
}

/** Does `tasklist /FI "IMAGENAME eq <image>" /NH` show the app running? Pure. */
export function tasklistShows(app: RestartableApp, stdout: string): boolean {
  const image = APPS[app].winImage.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  return new RegExp(`^\\s*${image}\\s`, 'im').test(stdout)
}

export function tasklistShowsTabby(stdout: string): boolean {
  return tasklistShows('tabby', stdout)
}

export function appWinImage(app: RestartableApp): string {
  return APPS[app].winImage
}

/**
 * The app's MAIN process among Windows processes of its image name. Pure.
 *
 * An image name is not enough for Orca: its terminal daemon is also `Orca.exe`,
 * run from `%LOCALAPPDATA%\Orca\daemon-host-profiles\…` (measured 2026-11-04),
 * and on macOS the daemon outlives the app — so "any Orca.exe" would read as
 * "still running" for ever, and killing by image would take the daemon too.
 * The main process is the one NOT under a daemon-host folder, without
 * Electron's `--type=` helper flag, and not started by another process of the
 * same image — Orca also runs `Orca.exe <…>\parcel-watcher-process-entry.js`
 * as a Node-mode child, which has neither marker and no window to close.
 */
export function winMainProcs(rows: Array<{ pid: number; ppid?: number; path?: string; command?: string }>): Array<{ pid: number; path?: string }> {
  const pids = new Set(rows.map((r) => r.pid))
  return rows.filter((r) =>
    !/[\\/]daemon-host[^\\/]*[\\/]/i.test(r.path ?? '') &&
    !/--type=/.test(r.command ?? '') &&
    !(r.ppid !== undefined && pids.has(r.ppid)))
}

/** How to quit and reopen the app on a platform. `exePath` is Windows' (and Linux's) way back. */
export function appLifecycle(app: RestartableApp, platform: Platform, exePath?: string): { quit: string[]; open: string[] } {
  const a = APPS[app]
  if (platform === 'darwin') {
    return {
      // A normal quit, the same as Cmd+Q: the app saves its state and closes cleanly.
      quit: ['osascript', '-e', `tell application "${a.label}" to quit`],
      open: ['open', '-a', a.label],
    }
  }
  if (platform === 'win32') {
    // No /F: ask the window to close, like clicking the X, rather than kill it.
    return { quit: ['taskkill', '/IM', a.winImage], open: [exePath ?? a.winImage] }
  }
  return { quit: ['pkill', '-TERM', '-x', a.linuxBinary], open: [exePath ?? a.linuxBinary] }
}

export function tabbyLifecycle(platform: Platform, exePath?: string): { quit: string[]; open: string[] } {
  return appLifecycle('tabby', platform, exePath)
}

/**
 * Bring the app to the front (macOS). `open -a Tabby` from the detached
 * restart worker does not: in take 2 of the demo (2026-10-26) the reopened
 * window came up behind another app's. Best effort, never fatal.
 */
export function bringAppToFront(app: RestartableApp, platform: Platform): void {
  if (platform !== 'darwin') return
  try { spawnSync('osascript', ['-e', `tell application "${APPS[app].label}" to activate`], { stdio: 'ignore', timeout: 5000 }) } catch { /* best effort */ }
}

export function bringTabbyToFront(platform: Platform): void {
  bringAppToFront('tabby', platform)
}

/**
 * The environment to start the app with. Pure.
 *
 * Never the caller's own. `restart-app` runs inside a Claude, and Claude
 * Code gives the processes its tools run CLAUDECODE, CLAUDE_CODE_SESSION_ID,
 * its Remote Control session, a messaging socket and CLAUDE_CODE_CHILD_SESSION=1.
 * `open -a Tabby` passed all of that to the new Tabby (measured 2026-10-15,
 * macOS), and Tabby passes its environment to every tab: each Claude started
 * there believed it was a sub-session and **saved no transcript**
 * ("Transcript saving is off — inherited CLAUDE_CODE_CHILD_SESSION marker"),
 * and carried another session's id. A backend preset's ANTHROPIC_BASE_URL would
 * have pointed every tab at that backend.
 *
 * macOS gets what the Dock would give it: a short allowlist. Elsewhere,
 * where an allowlist would drop what the platform needs (SystemRoot on
 * Windows, DISPLAY and friends on Linux), Claude's and cctabs' own variables
 * are removed instead, plus the app's own (see AppSpec.ownEnv).
 */
export function appLaunchEnv(app: RestartableApp, env: Record<string, string | undefined>, platform: Platform): Record<string, string> {
  const out: Record<string, string> = {}
  if (platform === 'darwin') {
    for (const k of ['HOME', 'USER', 'LOGNAME', 'SHELL', 'TMPDIR', 'PATH', 'LANG', 'LC_ALL', 'LC_CTYPE', 'SSH_AUTH_SOCK', '__CF_USER_TEXT_ENCODING']) {
      const v = env[k]
      if (v !== undefined) out[k] = v
    }
    return out
  }
  const own = APPS[app].ownEnv
  for (const [k, v] of Object.entries(env)) {
    if (v === undefined || /^(CLAUDE|ANTHROPIC_|CCTABS_)/i.test(k) || (own && own.test(k))) continue
    out[k] = v
  }
  return out
}

export function tabbyLaunchEnv(env: Record<string, string | undefined>, platform: Platform): Record<string, string> {
  return appLaunchEnv('tabby', env, platform)
}
