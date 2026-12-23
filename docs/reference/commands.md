---
title: Command Reference — cctabs
description: Complete reference for all cctabs CLI commands — sessions, new, resume, fork, close, rename, scrollback, send, and config.
---

# Commands

Every command below needs the CLI on your PATH — see
[Getting Started](/guide/getting-started) if you haven't installed it yet.

## cctabs (default)

Running `cctabs` with no arguments is equivalent to `cctabs sessions`.

## cctabs sessions

List all tabs with session status.

```bash
cctabs sessions
```

Output:
```
Sessions
==================================================

Workspace: work (current)

  [a1b2c3d4] "auth" ◄  ~/Dev/myapp
    ● active
  [e5f6a7b8] "api"  ~/Dev/myapp
    ○ idle
  [c9d0e1f2] "infra"  ~/Dev/myapp
      terminal
    last: $ git status
```

Status values:
- `● active` — Claude Code UI detected in scrollback
- `○ idle` — `claude` in last line but no active UI
- `  terminal` — plain shell, no Claude running
- `? unknown` — nothing readable in the scrollback, usually a tab whose shell died with the terminal

### `--json`

Emit the same listing as machine-readable JSON, one entry per tab:

```bash
cctabs sessions --json > snapshot.json
```

Each entry carries `{block_id, tab_id, name, cwd, current, status, last_line, session_id}`, plus `backend` and `config_dir` when the session belongs to a non-default Claude account. The shape is exactly what `cctabs restore --manifest` consumes, so the two pipe together directly.

## cctabs list

List all workspaces, tabs, and blocks with IDs.

```bash
cctabs list
```

## cctabs new

Open a new tab and launch `claude`.

```bash
cctabs new <name> [dir] [-w workspace]
```

