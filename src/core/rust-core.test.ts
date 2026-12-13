/**
 * The Rust core (crates/cctabs-core) through its Node binding, held against the TypeScript it would replace.
 *
 * Each block gives both the same input and compares their answers. Where they are meant to differ, the test says
 * so and checks the side Claude Code's own files support (docs/rust-core.md lists every case and its evidence).
 *
 * Skipped unless the binding has been built (`npm run build:native`, or `npm run test:native` to build and run):
 * cctabs does not ship the native module, so a plain `npm test` must not need a Rust toolchain.
 */
import { describe, it, expect, beforeEach, afterEach } from 'bun:test'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, utimesSync, writeFileSync } from 'fs'
import { createRequire } from 'module'
import { spawnSync } from 'child_process'
import { tmpdir } from 'os'
import { join, resolve } from 'path'
import { accountNameProblem, defaultAccountConfigDir } from './account.js'
import { pathToProjectSlug } from './session.js'
import { locateTranscriptFile } from './transcript.js'
import { isMetadataOnlyTranscript } from './transcript-kind.js'
import { executeSessionCopy, planSessionCopy, resolveCopyTargetCwd, stripBridgePointers } from './session-copy.js'
import { scanCodexLines } from './context-usage.js'
import type { ClaudeConfigDir } from './config-dirs.js'

const NODE_FILE = resolve(import.meta.dir, '../../crates/cctabs-core-node/cctabs-core.node')
const built = existsSync(NODE_FILE)

interface Core {
  accountNameProblem(name?: string | null): string | null
  defaultAccountConfigDir(home: string, name: string): string
  accountSignedIn(home: string, configDir?: string | null): {
    signedIn: boolean
    email?: string | null
    seatTier?: string | null
    noSeat: boolean
  }
  projectSlug(dir: string): string
  claudeConfigDirs(home: string, envConfigDir: string | null | undefined, extra: string[]): string[]
  locateClaude(configDirs: string[], id: string): { file: string; configDir: string } | null
  isMetadataOnly(text: string, sessionId?: string | null): boolean
  recordCwd(text: string): string | null
  copyTargetCwd(text: string, fallback?: string | null): { dir: string; reason: string } | null
  copyRecord(record: string, cwd: string, targetProjects: string, overwrite: boolean): {
    path: string
    sidecarFiles: number
    bridgeLinesRemoved: number
  }
  statuslineReading(input: string, configDir: string | null | undefined, home: string, now: number): any
  codexReading(rollout: string, sessionId: string, codexHome?: string | null): any
  handoverText(engine: string, record: string, why: string, recordPath: string, budget?: number | null): string | null
  takeoverPrompt(handoverPath: string, fromCodex: boolean): string
  presets(configToml: string | null, configLabel: string): any[]
  places(
    home: string,
    configToml: string | null,
    configLabel: string,
    codexHome: string | null,
    ollamaTags: string | null,
    includeDebug: boolean,
  ): any[]
}

const core: Core = built ? (createRequire(import.meta.url)(NODE_FILE) as Core) : (null as unknown as Core)

let tmp: string
beforeEach(() => {
  tmp = mkdtempSync(join(tmpdir(), 'cctabs-rust-core-'))
})
afterEach(() => {
  rmSync(tmp, { recursive: true, force: true })
})

const cfg = (root: string): ClaudeConfigDir => ({ root, projectsRoot: join(root, 'projects') })

