import { describe, it, expect } from 'bun:test'
import {
  blockIdOf,
  terminalIdOf,
  deliveryFromPrompt,
  herdrBin,
  herdrLaunchLine,
  herdrWindowsLaunchLine,
  msvcrtQuote,
  psQuote,
  HERDR_INLINE_MAX,
  paneNames,
  parseReply,
  rowFromAnsi,
  rowsFromAnsi,
  statusFromAgentStatus,
  workspaceForDir,
  HerdrCommandError,
} from './herdr.js'
import { readInputDraft } from './input-draft.js'

describe('parseReply', () => {
  it('returns result', () => {
    expect(parseReply<{ panes: unknown[] }>('x', '{"id":"a","result":{"panes":[]}}')).toEqual({ panes: [] })
  })
  it('throws Herdr\'s own error, with its code', () => {
    try {
      parseReply('x', '', '{"id":"a","error":{"code":"server_not_running","message":"no herdr server"}}', 1)
      throw new Error('no throw')
    } catch (e) {
      expect(e).toBeInstanceOf(HerdrCommandError)
      expect((e as HerdrCommandError).code).toBe('server_not_running')
    }
  })
  it('throws on no JSON at all', () => {
    expect(() => parseReply('x', 'unknown option: w1:p2', '', 2)).toThrow('unknown option')
  })
})

describe('ids', () => {
  it('drops and restores the term_ prefix', () => {
    expect(blockIdOf('term_661eeca6de5152')).toBe('661eeca6de5152')
    expect(terminalIdOf('661eeca6de5152')).toBe('term_661eeca6de5152')
    expect(terminalIdOf('term_661eeca6de5152')).toBe('term_661eeca6de5152')
  })
})

describe('herdrBin', () => {
  it('prefers CCTABS_HERDR_BIN, then the one Herdr names in its panes', () => {
    expect(herdrBin({ CCTABS_HERDR_BIN: '/x/herdr', HERDR_BIN_PATH: '/y/herdr' })).toBe('/x/herdr')
    expect(herdrBin({ HERDR_BIN_PATH: '/y/herdr' })).toBe('/y/herdr')
    expect(herdrBin({})).toBe('herdr')
  })
})

describe('rowFromAnsi', () => {
  it('finds dim text (Claude\'s prompt suggestion, as Herdr renders it)', () => {
    // measured 2026-12-06, Herdr 0.9.5: `❯ ` then ESC[0m ESC[2m <suggestion> ESC[0m
    const row = rowFromAnsi('\x1b[38;2;153;153;153m❯\x1b[0m \x1b[0m\x1b[2mReply with exactly RW-4\x1b[0m\r')
    expect(row.text).toBe('❯ Reply with exactly RW-4')
    expect(row.dim).toEqual([[2, 25]])
  })
  it('typed text is not dim', () => {
    expect(rowFromAnsi('❯ typed draft\r')).toEqual({ text: '❯ typed draft', dim: [] })
  })
  it('skips colour arguments, so 38;2;2;… is not dim', () => {
    expect(rowFromAnsi('\x1b[38;2;2;2;2mhi\x1b[0m').dim).toEqual([])
    expect(rowFromAnsi('\x1b[38;5;2mhi\x1b[0m').dim).toEqual([])
  })
  it('22 ends dim; OSC is dropped', () => {
    const r = rowFromAnsi('\x1b]0;title\x07a\x1b[2mb\x1b[22mc')
    expect(r).toEqual({ text: 'abc', dim: [[1, 2]] })
  })
})

describe('input box from an ANSI screen', () => {
  const rule = '─'.repeat(20)
  it('a suggestion reads as an empty box', () => {
    const rows = rowsFromAnsi([rule, '❯ \x1b[2mReply with exactly RW-4\x1b[0m', rule].join('\n'))
    expect(readInputDraft(rows)).toEqual({ state: 'empty', suggestion: 'Reply with exactly RW-4' })
  })
  it('typed text reads as a draft', () => {
    const rows = rowsFromAnsi([rule, '❯ my half-typed note', rule].join('\n'))
    expect(readInputDraft(rows)).toMatchObject({ state: 'draft', text: 'my half-typed note' })
  })
})

describe('statusFromAgentStatus', () => {
  it('maps Herdr states', () => {
    expect(statusFromAgentStatus('working')).toBe('active')
    expect(statusFromAgentStatus('idle')).toBe('idle')
    expect(statusFromAgentStatus('done')).toBe('idle')
    expect(statusFromAgentStatus('blocked')).toBe('idle')
    expect(statusFromAgentStatus('unknown')).toBeNull()
    expect(statusFromAgentStatus(undefined)).toBeNull()
  })
})

describe('paneNames', () => {
  const pane = (id: string, tab: string, label?: string) => ({ pane_id: `w1:${id}`, tab_id: tab, workspace_id: 'w1', terminal_id: `term_${id}aaaaaaaaaa`, label })
  it('a pane alone in its tab is called by the tab label', () => {
    const names = paneNames([pane('p1', 't1')], [{ tab_id: 't1', workspace_id: 'w1', label: 'api' }])
    expect(names.get('p1aaaaaaaaaa')).toBe('api')
  })
  it('split panes: own label, else the tab label plus short id', () => {
    const names = paneNames([pane('p1', 't1', 'left'), pane('p2', 't1')], [{ tab_id: 't1', workspace_id: 'w1', label: 'api' }])
    expect(names.get('p1aaaaaaaaaa')).toBe('left')
    expect(names.get('p2aaaaaaaaaa')).toBe('api [p2aaaaaa]')
  })
})

