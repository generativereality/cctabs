---
title: "How to manage multiple Claude Code sessions: 8 ways compared"
description: "Claude Desktop, agent view, Orca, Herdr, cmux, Claude Squad and cctabs, compared by what you want: one window, a separate copy per task, your phone, or your own terminal."
---

# How to manage multiple Claude Code sessions

**Start with what you already have.** If you're happy outside the terminal, use the Code tab in Claude Desktop: its sidebar lists your sessions and runs several at once. If you live in the terminal, run `claude agents`, Claude Code's own list of background sessions. Both come with Claude Code.

Look further when you want something they don't give you:

| You want | Use |
|---|---|
| One window, nothing to set up | **Claude Desktop**, Code tab |
| To hand off tasks and be told which one needs you | **Agent view** (`claude agents`) |
| A full workspace: diffs, browser, pull requests, phone app | **Orca** |
| Agents that keep running on a server, checked from your phone | **Herdr**, the app |
| The same idea inside a terminal, with panes | **Herdr TUI** |
| A new Mac terminal made for agents | **cmux** |
| A separate copy of the repo per task, on tmux | **Claude Squad** |
| To keep your terminal's own tabs, and let Claude open and message them | **cctabs** |

We make cctabs. It's the right pick for one of those rows.

## The differences that matter

| | Runs on | Agents | A separate copy of the repo per task | After a reboot |
|---|---|---|---|---|
| **Claude Desktop** | macOS, Windows, Linux (beta) | Claude Code | Yes | Sessions stay in the sidebar |
| **Agent view** | wherever Claude Code runs | Claude Code | Yes, by itself before it edits | Sessions stay listed; open one to restart it |
| **Orca** | macOS, Windows, Linux | Claude Code, Codex and many more | Yes | Tabs and layout return; agents have stopped |
| **Herdr app** (`hc`) | macOS, Windows, Linux | any you can start in a terminal | Ask your agent to make one | Panes return with a shell; start the agent again |
| **Herdr TUI** (`herdr`) | macOS, Linux, Windows | Claude Code, Codex and about 20 more | Yes, with a command | Tabs return; Claude too, with its hook installed |
| **cmux** | macOS | any that runs in a terminal | With a custom command, in the nightly build | Layout returns; Claude too, if you turn that on |
| **Claude Squad** | needs tmux | Claude Code, Codex, Gemini, Aider | Yes, always | Sessions come back paused; press `r` to reopen one |
| **cctabs** | macOS and Windows with Tabby, Orca or Herdr TUI; macOS and Linux with Herdr TUI or the Herdr app | Claude Code, Codex, opencode and others | If you ask for one (`--worktree`) | One command brings the tabs and conversations back |

Herdr is two programs. The app and the TUI are separate, and they don't share agents. cctabs can [move your Claude tabs](/reference/commands#cctabs-move) from one to the other.

## Which one, and when

**Claude Desktop** is the easy answer for most people. Claude can also list, read and message your other sessions there. It can't see the ones you started in a terminal.

**Agent view** suits work you can describe and leave. Each task is a row that says working, waiting for you, or done. It's still a research preview, and ten sessions use up your plan about ten times as fast as one.

**Orca** does the most: diffs you can comment on, a browser, pull requests and a phone app. Choose it if you want one place for the whole job and don't mind moving into it.

**Herdr**, the app, is for agents on other machines. They keep running when your laptop sleeps, and you can answer from your phone. **Herdr TUI** is the terminal version, with panes, mouse support and a list of who is stuck.

**cmux** is a Mac terminal with tabs down the side that light up when an agent needs you. It has a browser your agents can drive.

**Claude Squad** gives every task its own copy of the repo, so two agents never edit the same files. It's small and it's been around a while, but you work inside tmux.

**cctabs** adds no window of its own. Claude opens a named tab in your terminal, starts another session in it, reads what it said and sends it the next message. Each tab can use a different Claude account, or another model. Pick something else if you want to review diffs or have a phone app: cctabs has neither.

## Before you add more sessions

- **Name them.** `/rename api` beats six tabs called "claude".
- **Give two sessions that edit the same repo separate copies**, with `git worktree`, or one of the tools that does it for you.
- **Watch your limits.** Every session counts against the same plan.

Rebooting with all of this open? [How to get every session back](/restore-claude-code-sessions-after-a-reboot). More than one account? [How to use them at the same time](/multiple-claude-code-accounts).

*Read from each tool's own documentation in December 2026: [Claude Desktop](https://code.claude.com/docs/en/desktop), [agent view](https://code.claude.com/docs/en/agent-view), [Orca](https://orca.dev/docs), [Herdr](https://herdr.dev/guide/), [Herdr TUI](https://herdr.dev/docs/), [cmux](https://cmux.com/docs/getting-started), [Claude Squad](https://github.com/smtg-ai/claude-squad), [cctabs](https://github.com/generativereality/cctabs). Something out of date? [Tell us](https://github.com/generativereality/cctabs/issues).*