describe.skipIf(!built)('rust core vs TypeScript', () => {
  describe('accounts', () => {
    it('gives the same answer about every name', () => {
      const names = [undefined, '', 'client-x', 'gapfinder', '0x', 'Client X', 'a.b', '-x', 'x/y', '../x', 'anthropic', 'default', 'a'.repeat(40), 'a'.repeat(41), 'x_y', 'ÅÄÖ']
      for (const n of names) expect(core.accountNameProblem(n)).toBe(accountNameProblem(n))
    })

    it('puts an account in ~/.claude-<name>', () => {
      const home = process.env.HOME!
      expect(core.defaultAccountConfigDir(home, 'client-x')).toBe(defaultAccountConfigDir('client-x'))
    })

    it('reads a sign-in from the account folder, and the own account from ~/.claude.json (no TS counterpart)', () => {
      const acct = join(tmp, '.claude-x')
      mkdirSync(acct)
      expect(core.accountSignedIn(tmp, acct).signedIn).toBe(false)
      writeFileSync(join(acct, '.claude.json'), JSON.stringify({ oauthAccount: { emailAddress: 'x@example.com' } }))
      expect(core.accountSignedIn(tmp, acct)).toEqual({ signedIn: true, email: 'x@example.com', noSeat: false })
      writeFileSync(
        join(acct, '.claude.json'),
        JSON.stringify({ oauthAccount: { emailAddress: 'x@example.com', seatTier: 'unassigned' } }),
      )
      expect(core.accountSignedIn(tmp, acct)).toEqual({
        signedIn: true,
        email: 'x@example.com',
        seatTier: 'unassigned',
        noSeat: true,
      })
      expect(core.accountSignedIn(tmp, null).signedIn).toBe(false)
      writeFileSync(join(tmp, '.claude.json'), JSON.stringify({ oauthAccount: {} }))
      expect(core.accountSignedIn(tmp, null).signedIn).toBe(true)
      expect(core.accountSignedIn(tmp, join(tmp, '.claude')).signedIn).toBe(true)
    })
  })

  describe('records', () => {
    it('slugs an ordinary absolute path the same way', () => {
      for (const p of [
        '/Users/me/Remember This',
        '/Users/motin/Revenue Magnet · Builders',
        '/Users/motin/Dev/Projects/the-resistance/rememberthis.ai/.claude/worktrees/mmm-dev',
        '/x/emoji-😀-dir',
        '/x/åäö',
      ]) {
        expect(core.projectSlug(p)).toBe(pathToProjectSlug(p))
      }
    })

    it('differs above 200 characters, where Rust matches the folder Claude Code 2.1.346 made', () => {
      const p = `/private/tmp/claude-501/s/028533602603/scratchpad/slugprobe/${'a'.repeat(120)}/${'b'.repeat(120)}`
      const measured = `${p.replace(/[^A-Za-z0-9-]/g, '-').slice(0, 200)}-86qfkj`
      expect(core.projectSlug(p)).toBe(measured)
      expect(pathToProjectSlug(p)).not.toBe(measured)
    })

    it('finds the same record by id: the newest copy, never a trailer', () => {
      const id = '6bfb9369-dc0c-4bb3-a77b-8437e42655bd'
      const a = join(tmp, '.claude')
      const b = join(tmp, '.claude-x')
      const conv = JSON.stringify({ type: 'user', sessionId: id, message: { content: 'hi' } }) + '\n'
      const trailer = JSON.stringify({ type: 'custom-title', customTitle: 't', sessionId: id }) + '\n'
      for (const r of [a, b]) mkdirSync(join(r, 'projects', '-w-site'), { recursive: true })
      const older = join(a, 'projects', '-w-site', `${id}.jsonl`)
      const newer = join(b, 'projects', '-w-site', `${id}.jsonl`)
      writeFileSync(older, conv)
      writeFileSync(newer, conv)
      utimesSync(older, 1000, 1000)
      utimesSync(newer, 2000, 2000)
      const both = () => [locateTranscriptFile(id, [cfg(a), cfg(b)])?.file ?? null, core.locateClaude([a, b], id)?.file ?? null]
      expect(both()).toEqual([newer, newer])
      writeFileSync(newer, trailer)
      utimesSync(newer, 3000, 3000)
      expect(both()).toEqual([older, older])
      expect(locateTranscriptFile('nope', [cfg(a)])).toBeNull()
      expect(core.locateClaude([a], 'nope')).toBeNull()
    })

    it('agrees on what a metadata trailer is', () => {
      const id = 's1'
      const cases = [
        '{"type":"custom-title","sessionId":"s1"}\n{"type":"agent-name"}\n',
        '{"type":"user"}\n',
        '{"type":"custom-title","sessionId":"s2"}\n',
        '{"type":"custom-title"}\nnot json\n',
        '\n',
      ]
      for (const [i, text] of cases.entries()) {
        const f = join(tmp, `t${i}.jsonl`)
        writeFileSync(f, text)
        expect(core.isMetadataOnly(text, id)).toBe(isMetadataOnlyTranscript(f, id))
      }
    })

    it('picks the same folder to file a copy under', () => {
      const repo = join(tmp, 'repo')
      mkdirSync(repo)
      const line = (cwd: string) => JSON.stringify({ type: 'user', cwd })
      const cases: Array<[string, string | undefined]> = [
        [[line(repo), line('/no/such/folder')].join('\n'), undefined],
        [line(join(repo, '.claude', 'worktrees', 'gone')), undefined],
        [line('/no/such'), repo],
        [line('/no/such'), '/also/not'],
      ]
      for (const [i, [text, fallback]] of cases.entries()) {
        const f = join(tmp, `r${i}.jsonl`)
        writeFileSync(f, text)
        const ts = resolveCopyTargetCwd(f, fallback)
        expect(core.copyTargetCwd(text, fallback)).toEqual(ts ? { dir: ts.dir, reason: ts.reason } : null)
      }
      expect(core.recordCwd(cases[0][0])).toBe(repo)
    })

    it('files a copy where the session started, where cctabs still takes the newest folder (13 Dec 2026)', () => {
      const repo = join(tmp, 'vault')
      const sub = join(repo, 'Notes', 'life')
      mkdirSync(sub, { recursive: true })
      const line = (cwd: string) => JSON.stringify({ type: 'user', cwd })
      const text = [line(repo), line(sub)].join('\n')
      const f = join(tmp, 'moved.jsonl')
      writeFileSync(f, text)
      expect(resolveCopyTargetCwd(f, undefined)?.dir).toBe(sub)
      expect(core.copyTargetCwd(text, null)).toEqual({ dir: repo, reason: 'recorded-cwd' })
      expect(core.recordCwd(text)).toBe(repo)
    })

    it('copies a record the same way: same path, same lines, sidecar kept, bridge left out', () => {
      const src = join(tmp, 'src')
      const work = join(tmp, 'work')
      mkdirSync(join(src, 'abc', 'subagents'), { recursive: true })
      mkdirSync(work)
      writeFileSync(join(src, 'abc', 'subagents', 'agent-1.jsonl'), '{}')
      const rec = join(src, 'abc.jsonl')
      const text = [
        JSON.stringify({ type: 'user', cwd: work, message: { content: 'hi' } }),
        JSON.stringify({ type: 'bridge-session', url: 'https://claude.ai/code/x' }),
        JSON.stringify({ type: 'assistant', cwd: work, message: { content: [{ type: 'text', text: 'bridge-session is a word' }] } }),
      ].join('\n')
      writeFileSync(rec, text)

      const tsTarget = join(tmp, 'ts-projects')
      const plan = planSessionCopy({ sessionId: 'abc', sourceJsonl: rec, targetProjectsRoot: tsTarget })!
      const tsResult = executeSessionCopy(plan)
      const rsTarget = join(tmp, 'rs-projects')
      const rs = core.copyRecord(rec, core.recordCwd(text)!, rsTarget, false)

      expect(rs.path.slice(rsTarget.length)).toBe(plan.targetJsonl.slice(tsTarget.length))
      expect(readFileSync(rs.path, 'utf-8')).toBe(readFileSync(plan.targetJsonl, 'utf-8'))
      expect(readFileSync(rs.path, 'utf-8')).toBe(stripBridgePointers(text).content)
      expect([rs.sidecarFiles, rs.bridgeLinesRemoved]).toEqual([tsResult.sidecarFilesCopied, tsResult.bridgePointersStripped])
      // Both refuse to copy over a record that is already there unless told to.
      expect(() => core.copyRecord(rec, work, rsTarget, false)).toThrow()
      expect(() => executeSessionCopy(plan)).toThrow()
      expect(core.copyRecord(rec, work, rsTarget, true).path).toBe(rs.path)
    })
  })

  describe('quota', () => {
    it('reads a statusline refresh (no TS counterpart)', () => {
      const input = JSON.stringify({
        session_id: 's',
        workspace: { current_dir: '/w' },
        model: { id: 'claude-opus-5-5', display_name: 'Opus 5.5' },
        context_window: { used_percentage: 28.4 },
        rate_limits: { five_hour: { used_percentage: 40.2, resets_at: 1800010000 } },
      })
      const r = core.statuslineReading(input, '/Users/a/.claude-gapminder', '/Users/a', 1800000000)
      expect(r).toEqual({
        session_id: 's',
        at: 1800000000,
        account: 'gapminder',
        cwd: '/w',
        model: 'Opus 5.5',
        context_percentage: 28.4,
        five_hour: { used_percentage: 40.2, resets_at: 1800010000 },
      })
      expect(core.statuslineReading('{}', null, '/Users/a', 1)).toBeNull()
    })

    it('reads the same Codex context as scanCodexLines', () => {
      const lines = [
        '{"type":"session_meta"}',
        '{"timestamp":"2026-11-05T08:01:47.147Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":14712,"output_tokens":6,"total_tokens":14718},"model_context_window":475000},"rate_limits":{"primary":{"used_percent":12.0,"resets_at":1793883671},"secondary":{"used_percent":0.0,"resets_at":1794233638}}}}',
      ]
      const ts = scanCodexLines(lines)!
      const rs = core.codexReading(lines.join('\n'), 'x', null)
      expect(rs.context_percentage).toBeCloseTo((ts.used / ts.window) * 100, 10)
      expect(rs.five_hour).toEqual({ used_percentage: 12, resets_at: 1793883671 })
      // Without total_tokens both count input + output.
      const noTotal = lines.map((l) => l.replace('"total_tokens":14718', '"cached":1'))
      expect(core.codexReading(noTotal.join('\n'), 'x', null).context_percentage).toBeCloseTo(
        (scanCodexLines(noTotal)!.used / 475000) * 100,
        10,
      )
    })
  })

  describe('backends', () => {
    // backends.ts reads cctabs' config.toml under HOME at import, so the TypeScript side runs in a child with HOME
    // pointed at a throwaway folder that holds the test's config.
    const tsPresets = (home: string) => {
      const script = `import { listBackendSpecs } from ${JSON.stringify(resolve(import.meta.dir, 'backends.ts'))};
        console.log(JSON.stringify(listBackendSpecs()))`
      const r = spawnSync(process.execPath, ['-e', script], { env: { ...process.env, HOME: home }, encoding: 'utf-8' })
      if (r.status !== 0) throw new Error(r.stderr)
      return JSON.parse(r.stdout) as Array<{ name: string; spec: any }>
    }

    it('reads and merges [backends.*] sections the way cctabs does', () => {
      const dir = join(tmp, '.' + 'config', 'cctabs')
      const configPath = join(dir, 'config.toml')
      const text = [
        '# a comment',
        '[claude]',
        'color = "green"',
        '[backends.kimi]',
        'color = "blue"',
        '[backends.mine]',
        'model = "m:1"',
        'base_url = "http://h:1"',
        'env_ANTHROPIC_AUTH_TOKEN = "t"',
        'env_FOO = "a=b"',
        'count = 3',
        '[backends.client-x]',
        `env_CLAUDE_CONFIG_DIR = "${join(tmp, 'client-x')}"`,
        'description = "Client X"',
      ].join('\n')
      mkdirSync(dir, { recursive: true })
      writeFileSync(configPath, text)
      const ts = tsPresets(tmp)
      const rs = core.presets(text, configPath)
      expect(rs.map((p) => p.name)).toEqual(ts.map((p) => p.name))
      for (const [i, { spec }] of ts.entries()) {
        expect(rs[i].env).toEqual(spec.env)
        expect(rs[i].model).toBe(spec.model)
        expect(rs[i].description ?? undefined).toBe(spec.description)
        expect(rs[i].color ?? undefined).toBe(spec.color)
      }
    })

    it('lists places: accounts with their preset, Codex, then installed Ollama models', () => {
      mkdirSync(join(tmp, '.claude-work'), { recursive: true })
      writeFileSync(join(tmp, '.claude-work', '.claude.json'), '{"oauthAccount":{"emailAddress":"w@example.org"}}')
      mkdirSync(join(tmp, '.codex'), { recursive: true })
      const text = `[backends.work]\nenv_CLAUDE_CONFIG_DIR = "${join(tmp, '.claude-work')}"\n`
      const tags = '{"models":[{"name":"gpt-oss:20b"}]}'
      const ps = core.places(tmp, text, 'cfg', null, tags, false)
      expect(ps.slice(0, 3).map((p) => p.id)).toEqual(['claude:default', 'claude:work', 'codex'])
      expect(ps[1]).toMatchObject({ preset: 'work', ready: true, email: 'w@example.org', kind: 'claude-account' })
      expect(ps[2].ready).toBe(false)
      expect(ps.find((p) => p.id === 'preset:gpt-oss')).toMatchObject({ kind: 'ollama-local', ready: true })
      expect(ps.find((p) => p.id === 'preset:kimi')).toMatchObject({ kind: 'ollama-cloud', ready: false })
      expect(ps.some((p) => p.id.endsWith('-tee'))).toBe(false)
    })
  })

  describe('handover (no TS counterpart)', () => {
    it('writes a handover from a Claude record and refuses an unknown engine', () => {
      const rec = [
        '{"type":"user","message":{"content":"Write the launch post"}}',
        '{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the brief."},{"type":"tool_use","name":"Read","input":{"file_path":"/v/brief.md"}}]}}',
      ].join('\n')
      const h = core.handoverText('claude', rec, 'stopped', '/r.jsonl', null)!
      expect(h.startsWith('# Handover from an earlier Claude Code session')).toBe(true)
      expect(h).toContain('> Write the launch post')
      expect(h).toContain('- Read: /v/brief.md')
      expect(core.handoverText('gemini', rec, 'x', '/r', null)).toBeNull()
      expect(core.takeoverPrompt('/h.md', true)).toContain('earlier Codex session')
    })
  })
})
