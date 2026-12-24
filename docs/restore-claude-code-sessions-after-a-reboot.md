---
title: Get every Claude Code session back after a reboot
description: Your conversations are still on disk. How to reopen them one by one with claude --resume, and how to bring a whole set of tabs back with one command.
---

# Get every Claude Code session back after a reboot

A reboot closes your Claude Code sessions, but it doesn't delete the conversations. Claude Code saves each one to disk as you work. To reopen one, go to its project folder and run:

```bash
claude --resume
```

Pick the session from the list and it carries on where it stopped. For a handful of sessions, that's all you need.

## Find the ones you had open

In the list that `claude --resume` shows, press `Ctrl+A` to see sessions from every project on this computer, not only this folder.

If you know the name, skip the list:

```bash
claude --resume api
```

To reopen the last session in a folder, run `claude --continue`.

## What comes back, and what doesn't

- **Back:** the whole conversation, and the model it was using.
- **Not back:** anything that was running. A build, a dev server or a background agent stopped with the computer. The conversation notes that it didn't finish.
- **Not back:** most launch flags. If you started with `--add-dir`, for example, pass it again.

Saved conversations are deleted after 30 days by default. The setting is `cleanupPeriodDays` in Claude Code's `settings.json`.

## Make the next reboot easier

Name your sessions. `/rename api` inside a session gives it a name you can resume by, instead of guessing from a list of first messages.

## When there are twenty of them

One at a time gets slow, and you have to remember what was open. These bring back a set:

- **Claude Code's agent view.** Sessions you run in the background stay listed in `claude agents` after a restart. Open or reply to one and it restarts from its saved conversation.
- **Orca, cmux and Herdr TUI** bring your tabs and layout back. Two of them can also resume the Claude conversations: cmux when its Claude integration is on in Settings, and Herdr TUI after `herdr integration install claude`.
- **cctabs** brings back tabs and conversations in Tabby, Orca, Herdr TUI or the Herdr app.

### With cctabs

Before you restart, save the list of what's open:

```bash
cctabs manifest -o ~/tabs.json
```

After the restart, open your terminal and run:

```bash
cctabs restore --manifest ~/tabs.json --create-missing
```

Each session comes back in a tab with its own name, in the folder it was working in.

In Herdr TUI on a Mac, three sessions that had been shut down were all running again 28 seconds after `cctabs restore --manifest`.

**Didn't save a list?** `cctabs restore` looks through your saved conversations and matches them to your tabs by name.

**A lot of tabs?** Add `--suspended`. Every tab comes back named but asleep, and Claude starts when you press Enter in it.

cctabs is free and open source: [install it](/guide/getting-started) or [see how it works](https://github.com/generativereality/cctabs). Choosing between the tools above? [We compared them](/many-claude-code-sessions). More than one account? [How to use them at the same time](/multiple-claude-code-accounts).

*Last checked in December 2026.*
