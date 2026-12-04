import { define } from 'gunshi'
import { consola } from 'consola'
import { writeFileSync, existsSync, readFileSync } from 'fs'
import { tmpdir, homedir } from 'os'
import { join, resolve } from 'path'
import { openSession } from '../core/open-session.js'
import { loadConfig, applyPrefix, keepCallerInFront } from '../core/config.js'
import { resolveBackend, resolveBackendName, backendEnvWithMarker, listBackends } from '../core/backends.js'
import { expandSessionId, pathToProjectSlug } from '../core/session.js'
import { setupWorktree } from '../core/worktree.js'
import { resolveColorPreference, TAB_COLOR_NAMES } from '../core/colors.js'
import { buildPathHandoff } from '../core/handoff.js'
import { requireAdapter } from '../core/adapter.js'
import { tabsNamed, nameClashWarning } from '../core/tab-match.js'
import { openPlaceholderTab } from '../core/suspend-ops.js'
import { locateTranscriptFile } from '../core/transcript.js'
import { launchEngine } from '../core/engine.js'
import { openCodexSession } from '../core/open-codex.js'
import { openHarnessSession } from '../core/open-harness.js'
import { HARNESS_LABEL, harnessUnsupported, parseHarness } from '../core/harness.js'

export const newCommand = define({
  name: 'new',
  description: 'Open a new tab with the calling session’s engine (Claude outside an agent session). Usage: cctabs new <name> [dir] (dir defaults to cwd). From an agent, run it as its own Bash call — no `cd …;`, `; echo` or second `cctabs new` chained to it — so a `Bash(cctabs:*)` allow rule covers it.',
  args: {
    name: { type: 'positional', description: 'Tab name' },
    // `dir` is read from ctx.positionals, deliberately NOT declared: this gunshi
    // treats every declared positional as required, so declaring it made
    // `cctabs new <name>` fail with "Positional argument 'dir' is required"
    // despite the documented cwd default.
    workspace: { type: 'string', short: 'w', description: 'Target workspace' },
    worktree: { type: 'boolean', short: 'W', description: 'Launch claude with --worktree <name> for isolated branch work' },
    file: { type: 'string', short: 'f', description: 'Send initial prompt from file once Claude is ready' },
    prompt: { type: 'string', short: 'p', description: 'Send initial prompt text once Claude is ready' },
    path: { type: 'string', description: "Hand the new session this file PATH as its opening instruction and let it read the file itself, instead of pasting the contents through the prompt line. Same handoff as `cctabs send --path`, and the right choice for anything large. NOTE: no short flag — `-p` is `--prompt` here, while on `send` it is `--path`." },
    resume: { type: 'string', short: 'r', description: 'Resume an existing Claude session ID (passes --resume <id> to claude). Mutually exclusive with --prompt/--file.' },
    backend: { type: 'string', short: 'b', description: 'Backend preset (e.g. kimi, qwen-cloud, qwen-next-local, gpt-oss). Defaults to the CURRENT session\'s backend if any (via CCTABS_ACTIVE_BACKEND) — pass -b anthropic to force the default back explicitly. Run `cctabs backends` to list.' },
    model: { type: 'string', short: 'm', description: 'Override the model name (passed as --model to Claude or -m to Codex). Useful with --backend ollama-local.' },
    color: { type: 'string', short: 'c', description: `Tab colour: ${TAB_COLOR_NAMES.join(', ')} or a hex value like "#0275d8". Defaults to the backend preset's \`color\`, else \`[defaults] color\`.` },
    engine: { type: 'string', short: 'e', description: 'Engine: claude, codex, opencode, opencode2, pi, omp, hermes or grok. Defaults to the calling agent, else Claude; an explicit --backend selects Claude. --resume uses that engine’s session ID; Codex --model passes -m.' },
    background: { type: 'boolean', short: 'B', description: 'Keep the tab you ran this from in front; the new tab opens and starts behind it. Default from `[defaults] background` in the config. Needs Tabby plugin 0.2.1+ (`tab-focus`) or Orca.' },
    foreground: { type: 'boolean', description: 'Switch to the new tab (the default), overriding `[defaults] background`.' },
    suspended: { type: 'boolean', short: 's', description: 'Open the tab SUSPENDED (needs --resume): named and holding the session, but running a placeholder instead of its agent until woken by Enter, `cctabs resume`/`wake`, or `cctabs send`.' },
  },
  async run(ctx) {
    const name = ctx.positionals[1]
    const dir = ctx.positionals[2] ?? process.cwd()
    const workspace = ctx.values.workspace
    const useWorktree = ctx.values.worktree ?? false
    const promptFile = ctx.values.file as string | undefined
    const promptText = ctx.values.prompt as string | undefined
    const handoffPath = ctx.values.path as string | undefined
    const resumeId = ctx.values.resume as string | undefined
    const explicitBackend = ctx.values.backend as string | undefined
    const backendName = resolveBackendName(explicitBackend)
    const inheritedBackend = !explicitBackend && !!backendName
    const modelOverride = ctx.values.model as string | undefined
    const colorInput = ctx.values.color as string | undefined
    const suspended = !!ctx.values.suspended
    if (!name) { consola.error('Tab name is required'); process.exit(1) }
    const harness = parseHarness(ctx.values.engine as string | undefined)
    const engine = harness ? 'codex' : launchEngine(ctx.values.engine as string | undefined, explicitBackend)
    if (!engine) { consola.error(`Unknown --engine "${ctx.values.engine}". Use claude, codex, opencode, opencode2, pi, omp, hermes or grok.`); process.exit(1) }
    if (harness) {
      if (explicitBackend) { consola.error(`--backend picks a Claude backend preset; it does not apply to --engine ${harness}.`); process.exit(1) }
      if (suspended || useWorktree || handoffPath !== undefined) {
        consola.error(`--engine ${harness} opens a tab with an optional --prompt, --file, --resume or --model; --suspended, --worktree and --path are Claude and Codex only for now.`)
        process.exit(1)
      }
      if (resumeId && (promptText !== undefined || promptFile !== undefined)) {
        consola.error('--resume cannot be combined with --prompt or --file.'); process.exit(1)
      }
      if (promptText !== undefined && promptFile !== undefined) { consola.error('Pick one initial prompt source — --prompt or --file.'); process.exit(1) }
      const config = loadConfig()
      const background = keepCallerInFront({ background: ctx.values.background as boolean | undefined, foreground: ctx.values.foreground as boolean | undefined }, config)
      const displayName = applyPrefix(name, config.defaults.prefix)
      let color: string | null | undefined
      try { color = resolveColorPreference(colorInput, undefined, config.defaults.color) } catch (e) { consola.error((e as Error).message); process.exit(1) }
      const prompt = promptFile !== undefined ? readFileSync(promptFile, 'utf-8').trimEnd() : promptText
      const unsupported = harnessUnsupported(harness, { prompt, model: modelOverride })
      if (unsupported) { consola.error(unsupported); process.exit(1) }
      try {
        const tabId = await openHarnessSession({ engine: harness, tabName: displayName, dir, prompt, resumeId, model: modelOverride, afterActive: true, color, background })
        const rs = resumeId ? ` resume ${resumeId.slice(0, 8)}…` : ''
        consola.success(`Tab "${displayName}" [${tabId.slice(0, 8)}] → ${HARNESS_LABEL[harness]}${rs} at ${dir}`)
      } catch (e) {
        consola.error((e as Error).message)
        process.exit(1)
      }
      return
    }
    if (engine === 'codex') {
      if (explicitBackend) { consola.error('--backend picks a Claude backend preset; it does not apply to --engine codex.'); process.exit(1) }
    }
    if (suspended && !resumeId) {
      consola.error('--suspended needs --resume <session-id>: a suspended tab holds an existing session until it is woken. For a fresh session, just `cctabs new`.')
      process.exit(1)
    }
    if (suspended && (promptText || promptFile || handoffPath)) {
      consola.error('--suspended cannot be combined with --prompt, --file or --path — nothing is running to receive them. Suspend it, then `cctabs send` wakes it and delivers.')
      process.exit(1)
    }

    const config = loadConfig()
    const background = keepCallerInFront({ background: ctx.values.background as boolean | undefined, foreground: ctx.values.foreground as boolean | undefined }, config)

    // Prefix (if configured) rides on the tab title + `claude --name` only —
    // the raw `name` still drives the worktree branch/dir so those stay clean.
    const displayName = applyPrefix(name, config.defaults.prefix)

    if (resumeId && (promptText || promptFile || handoffPath)) {
      consola.error('--resume cannot be combined with --prompt, --file or --path (you cannot send an initial prompt to a resumed session via this path).')
      process.exit(1)
    }
    const promptSources = [
      promptText !== undefined && '--prompt',
      promptFile !== undefined && '--file',
      handoffPath !== undefined && '--path',
    ].filter(Boolean) as string[]
    if (promptSources.length > 1) {
      consola.error(`Pick one initial prompt source — ${promptSources.join(', ')} were all given.`)
      process.exit(1)
    }

    let resolvedSessionId: string | undefined
    if (resumeId && engine === 'codex') {
      resolvedSessionId = resumeId
    } else if (resumeId) {
      const absDir = resolve(dir.replace(/^~/, homedir()))
      const expanded = expandSessionId(resumeId, absDir) ?? expandSessionId(resumeId)
      if (expanded) {
        resolvedSessionId = expanded
      } else {
        const slug = pathToProjectSlug(absDir)
        const expected = join(homedir(), '.claude', 'projects', slug, `${resumeId}.jsonl`)
        if (existsSync(expected)) {
          resolvedSessionId = resumeId
        } else {
          consola.warn(`Session ID "${resumeId}" not found in ~/.claude/projects/ — proceeding anyway (claude will error if invalid).`)
          resolvedSessionId = resumeId
        }
      }
    }

    let envVars: Record<string, string> | undefined
    let resolvedModel = modelOverride
    let backendColor: string | undefined
    if (backendName && engine === 'claude') {
      const backend = resolveBackend(backendName)
      if (!backend) {
        consola.error(`Unknown backend "${backendName}". Available:`)
        for (const b of listBackends()) consola.log(`  ${b.name.padEnd(22)} ${b.description}`)
        process.exit(1)
      }
      envVars = backendEnvWithMarker(backendName, backend)
      resolvedModel ??= backend.model || undefined
      backendColor = backend.color
    }

    // Validate before doing any work — a bad colour should cost nothing, not
    // leave a worktree and a tab behind.
    let color: string | null | undefined
    try {
      color = resolveColorPreference(colorInput, backendColor, config.defaults.color)
    } catch (e) {
      consola.error((e as Error).message)
      process.exit(1)
    }

    // If prompt text provided, write to temp file so we can pass it via --file
    let initialPromptFile: string | undefined
    if (promptText) {
      initialPromptFile = join(tmpdir(), `cctabs-prompt-${Date.now()}.txt`)
      writeFileSync(initialPromptFile, promptText)
    } else if (handoffPath) {
      // Deliver the PATH, not the contents — the same handoff `send --path`
      // performs, so a session that learned the pattern there can reach for it
      // here. Checked before the tab is opened: a tab pointed at a file that
      // isn't there is worse than no tab, because it looks like it worked.
      const abs = resolve(handoffPath)
      if (!existsSync(abs)) {
        consola.error(`--path ${abs} does not exist. The new session would be handed a path to nothing.`)
        process.exit(1)
      }
      initialPromptFile = join(tmpdir(), `cctabs-prompt-${Date.now()}.txt`)
      writeFileSync(initialPromptFile, buildPathHandoff(abs))
    } else if (promptFile) {
      initialPromptFile = promptFile
    }

    // When --worktree is requested, create the worktree explicitly here so it's
    // anchored to the target repo's current HEAD. Delegating to `claude --worktree`
    // can branch from the upstream tracking ref (or other unexpected commit) when
    // local commits aren't pushed — silently producing a stale-base worktree.
    let sessionDir = dir
    let worktreeInfo: { worktreePath: string; baseSha: string } | undefined
    if (useWorktree) {
      try {
        const wt = setupWorktree(dir, name)
        sessionDir = wt.worktreePath
        worktreeInfo = wt
        if (wt.created) {
          const branchNote = wt.reusedBranch ? ` (reused existing branch ${wt.branchName})` : ''
          consola.info(`Worktree created at ${wt.worktreePath} (base ${wt.baseSha.slice(0, 8)})${branchNote}`)
          if (wt.baseSha !== wt.parentHeadSha) {
            consola.warn(`Worktree base ${wt.baseSha.slice(0, 8)} differs from ${dir} HEAD ${wt.parentHeadSha.slice(0, 8)} — branch '${wt.branchName}' already existed and was checked out at its prior tip.`)
          }
        } else {
          consola.info(`Worktree already present at ${wt.worktreePath} (base ${wt.baseSha.slice(0, 8)}) — reusing`)
        }
      } catch (e: any) {
        consola.error(e?.message ?? String(e))
        process.exit(1)
      }
    }

    // Best-effort: a terminal we can't list now is the open's problem to report.
    try {
      const probe = requireAdapter()
      const { tabNames } = await probe.getAllData()
      probe.closeSocket()
      const clash = nameClashWarning(displayName, tabsNamed(displayName, tabNames), tabNames)
      if (clash) consola.warn(clash)
    } catch { /* never block a new tab on the warning */ }

    if (suspended) {
      const located = engine === 'claude' ? locateTranscriptFile(resolvedSessionId!) : null
      try {
        const tabId = await openPlaceholderTab(requireAdapter(), {
          engine,
          sessionId: resolvedSessionId!,
          name: displayName,
          dir: resolve(sessionDir.replace(/^~/, homedir())),
          backend: engine === 'claude' ? backendName || located?.backend : undefined,
          configDir: located?.configDir,
        }, { afterActive: true, color })
        consola.success(`⏸ Tab "${displayName}" [${tabId.slice(0, 8)}] suspended on ${resolvedSessionId!.slice(0, 8)}… at ${dir} — wakes on Enter, \`cctabs resume\`, or \`cctabs send\``)
      } catch (e) {
        consola.error((e as Error).message)
        process.exit(1)
      }
      return
    }

    if (engine === 'codex') {
      const prompt = initialPromptFile ? readFileSync(initialPromptFile, 'utf-8').trimEnd() : undefined
      try {
        const tabId = await openCodexSession({
          tabName: displayName,
          dir: sessionDir,
          prompt,
          resumeId: resolvedSessionId,
          model: modelOverride,
          afterActive: true,
          color,
          background,
        })
        const wt = worktreeInfo ? ` (worktree: .claude/worktrees/${name} @ ${worktreeInfo.baseSha.slice(0, 8)})` : ''
        const rs = resolvedSessionId ? ` resume ${resolvedSessionId.slice(0, 8)}…` : ''
        consola.success(`Tab "${displayName}" [${tabId.slice(0, 8)}] → codex${rs} at ${dir}${wt}`)
      } catch (e) {
        consola.error((e as Error).message)
        process.exit(1)
      }
      return
    }


    let claudeCmd: string
    if (resolvedSessionId) {
      claudeCmd = `claude --resume ${resolvedSessionId} --name ${JSON.stringify(displayName)}`
    } else {
      claudeCmd = 'claude'
    }

    const tabId = await openSession({
      tabName: displayName,
      dir: sessionDir,
      claudeCmd,
      workspaceQuery: workspace,
      initialPromptFile,
      envVars,
      modelOverride: resolvedModel,
      afterActive: true,
      color,
      background,
    })
    const wt = worktreeInfo ? ` (worktree: .claude/worktrees/${name} @ ${worktreeInfo.baseSha.slice(0, 8)})` : ''
    const be = backendName ? ` [backend: ${backendName}${inheritedBackend ? ' (inherited)' : ''}${resolvedModel ? ` → ${resolvedModel}` : ''}]` : ''
    const rs = resolvedSessionId ? ` --resume ${resolvedSessionId.slice(0, 8)}…` : ''
    consola.success(`Tab "${displayName}" [${tabId.slice(0, 8)}] → claude${rs} at ${dir}${wt}${be}`)
  },
})
