# cctabs

Claude Code tab manager. Terminal tabs as the UI, no tmux.

## Two packages ship from this repo

| Package | Source | Released by |
|---|---|---|
| `@generativereality/cctabs` | `crates/cctabs/` (Rust; npm carries the native builds) | the CLI. `release.yml`, on a `v*` tag. |
| `tabby-cctabs` | `tabby-plugin/` | the Tabby-side plugin. `release-tabby-plugin.yml`, on a `tabby-v*` tag. |

Both publish from CI with no token — trusted publishing, each gated on the `release`
environment. (Local tokens used to matter and the trap is worth remembering if you
ever publish by hand: `tabby-cctabs` is **unscoped**, so a token scoped to
`@generativereality` 403s on it.)

They version independently and are published separately. A CLI release does
not require a plugin release — the CLI feature-detects what the plugin can do
(see **Plugin capabilities**) and degrades rather than breaking.

## Release flow

**Publishing is CI's job. Never `npm publish` by hand** — `.github/workflows/release.yml`
publishes via npm **OIDC trusted publishing**, so there is no token to hold, and the
job is gated on the `release` environment. That gate is the whole release control:
pushing a tag *queues* a publish, it does not perform one. (It exists because on
2026-08-22 three versions went out inside forty minutes with nobody approving them
— tagging was the only control, and anything that could push a tag could publish.)

1. Make changes in `crates/` and/or `skills/`
2. Bump the version in `package.json`, `crates/cctabs/Cargo.toml` and `.claude-plugin/plugin.json` (the release run refuses a tag that disagrees with either of the first two) — the
   second is what `sync-plugin.sh` copies to the marketplace, and `prepack`'s sync
   check fails the publish if it lags
3. Fold `CHANGELOG.md`'s `## Unreleased` into a dated `## <version> — <date>` section
4. Run `npm run sync-plugin` — pushes plugin.json + the whole `skills/cctabs/` directory (SKILL.md and `references/`) to `../plugins`
5. Commit and push **this repo first**, then `git tag -a v<version>` and push the tag —
   push main before the tag, or the run publishes a commit that isn't on main yet.
   The workflow verifies the tag matches `package.json`
6. **Approve the run** in the Actions UI. Until someone does, it sits at `waiting` and
   nothing is published — a queued run is not a release
7. Users update via Claude Code: `/plugins` → Marketplaces → Update generativereality
   → update cctabs plugin. The CLI separately: `npm i -g @generativereality/cctabs@latest`.
   Right after a publish that can fail `ETARGET … No matching version` from npm's local
   metadata cache while the registry already serves it — add `--prefer-online`.

**A tarball for testing before a release** (e.g. to install into the Windows guest):
`npm pack --ignore-scripts`. Plain `npm pack` runs `prepack`, whose marketplace sync check
fails until the release's `sync-plugin` — and syncing early would publish the skill to users.

### Don't leave gaps in the npm version sequence

A tag can be cut and its run never approved — that has happened, and the tag then sits
pointing at a commit that later work lands on top of. Approving it afterwards publishes
the *old* tree under the new number.

When a version was tagged but **never published**, re-point that tag rather than burning
the number:

```bash
npm view @generativereality/cctabs versions   # confirm the version really isn't there
gh run cancel <waiting-run-id>                # the stale queued run, so nobody approves it later
git tag -f -a v<version> -m "…" <new-sha> && git push -f origin v<version>
```

Safe only while npm has never seen the version — nothing is being rewritten under anyone.
Once it is published, the number is spent: bump instead. Force-pushing a tag re-fires the
workflow, so a fresh run appears for approval.

