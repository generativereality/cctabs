import { describe, it, expect } from 'bun:test'
import {
  blocksFromTerminals,
  composeScrollback,
  deliveryFromReceipt,
  draftFromScreen,
  draftWithOrca,
  probeVerdict,
  DRAFT_PROBE,
  enclosingWorkspace,
  pathKey,
  orcaLaunchLine,
  ORCA_INLINE_MAX,
  orcaBinCandidates,
  OrcaCommandError,
  parseEnvelope,
  pidsFromMemory,
  paneNames,
  shellsUnderLogins,
  statusFromAgentState,
} from './orca.js'

describe('parseEnvelope', () => {
  it('returns result on ok', () => {
    expect(parseEnvelope<{ a: number }>('x', '{"ok":true,"result":{"a":1}}')).toEqual({ a: 1 })
  })
  it('throws the error code and first next step on ok:false', () => {
    const out = '{"ok":false,"error":{"code":"selector_not_found","message":"selector_not_found","data":{"nextSteps":["Run orca worktree list"]}}}'
    try {
      parseEnvelope('Opening', out)
      throw new Error('did not throw')
    } catch (e) {
      expect(e).toBeInstanceOf(OrcaCommandError)
      expect((e as OrcaCommandError).code).toBe('selector_not_found')
      expect((e as Error).message).toContain('Run orca worktree list')
    }
  })
  it('throws, never returns empty, when there is no JSON', () => {
    expect(() => parseEnvelope('Reading', '', 'orca: runtime not running', 1)).toThrow('runtime not running')
  })
})

describe('blocksFromTerminals', () => {
  const t = (over: object) => ({ handle: 'term_a', ptyId: 'p1', tabId: 'T', leafId: 'L', worktreeId: 'r::/w', worktreePath: '/w', connected: true, ...over })
  it('maps a pane to a block keyed by handle, with its shell pid', () => {
    const [b] = blocksFromTerminals([t({ agentIdentity: 'claude' })], new Map([['p1', 42]]))
    expect(b.blockid).toBe('a') // the uuid, without Orca's term_ prefix
    expect(b.tabid).toBe('a')
    expect(b.shellPid).toBe(42)
    expect(b.meta?.['cmd:cwd']).toBe('/w')
    expect(b.meta?.['orca:paneKey']).toBe('T:L')
    expect(b.meta?.['orca:agent']).toBe('claude')
  })
  it('drops closed (orphaned / disconnected) handles', () => {
    expect(blocksFromTerminals([t({ orphaned: true }), t({ handle: 'b', connected: false })], new Map())).toEqual([])
  })
  it('drops a pane whose shell has exited, even while Orca still lists it', () => {
    const blocks = blocksFromTerminals([t({}), t({ handle: 'term_b', ptyId: 'p2' })], new Map([['p1', 42], ['p2', 43]]), (p) => p, (p) => p !== 43)
    expect(blocks.map((b) => b.blockid)).toEqual(['a'])
  })
  it('leaves shellPid undefined when Orca reported no pid', () => {
    expect(blocksFromTerminals([t({})], new Map())[0].shellPid).toBeUndefined()
  })
})

describe('pidsFromMemory', () => {
  it('keys pids by pty session id', () => {
    const m = pidsFromMemory({ worktrees: [{ sessions: [{ sessionId: 'p1', pid: 7 }, { sessionId: 'p2' }] }] })
    expect([...m]).toEqual([['p1', 7]])
  })
})

describe('enclosingWorkspace', () => {
  const ws = [
    { id: 'a', path: '/r' },
    { id: 'b', path: '/r/wt/feature' },
    { id: 'c', path: '/rx' },
    { id: 'd', path: '/r/old', isArchived: true },
  ]
  it('picks the deepest workspace containing the directory', () => {
    expect(enclosingWorkspace('/r/wt/feature/src', ws)?.id).toBe('b')
    expect(enclosingWorkspace('/r/src', ws)?.id).toBe('a')
    expect(enclosingWorkspace('/r', ws)?.id).toBe('a')
  })
  it('does not treat a shared name prefix as containment', () => {
    expect(enclosingWorkspace('/rx/y', ws)?.id).toBe('c')
    expect(enclosingWorkspace('/rxy', ws)).toBeNull()
  })
  it('skips archived workspaces', () => {
    expect(enclosingWorkspace('/r/old/x', ws)?.id).toBe('a')
  })
})

