import { describe, it, expect } from 'bun:test'
import { mkdtempSync, writeFileSync } from 'fs'
import { tmpdir } from 'os'
import { join } from 'path'
import {
  checkCapture, clearPending, restorableEntries, defaultSuspendAge, pendingPath, readPending, stampedManifestPath,
  tabbyLaunchEnv, tabbyLifecycle, tabbyMainPids, tasklistShowsTabby, writePending, type PendingRestore,
  appMainPids, appLifecycle, appLaunchEnv, tasklistShows, pendingReasonText, winMainProcs,
} from './fleet-state.js'

describe('checkCapture', () => {
  it('accepts a capture that saw exactly the tabs the terminal has', () => {
    expect(checkCapture({ capturedTabIds: ['a', 'b'], liveTabIds: ['b', 'a'], errors: [] })).toEqual({ ok: true })
  })
  it('refuses when a read came back short — the 0-entry manifest of 2026-10-15', () => {
    const r = checkCapture({ capturedTabIds: [], liveTabIds: ['a', 'b'], errors: [] })
    expect(r.ok).toBe(false)
  })
  it('refuses when tabs changed mid-capture', () => {
    expect(checkCapture({ capturedTabIds: ['a', 'gone'], liveTabIds: ['a'], errors: [] }).ok).toBe(false)
  })
  it('refuses a fleet that would not restore cleanly, and says why', () => {
    const r = checkCapture({ capturedTabIds: ['a'], liveTabIds: ['a'], errors: ['dal: two tabs share this name'] })
    expect(r).toMatchObject({ ok: false })
    expect((r as { message: string }).message).toContain('dal: two tabs share this name')
  })
})

describe('pending restore marker', () => {
  const dir = mkdtempSync(join(tmpdir(), 'cctabs-fleet-'))
  const p: PendingRestore = { manifest: '/x/manifest.json', savedAt: '2026-10-15T12:00:00.000Z', reason: 'reboot', sessions: 96, suspendOlderThan: '3d', noSession: ['OS default'] }
  it('round-trips, and clears', () => {
    expect(readPending(dir)).toBeNull()
    writePending(p, dir)
    expect(readPending(dir)).toEqual(p)
    clearPending(dir)
    expect(readPending(dir)).toBeNull()
  })
  it('reads a damaged marker as none rather than throwing', () => {
    writeFileSync(pendingPath(dir), '{"manifest":')
    expect(readPending(dir)).toBeNull()
  })
})

describe('stampedManifestPath', () => {
  it('is dated to the second, so a save never overwrites another', () => {
    expect(stampedManifestPath(new Date(2026, 9, 15, 14, 31, 5), '/d')).toBe('/d/manifest-20261015-143105.json')
  })
})

describe('defaultSuspendAge', () => {
  it('suspends idle sessions only for a large fleet', () => {
    expect(defaultSuspendAge(96)).toBe('3d')
    expect(defaultSuspendAge(30)).toBeUndefined()
  })
})

describe('tabbyMainPids', () => {
  const rows = (cmds: string[]) => cmds.map((command, i) => ({ pid: 100 + i, ppid: 1, command }))
  it('finds the macOS main process and not its helpers', () => {
    // Real command lines from this machine: the helpers' path has a space in
    // "Tabby Helper.app", so a first-word match ends in ".../Tabby" too.
    const r = rows([
      '/Applications/Tabby.app/Contents/MacOS/Tabby',
      '/Applications/Tabby.app/Contents/Frameworks/Tabby Helper.app/Contents/MacOS/Tabby Helper --type=utility',
      '/Applications/Tabby.app/Contents/Frameworks/Tabby Helper (Renderer).app/Contents/MacOS/Tabby Helper (Renderer) --type=renderer',
      '/Applications/Tabby.app/Contents/Frameworks/Electron Framework.framework/Helpers/chrome_crashpad_handler',
      'vim /Users/x/notes/Tabby.md',
    ])
    expect(tabbyMainPids(r, 'darwin')).toEqual([100])
  })
  it('finds the Linux main process and not the Electron children', () => {
    const r = rows(['/opt/Tabby/tabby', '/opt/Tabby/tabby --type=renderer --enable-sandbox', 'grep tabby'])
    expect(tabbyMainPids(r, 'linux')).toEqual([100])
  })
})