**Note:** Claude Code only discovers skills from directory-sourced plugins in the marketplace repo (npm source doesn't support skill discovery). The `sync-plugin` script keeps `generativereality/plugins` in sync. Requires the plugins repo checked out at `../plugins`.

### A conflict in `../plugins` is resolved by RESETTING, never by merging

`npm run sync-plugin` pushes to `generativereality/plugins`. When that clone has
drifted — a sync commit made here that was never pushed, while another machine
pushed its own — the push is rejected and `git pull --rebase` conflicts in
`SKILL.md` and `plugin.json`.

**Do not resolve those conflicts.** Both sides are *generated copies* of files
that live here; hand-merging them invents a third version matching neither
source. The marketplace copy has no independent content to preserve, so:

```bash
cd ../plugins
git rebase --abort                 # if a rebase is in progress
git log --oneline origin/main..HEAD   # confirm the only local commits are `chore: sync …`
git reset --hard origin/main
cd - && npm run sync-plugin        # regenerates from source and pushes
```

Then verify rather than assume — `bash scripts/sync-plugin.sh --check`, and
`diff -rq skills/cctabs ../plugins/plugins/cctabs/skills/cctabs`.

Check that `origin/main..HEAD` line before resetting: it is what makes this safe.
A local commit that is *not* a sync — an edit made directly in the marketplace
repo — would be destroyed, and the reset is the wrong tool for that case.

⚠️ Hit on 2026-09-22 cutting 0.5.5. The cause is worth stating precisely, because
it is the ordinary case rather than a mishap: **nothing was wrong on either side.**
The other machine synced 0.5.4 and pushed it; this clone had simply not pulled
since, and `sync-plugin` committed 0.5.5 on top of a stale `main`. The script does
not pull first, so any clone that is one release behind diverges the moment it
syncs — no unpushed work and no mistake required.

⇒ So the cheap prevention is `git -C ../plugins pull --ff-only` before a release,
and the conflict above is what you get for skipping it.

See also `generativereality/plugins`'s own README, which covers the *other*
marketplace failure: `~/.claude/plugins/marketplaces/<name>` is a git clone and
`marketplace update` is a pull, so a force-push to that repo leaves every existing
clone unreconcilable. That one is about consumers of the marketplace; this section
is about publishing to it.

### Releasing the Tabby plugin

Only needed when `tabby-plugin/src/` changed. Its version is independent of the
CLI's, and **npm forbids republishing a version**, so if the currently published
version already exists with different contents, bump — don't reuse it.

**Publishing is CI's job now** — `.github/workflows/release-tabby-plugin.yml`, triggered by a
`tabby-v*` tag and gated on the `release` environment, same as the CLI. Bump
`tabby-plugin/package.json`, push `tabby-v<version>`, approve the run. No token anywhere.

The no-gaps rule above applies here too: a `tabby-v*` tag whose run was never
approved should be re-pointed, not abandoned for the next number.

**Publishing a plugin release does not ship it to anyone.** The CLI installs a pinned
version — `TABBY_PLUGIN` in `crates/cctabs/src/core/tabby_plugin_dir.rs` — never the latest, because
the plugin runs inside Tabby with the user's full rights and a release should be taken
on deliberately. So a plugin release is two steps: publish `tabby-v<version>`, then bump
`TABBY_PLUGIN` in the same PR as the CLI change that needs it, and cut a CLI release.
Also update the version spelled out in `skills/cctabs/references/install.md`;
`crates/cctabs/src/core/tabby_plugin_pin.rs` fails until you do.

To build locally (for `sideload`, or to check a change before tagging):

```bash
# once: Tabby at this exact path, at the ref CI pins (TABBY_REF in the workflow)
git clone --depth 1 --branch v1.0.235 https://github.com/Eugeny/tabby.git related-repos/tabby
cd related-repos/tabby && yarn install && npm run build:typings && cd -

cd tabby-plugin
npm install --legacy-peer-deps                     # peers come from Tabby; only `uuid` installs
../related-repos/tabby/node_modules/.bin/webpack   # `npm run build` alone fails: webpack isn't a local dep
npm run sideload                                   # copy into Tabby's plugins dir for local testing
```

Three things that each cost a failed build to discover, so they are worth stating plainly:

- **Tabby must live at `related-repos/tabby` exactly.** `webpack.config.mjs` advertises a
  `TABBY_REPO` override, but `tsconfig.json` hardcodes `../../related-repos/tabby/...` in its
  `paths`. Setting TABBY_REPO moves webpack's resolution and leaves TypeScript's behind, and you
  get `Cannot find module '@angular/core'` from a webpack run that is otherwise fine.
- **`npm run build:typings` in Tabby is not optional.** Its workspace packages point `types` at
  `typings/index.d.ts`, absent from a fresh clone. Skip it and the build fails on `Cannot find
  module 'tabby-core'` — *after* the Angular errors clear, so it reads as a new problem.
- **`--legacy-peer-deps` is required.** The plugin's peers are all `"*"`, so npm resolves each
  independently, lands on conflicting Angular majors (seen: 20.1.8 vs 22.1.3) and fails ERESOLVE.
  Those peers are webpack `externals`, supplied by Tabby at runtime.

- `dist/` is gitignored, and CI builds it from source — so a stale local `dist/` can no longer be
  published by accident, which was the old failure mode. The workflow also refuses to publish an
  empty bundle, since `files` ships `dist/` alone and npm would happily accept nothing.
- Keep `PLUGIN_VERSION` in `tabby-plugin/src/server.ts` in step with `tabby-plugin/package.json` — it's what `/api/health` reports. It has now drifted twice: once a release behind, once a release *ahead* (a renumbered release caught `package.json` and missed the constant). Neither broke anything, because capabilities are feature-detected rather than version-compared — which is exactly why both survived review. Guarded now by `crates/cctabs/src/core/plugin_version.rs` and, because the plugin's release workflow never runs the test suite, by that workflow's own pre-publish check.
  The 0.1.4 tarball on npm announces itself as `0.1.5` (its bundle was built a release ahead).
  Resolved 2026-09-23: 0.1.5 — the `stable-pid` release — is published, and its bundle's
  `PLUGIN_VERSION` is `0.1.5` (checked by unpacking the tarball). Only an installed 0.1.4 still
  misreports itself, and updating the plugin fixes that.
- **Six commits on `main` carry a work-identity author address** instead of the canonical
  `Motin <motin@motin.eu>` (110 commits). The address is not repeated here: this file is public
  too, and there is no reason to add another plaintext copy of it. Nothing new is being added:
  squash-merges land as `motin@motin.eu`. Removing the existing six means rewriting history and
  force-pushing, which last time left a second machine's marketplace clone diverged and needing
  manual realignment. Open decision, not urgent.
- Sideloading only changes files on disk; **Tabby must be restarted/reloaded** to run the new plugin.

### Before releasing, check the docs that ship

`skills/cctabs/SKILL.md` is synced to the marketplace **and** included in the npm
tarball, so a stale claim in it reaches every user. It has twice described
behavior that had already been inverted by an unreleased commit. Re-read the
sections your change touches.

### The skill's `description` has a hard 1535-character budget

Claude Code truncates a skill description at **1535 characters** in the
available-skills listing and appends `…`. There is no warning: the skill still
loads and still works when invoked by name, so the loss is invisible unless you
go read a transcript's `skill_listing` attachment. Ours silently overran for
several releases and the amputated tail was the anti-substitution rule — the one
thing the description exists to say.

Rules for editing it:

- **Keep it under ~1450** so there is headroom, and re-measure after any edit.
- **Put the load-bearing sentences first.** Order is the only truncation
  protection there is. The TRIGGER list is long but individually cheap to lose a
  tail of; the "a subagent is NOT a tab" rule is not, so it goes above it.
- **Lead with the literal words a user would type** (`cctab`, `cctabs`, `tab`).
  In a project with dozens of its own skills this entry can land 75% of the way
  down 80+ entries, and the first clause is what registers.

Note what this can and cannot fix: the full listing is injected **once per
session** and is **not re-injected after a compaction** — only single-skill
recall deltas are. A long session that has compacted has no listing at all, and
no description wording reaches it. That is why `cctab` exists as a real bin
alias: probing the shell is the only discovery path left in that state.

## Plugin capabilities

`/api/health` returns `{ok, version, capabilities: [...]}`. The CLI probes it via
`TerminalAdapter.backendCapabilities()` and adapts, because a user's installed
plugin is routinely older than the CLI talking to it. Add behavior that depends
on a plugin fix as a **new capability token**, never as a version comparison.

- `tab-color` — tabs carry a colour: reported on `/api/tabs`, accepted by `POST /api/tabs/new`, and settable via `PUT /api/tabs/:uuid/color`. `--color` and `cctabs color` probe for this and degrade with one warning, because an older plugin drops the unknown `color` field silently — indistinguishable from a colour that was applied and didn't render.

  The colour is assigned straight to `BaseTabComponent.color`, which is literally what Tabby's own right-click → Color menu does (`tabby-core/src/tabContextMenu.ts`), so a cctabs-set colour is indistinguishable from a hand-set one. `crates/cctabs/src/core/colors.rs` mirrors Tabby's `TAB_COLORS` **hex values**, not just its names: that menu ticks its radio by comparing `tab.color === color.value`, so a different blue would colour the tab and still leave the menu showing no selection. Tabby persists the colour via `tabRecovery.service.ts` (`token.tabColor`) on a 30s save timer — the `color` setter, unlike `pinned`, doesn't request an earlier save, so a colour set just before a hard quit can be lost. That's upstream behaviour and matching it is deliberate.

- `stable-pid` — `/api/tabs` reports each tab's `shellPid` (`pty.getPID()`, the process the PTY spawned) and `/api/tabs/identify` matches on it first. The older `pid` field is Tabby's `getTruePID()`, which `tabby-electron/src/pty.ts` computes **once**, two seconds after spawn, by descending through single-child chains — for a `zsh -c claude …` tab that lands on Claude's own `caffeinate -t 300` helper, dead five minutes later. Measured: 52 of 57 tabs reported a pid that no longer existed, and `whoami` answered `unknown` in a tab with a clean process chain. Without the capability the CLI falls back to argv (`crates/cctabs/src/core/claude_procs.rs`): a Claude's `--resume <id>` is exact, its `--name` is a spawn-time snapshot and is only trusted when unique both ways.

- `screen` — `GET /api/tabs/:uuid/screen` returns the tab's visible rows from its xterm (`tab.frontend.xterm`), with dim ranges marked; `attached: false` for a tab whose frontend never attached. `send` and `rename` read it (`crates/cctabs/src/core/input_draft.rs`) to avoid typing into an unsent draft. It has to be the screen: `/buffer` is the PTY stream with escapes stripped, and Claude redraws its input line by diffs, so a typed draft shows up there with its spaces gone and a backspace leaves no trace. Claude's empty-box placeholder is dim, which is the only thing that tells it from a draft. To check a change here without restarting Tabby (which kills the fleet), replay a real `claude` PTY capture through `@xterm/headless` at Tabby's xterm version and run `readScreen` on it.

- `spawn-waits-for-pty` — `POST /api/tabs/new` serialises concurrent creates and doesn't respond until the new tab's process is actually running. Restore spawns in parallel only when this is present; otherwise one at a time with a settle gap.

  Why it exists: a Tabby terminal tab spawns its PTY only after its xterm frontend attaches, which `BaseTerminalTabComponent.ngOnInit` defers until the tab `hasFocus` — and `AppService.addTabRaw → selectTab` blurs the outgoing tab synchronously but emits focus from a `setImmediate` that reads `_activeTab` at callback time. Two creates in one event-loop turn means the first tab is never focused, never attaches, and **never spawns a process at all**. The upstream sources are readable via the sourcemaps in `/Applications/Tabby.app/Contents/Resources/builtin-plugins/*/dist/index.js.map`.

  ⚠️ **Not a guarantee in a Tabby that has only just started.** On Windows (11 ARM64, Tabby 1.0.238, 2026-10-15) the first tab a restore spawned seconds after Tabby launched never got a process: no `shellPid`, empty buffer, while the next one started. In a Tabby that had been running, two concurrent creates both started (checked the same day). The plugin's wait gives up after 20s and returns the tab anyway, so the CLI cannot treat "the create returned" as "it started": `restore --pending` makes a second pass, which sees the process-less tab and recreates it. Anything else that spawns into a freshly (re)started Tabby needs the same.

## Key files

- `crates/cctabs/src/main.rs` — CLI entry point; `cli.rs` the argument parser (gunshi's behaviour), `log.rs` consola's output
- `src/commands/` — subcommands (`new`, `fork`, `close`, `send`, etc.)
- `src/core/` — core logic (session management, Tabby / Orca adapters)
- `crates/cctabs/src/core/restore_plan.rs` — the restore planner: **read-only by construction**, which is what makes `--dry` faithful. `restore.rs` builds entries (from a manifest, or from scanned tabs) and both feed this one planner; `--dry` stops right after it. Don't add mutations here.
- `crates/cctabs/src/core/config_dirs.rs` — every Claude config dir on the machine (default + one per backend preset that sets `env_CLAUDE_CONFIG_DIR`). Session discovery searches all of them and reports which one each session came from; that origin *is* the backend inference, and it must travel with a session id all the way to launch — resuming an id under the wrong config dir doesn't fail, it silently opens a fresh conversation.
- `crates/cctabs/src/core/session_copy.rs` — moving a session between Claude config dirs. Every function there encodes a failure that has actually happened, so read the comments before changing one: the **sidecar** (`<session-id>/` beside the .jsonl, holding `subagents/`+`tool-results/` — one session had 357 files) is lost by any copy that only takes the transcript; the copy's **target slug** is the last recorded cwd that still *exists*, not the transcript's own slug, because `--resume` 404s on a slug whose directory is gone (observed on an older Claude Code — 2.1.280 was measured resolving `--resume <id>` across every project dir of its config dir, so the risk that remains is the *config dir*, not the slug); and a **metadata-only trailer** (`custom-title`, `agent-name`, `permission-mode`, no messages) is what a closing Claude writes back to the old path *after* the tab is reported closed — it carries a customTitle with a fresh mtime and therefore shadows the session that was just moved; and the **`bridge-session` entries** (the source account's Remote Control pointer) are left out of the copy, because Claude Code (2.1.296) treats a pointer owned by another account as `restored_owner_mismatch`, permanently history-suppresses the session and registers RC under a random name instead of the customTitle. It is deliberately fs-pure and unit-tested; terminal-side waiting lives in `crates/cctabs/src/core/tab_exit.rs`.
- `crates/cctabs/src/commands/restart_tabby.rs` + `crates/cctabs/src/core/fleet_state.rs` — `restart-app` (alias `restart-tabby`, Tabby or Orca, per-app details in `fleet_state.rs`'s `APPS`) / `prepare-reboot` / `restore --pending`. Every rule here is a failure from the first live runs (2026-10-15), so keep them: the save is checked against Tabby's own tab list **after** capture (a short read once produced a 0-entry manifest reported as saved); only tabs **with a session** are saved (a plain shell came back as a fresh Claude at the trust dialog); the worker closes the **last** tab itself (a tab with a running process makes Tabby's quit ask "still running. Close?") and then waits 3s (Tabby saves its recovery list 1s debounced after a change, and quitting sooner relaunches the closed tabs); Tabby is reopened with a **clean environment** (`tabbyLaunchEnv` — reopened from inside Claude it inherited `CLAUDE_CODE_CHILD_SESSION` and every Claude in it saved no transcript); and `restore --pending` makes one extra pass (see `spawn-waits-for-pty` above). Live-tested only by actually restarting Tabby, which ends the calling session — the session resumes in the restored tab.
- `scripts/windows-guest/` — the rig that tested cctabs on Windows 11 ARM64 (staging, setup, a `restart-tabby` run). Read its README before touching the shared Windows VM: snapshot before, revert after.
- `crates/cctabs/src/core/context_usage.rs` — the `ctx 42%` in `sessions`/`list`, read from the session file's tail (Claude: the last main-thread assistant `usage`, input + both cache kinds + output; Codex: the last `token_count`, which carries `model_context_window`). Claude's **window** comes from its `"attachment":{"type":"model"}` entry (`modelId` ends `[1m]`, `marketingName` says `1M context`), which is written at session start and after each compaction, so it can sit megabytes behind the last turn: measured 4,000 lines back in a 13 MB transcript, where reading only the tail and head showed `ctx ~66%` for a session at 13%. Trust the attachment over the process's `--model`: a tab launched `--model opus[1m]` recorded plain `claude-opus-5-5`, which is the window Claude Code then compacts at. `requestedModel` and `message.model` never carry `[1m]`.
- `crates/cctabs/src/core/orca.rs` — the Orca adapter. No plugin: every call is `orca <cmd> --json` (parse the `{ok,result,error}` envelope; a non-zero exit still prints it). Each rule below is a measurement from the first live run (Orca 1.4.245, 2026-11-02), so keep them:
  - **Read the screen, not the stream.** `terminal read` without `--screen` is the output stream with escapes stripped; Claude repaints by cursor movement, so a resumed tab's stream *ended* in blank rows and `Bine 114` for `line 114`, and every readiness check in `confirmResumePicker` waited out its timeout (78s → 6.5s once `scrollback` read the screen). Screen rows carry **no dim attribute**, so Claude's `Try "…"` and Codex's `Ask Codex to do anything` placeholders are recognised by text in `draftFromScreen` — otherwise the draft guard refuses every send to an idle Codex.
  - **Names come from the tab title, not the terminal row.** A terminal row's `title` is the *pane* title, which follows Claude's OSC title; after `terminal rename` the tab bar showed the new name and the row still the old one. Tab titles are in `--include-visual-layouts`. A split tab's panes share one tab title, so there the pane's own title is used and `rename` uses `set-pane-title` — which writes a separate `paneTitle` field and leaves `title` alone, so read `paneTitle` first. A pane opened by `terminal split` starts with the tab's title as its `title`, so `paneNames` gives every pane but the agent's its short id until renamed.
  - **Launch with `exec`.** `--command` is *typed into* an interactive shell. Typed as-is, a suspend placeholder ran inside zsh with no process carrying `true cctabs-suspended <id>`, and restore waited 20s for one. `cd <dir> && exec <tabLaunchArgv>` makes the pane's shell become the launch, the same process tree as Tabby.
  - **`shellPid` is the shell, not Orca's pid.** `create`'s `processId` and `diagnostics memory`'s per-session `pid` are `/usr/bin/login`, which forks the shell and stays its parent; `shellsUnderLogins` maps it to its only child.
  - **`--worktree path:` matches a workspace root exactly** (a subdirectory is `selector_not_found`), so `enclosingWorkspace` finds the deepest workspace containing the directory and the launch `cd`s the rest. An unknown folder is added with `orca repo add` (git root if any). The undo is `orca project setup-delete --setup <repo-id> --force` — a project's setup id is its repo id; without `--force` it refuses once any tab has been opened there ("saved details for 1 workspace"). Checked live 2026-11-03.
  - **Closed handles linger.** `terminal show` answers for a closed handle (`orphaned: true`), and `terminal list` can keep listing it for a few seconds; a close on a stale handle errors `terminal_handle_stale`, which `deleteBlock` treats as already closed. `terminal close` answers before the pane's process exits (`ptyKilled: false`); list and process go together ~1.5s later, so `cctabs close` waits with `waitForTabExit`.
  - **Native prompt delivery** (`submitPrompt`) only for a pane whose `agentIdentity` Orca reports: for a shell, `send --enter` is a raw write with `observation: unsupported`, and the keystroke path is better. `rename` sends `/rename` this way too: on Windows it is the only route that works (below).
  - **Windows** (Orca 1.4.248, Windows 11 ARM64, 2026-11-04 — all measured; `scripts/windows-guest/orca-*.ps1` re-runs them):
    - The CLI is `%LOCALAPPDATA%\Programs\orca\resources\bin\orca.exe`, on PATH only inside Orca panes, and `ORCA_CLI_BIN_DIR` is not set there — hence `orcaBinCandidates`. The app is x64 (runs emulated on ARM64).
    - Orca's default pane shell is PowerShell; cctabs asks for `--shell git-bash` (or `cmd.exe`) to match `resolveTabShell`. Workspace paths come back as `C:/Users/…` — compare with `pathKey`.
    - The pane pid Orca reports IS the shell (no `login`), a child of `Orca.exe`. Git Bash's fork-then-exec breaks Windows parent chains (a `sh.exe` running a shim reported a ppid in no process table), so `currentTabId` falls back to `ORCA_TERMINAL_HANDLE`.
    - **Text typed raw into Claude's box never renders on Orca's screen** but does reach Claude (a raw Enter later submitted all of it), and Ctrl-U doesn't clear it. Orca's `draft` field tracked it — and also held a prompt Claude itself suggested, so it must not be read as "someone's draft" (`draftWithOrca` explains). Keys (arrows, Enter) work, which is what the startup-dialog answers use.
    - **Orca types `--command` slowly**, in proportion to its length: ~5-10s for 250 characters, ~2 minutes for a 1,100-character placeholder line. `orcaLaunchLine` moves a body over `ORCA_INLINE_MAX` into a self-deleting script and keeps a leading `true cctabs-suspended <id>;` marker inline for the process table.
    - Typing into a pane while its processes change (Claude exiting, a login shell starting) loses or delays input, so the adapter advertises **`suspend-by-new-tab`** there and suspend replaces the tab instead (`CAP_SUSPEND_BY_NEW_TAB` in `suspend_ops.rs`).
    - **Closing a pane kills its whole process tree, detached children included.** The restart worker closes its own pane, so on Windows it is started through Explorer (`startOutsideThePane`). Orca's terminal daemon is also `Orca.exe` (under `daemon-host-profiles`), and Orca runs a Node-mode `Orca.exe` child (`parcel-watcher`): the app is found and quit by its main pid (`winMainProcs`), never by image name.
- `crates/cctabs/src/core/tab_exit.rs` — waits for a tab to close **and** its pid to disappear. `adapter.deleteBlock()` returning is not the process exiting, and the gap is long enough for the trailer above to be written into it.
- `crates/cctabs/src/core/tab_match.rs` — shared tab-name matching. Deciding "does this session's tab already exist?" must use `{exact: true}`; the prefix fallback is only for hand-typed targets.
- `crates/cctabs/src/core/suspend.rs` / `crates/cctabs/src/core/suspend_ops.rs` — suspended tabs. `suspend.rs` is pure (registry files, the placeholder script, process detection, tab matching) and unit-tested; `suspend_ops.rs` drives the terminal (suspend, wake, dormant revive). The screen is **never** the source of truth for "suspended" — a background Tabby tab captures nothing — so the placeholder carries `true cctabs-suspended <id>` at the head of its argv and the registry keeps one file per session. The wake reads only output newer than its own nonce'd echo (`scopedAfter`), because the old Claude's footer is still in the buffer and would read as "ready" before anything has started.
- `skills/cctabs/SKILL.md` — Claude Code skill (must be synced to `generativereality/plugins`). Kept **under 500 lines** — marketplace skill lints fail above that. **And keep its body near 1,600 tokens (~6.5 KB):** every session that uses cctabs carries the whole body for the rest of its life. It was ~8,450 tokens (475 lines) until 2026-10-29, ClaudeTTY's is ~520; the core now holds only rules that each prevent a failure that has happened, the common commands and the reference index (`notes/2026-10-29-borrow-from-claudetty.md`). A new gotcha goes in a reference with a one-line pointer, not in the core. Reference material lives in `skills/cctabs/references/*.md`, linked from SKILL.md with a line saying when to read each; `sync-plugin.sh` syncs the whole `skills/cctabs/` directory. Add new detail there, not to SKILL.md
- `.claude-plugin/plugin.json` — plugin manifest (version must match `package.json`)

## Conventions

- `npm run check` (= `cargo test --workspace` + a release build). cctabs is one Rust program, `crates/cctabs`; how the TypeScript was ported, file by file, is in `docs/rust-port.md`.
- Verifying which sessions are alive: use `cctabs sessions` or the plugin's `/api/tabs`. **Never `ps aux | grep`** — it truncates long command lines, so a tab whose `--name` falls past the cutoff reads as dead when it isn't. Code that reads the process table goes through `readProcessTable()` in `crates/cctabs/src/core/claude_procs.rs`, which passes `-ww` for exactly that reason.
- `crates/cctabs/src/core/claude_procs.rs` — the process table as a source of truth. Trust a Claude's `--resume` for its **session id**; never trust its `--name` for the **tab's** name (it doesn't follow a rename). `fleet_manifest.rs` and `restart_plan.rs` are the pure halves of `cctabs manifest` / `cctabs restart`, and every rule in them is a correction a hand-run fleet restart needed.