describe('statusFromAgentState', () => {
  it('working is active, settled states are idle, the rest defer to the buffer', () => {
    expect(statusFromAgentState('working')).toBe('active')
    expect(statusFromAgentState('done')).toBe('idle')
    expect(statusFromAgentState(undefined)).toBeNull()
    expect(statusFromAgentState('something-new')).toBeNull()
  })
})

describe('draftFromScreen', () => {
  const rule = '─'.repeat(40)
  const box = (line: string) => ['header', rule, line, rule, '  footer']
  it('reads an empty box', () => {
    expect(draftFromScreen(box('❯'))).toEqual({ state: 'empty' })
  })
  it('treats the welcome placeholder as empty — Orca rows carry no dim attribute', () => {
    expect(draftFromScreen(box('❯ Try "how does index.ts work?"'))).toEqual({ state: 'empty' })
  })
  it('treats Codex\'s placeholder as empty', () => {
    expect(draftFromScreen(['>_ OpenAI Codex (v0.164.0)', '› Ask Codex to do anything', '  ? for shortcuts'])).toEqual({ state: 'empty' })
    expect(draftFromScreen(['>_ OpenAI Codex (v0.164.0)', '› fix the tests', '  ? for shortcuts'])).toEqual({ state: 'draft', text: 'fix the tests' })
  })
  it('reads a typed draft (Orca renders an NBSP after the glyph)', () => {
    expect(draftFromScreen(box('❯ half typed draft'))).toEqual({ state: 'draft', text: 'half typed draft' })
  })
})

describe('deliveryFromReceipt', () => {
  it('a turn that started is submitted and observed', () => {
    const d = deliveryFromReceipt({ send: { accepted: true, prompt: { stages: ['input_accepted', 'turn_started'], observation: 'supported', provider: 'claude' } } })
    expect(d).toMatchObject({ accepted: true, submitted: true, observed: true })
    expect(d.detail).toContain('turn_started')
  })
  it('a plain shell is accepted but unobserved', () => {
    const d = deliveryFromReceipt({ send: { accepted: true, prompt: { stages: ['input_accepted'], observation: 'unsupported' } }, warnings: ['cannot report delivery'] })
    expect(d).toMatchObject({ accepted: true, submitted: false, observed: false })
    expect(d.detail).toContain('cannot report delivery')
  })
})

describe('composeScrollback', () => {
  const screen = (tail: string[]) => ({ tail, source: 'screen' })
  it('is the screen alone when it covers the request, trailing blank rows dropped', () => {
    expect(composeScrollback(screen(['a', 'b', 'c', '', '']), 2, () => { throw new Error('no stream read') })).toBe('b\nc')
  })
  it('puts older stream lines in front, without the stream\'s own last screenful', () => {
    const stream = ['h1', 'h2', 'h3', 'x-frag', 'Bine 2']
    expect(composeScrollback(screen(['s1', 's2']), 4, () => stream)).toBe('h2\nh3\ns1\ns2')
  })
  it('falls back to whatever came back when no screen could be rendered', () => {
    expect(composeScrollback({ tail: ['1', '2', '3'], source: 'screen-unavailable' }, 2, () => [])).toBe('2\n3')
  })
})

describe('shellsUnderLogins', () => {
  it('maps a login to its only child, and keeps its own pid otherwise', () => {
    const rows = [{ pid: 11, ppid: 10 }, { pid: 21, ppid: 20 }, { pid: 22, ppid: 20 }, { pid: 99, ppid: 11 }]
    expect([...shellsUnderLogins([10, 20, 30], rows)]).toEqual([[10, 11], [20, 20], [30, 30]])
  })
})