describe('workspaceForDir', () => {
  const p = (ws: string, cwd: string) => ({ pane_id: `${ws}:p1`, tab_id: `${ws}:t1`, workspace_id: ws, terminal_id: `term_${ws}`, cwd })
  it('the deepest workspace at or above the folder', () => {
    expect(workspaceForDir('/src/app/pkg', [p('w1', '/src'), p('w2', '/src/app'), p('w3', '/other')])).toBe('w2')
    expect(workspaceForDir('/src/appx', [p('w2', '/src/app')])).toBeNull()
  })
})

describe('herdrLaunchLine', () => {
  it('cd then exec the argv', () => {
    expect(herdrLaunchLine('/a b', '/bin/zsh', ['-l', '-i', '-c', 'claude'])).toBe("cd '/a b' && exec '/bin/zsh' '-l' '-i' '-c' 'claude'")
  })
  it('a long body goes into a script, keeping the suspended marker on the line', () => {
    const body = `true cctabs-suspended abc; ${'x'.repeat(HERDR_INLINE_MAX)}`
    let written = ''
    const line = herdrLaunchLine('/d', '/bin/zsh', ['-l', '-i', '-c', body], (b) => { written = b; return '/tmp/s.sh' })
    expect(line).toBe(`cd '/d' && exec '/bin/zsh' '-l' '-i' '-c' 'true cctabs-suspended abc; . '\\''/tmp/s.sh'\\'''`)
    expect(written).toBe('x'.repeat(HERDR_INLINE_MAX))
  })
})

describe('herdrLaunchLine on Windows (PowerShell panes)', () => {
  const bash = 'C:\\Program Files\\Git\\bin\\bash.exe'
  it('every -c body goes into a script, so the line has no inner double quote', () => {
    let written = ''
    const line = herdrLaunchLine("C:\\Users\\dev\\it's", bash, ['-l', '-i', '-c', 'claude --name "a b"'], (b) => { written = b; return 'C:\\Users\\dev x\\s.sh' }, 'win32')
    expect(line).toBe(`Set-Location -LiteralPath 'C:\\Users\\dev\\it''s'; & 'C:\\Program Files\\Git\\bin\\bash.exe' --% -l -i -c ". 'C:/Users/dev x/s.sh'"`)
    expect(written).toBe('claude --name "a b"')
  })
  it('without a script writer, Set-Location, then the call operator with --% and MSVCRT-quoted argv', () => {
    expect(herdrLaunchLine("C:\\Users\\dev\\it's", bash, ['-l', '-i', '-c', 'claude --name "a b"'], undefined, 'win32')).toBe(
      `Set-Location -LiteralPath 'C:\\Users\\dev\\it''s'; & 'C:\\Program Files\\Git\\bin\\bash.exe' --% -l -i -c "claude --name \\"a b\\""`,
    )
  })
  it('a long body goes into a script with forward slashes, the marker kept on the line', () => {
    const body = `true cctabs-suspended abc; ${'x'.repeat(HERDR_INLINE_MAX)}`
    let written = ''
    const line = herdrWindowsLaunchLine('C:\\d', bash, ['-l', '-i', '-c', body], (b) => { written = b; return 'C:\\Temp\\s.sh' })
    expect(line).toBe(`Set-Location -LiteralPath 'C:\\d'; & 'C:\\Program Files\\Git\\bin\\bash.exe' --% -l -i -c "true cctabs-suspended abc; . 'C:/Temp/s.sh'"`)
    expect(written).toBe('x'.repeat(HERDR_INLINE_MAX))
  })
  it('cmd.exe gets /k and its body raw', () => {
    expect(herdrWindowsLaunchLine('C:\\d', 'C:\\Windows\\System32\\cmd.exe', ['/k', 'claude "x y"'])).toBe(
      `Set-Location -LiteralPath 'C:\\d'; & 'C:\\Windows\\System32\\cmd.exe' --% /k claude "x y"`,
    )
  })
  it('quotes', () => {
    expect(psQuote("a'b")).toBe("'a''b'")
    expect(msvcrtQuote('plain')).toBe('plain')
    expect(msvcrtQuote('')).toBe('""')
    expect(msvcrtQuote('a\\"b')).toBe('"a\\\\\\"b"')
    expect(msvcrtQuote('dir\\ x\\')).toBe('"dir\\ x\\\\"')
  })
  it('workspaceForDir compares Windows paths case- and slash-blind', () => {
    const p = (ws: string, cwd: string) => ({ pane_id: `${ws}:p1`, tab_id: `${ws}:t1`, workspace_id: ws, terminal_id: `term_${ws}`, cwd })
    expect(workspaceForDir('c:/users/dev/src/app', [p('w1', 'C:\\Users\\dev\\src'), p('w2', 'C:\\Users\\dev\\src\\app\\')], 'win32')).toBe('w2')
    expect(workspaceForDir('C:\\Users\\dev\\srcx', [p('w1', 'C:\\Users\\dev\\src')], 'win32')).toBeNull()
  })
})

describe('deliveryFromPrompt', () => {
  it('reads Herdr\'s outcomes', () => {
    expect(deliveryFromPrompt({ ok: true }).submitted).toBe(true)
    expect(deliveryFromPrompt({ ok: false, code: 'timeout', message: '' }).submitted).toBe(true)
    expect(deliveryFromPrompt({ ok: false, code: 'agent_prompt_stalled', message: '' })).toMatchObject({ accepted: true, submitted: false })
    expect(deliveryFromPrompt({ ok: false, code: 'agent_blocked', message: 'a dialog' })).toMatchObject({ accepted: false, submitted: false })
  })
})
