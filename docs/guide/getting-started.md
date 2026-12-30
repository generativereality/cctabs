---
title: Getting Started — cctabs
description: Install cctabs as a Claude Code plugin or as a single program on its own, then open your first multi-session terminal workflow in under a minute.
---

# Getting Started

## What you need

- **Claude Code**, with `claude` on your PATH.
- **A terminal cctabs works in:** [Tabby](https://tabby.sh), [Orca](https://onorca.dev), [Herdr TUI](https://herdr.dev/tui) or the [Herdr app](https://herdr.dev). cctabs is tested on macOS and Windows 11, and on Linux in both Herdrs.

## Install

### As a Claude Code plugin (recommended)

In [Claude Code](https://claude.ai/code):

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

### The program on its own

This gives you the `cctabs` command but does **not** teach Claude to use it (see [below](#add-the-claude-code-skill)).

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/generativereality/cctabs/main/install.sh | bash
```

On Windows 11, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/generativereality/cctabs/main/install.ps1 | iex
```

Both put `cctabs` in `~/.local/bin` and say what to do if your shell doesn't look there. If you already use npm, `npm install -g @generativereality/cctabs` installs the same program on any of the three.

Check it with:

```bash
cctabs --version
```

In Tabby, run `cctabs install-tabby-plugin` in a Tabby tab as well, then quit Tabby and open it again. You can also install it from Tabby → **Settings → Plugins** (search "cctabs").

::: warning Wave Terminal is no longer supported
Wave was supported through 0.4.x and withdrawn in **0.5.0**: tabs would open, but the Claude session inside them often never started. Your conversations are not affected. They live in `~/.claude/projects`, so `cctabs restore` brings them back by name in another terminal.
:::

## First session

In a tab of your terminal:

```bash
cctabs sessions
```

This shows all open tabs and whether they have active Claude Code sessions.

Open a new session:

```bash
cctabs new myproject ~/Dev/myproject
```

cctabs will:
1. Open a new tab
2. Rename it to `myproject`
3. `cd` to `~/Dev/myproject`
4. Launch `claude --name myproject`

The tab title and Claude session name are in sync from the start.

## Add the Claude Code skill

The plugin above already includes it.

If you installed the CLI on its own and want to add the skill separately:

```bash
mkdir -p .claude/skills
curl -fsSL https://codeload.github.com/generativereality/cctabs/tar.gz/main \
  | tar -xz --strip-components=2 -C .claude/skills cctabs-main/skills/cctabs
```

That fetches the whole skill directory: `SKILL.md` plus the `references/` files it points to.

With the skill installed, Claude Code can call `cctabs sessions`, `cctabs new`, `cctabs fork`, and more to orchestrate parallel work autonomously.