describe('paneNames', () => {
  const term = (handle: string, tabId: string, title: string, agentIdentity?: string) => ({ handle: `term_${handle}`, tabId, title, agentIdentity })
  it('names a single-pane tab by its tab title, not the pane title', () => {
    expect(paneNames([term('aaaaaaaa1', 'T', 'old-osc-title', 'claude')], new Map([['T', 'renamed']])).get('aaaaaaaa1')).toBe('renamed')
  })
  it('keeps split panes apart when a new pane inherited the tab title — the agent pane keeps the name', () => {
    const names = paneNames(
      [term('bbbbbbbb1', 'T', 'orca-split'), term('aaaaaaaa1', 'T', 'orca-split', 'claude')],
      new Map([['T', 'orca-split']]),
    )
    expect(names.get('aaaaaaaa1')).toBe('orca-split')
    expect(names.get('bbbbbbbb1')).toBe('orca-split [bbbbbbbb]')
  })
  it('a split pane renamed with set-pane-title goes by its paneTitle', () => {
    const names = paneNames(
      [term('aaaaaaaa1', 'T', 'orca-split', 'claude'), { ...term('bbbbbbbb1', 'T', 'orca-split'), paneTitle: 'split-shell' }],
      new Map([['T', 'orca-split']]),
    )
    expect([names.get('aaaaaaaa1'), names.get('bbbbbbbb1')]).toEqual(['orca-split', 'split-shell'])
  })
  it('uses pane titles in a split tab when they differ', () => {
    const names = paneNames([term('a1', 'T', 'api'), term('b1', 'T', 'web')], new Map([['T', 'shared']]))
    expect([names.get('a1'), names.get('b1')]).toEqual(['api', 'web'])
  })
})

describe('Windows paths', () => {
  it('treats slash direction and case as the same folder on win32 only', () => {
    expect(pathKey('C:\\Users\\dev\\X\\', 'win32')).toBe('c:/users/dev/x')
    expect(pathKey('/Users/Dev/X/', 'darwin')).toBe('/Users/Dev/X')
  })
  it('finds the workspace containing a directory across spellings', () => {
    const ws = [{ id: 'a', path: 'C:\\Users\\dev\\proj' }, { id: 'b', path: 'C:/Users/dev/proj2' }]
    expect(enclosingWorkspace('c:/users/dev/proj/src', ws, 'win32')?.id).toBe('a')
    expect(enclosingWorkspace('C:\\Users\\dev\\proj2', ws, 'win32')?.id).toBe('b')
    expect(enclosingWorkspace('C:\\Users\\dev\\proj22', ws, 'win32')).toBeNull()
  })
})

describe('orcaLaunchLine', () => {
  it('POSIX: cd then exec the launch argv', () => {
    expect(orcaLaunchLine('/r/x', '/bin/zsh', ['-l', '-i', '-c', 'claude'], 'darwin')).toEqual({ line: "cd '/r/x' && exec '/bin/zsh' '-l' '-i' '-c' 'claude'" })
  })
  it('Windows Git Bash: asks Orca for git-bash and uses forward slashes', () => {
    expect(orcaLaunchLine('C:\\Users\\dev\\p', 'C:\\Program Files\\Git\\bin\\bash.exe', ['-l', '-i', '-c', 'claude'], 'win32')).toEqual({
      line: "cd 'C:/Users/dev/p' && exec 'C:/Program Files/Git/bin/bash.exe' '-l' '-i' '-c' 'claude'",
      shell: 'git-bash',
    })
  })
  it('Windows cmd: asks Orca for cmd.exe and nests cmd /k', () => {
    expect(orcaLaunchLine('C:\\Users\\dev\\p', 'C:\\Windows\\System32\\cmd.exe', ['/k', 'claude --name "x"'], 'win32')).toEqual({
      line: 'cd /d "C:\\Users\\dev\\p" && C:\\Windows\\System32\\cmd.exe /k claude --name "x"',
      shell: 'cmd.exe',
    })
  })
})

