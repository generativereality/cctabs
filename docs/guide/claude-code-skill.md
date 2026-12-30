---
title: Claude Code Skill — cctabs
description: Let Claude Code orchestrate parallel sessions autonomously using the built-in cctabs skill. Spawn, fork, monitor, and send input across tabs.
---

# Claude Code Skill

The included skill lets Claude Code call `cctabs` itself — checking what sessions are running, spawning parallel agents, forking conversations, and sending input to coordinate across tabs.

## Install

In [Claude Code](https://claude.ai/code):

```
/plugin marketplace add generativereality/plugins
/plugin install cctabs@generativereality
/reload-plugins
```

They are typed at Claude Code's `❯` prompt, one at a time, not in a shell.

The plugin teaches Claude to use cctabs. The `cctabs` program itself is installed the first time you ask for a tab: Claude notices it is missing and asks you first. In Tabby, one small plugin follows; [Getting started](./getting-started.md) has the whole way through.

The two update separately: `/plugin update cctabs@generativereality` for what Claude knows, and the command cctabs names when a newer program is out.

## What Claude can do with it

**Check what's running:**
```bash
cctabs sessions
```

**Spawn a parallel session and send it a task:**
```bash
cctabs new payments ~/Dev/myapp
cctabs send payments --file /tmp/task.txt
echo "implement the billing endpoint" | cctabs send payments
```

**Fork its own session to try an alternative approach:**
```bash
cctabs fork auth -n auth-v2
```

**Monitor a sibling session without switching to it:**
```bash
cctabs scrollback payments 100
```

**Approve a tool call in another session:**
```bash
cctabs send payments "yes\n"
```

## How it works

The skill (`SKILL.md`) is loaded into Claude Code's context when placed in `.claude/skills/cctabs/`. Longer reference material (restore, backends, routing, sending, worktrees) lives beside it in `references/`, and Claude reads a file from there only when the task needs it. It gives Claude:

- The full command reference
- Workflow patterns for common multi-session tasks
- Tab naming conventions
- Auto-install logic for the CLI itself
