# cctabs

**Make Claude Code aware of the other tabs in your terminal, so it can message them and hand out work.**

Your terminal and your tabs stay as they are; cctabs adds the awareness. It works in [Tabby](https://tabby.sh), [Orca](https://onorca.dev), [Herdr TUI](https://herdr.dev/tui) and the [Herdr app](https://herdr.dev), and it can [move your Claude tabs](#from-herdr-tui-to-the-herdr-app-and-back) from one Herdr to the other.

https://github.com/user-attachments/assets/69a50f86-27dc-42b3-a401-330cac051810

No video above? [Watch the 47-second demo on cctabs.com](https://cctabs.com/guide/features).

- **Claude hands out the work.** It opens tabs by name, reads what each one is doing, and sends them prompts (`cctabs send`), on any account or backend, checking that the message arrived.
- **Built for 20+ sessions.** Around ten you can juggle by hand; past that you need orchestration, and Claude Code can do it itself.
- **Native tabs, not tmux.** Your keybindings work and scrolling behaves.
- **Any account, any backend, per tab.** Your Claude account, a client's, [Codex CLI](skills/cctabs/references/codex.md), opencode, pi, Hermes, Grok Build, Ollama Cloud or a local model, side by side.
- **Out of quota? Move the session** to another account and pick it up where it left off (`cctabs profile-copy`).
- **Restore after a restart.** Every tab comes back, named, in order, resumed.
- And: tab colours by account or by rule, reorder tabs by recent activity, suspend idle tabs so they stop taking memory.

cctabs is one small native program, written in Rust: nothing else to install, and it starts in about 10 ms.

CLI command: `cctabs` (also installed as `cctab`) · Website: [cctabs.com](https://cctabs.com)

```bash
cctabs new auth ~/Dev/myapp       # new tab, claude starts
cctabs new api ~/Dev/myapp -b client-x        # same, on another Claude account
cctabs new review ~/Dev/myapp --engine codex
cctabs new explore ~/Dev/myapp --engine opencode   # or opencode2, pi, omp, hermes, grok

cctabs sessions                   # what's running across all tabs
cctabs scrollback auth            # read what auth is doing without switching tabs
cctabs send api --file task.txt   # drop a prompt into any session
cctabs fork auth -n auth-v2       # branch a conversation, keep the original
cctabs profile-copy auth --to client-x   # out of quota: carry on under another account
```

No tmux. No dashboard. Your terminal tabs are the UI.

---

## The idea

When you're running multiple Claude Code sessions in parallel, you lose track fast. Which tab is working on what? Did it finish? Is it waiting for input?

cctabs solves this with a simple CLI that treats **terminal tabs as the unit of orchestration** — open them by name, read their output, send them prompts, fork them, close them. Everything stays in sync: the tab title, the Claude session name, and the working directory.

The killer feature: **Claude can run cctabs itself.** Install the skill and your Claude Code session can spawn parallel sibling sessions, monitor their output, and coordinate across them — without you switching tabs.

## Install

**As a Claude Code plugin** (recommended). In [Claude Code](https://claude.ai/code):

```
/plugin marketplace add generativereality/plugins
/plugin install cctabs@generativereality
/reload-plugins
```

They are typed at Claude Code's `❯` prompt, one at a time, not in a shell.

Then ask Claude, in a terminal cctabs supports: *"With cctabs, which tabs do I have open?"* The plugin is what teaches Claude to use cctabs. The `cctabs` program itself comes next: Claude notices it is missing, asks you, and installs it.

**In Tabby there is one more step**, once: a small plugin inside Tabby that cctabs talks to. Claude asks about that too, or run `cctabs install-tabby-plugin` in a Tabby tab. Then quit Tabby and open it again, because it loads new plugins only when it starts. That closes the Claude you were talking to; `claude --continue` in the same folder picks the conversation up again. Orca, Herdr TUI and the Herdr app need nothing installed.

**It works when** Claude answers that question with your tabs. Now try: *"Open a tab called tests and ask it to run the tests."*

**Stuck?** `cctabs doctor` checks the setup and says what is missing. If that doesn't settle it, [ask here](https://github.com/generativereality/cctabs/issues/new): any question is fine, and what your screen said is enough.

**The program alone** (without teaching Claude to use it). On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/generativereality/cctabs/main/install.sh | bash
```

On Windows 11, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/generativereality/cctabs/main/install.ps1 | iex
```

Both put `cctabs` in `~/.local/bin` and say what to do if your shell doesn't look there. If you already use npm, `npm install -g @generativereality/cctabs` installs the same program on any of the three.

**Skill only** (if you already have the CLI installed):

```bash
mkdir -p .claude/skills
curl -fsSL https://codeload.github.com/generativereality/cctabs/tar.gz/main \
  | tar -xz --strip-components=2 -C .claude/skills cctabs-main/skills/cctabs
```

That fetches the whole skill directory: `SKILL.md` plus the `references/` files it points to.

**Requirements:** [Tabby](https://tabby.sh), [Orca](https://onorca.dev), [Herdr TUI](https://herdr.dev/tui) or the [Herdr app](https://herdr.dev) · macOS, Linux or Windows 11

**Using auto mode?** Allow cctabs, so Claude can open and drive tabs without each command being judged: add `"Bash(cctabs:*)"` to `permissions.allow` in your project's `.claude/settings.json` (or `~/.claude/settings.json` for every project). The skill tells Claude to run each `cctabs` command as its own Bash call, which is what the rule matches; a command chained to `cd` or `echo` falls to auto mode's classifier, which can refuse to open a tab.

## Usage

```
cctabs sessions [--json]                 what's running (busy/waiting status + permission mode)
cctabs list                              all workspaces, tabs, and blocks
cctabs new <name> [dir] [-w workspace]   open tab, inherit calling engine (else Claude)
cctabs new <name> [dir] -c <colour>      ...and colour its tab (also on resume/fork)
cctabs new <name> [dir] --path <file>    ...or hand it a file to read (no truncation surface)
cctabs new <name> [dir] -r <session-id>  open tab, resume an existing session by ID
cctabs resume <name> [dir]               resume that session (reuses its tab, or opens one)
cctabs fork <tab> [-n new-name]          fork a session into a new tab
cctabs close <tab>                       close a tab
cctabs rename <tab> <new-name>           rename a tab (+ on-disk title, so `resume` finds it)
cctabs color <tab> <colour>              set or clear a tab's colour
cctabs whoami [--json]                   which tab am I? (for self-attribution)
cctabs sort [--dry] [--reverse]          reorder the tab bar by session activity (Tabby only)
cctabs scrollback <tab> [lines]          read terminal output (default: 50 lines)
cctabs send <tab> [text] [--wait-for-prompt]   send input — arg, --file, or stdin pipe
cctabs move --to herdr-app [--dry]       every Claude tab from Herdr TUI to the Herdr app (--to herdr: back)
cctabs restore [dir] [--dry]             bring back every tab that lost its session
cctabs restore --manifest <file|-> [--create-missing]   ...or drive it from an explicit list
cctabs manifest [-o file]                validated snapshot: one entry per session, this session left out
cctabs restart [--all | --only a,b]      restart Claude in every tab, keeping each conversation (bare = plan)
cctabs suspend <tab>                     stop Claude, keep the tab + its session as a placeholder
cctabs wake <tab>                        wake a suspended tab (so do `resume`, Enter, or `send`)
cctabs restore --manifest <f> -c --suspended   bring a whole fleet back asleep, in seconds
cctabs profile-copy <tab> --to <preset>  copy/move a session into another Claude account
cctabs backends                          list backend presets (providers / Claude accounts)
cctabs config                            show config path and values
```

Tab names match by prefix. Block IDs can be shortened to 8 chars. (`resume` and
`restore` are the exception — deciding whether a session's tab already exists is
exact-name only, so a longer-named neighbour can't be mistaken for it.)

### Spin up a session fleet

```bash
cctabs sessions                 # check what's already running first

cctabs new auth ~/Dev/myapp
cctabs new payments ~/Dev/myapp
cctabs new infra ~/Dev/myapp
cctabs new review ~/Dev/myapp --engine codex
```

Each tab gets named, Claude's session name syncs to the tab title via `--name`.

### Send a prompt

```bash
# From a file (good for long context-heavy prompts)
cctabs send auth --file ~/prompts/task.txt

# Via stdin
echo "focus on the edge cases in the OAuth flow" | cctabs send auth

# Quick reply or approval
cctabs send auth "yes\n"
cctabs send auth "/clear\n"
```

### Suspend the sessions you aren't using

```bash
cctabs suspend old-spike                              # Claude stops; the tab stays, named, knowing its session
cctabs restore --manifest fleet.json -c --suspended   # a 60-tab fleet back in seconds, nothing running
cctabs send old-spike "pick this back up"             # wakes it, waits for a ready prompt, then delivers
```

A suspended tab runs a tiny placeholder instead of Claude. It wakes on Enter,
on `cctabs wake`/`resume`, or when another tab `send`s to it — the sender never
needs to know it was asleep. The trade-off, stated plainly: **a suspended tab is
not on Remote Control** — it won't show on claude.ai or your phone until woken.
That is also what keeps the remote-control list down to the sessions you're
actually using.

### Check in without switching tabs

```bash
cctabs scrollback auth          # last 50 lines
cctabs scrollback auth 200      # last 200 lines
```

### Resume a specific session in a new tab

```bash
# Useful when multiple sessions share the same dir — pass the exact session ID
cctabs new auth ~/Dev/myapp -r 19aae7b4-1234-…

# Combines with --worktree to resume inside an existing worktree
cctabs new auth ~/Dev/myapp -W -r 19aae7b4-…
```

`cctabs resume <name>` is the right tool when there's only one session for a dir. Use `cctabs new ... --resume` when you need to disambiguate by session ID.

### Migrate a fleet between terminals

```bash
# On the source terminal, dump everything as a manifest
cctabs sessions --json > /tmp/fleet.json

# On the destination terminal, attach to any existing tabs and spawn the rest
cctabs restore --manifest /tmp/fleet.json --create-missing

# Or pipe directly
cctabs sessions --json | cctabs restore --manifest - --create-missing
```

### Move a session to another Claude account

```bash
cctabs profile-copy auth --to enterprise            # copy, source keeps running
cctabs profile-copy auth --to enterprise --dry      # preview first
```

`CLAUDE_CONFIG_DIR` isolates each account's transcripts, so a session started
under one account is invisible to anything running under another. This copies the
transcript **and its sidecar** (the `<session-id>/` directory holding `subagents/`
and `tool-results/` — sometimes hundreds of files) into the target profile, names
the copy distinctly, and opens it in a tab under that account.

Claude Code asks before a conversation continues on another account. `--to` names the
account, so cctabs answers *copy and continue* and the tab is ready for your next
message. The whole conversation goes to that account, with the files Claude read in
it; if it belongs to an organization, its admins may be able to read it.

Default is a copy, which diverges cleanly like `--fork-session`. `--move` removes
the source afterwards, but refuses while the source is still running: a `mv`
within one filesystem is a rename, so the running `claude` follows the file and
both tabs interleave into one transcript. `--close-source` closes the tab, waits
for the process to actually exit, then moves — and sweeps the metadata trailer a
closing Claude writes back to the old path, which would otherwise shadow the
session it just moved.

If the session's original directory is gone (a deleted worktree, usually), the
copy is filed under the repo-root slug instead, because `claude --resume` fails
with `No conversation found with session ID` when a transcript sits under the slug
of a directory that no longer exists.

### Fork a session

```bash
# Try a different approach without losing the original conversation
cctabs fork auth -n auth-v2
```

Preserves the source engine: `claude --resume <id> --fork-session` or `codex fork <id>` — a new independent session with shared context. `new` inherits the calling engine; use `--engine claude` or `--engine codex` to override.

### Target a workspace

```bash
cctabs new api ~/Dev/myapp -w work
```

## Claude Code Skill

The real unlock: install the plugin (see [Install](#install)) so **Claude Code can run cctabs itself**.

With the skill installed, Claude can:

- Check what's running before starting duplicate work (`cctabs sessions`)
- Spawn a parallel session for an independent subtask (`cctabs new payments ~/Dev/myapp`)
- Monitor siblings without interrupting them (`cctabs scrollback payments`)
- Drop a prompt into any session (`cctabs send payments --file spec.txt`)
- Fork its own session to explore an alternative approach (`cctabs fork auth`)

Claude becomes the orchestrator of its own fleet.

## Tip: pair with Claude Code Remote Control

Claude Code's [Remote Control](https://docs.anthropic.com/en/docs/claude-code/remote-control) lets you access a local session from any device — phone, tablet, browser — via `claude.ai/code`. The session still runs on your machine, with full filesystem and tool access.

Paired with cctabs, the pattern is:

1. Start a **command session** with Remote Control enabled:
   ```bash
   claude --remote-control "command"
   ```
2. From your phone or browser, connect to that session and assign work:
   > *"Spawn three sessions — auth, payments, infra — and start them on these tasks..."*
3. The command session uses `cctabs` to open tabs, send prompts, and check in on workers
4. You monitor and steer the whole fleet from your phone while the machine does the work

One remote-controlled session orchestrating a local fleet.

Suspended tabs (`cctabs suspend`) are off Remote Control until woken — but the
command session can still `cctabs send` to one, which wakes it.

## Config

```toml
# ~/.config/cctabs/config.toml

[claude]
# Flags passed to every claude invocation. Leave this out and cctabs adds only
# --allow-dangerously-skip-permissions, and only if you have already accepted
# Bypass Permissions mode in Claude Code.
# flags = ["--model", "sonnet"]

[defaults]
# Default workspace for new sessions (inert on Tabby, which has no workspaces)
# workspace = ""

# Colour every tab opened by new/resume/fork. One of blue, green, orange,
# purple, red, yellow, none — or a hex value like "#0275d8". Overridden by a
# backend preset's own `color`, and by `--color` on the command line.
# color = ""

# Backend presets: another model provider, or another Claude account entirely.
# Launch with `cctabs new <name> [dir] -b client-x`; tabs spawned from inside
# that session inherit it. Sessions started under a preset that sets its own
# CLAUDE_CONFIG_DIR are still found by `resume`/`restore`, and come back under
# that account automatically. `cctabs account add client-x` writes an account's
# preset for you: you sign in as that account in the tab it opens, with Claude's
# normal login. Its login stays in its own config dir; no token is stored here.
[backends.client-x]
description = "Client X's Claude account"
env_CLAUDE_CONFIG_DIR = "/Users/you/.claude-client-x"
# Colour this account's tabs, so which account a tab belongs to is visible in
# the tab bar rather than something you have to remember.
color = "blue"
```

### Tab colours

`--color` on `new`, `resume` and `fork` sets the Tabby tab colour; `cctabs color
<tab> <colour>` changes one that already exists (including a tab `resume`
reused rather than created). Named colours are Tabby's own palette — `blue`,
`green`, `orange`, `purple`, `red`, `yellow`, plus `none` to clear — and hex
values like `#0275d8` work too. The named ones map to the exact hex Tabby's
right-click → **Color** menu uses, so a cctabs-set colour is indistinguishable
from a hand-set one, radio button included.

Colours survive a reboot. Tabby persists them across its own restart, but
`cctabs restore` *recreates* a dead tab rather than reviving it, so `restore`
re-applies the colour — from the manifest, from the tab it is replacing, or
failing both from whatever the config implies for that session's account. So
`[backends.enterprise] color = "blue"` plus `[defaults] color = "orange"` keeps
holding across restarts without anything recorded per tab.

Colouring needs a `tabby-cctabs` build that advertises the `tab-color`
capability. Against an older plugin the colour is skipped with one warning and
the tab still opens — a cosmetic field is never worth failing a spawn over.

## From Herdr TUI to the Herdr app, and back

Herdr TUI (the `herdr` command) and the Herdr app are two programs that share no tabs. With both running:

```bash
cctabs move --to herdr-app --dry   # what would move, what would stay and why
cctabs move --to herdr-app         # every Claude tab, from Herdr TUI to the app
cctabs move --to herdr             # and back
```

Each conversation is resumed under its own name, in its folder and workspace, in the same order, on the Claude account it was on. Suspended tabs stay suspended. For each tab, cctabs stops its Claude, sees it gone, and only then starts it on the other side, so a conversation never runs in both. A tab that doesn't come up there is opened again where it was.

A tab stays open where it is, and is named with the reason, when Claude is working in it, when it is showing you a question, when it has unsent text, when its conversation is still empty, when it runs something other than Claude Code, or when the other side already has a tab with its name. So does the tab you run the command from: use a plain shell tab. `--only web,api` moves just those.

The list of tabs is saved first, and cctabs prints the `restore` command that uses it, should the move be interrupted.

## Terminal support

| Terminal | Status |
|----------|--------|
| [Tabby](https://tabby.sh) | ✅ Full support (requires the [`tabby-cctabs`](./tabby-plugin/) companion plugin) |
| [Orca](https://onorca.dev) | ✅ Supported through Orca's own `orca` CLI, no plugin, on macOS and Windows. No tab colours or `sort` |
| [Herdr TUI](https://herdr.dev/tui) | ✅ Supported through Herdr TUI's own `herdr` CLI, no plugin, on macOS and Linux. A cctabs tab is a Herdr tab, in the workspace you run cctabs from. No tab colours, `sort` or `restart-app` (Herdr's server keeps panes running when you detach). On Windows, new/list/rename/close run in CI under both PowerShells. |
| [Herdr app](https://herdr.dev) | ✅ Supported through the commands it ships (`hc`, `herdr-app`), no plugin, on macOS and Linux; not tried on Windows. Its window has to be open for tabs to be opened, renamed or moved. A tab cctabs opens comes back on its conversation, and on its Claude account, when the app's background service restarts. No tab colours, `sort` or `restart-app` |
| [Wave Terminal](https://waveterm.dev) | ❌ Withdrawn in 0.5.0 |
| iTerm2 | Planned |
| Ghostty | Planned |
| Warp | Planned |

Tabby is supported via a small companion plugin that exposes a localhost HTTP API the cctabs CLI talks to — install with `cctabs install-tabby-plugin` (npm is not needed). Orca and both Herdrs are driven through the CLIs they ship (`orca`, `herdr`, `hc`), so they need nothing extra. Outside a Herdr pane, cctabs talks to Herdr's default session, or the one `HERDR_SESSION` names. Other terminals will follow as adapters — PRs welcome.

**Wave Terminal was supported through 0.4.x and is not supported from 0.5.0 on.** It had reached the point where tabs would open but the Claude session inside them often never started. Running cctabs under Wave now exits with a message pointing at Tabby. Nothing is lost in the move: Claude sessions live in `~/.claude/projects`, not in the terminal, so once Tabby and its plugin are installed, `cctabs restore` reopens them by name.

### Login shells on macOS

cctabs-spawned tabs default to **login shells** (`zsh -l`, `bash -l`, etc.) so PATH is initialised the same way Tabby's UI-spawned tabs are. Without `-l`, macOS's `/etc/zprofile` doesn't run, `path_helper` doesn't populate `/usr/local/bin` and `/opt/homebrew/bin` from `/etc/paths`, and brand-new tabs are missing Homebrew and anything else that lives there. Symptoms: `env: node: No such file or directory` in Claude Code's Bash tool, plugin MCP servers failing to start with ENOENT when they shell out to `npx`, and `cctabs` itself not found inside the tab it just spawned. See [Tabby issue #2](https://github.com/Eugeny/tabby/issues/2) for the historical context. Pass an explicit `args` array (including `[]`) when calling the `/tabs` endpoint if you need a non-login shell.

## License

MIT