describe('orcaLaunchLine on Windows: long bodies go into a script', () => {
  const bash = 'C:\\Program Files\\Git\\bin\\bash.exe'
  it('keeps a placeholder marker on the command line and sources the rest', () => {
    const body = 'true cctabs-suspended 11111111-2222-3333-4444-555555555555; ' + 'printf x; '.repeat(40) + 'read w'
    let written = ''
    const r = orcaLaunchLine('C:\\p', bash, ['-l', '-i', '-c', body], 'win32', (b) => { written = b; return 'C:/T/launch.sh' })
    expect(r.line).toContain("true cctabs-suspended 11111111-2222-3333-4444-555555555555; . '\\''C:/T/launch.sh'\\''")
    expect(written.startsWith('printf x;')).toBe(true)
    expect(r.line.length).toBeLessThan(ORCA_INLINE_MAX * 2)
  })
  it('a long claude body without a marker is sourced whole', () => {
    const body = 'claude ' + '--flag '.repeat(30) + '--name "x"; exec bash -l -i'
    let written = ''
    const r = orcaLaunchLine('C:\\p', bash, ['-l', '-i', '-c', body], 'win32', (b) => { written = b; return 'C:/T/l.sh' })
    expect(written).toBe(body)
    expect(r.line).toBe("cd 'C:/p' && exec 'C:/Program Files/Git/bin/bash.exe' '-l' '-i' '-c' '. '\\''C:/T/l.sh'\\'''")
  })
  it('a short body stays inline', () => {
    expect(orcaLaunchLine('C:\\p', bash, ['-l', '-i', '-c', 'claude'], 'win32', () => { throw new Error('no script for a short body') }).line).toContain("'-c' 'claude'")
  })
})

describe('orcaBinCandidates', () => {
  it('prefers the override, then Orca\'s own bin dir, then the install location', () => {
    expect(orcaBinCandidates({ ORCA_CLI_BIN_DIR: 'C:\\o\\bin\\', LOCALAPPDATA: 'C:\\L' }, 'win32')).toEqual(['C:\\o\\bin\\orca.exe', 'C:\\L\\Programs\\orca\\resources\\bin\\orca.exe'])
    expect(orcaBinCandidates({ CCTABS_ORCA_BIN: '/x/orca' }, 'darwin')[0]).toBe('/x/orca')
    expect(orcaBinCandidates({}, 'linux')).toEqual([])
  })
})

describe('draftWithOrca', () => {
  it('a box the screen shows empty but Orca says holds text is a draft (Windows)', () => {
    expect(draftWithOrca({ state: 'empty' }, ' half typed ')).toEqual({ state: 'draft', text: 'half typed' })
  })
  it('otherwise the screen stands', () => {
    expect(draftWithOrca({ state: 'empty' }, undefined)).toEqual({ state: 'empty' })
    expect(draftWithOrca({ state: 'draft', text: 'x' }, 'y')).toEqual({ state: 'draft', text: 'x' })
    expect(draftWithOrca({ state: 'unknown', why: 'w' }, 'y')).toEqual({ state: 'unknown', why: 'w' })
  })
})

describe('capabilities', () => {
  it('advertises suspend-by-new-tab only on Windows, with the token suspend-ops reads', async () => {
    const { CAP_SUSPEND_BY_NEW_TAB } = await import('./suspend-ops.js')
    const { OrcaAdapter } = await import('./orca.js')
    const caps = await new OrcaAdapter().backendCapabilities()
    expect(caps.includes(CAP_SUSPEND_BY_NEW_TAB)).toBe(process.platform === 'win32')
    expect(CAP_SUSPEND_BY_NEW_TAB).toBe('suspend-by-new-tab')
  })
})

describe('probeVerdict', () => {
  const d = { state: 'draft' as const, text: 'Reply with exactly RW-4' }
  it('a suggestion: the probe letter replaced it', () => {
    expect(probeVerdict(d, { state: 'draft', text: DRAFT_PROBE })).toEqual({ state: 'empty', suggestion: d.text })
  })
  it('a draft: the letter went on the end', () => {
    expect(probeVerdict(d, { state: 'draft', text: d.text + DRAFT_PROBE })).toEqual(d)
  })
  it('a box that did not change (typed text never renders, Windows) keeps the draft', () => {
    expect(probeVerdict(d, d)).toEqual(d)
  })
  it('an unreadable box keeps the draft', () => {
    expect(probeVerdict(d, { state: 'unknown', why: 'x' })).toEqual(d)
  })
})
