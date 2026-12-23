---
title: Everything it does — cctabs
description: What cctabs does for a fleet of Claude Code and Codex CLI tabs, with a 47-second demo, the terminals and platforms it supports, and how it grew.
---

# Everything it does

<DemoClip />

## Claude hands out the work

Claude opens tabs by name, reads what any tab is doing without switching to it, and sends it a prompt, whatever account or backend either one runs on. The send checks that the message actually arrived.

## Built for 20+ sessions

Around ten sessions you can still juggle by hand. Past that you need orchestration. cctabs names every tab, shows which sessions are busy and which are waiting for you, and lets Claude open, read and message the rest, so the fleet keeps growing without the bookkeeping growing with it.

## Native tabs, not tmux

Each session is an ordinary tab in your terminal. Your keybindings work, scrolling and copy-paste behave the way they do everywhere else, and switching is a click. There is no tmux underneath and no dashboard to live in.

## Any account, any backend, per tab

Run one tab on your own Claude account, the next on a client's or your company's, another on Codex CLI, Ollama Cloud or a local model. Tabs a session spawns stay on its account, and resume finds each session under the account it belongs to. [Set up accounts](/guide/configuration#multiple-claude-accounts).

## Out of quota? Move the session

When one account runs out, move the session to another and pick it up right where it left off. cctabs copies the whole conversation, subagent history included, and opens it in a new tab under the other account. The other account then has the whole conversation, and if it belongs to an organization, its admins may be able to read it. [profile-copy](/reference/commands#cctabs-profile-copy).

## Restore after a restart

Restart the computer and every tab comes back, named, in its original order, resumed where it left off. cctabs can also restart Tabby itself, or the whole fleet onto a new Claude Code version, without losing a conversation. [How restore works](/guide/workflows#resuming-after-a-restart).

## Colours that mean something

Colour tabs by hand, or set rules, one colour per Claude account or a default for every new tab, so you can tell at a glance what each one is. Colours survive a restart. [Tab colours](/reference/commands#cctabs-color).

## Tidy the tab bar

Ask Claude to reorder the tabs by recent activity, newest first, or pin the handful you are working with to the front. Tabs without a Claude session keep their order at the end. [cctabs sort](/reference/commands#cctabs-sort).

## Suspend what you aren't using

A suspended tab keeps its name, its place and its conversation, but runs no Claude, so it stops taking memory. It wakes on Enter, or when another tab sends it a message. A 60-tab fleet can come back asleep in seconds. [Suspended tabs](https://github.com/generativereality/cctabs/blob/main/skills/cctabs/references/suspended-tabs.md).

## Everything else

**Claude drives the fleet.** One plugin install gives Claude Code the CLI and a skill to use it. Claude checks what is already running, opens new tabs, starts sessions in them, reads their output and sends them work, without you relaying anything by hand. Pair it with Claude Code's [Remote Control](https://docs.anthropic.com/en/docs/claude-code/remote-control) and you steer the whole fleet from your phone.

**Fork to explore.** Branch any conversation into a new tab and try a different approach, with the original left exactly as it was. `--worktree` gives a new session its own branch and checkout.

**Check in without switching tabs.** `cctabs sessions` lists every session with its status; `scrollback` and `transcript` show what a tab is doing and what it has worked out.

**Names that stay put.** `cctabs rename` changes the tab title, the live session's name and the name `resume` looks for, together. A per-machine `prefix` keeps names apart when several machines share one Remote Control list.

**Move to another machine.** `cctabs export` packs a tab or a whole workspace, conversation included, and `cctabs import` opens it on the new laptop.

**Claude Code and Codex CLI.** cctabs runs both, and one fleet can mix them.

**One small program.** cctabs is written in Rust and ships as a single native program of a few megabytes, for macOS, Linux and Windows. There is nothing else to install, and it starts in about 10 ms.

See [all commands](/reference/commands), or [how it compares](/guide/what-is-cctabs) to claude-squad, ccmanager and agent-deck.

## Supported terminals

| Terminal | Platforms | Companion install |
|---|---|---|
| **[Tabby](https://tabby.sh)** | macOS · Linux · Windows | Tabby → Settings → Plugins → search **cctabs** → install → restart |
| **[Orca](https://onorca.dev)** | macOS · Windows | None: cctabs drives Orca through its own `orca` CLI |
| **[Herdr TUI](https://herdr.dev/tui)** | macOS (Windows: the basics, tested in CI) | None: cctabs drives Herdr TUI through its own `herdr` CLI |
| **[Herdr app](https://herdr.dev)** | macOS · Linux | None: cctabs drives the app through its own `hc` and `herdr-app` commands |

> **Platform status:** cctabs is tested on **macOS** and **Windows 11**. On Linux it is tested in Herdr TUI and the Herdr app. The Herdr app on Windows hasn't been tried yet. Tabby and Orca on Linux haven't been tried yet, so they might Just Work.
>
> **The [Herdr app](https://herdr.dev) and Herdr TUI are two programs** that share no tabs. [`cctabs move`](/reference/commands#cctabs-move) takes every Claude tab from one to the other, with its conversation, name and account.
>
> **Wave Terminal was supported through 0.4.x and was withdrawn in 0.5.0** — tabs would open but the Claude session inside them often never started. Running cctabs under Wave now exits with a pointer to Tabby. Your sessions are unaffected: they live in `~/.claude/projects`, so `cctabs restore` reopens them by name once Tabby is set up.
>
> **Hitting issues on Linux or another terminal?** Point Claude Code at [the cctabs repo](https://github.com/generativereality/cctabs), share the error, and ask it to investigate and open a PR. Adding a new terminal backend means implementing the small [`TerminalAdapter`](https://github.com/generativereality/cctabs/blob/main/crates/cctabs/src/core/adapter.rs) trait — [`orca.rs`](https://github.com/generativereality/cctabs/blob/main/crates/cctabs/src/core/orca.rs) and [`herdr.rs`](https://github.com/generativereality/cctabs/blob/main/crates/cctabs/src/core/herdr.rs) are worked examples.

## How it grew

It grew release by release: Wave Terminal in April (0.1), Tabby and a backend per tab in May (0.3–0.4), moving a session to another Claude account in August (0.5), Windows 11 in September (0.5.4), in October restore across a reboot, Codex tabs and a token that locks the plugin's API (0.5.12–0.7.0), Orca and Herdr in December (0.9), and then cctabs itself rewritten in Rust as one native program (0.10). The whole history is in the [changelog](/changelog).