describe('tasklistShowsTabby', () => {
  it('reads tasklist output', () => {
    expect(tasklistShowsTabby('\r\nTabby.exe                    12345 Console                    1    210,000 K\r\n')).toBe(true)
    expect(tasklistShowsTabby('INFO: No tasks are running which match the specified criteria.\r\n')).toBe(false)
  })
})

describe('tabbyLifecycle', () => {
  it('quits gracefully everywhere — never a kill', () => {
    expect(tabbyLifecycle('darwin').quit).toEqual(['osascript', '-e', 'tell application "Tabby" to quit'])
    expect(tabbyLifecycle('win32').quit).not.toContain('/F')
    expect(tabbyLifecycle('linux').quit).toContain('-TERM')
  })
  it('reopens Windows and Linux from the path the running Tabby had', () => {
    expect(tabbyLifecycle('win32', 'C:\\\\Users\\\\x\\\\AppData\\\\Local\\\\Programs\\\\Tabby\\\\Tabby.exe').open[0]).toContain('Tabby.exe')
    expect(tabbyLifecycle('darwin').open).toEqual(['open', '-a', 'Tabby'])
  })
})

describe('tabbyLaunchEnv', () => {
  // What the worker had on 2026-10-15, inherited from the Claude that ran restart-tabby.
  const leaked = {
    HOME: '/Users/x', USER: 'x', SHELL: '/bin/zsh', PATH: '/usr/bin:/bin', TMPDIR: '/tmp/',
    CLAUDECODE: '1', CLAUDE_CODE_CHILD_SESSION: '1', CLAUDE_CODE_SESSION_ID: 'a7829faa-9bda-4f95-b42c-0a7e004936ef',
    CLAUDE_CODE_BRIDGE_SESSION_ID: 'session_x', CLAUDE_CODE_MESSAGING_SOCKET: '/tmp/cc-socks/1.sock', CLAUDE_PID: '30125',
    CLAUDE_CONFIG_DIR: '/Users/x/.claude-other', ANTHROPIC_BASE_URL: 'https://backend.example', CCTABS_TABBY_PORT: '3397',
    SystemRoot: 'C:\\Windows', DISPLAY: ':0',
  }
  const claudeish = (env: Record<string, string>) => Object.keys(env).filter((k) => /^(CLAUDE|ANTHROPIC_|CCTABS_)/i.test(k))

  it('gives macOS Tabby a Dock-like environment, nothing of the Claude it came from', () => {
    const env = tabbyLaunchEnv(leaked, 'darwin')
    expect(claudeish(env)).toEqual([])
    expect(env).toMatchObject({ HOME: '/Users/x', SHELL: '/bin/zsh', PATH: '/usr/bin:/bin' })
    expect(env.DISPLAY).toBeUndefined()
  })
  it('strips Claude, backend and cctabs variables elsewhere, and keeps what the platform needs', () => {
    for (const p of ['win32', 'linux'] as const) {
      const env = tabbyLaunchEnv(leaked, p)
      expect(claudeish(env)).toEqual([])
      expect(env.SystemRoot).toBe('C:\\Windows')
      expect(env.DISPLAY).toBe(':0')
    }
  })
})

describe('restorableEntries', () => {
  it('drops tabs with no session, so a restart never brings a shell back as a fresh Claude', () => {
    const e = [{ name: 'a', session_id: 's1' }, { name: 'rt-driver' }, { name: 'b', session_id: 's2' }]
    expect(restorableEntries(e).map((x) => x.name)).toEqual(['a', 'b'])
  })
})

it('restart-tabby and prepare-reboot saves keep resumable Codex entries only', () => {
  const entries = [{ name: 'cx', engine: 'codex', session_id: 'id', dir: '/scratch' }, { name: 'unresolved-cx', engine: 'codex', dir: '/scratch' }]
  const saved = restorableEntries(entries)
  expect(saved).toEqual([entries[0]])
})

