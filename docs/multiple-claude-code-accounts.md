---
title: "Multiple Claude Code accounts at the same time: how to"
description: "Work and personal, or one per client. Give each account its own folder, open them side by side, and check which account a session is on before you type."
---

# How to use multiple Claude Code accounts at the same time

Give each account its own folder. Claude Code keeps your login, settings and history in `~/.claude`, and it will use another folder if you tell it to. Add this line to `~/.zshrc` or `~/.bashrc`:

```bash
alias claude-work='CLAUDE_CONFIG_DIR=~/.claude-work claude'
```

Open a new terminal and run `claude-work`. The first time, it asks you to log in, so log in with the work account. From then on `claude` is your own account and `claude-work` is the other one, and both can be open at once. This is [the way Anthropic documents](https://code.claude.com/docs/en/authentication#log-in-with-multiple-accounts).

To see which account a command uses, ask it:

```bash
claude-work auth status
```

It prints the email address and the plan. Inside a session, type `/status`.

On Windows, set the same variable, `CLAUDE_CONFIG_DIR`, before you start `claude`. In PowerShell, type `$PROFILE` to see where your profile file is, and add this line to it:

```powershell
function claude-work { $env:CLAUDE_CONFIG_DIR = "$HOME\.claude-work"; try { claude @args } finally { Remove-Item Env:CLAUDE_CONFIG_DIR } }
```

If PowerShell says that running scripts is disabled, run `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned` once and open a new window.

## Which way suits you

| You want | Use |
|---|---|
| Two accounts, and you'll remember which command to type | The alias above |
| The right account in each project, without thinking about it | The function below, or `cswap map` in [claude-swap](https://github.com/realiti4/claude-swap) |
| To switch accounts, and see how much each has left | **claude-swap** |
| Many terminal tabs open, each kept on its own account | **cctabs** |

We make cctabs. If you only want to switch, claude-swap is the better answer: it shows the usage of every account and can switch for you near a limit.

## A different account for each project

If your work lives in one folder, let the folder decide. Put this in `~/.zshrc` or `~/.bashrc` instead of the alias:

```bash
claude() {
  case "$PWD/" in
    "$HOME/work/"*) CLAUDE_CONFIG_DIR="$HOME/.claude-work" command claude "$@" ;;
    "$HOME/client-x/"*) CLAUDE_CONFIG_DIR="$HOME/.claude-client-x" command claude "$@" ;;
    *) command claude "$@" ;;
  esac
}
```

Now `claude` is the work account anywhere under `~/work`, a client's under `~/client-x`, and your own everywhere else. Run it once in each folder to log in.

## Switching, or side by side

Switching changes the login that all your ordinary sessions share. claude-swap's guide says a session that is already open picks up the new account too, within about 30 seconds on a Mac. That's handy when one account has run out and you want to carry on.

But if a client's session is open in the next tab, you don't want it to move. Then keep the accounts in separate folders, so a change to one doesn't reach the other. The alias, the function and cctabs all do this. So does claude-swap when you start a session with `cswap run`.

## What to know before you start

- **The second folder starts empty.** Your settings, skills, plugins and personal `CLAUDE.md` stay in the first one. Copy over what you want in both: `settings.json`, `CLAUDE.md` and the `skills` folder are the usual ones. `cswap run` shares most of it for you.
- **Each account has its own history.** `claude --resume` on one account doesn't list the other's conversations.
- **An API key can win over both.** If `ANTHROPIC_API_KEY` is set and you've approved it, Claude Code uses the key and not your login. `/status` shows which one is active.
- **VS Code uses your ordinary login.** The extension shares it with plain `claude`, so it doesn't follow the alias or the function. claude-swap can switch it.
- **Paying by API usage?** Two Claude Console accounts signed in without an API key can still mix, because that login is saved outside the folder. Pro, Max, Team and Enterprise logins stay apart.

## With cctabs: an account per tab

The alias works until you have a lot of tabs open and can't remember which is which. cctabs is a small command that opens Claude Code in named tabs in your terminal, and Claude can use it too, to open tabs for its own work. In cctabs the account belongs to the tab. Add an account once, and log in when the browser opens:

```bash
cctabs account add client-x
```

Then open a tab called `api` in a project, on that account:

```bash
cctabs new api ~/code/api -b client-x
```

The tab stays on that account. When Claude opens more tabs from it, they're on the client's account too.

In [Tabby](https://tabby.sh) you can also give the account a colour, so you see whose tab you're in before you type. Run `cctabs config` to find the settings file, and add a line under the account:

```toml
[backends.client-x]
color = "blue"
```

cctabs also runs in other terminals, [listed here](/guide/getting-started), but without the colours. It doesn't show how much of each account's limit you've used. It's free and open source: [install it](/guide/getting-started#install) or [see how it works](https://github.com/generativereality/cctabs).

## Is it allowed to have more than one account?

Anthropic's own guide explains how to stay signed in to several, "such as work and personal accounts". These are the limits we found in its rules:

- Don't share a login or let someone else use your account ([consumer terms](https://www.anthropic.com/legal/consumer-terms)).
- Don't use another account to get around a ban ([usage policy](https://www.anthropic.com/legal/aup)).
- One phone number can verify three accounts at most ([help centre](https://support.claude.com/en/articles/8287232-verify-your-phone-number)).

We didn't find a clear answer there on buying a second subscription just to get more usage. Ask Anthropic before you rely on that.

Lots of sessions as well as accounts? [Eight ways to manage them, compared](/many-claude-code-sessions).

*Checked on 24 December 2026 against [Claude Code's documentation](https://code.claude.com/docs/en/authentication) and [claude-swap's](https://github.com/realiti4/claude-swap/blob/main/docs/session-mode.md). Something out of date? [Tell us](https://github.com/generativereality/cctabs/issues).*
