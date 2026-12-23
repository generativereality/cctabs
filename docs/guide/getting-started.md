---
title: Getting Started — cctabs
description: Install cctabs as a Claude Code plugin or as a single program on its own, then open your first multi-session terminal workflow in under a minute.
---

# Getting Started

## Prerequisites

- **A terminal cctabs supports.** [Orca](https://onorca.dev) and
  [Herdr TUI](https://herdr.dev/tui) (the `herdr` command, not the Herdr app) need
  nothing extra: cctabs drives them through their own CLIs. The rest of this page uses Tabby, which needs a companion plugin.
- **[Tabby](https://tabby.sh)** with the
  [`tabby-cctabs`](https://www.npmjs.com/package/tabby-cctabs) plugin installed.
  It stays responsive with many open tabs and is fast on tab creation and
  scrollback reads, which matters once Claude is orchestrating 10+ sessions.
  Tabby runs on macOS, Linux, and Windows; cctabs is tested on **macOS** and
  **Windows 11**, and on Linux in Herdr TUI. Tabby on Linux hasn't been tried yet, but the
  plugin format is portable, so it might Just Work. If you hit issues on another platform or
  want a new terminal supported, point Claude Code at
  [the repo](https://github.com/generativereality/cctabs), share the
  error, and ask it to investigate + open a PR — the backend interface is
  small ([`TerminalAdapter`](https://github.com/generativereality/cctabs/blob/main/crates/cctabs/src/core/adapter.rs)).

  ::: warning Wave Terminal is no longer supported
  Wave was supported through 0.4.x and was withdrawn in **0.5.0**: tabs would
  open, but the Claude session inside them often never started. cctabs now
  exits with a pointer to Tabby when it detects Wave. Your conversations are
  not affected — they live in `~/.claude/projects`, so `cctabs restore` brings
  them back by name once Tabby is set up.
  :::
- [Claude Code](https://claude.ai/code) — `claude` on your PATH

**One-time setup:** install the cctabs plugin from Tabby → **Settings → Plugins** (search "cctabs"), or run `cctabs install-tabby-plugin` from inside a Tabby tab. To sideload a dev build instead, see [`tabby-plugin/README.md`](https://github.com/generativereality/cctabs/tree/main/tabby-plugin). Restart Tabby afterwards.

## Install

### As a Claude Code plugin (recommended)

The plugin installs both the `cctabs` CLI and the Claude Code skill in one step. Run these slash commands inside a [Claude Code](https://claude.ai/code) session:

```
❯ /plugin marketplace add generativereality/plugins
  ⎿  Successfully added marketplace: generativereality

❯ /plugin install cctabs@generativereality
  ⎿  ✓ Installed cctabs. Run /reload-plugins to activate.

❯ /reload-plugins
  ⎿  Reloaded: 1 plugin · 0 skills · 5 agents · 0 hooks · 0 plugin MCP servers · 0 plugin LSP servers
```

> **Note:** These are Claude Code slash commands, not shell commands. Type them at the `❯` prompt inside a Claude Code session.

### The CLI on its own

cctabs is one native program, written in Rust, with nothing else to install. This
gives you the `cctabs` command but **not** the Claude Code skill (see
[below](#add-the-claude-code-skill)).

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/generativereality/cctabs/main/install.sh | bash
```

It puts `cctabs` in `~/.local/bin`. On Windows, download `cctabs-win32-x64.zip`
(or `-arm64`) from [Releases](https://github.com/generativereality/cctabs/releases)
and put the `cctabs.exe` inside it on your PATH.

If you already use npm, this installs the same program on any of the three:

```bash
npm install -g @generativereality/cctabs
```

Verify:

```bash
cctabs --version
```

## First session

From inside Tabby, with the cctabs plugin running:

```bash
cctabs sessions
```

This shows all open tabs and whether they have active Claude Code sessions.

Open a new session:

```bash
cctabs new myproject ~/Dev/myproject
```

cctabs will:
1. Open a new Tabby tab
2. Rename it to `myproject`
3. `cd` to `~/Dev/myproject`
4. Launch `claude --name myproject`

The tab title and Claude session name are in sync from the start.

## Add the Claude Code skill

If you installed via the plugin method above, the skill is already included — no extra steps needed.

If you installed the CLI on its own and want to add the skill separately:

```bash
mkdir -p .claude/skills
curl -fsSL https://codeload.github.com/generativereality/cctabs/tar.gz/main \
  | tar -xz --strip-components=2 -C .claude/skills cctabs-main/skills/cctabs
```

That fetches the whole skill directory: `SKILL.md` plus the `references/` files it points to.

With the skill installed, Claude Code can call `cctabs sessions`, `cctabs new`, `cctabs fork`, and more to orchestrate parallel work autonomously.