| Argument | Description |
|----------|-------------|
| `name` | Tab name (required) |
| `dir` | Working directory (default: current) |
| `-p, --prompt` | Initial prompt text, sent once Claude is ready |
| `-f, --file` | Initial prompt read from a file and pasted |
| `--path` | Hand the session this file **path** and let it read the file itself |
| `-r, --resume` | Resume an existing session ID instead of starting fresh |
| `-W, --worktree` | Launch in an isolated git worktree |
| `-b, --backend` | Backend preset / Claude account — see [`cctabs backends`](#cctabs-backends) |
| `-m, --model` | Override the model passed to `claude` |
| `-w, --workspace` | Target workspace (legacy Wave concept; no-op on Tabby) |
| `-c, --color` | Tab colour — see [`cctabs color`](#cctabs-color) |

`--prompt`, `--file` and `--path` are mutually exclusive, and none combines with
`--resume`.

### `--path` vs `--file`

`--file` pastes the file's **contents** through the prompt line. `--path` sends
only the **path**, with an instruction to read it — the same handoff
[`cctabs send --path`](#cctabs-send) performs, and the right choice for anything
large, since nothing long crosses the prompt line and there is no truncation
surface. The file is checked before the tab is opened: a tab pointed at a file
that isn't there is worse than no tab, because it looks like it worked.

::: warning `-p` means different things on `new` and `send`
On `new`, `-p` is `--prompt`. On `send`, `-p` is `--path`. `new --path` therefore
has **no short form** — spell it out.
:::

### Unknown options are refused

An option a command doesn't declare is an error, not a silent no-op:

```bash
$ cctabs new mmm-b2b "~/notes" --path-typo brief.md
ERROR  `--path-typo` is not an option of `cctabs new`. Nothing was run.
```

This matters most for flags borrowed from a neighbouring command, which used to
open the tab and quietly deliver nothing.

## cctabs resume

Bring a named session back with `claude --resume <id>`, reusing that tab if it's
still open and creating one otherwise. A tab whose shell died is rebuilt rather
than typed into.

```bash
cctabs resume <name> [dir]
cctabs resume <name> [dir] -s <session-id>   # when several sessions share the name
cctabs resume <name> [dir] -b <preset>       # force a backend / Claude account
cctabs resume <name> [dir] -m <model>        # override the model
cctabs resume <name> [dir] -c <colour>      # colour the tab, reused or new
```

The session is looked up by its `--name` under `dir` (default: cwd), across every
Claude config dir — so a session belonging to a second Claude account is found
too, and is resumed **under that account** without any flags. Precedence for the
backend: explicit `-b`, then the account the session was found in, then the one
inherited from the calling tab (`CCTABS_ACTIVE_BACKEND`). The success line says
which was used.

With `-s <id>` and a `dir`, a session filed under a worktree that has since been
deleted is moved into `dir`'s project folder first, with its subagent
transcripts, and the dead worktree's empty folder is archived out of
`projects/`. A session whose worktree still exists is left where it is.

## cctabs restore

Bring back every tab that lost its session — the usual after a reboot or a
terminal restart. Tabs still running Claude are left alone.

```bash
cctabs restore                    # scan this window's tabs, resume each by name
cctabs restore --dry              # print the decisions without acting on any of them
cctabs restore ~/Dev/myapp        # only consider sessions under one directory
```

For each dead tab it finds the newest session with the tab's name (searching every
project directory in every Claude config dir, newest first), says which one and where
it ran, then either types the resume into the tab's live
shell or, when the shell is gone too, rebuilds the tab around it. The
pre-restore tab order is restored once everything is back.

`--dry` runs exactly the same planning a real run does and stops before executing,
so what it prints is what a real run would do — including tabs it would close as
duplicates.

### Manifest mode

Drive the restore from an explicit list instead of scanning:

```bash
cctabs restore --manifest snapshot.json [--create-missing] [--dry]
cctabs sessions --json | cctabs restore --manifest - --create-missing
```

Entries are `{name, dir, session_id?, backend?, config_dir?}`; `dir` and `cwd` are
interchangeable, and `cctabs sessions --json` output is accepted as-is (both its
`{workspaces: [{sessions: […]}]}` shape and a bare array). Without
`--create-missing`, entries with no existing tab are reported and skipped.
`backend` / `config_dir` are optional — restore infers the account from wherever
it finds the session id.

The manifest's order is the order the tab bar is rebuilt in.

## cctabs move

Move every Claude tab from Herdr TUI to the Herdr app, or back.

Herdr TUI (the `herdr` command) and the Herdr app are two programs that share no tabs. With both running:

```bash
cctabs move --to herdr-app --dry   # what would move, what would stay and why
cctabs move --to herdr-app         # every Claude tab, from Herdr TUI to the app
cctabs move --to herdr             # and back
```

Each conversation is resumed under its own name, in its folder and workspace, in the same order, on the Claude account it was on. Suspended tabs stay suspended. For each tab, cctabs stops its Claude, sees it gone, and only then starts it on the other side, so a conversation never runs in both. A tab that doesn't come up there is opened again where it was.

A tab stays open where it is, and is named with the reason, when Claude is working in it, when it is showing you a question, when it has unsent text, when its conversation is still empty, when it runs something other than Claude Code, or when the other side already has a tab with its name. So does the tab you run the command from: use a plain shell tab. `--only web,api` moves just those.

The list of tabs is saved first, and cctabs prints the `restore` command that uses it, should the move be interrupted.

The exit code is 1 when a tab that should have moved did not.

## cctabs backends

List the available backend presets — model providers and alternate Claude
accounts. See [Configuration](/guide/configuration#backends).

```bash
cctabs backends
```

## cctabs account

Add another Claude account (a client's, an organisation's) as a backend preset.

```bash
cctabs account add client-x   # you sign in as that account, in its own config dir
cctabs account list
cctabs new task ~/Dev/client -b client-x
```

`add` runs Claude's normal sign-in (`claude auth login`) under the account's own
config dir (`~/.claude-client-x`, or `--config-dir`). You sign in in the browser as
the account you are adding, and cctabs writes `[backends.client-x]` into its config
file. Claude Code keeps each config dir's login in its own Keychain entry, so your
own login is untouched and the preset holds no token. Run from an agent, which has
no terminal, it opens a tab and runs there.

## cctabs fork

Fork a session into a new tab using `claude --resume <session-id> --fork-session`.

```bash
cctabs fork <tab-name> [-n new-name]
```

| Argument | Description |
|----------|-------------|
| `tab-name` | Source tab (name or ID prefix) |
| `-n, --name` | Name for the new tab (default: `<source>-fork`) |
| `-b, --backend` | Backend preset / Claude account |
| `-c, --color` | Tab colour — see [`cctabs color`](#cctabs-color) |

## cctabs close

Close a tab by name or ID prefix.

```bash
cctabs close <name-or-id>
```

## cctabs rename

Rename a tab.

```bash
cctabs rename <name-or-id> <new-name>
```

## cctabs whoami

Print the name of the tab this session is running in.

```bash
cctabs whoami          # → my-tab-name   (or "unknown")
cctabs whoami --json
```

Written for self-attribution: a Claude session that needs to name itself in a PR
body, a commit trailer or a status post, so a reader can find the session — and
the worktree — the work came from.

```json
{
  "tab": "dropoff-ux",
  "tab_id": "0ea090fb-cf89-4ebf-b489-8051dc19ffed",
  "session_id": "550e9d82-4f14-4f93-968f-79c7564348a3",
  "cwd": "/Users/you/Dev/horizon/.claude/worktrees/dropoff-ux",
  "worktree": ".claude/worktrees/dropoff-ux",
  "backend": "enterprise",
  "config_dir": "/Users/you/.claude-enterprise",
  "color": "#0275d8",
  "via": "pid"
}
```

Plain output is the bare tab name on stdout, so it drops into a command
substitution: `$(cctabs whoami)`.

### "unknown" is an answer, not an error

A session in a plain terminal, over SSH, or in CI has no cctabs tab. That prints
`unknown` and **exits 0** — say so ("opened from an unnamed session") rather than
inventing a name.

### How the tab is identified

Two independent routes, because neither is sufficient alone:

1. **`via: "pid"`** — the terminal matched this process's tree to a tab.
   Definitive when it answers.
2. **`via: "session-slug"`** — the fallback. `CLAUDE_CODE_SESSION_ID` tells the
   session its own id, which tells us the project directory its transcript lives
   in; a tab whose cwd maps to that directory is us. Accepted only when exactly
   one tab matches, since two tabs in one directory are indistinguishable this
   way and guessing is the thing being avoided.

Neither route is "the focused tab". Focus is a different question, and it reads
false for a background tab running the command — so a focus-based check silently
misattributes.

### It does not scan transcripts

The equivalent hand-rolled check pipes `cctabs sessions --json` into a matcher,
which resolves *every* tab's session by reading the transcripts in each project
directory: measured at **7.7s** on a 65-tab fleet with ~1.7GB of history, and
minutes on a cold cache. `whoami` reads the tab list and one directory listing —
about **1s**, most of it process startup. That difference is why it's a command
rather than a documented snippet.

## cctabs color

Set or clear a tab's colour.

```bash
cctabs color <name-or-id> blue
cctabs color <name-or-id> "#0275d8"
cctabs color <name-or-id> none        # clear it
```

Accepts Tabby's own palette names — `blue`, `green`, `orange`, `purple`, `red`,
`yellow` — plus `none`, or any 3-, 6- or 8-digit hex value. An unrecognised
colour is rejected before the terminal is touched: Tabby binds the value
straight into a CSS `background-color`, so a bogus one would silently fail to
render rather than complain.

The palette names resolve to the exact hex values Tabby's right-click →
**Color** menu uses, so a colour set here is indistinguishable from a hand-set
one — including that menu showing the matching radio button as selected.

`--color` on [`new`](#cctabs-new), [`resume`](#cctabs-resume) and
[`fork`](#cctabs-fork) does the same at launch, and colours ride along with the
tab's creation so it never renders uncoloured first. `resume` also colours a tab
it reused rather than created. Without `--color`, a tab takes its backend
preset's `color`, else `[defaults] color` — see
[Configuration](/guide/configuration).

Colouring requires a `tabby-cctabs` plugin advertising the `tab-color`
capability. Against an older plugin, `cctabs color` warns and exits non-zero
(colouring was the whole job), while `new`/`resume`/`fork` warn once and open the
tab anyway.

### Surviving a reboot

Tabby persists a tab's colour across its own restart, but that isn't sufficient:
[`cctabs restore`](#cctabs-restore) *recreates* a dead tab — closes it and spawns
a replacement — and a fresh tab starts uncoloured. So colour travels the same
route `permission_mode` does:

- `cctabs sessions --json` records `color` per tab.
- `restore --manifest` hands it back.
- A scan-mode `restore` reads the colour off the tab it is about to replace.
- An entry with no recorded colour takes whatever the config implies for its
  backend — `[backends.<name>] color`, else `[defaults] color`. Since the backend
  is inferred from the Claude config dir the session was found in, a rule like
  "the enterprise account's tabs are blue" holds after a reboot with nothing
  recorded per tab at all.

A recorded `null` means "deliberately uncoloured" and is honoured rather than
treated as missing.

## cctabs sort

Reorder the tab bar by Claude session activity, most recently active first.

```bash
cctabs sort [--dry] [--reverse]
```

| Flag | Effect |
|------|--------|
| `--dry`, `-n` | Print the planned order without applying it (`--dry-run` also works) |
| `--reverse`, `-r` | Oldest first instead of newest |

Activity is the modification time of the newest Claude transcript whose title
matches the tab's name, across every [config dir](/guide/configuration#backends).
Tabs with no matching session — a plain shell, an editor — sink to the end and
keep their relative order, so sorting never scrambles your non-Claude tabs.

Requires the Tabby companion plugin's reordering API.

## cctabs scrollback

Read terminal output for a tab or block.

```bash
cctabs scrollback <tab-or-block> [lines]
```

Default: last 50 lines. Accepts a tab name, tab ID prefix, or block ID prefix.

## cctabs send

Send input to a tab or terminal block.

```bash
cctabs send <tab-or-block> [text] [--file <path>]
```

| Source | Example |
|--------|---------|
| Inline text | `cctabs send auth "yes\n"` |
| File | `cctabs send auth --file ~/prompts/task.txt` |
| Stdin | `echo "do the thing" \| cctabs send auth` |

Escape sequences in inline text: `\n` = Enter, `\t` = Tab.

Accepts a tab name (resolves to its first terminal block), or a block ID prefix.

## cctabs config

Show the config file path and current values.

```bash
cctabs config
```

## cctabs export

Bundle a tab (or every tab in a workspace) and its Claude session(s) into a tarball
you can move to another machine, then resume there with `cctabs import`.

```bash
cctabs export auth                              # → ./cctabs-export-auth-<ts>.tar.gz
cctabs export auth --out ~/Downloads/auth.tar.gz
cctabs export --all                             # every tab in the current workspace
cctabs export --all --workspace tabby
```

The archive layout is:

```
meta.json                     # cctabsExportVersion, source machine, tab list
tabs/<name>/manifest.json     # name, cwd, sessionId, claudeProjectSlug, backend?
tabs/<name>/session.jsonl     # Claude conversation
tabs/<name>/sidecar/          # subagent transcripts + tool results, when present
```

Tabs without a resolved Claude session (e.g. a terminal that never started Claude)
are skipped with a reason.

The `sidecar/` directory is the session's `subagents/` and `tool-results/` trees.
Without it an imported session resumes having forgotten every subagent — one real
session had 357 files in there. Archives written before sidecars were bundled
simply have none, and import handles both.

Sessions belonging to a second Claude account are exported too: the transcript is
read from whichever config dir it actually lives in, and the owning preset is
recorded as `backend` so `import` can put it back under the same account.

## cctabs import

Import a tarball produced by `cctabs export`: copies each session jsonl (and its
sidecar) into the local `projects/<slug>/`, then opens a tab and resumes the
session.

```bash
cctabs import ./auth.tar.gz                    # restore at the original cwd
cctabs import ./auth.tar.gz --cwd ~/Dev/myapp  # single-tab archives only
cctabs import ./team-export.tar.gz --dry-run   # show what would happen
cctabs import ./auth.tar.gz --force            # overwrite a session id that already exists locally
```

If the target cwd doesn't exist on this machine, the entry is skipped with a hint to
clone the repo first. Absolute paths inside the conversation log itself are *not*
rewritten — they'll reference the source machine's paths historically, but Claude
adapts to the actual current cwd on resume.

An entry recorded with a `backend` is imported into that preset's config dir and
relaunched under that account. If this machine has no preset of that name, the
session lands in the default profile with a warning — worth heeding, because
`claude --resume` against the wrong config dir doesn't fail, it just opens a
fresh conversation.

## cctabs profile-copy

Copy (or move) a Claude session into another Claude profile / account, and open it
in a new tab under that account.

```bash
cctabs profile-copy auth --to enterprise                  # copy; source keeps running
cctabs profile-copy auth --to enterprise -n auth-ent      # pick the new name
cctabs profile-copy auth --to enterprise --dry            # show what would happen
cctabs profile-copy <session-id> --to enterprise          # when the tab is already gone
cctabs profile-copy auth --to enterprise --move --close-source
```

| Argument | Description |
|----------|-------------|
| `target` | Source tab name, or a session ID |
| `-t, --to` | Target backend preset (one that sets `env_CLAUDE_CONFIG_DIR`), or a config dir path |
| `-n, --name` | Name for the new tab / session (default: `<source>-<preset>`) |
| `--move` | Remove the session from the source profile afterwards |
| `--close-source` | Close the source tab and wait for its process to exit, then move |
| `-f, --force` | Overwrite an existing session file in the target profile |
| `--no-open` | Copy the files but don't open a tab |
| `--dry` | Report without copying, removing or opening anything |

### Why this isn't just `cp`

`CLAUDE_CONFIG_DIR` isolates each profile's transcripts, so a session started
under the default account is invisible to anything running under another one. Five
things make the hand-copy easy to get wrong, and this command handles each:

- **The sidecar.** A session's `subagents/` and `tool-results/` live in a
  `<session-id>/` directory beside the `.jsonl` — one real session had 357 files
  in it. Copying only the transcript loses all of it, silently.
- **Copy, not move, while the source is alive.** A `mv` within one filesystem is
  a rename: the inode is unchanged, so a running `claude`'s open descriptor
  follows the file and both tabs append to the *same* transcript, interleaving
  two conversations into one unusable file. `--move` refuses while the source is
  running and tells you to use `--close-source` (or drop `--move`, since a copy
  diverges cleanly, like `--fork-session`).
- **Closing a tab isn't the process exiting.** A closing Claude Code writes a
  metadata trailer — `custom-title`, `agent-name`, `permission-mode` — back to its
  transcript path *after* the tab is gone. `--close-source` waits for the pid to
  actually disappear, then re-checks the old path and sweeps the trailer if one
  reappeared. Left in place it carries a `customTitle` with a fresh mtime, which
  shadows the session that was just moved.
- **A dead recorded cwd.** `claude --resume` fails with `No conversation found
  with session ID` when a transcript is filed under the slug of a directory that
  no longer exists — a deleted worktree, typically — even though the file is right
  there. The copy is filed under the last recorded cwd that still exists, and
  failing that under the repo root, which makes it resumable again.
- **A stale project dir shadows the relocation.** After a `--move` that relocated
  the session, an emptied worktree-named project dir is archived to
  `<config-dir>/cctabs-archived-projects/` — out of `projects/` entirely, since
  renaming it in place doesn't help: resolution matches the `customTitle` inside
  the transcripts, not the directory name.

### Claude Code asks about the other account

Since version 2.1.339 Claude Code stops when a conversation is opened on a different
account than it started on: *This session belongs to another account*, with *Exit*
highlighted. You named the account with `--to`, so `profile-copy` answers it with
*Copy to … and continue*. What that means:

- **The other account gets the whole conversation**, with the files Claude read in
  it. If that account belongs to an organization, its admins may be able to read it.
  `profile-copy` says so before it copies, also with `--dry`.
- **Claude Code continues in a new session.** It gets the name you chose. The copy
  from before the question is kept as `<name> (before the move)`.
- **Claude can't use its earlier thinking there** when the account is in another
  organization, so the first replies may be slower and use more tokens.

To answer the question yourself, use `--no-open` and open the copy with
`cctabs resume <name>`. `resume` and `restore` never answer it for you: they say
that the tab is waiting. If `profile-copy` can't get past the question, it says
what to choose and ends with exit code 2.

### Why `--to` names a preset

A preset names the account, so the copy reopens under it and tabs spawned from it
inherit it. A bare config-dir path works too, since Claude Code keeps each config
dir's login in its own Keychain entry, but it has to be signed in once, and the
warning says how, or how to name it with `cctabs account add`.

### Naming

The source usually keeps running, so the copy needs a distinct name or `cctabs`'
prefix matching becomes ambiguous between the two. Default is
`<source>-<preset>`; `--name` overrides. The new name is written into the copied
transcript as a `custom-title` entry, so `cctabs resume <new-name>` finds it.

## cctabs doctor

Run environment checks and report what's wrong. See
[Troubleshooting](../guide/troubleshooting.md) for the full background.

```bash
cctabs doctor
```

Checks:

- **Terminal** — which backend was detected, and how (env sniffing, a
  `CCTABS_TERMINAL` override, or the Tabby plugin probe used over SSH).
- **Spawned shell PATH** — whether a login+interactive `zsh` can find `cctabs`.
  This is the canonical macOS PATH-sourcing failure: when it breaks, tabs spawn
  but the session inside them can't run cctabs, and plugin MCPs can't start.
- **cctabs skill** — whether the skill Claude Code has installed is older than
  this CLI. They update through different channels (the plugin marketplace and
  the CLI's own install), and a stale skill can lack what the CLI now does.
- **Tabby cctabs plugin** — whether the companion plugin answers on
  `127.0.0.1:3300`, and which version.

Exits non-zero if any check fails. It's safe to run under an unsupported
terminal — it reports what it found rather than refusing, which is the point.

::: info Changed in 0.5.0
`--fix` and `--yes` are gone. They only ever repaired Wave Terminal's
orphan-tabid database bug, and the Wave backend was removed in 0.5.0.
:::