describe('the Orca app (restart-app)', () => {
  const rows = (cmds: string[]) => cmds.map((command, i) => ({ pid: 100 + i, ppid: 1, command }))
  it('finds Orca\'s main process, not its helpers or its terminal daemon', () => {
    const r = rows([
      '/Applications/Orca.app/Contents/MacOS/Orca',
      '/Applications/Orca.app/Contents/Frameworks/Orca Helper (Renderer).app/Contents/MacOS/Orca Helper (Renderer) --type=renderer',
      '/Users/u/Library/Application Support/orca/daemon-host/macos/terminal-host-ab/app.noindex/Orca Terminal Host.app/Contents/MacOS/Orca Terminal Host',
    ])
    expect(appMainPids('orca', r, 'darwin')).toEqual([100])
  })
  it('quits and reopens by app name on macOS, by image on Windows', () => {
    expect(appLifecycle('orca', 'darwin')).toEqual({ quit: ['osascript', '-e', 'tell application "Orca" to quit'], open: ['open', '-a', 'Orca'] })
    expect(appLifecycle('orca', 'win32', 'C:\\Orca\\Orca.exe')).toEqual({ quit: ['taskkill', '/IM', 'Orca.exe'], open: ['C:\\Orca\\Orca.exe'] })
    expect(tasklistShows('orca', '\r\nOrca.exe                    12345 Console                    1    210,000 K\r\n')).toBe(true)
    expect(tasklistShows('orca', '\r\nTabby.exe                   12345 Console                    1    210,000 K\r\n')).toBe(false)
  })
  it('keeps the pane identity Orca exported out of the relaunched Orca (non-macOS)', () => {
    const env = appLaunchEnv('orca', { PATH: 'p', SystemRoot: 'C:\\Windows', ORCA_TERMINAL_HANDLE: 'term_x', ORCA_AGENT_HOOK_TOKEN: 't', CLAUDECODE: '1' }, 'win32')
    expect(env).toEqual({ PATH: 'p', SystemRoot: 'C:\\Windows' })
    // Tabby's launch env is unchanged by the Orca rule.
    expect(appLaunchEnv('tabby', { PATH: 'p', ORCA_TERMINAL_HANDLE: 'x' }, 'win32')).toEqual({ PATH: 'p', ORCA_TERMINAL_HANDLE: 'x' })
  })
  it('names the pending reason per app', () => {
    expect(pendingReasonText('orca-restart')).toBe('an Orca restart')
    expect(pendingReasonText('tabby-restart')).toBe('a Tabby restart')
    expect(pendingReasonText('reboot')).toBe('a reboot')
  })
})

describe('winMainProcs', () => {
  it('keeps Orca\'s app process and drops its terminal daemon and helpers', () => {
    const rows = [
      { pid: 1, path: 'C:\\Users\\dev\\AppData\\Local\\Programs\\orca\\Orca.exe', command: '"C:\\Users\\dev\\AppData\\Local\\Programs\\orca\\Orca.exe"' },
      { pid: 2, path: 'C:\\Users\\dev\\AppData\\Local\\Orca\\daemon-host-profiles\\7f47\\1.4.248\\build-fd\\Orca.exe', command: 'Orca.exe --max-semi-space-size=1' },
      { pid: 3, path: 'C:\\Users\\dev\\AppData\\Local\\Programs\\orca\\Orca.exe', command: 'Orca.exe --type=renderer' },
    ]
    expect(winMainProcs(rows).map((r) => r.pid)).toEqual([1])
  })
  it('drops a Node-mode child of the app, which has no helper flag (measured: parcel-watcher)', () => {
    const app = 'C:\\Users\\dev\\AppData\\Local\\Programs\\orca\\Orca.exe'
    const rows = [
      { pid: 8488, ppid: 6016, path: app, command: `"${app}"` },
      { pid: 3772, ppid: 8488, path: app, command: `${app} C:\\...\\parcel-watcher-process-entry.js` },
    ]
    expect(winMainProcs(rows).map((r) => r.pid)).toEqual([8488])
  })
})
