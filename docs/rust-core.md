# The Rust core (`crates/cctabs-core`)

cctabs' Claude Code / Codex session plumbing in Rust: Claude accounts, finding a session's record, copying a session
to another account, reading a transcript, quota, and reading what a pane says. It is a library other Rust tools can
use as well, and cctabs is meant to move onto it one function at a time, not in a rewrite.

This page is for contributors. It is excluded from the docs site (`srcExclude` in `docs/.vitepress/config.ts`).

## What is in it

`crates/cctabs-core` is a plain library: no async runtime, no tmux, no terminal. Every path (home folder, config
folders) is an argument, so the same code runs on macOS, Linux and Windows. Dependencies: `serde`, `serde_json`,
`chrono` (without default features).

| Module | What it does | TS counterpart in cctabs |
|---|---|---|
| `accounts` | Account name rule (`account_name_problem`, with cctabs' wording), `~/.claude-<name>`, which file holds a sign-in (`state_file`), whether it is signed in, the accounts in a home folder, `account_of` (config folder to account name) | `src/core/account.ts` |
| `records` | Claude Code's project folder slug, `real_dir`, `projects_root`, every config folder, finding a record by id, metadata trailers, the folder a record worked in, the folder to file a copy under, removing bridge lines, copying a record and its sidecar, finding a Codex rollout | `src/core/session.ts`, `session-copy.ts`, `transcript.ts`, `transcript-kind.ts`, `config-dirs.ts`, `worktree.ts` (`repoRootOf`) |
| `transcript` | A record's last messages (the agent's words and one line per tool call, never tool results), for Claude and Codex; `clip`, `tool_line`, `parse_iso`, reading a file's tail | partly `src/core/transcript.ts` (`parseAssistantTurns` reads text only) |
| `handover` | The summary one engine's session is given to carry on another engine's conversation, and the prompt it starts with | none |
| `quota` | `Reading` / `Window` from Claude Code's statusline stdin JSON and from a Codex rollout's `token_count`; an account's current quota; the one-line pane status | Codex context only: `scanCodexLines` in `src/core/context-usage.ts` |
| `backends` | Places to run a session: cctabs' builtin presets and its `[backends.<name>]` config sections (same line parser, same merge over a builtin), then `places`: the person's own Claude account, every `~/.claude-<name>` account with the preset that points at it, folders only a preset names, Codex, then model presets (local Ollama, Ollama Cloud, other endpoints), each with the env to launch it and whether it is ready (signed in; model installed, from Ollama's `/api/tags`) | `src/core/backends.ts` (`listBackendSpecs`, `mergeBackendSpec`) |
| `pane` | Signed out, login expired, the usage and weekly limit line and when it lifts, the limit menu's wait row, Claude Code is waiting out a limit, the two questions Claude Code asks about a conversation moved to another account, `strip_ansi` | none |

Every function has tests with the captured pane text and record lines beside them.

`crates/cctabs-core-node` is a napi-rs binding exposing a few of these under cctabs' names: `accountNameProblem`,
`defaultAccountConfigDir`, `accountSignedIn`, `projectSlug`, `claudeConfigDirs`, `locateClaude`, `isMetadataOnly`,
`recordCwd`, `copyTargetCwd`, `copyRecord`, `statuslineReading`, `codexReading`, `handoverText`, `takeoverPrompt`, `presets`, `places`.
It uses napi's `dyn-symbols` feature, which also lets `cargo test` link the crate's own tests without Node.

How to run:

```sh
cargo test                  # both crates
npm run test:native         # builds crates/cctabs-core-node/cctabs-core.node, then runs src/core/rust-core.test.ts
```

`src/core/rust-core.test.ts` gives the binding and the TypeScript the same inputs and compares their answers. It is
skipped when the `.node` file has not been built, so `npm test` still needs no Rust toolchain. Nothing in cctabs'
shipped code loads the binding.

## What Claude Code does, measured

Measured on Claude Code 2.1.346 and Codex CLI 0.164.0, 13 Dec 2026. Where cctabs' TypeScript differs, the crate
follows the measurement and the difference is noted.

- **Project folder slug.** Every UTF-16 code unit that is not ASCII alphanumeric or `-` becomes `-` (so an emoji,
  two units, is two dashes: `…/emoji-😀-dir` was filed as `…-emoji----dir`). A slug longer than 200 characters is cut
  at 200 and given `-` plus the base-36 of the absolute value of the 32-bit `h = (h << 5) - h + charCode` hash of the
  original path (a 301-character path was filed under its first 200 characters plus `-86qfkj`). cctabs'
  `pathToProjectSlug` does not cut or hash, so for a long path it looks in a folder Claude Code never uses.
  `records::project_slug` does both.
- **Symlinks.** A session started from `/tmp/…` on macOS recorded `cwd` `/private/tmp/…` and was filed as
  `-private-tmp-…`. `project_slug` takes the path as given (pass a recorded `cwd`, which is already real), and
  `records::real_dir` resolves a folder the way Claude Code does (and drops Windows' `\\?\` prefix).
- **Finding a record by id.** Every project folder in every config folder, metadata trailers (the short
  `custom-title`/`agent-name` lines a closing Claude Code writes back to a record's old path) skipped, newest
  modification time wins: a copied session exists in two accounts, and a trailer cannot be resumed. Same as cctabs.
- **Config folders.** `records::claude_config_dirs` is the union of `CLAUDE_CONFIG_DIR`, `~/.claude`, every
  `~/.claude-<name>` folder, and the caller's extra folders (cctabs passes its presets'), each once, so an account
  folder no preset names is found too.
- **Where a sign-in lives.** `~/.claude.json` for the person's own account (not `~/.claude/.claude.json`, which does
  not exist) and `<dir>/.claude.json` for `CLAUDE_CONFIG_DIR=<dir>`. The crate reads the file (no process to start);
  cctabs runs `claude auth status --json`. A file read says "signed in" for a saved login the server no longer
  accepts; `pane::claude_reads_login_expired` catches that.
- **The folder a copy is filed under.** The record's *first* recorded `cwd` that still exists (Claude Code's `cwd`,
  or a Codex rollout's `payload.cwd`): Claude Code files a conversation under the folder it started in, so that is the
  one a resume matches. cctabs' `resolveCopyTargetCwd` still takes the newest. `copy_target_cwd` keeps cctabs' repo
  root and caller fallbacks for a folder that is gone.
- **Copying a record.** Written beside and renamed over, so no reader sees half a record; bridge lines
  (`type: bridge-session`) removed, byte-identical to cctabs' output; `overwrite` maps to `--force`. Removing the
  source (`--move`) and sweeping the trailer stay in cctabs for now.
- **Codex context.** `total_tokens` when present, else `input_tokens + output_tokens` (cctabs' fallback).

## Places to run, and resuming a conversation on Ollama

`backends::places` is one list of where a session can run: cctabs for `-b <preset>`, or any launcher's *Continue on…* menu. An
account folder and a preset pointing at it are one place (named by the account, carrying the preset); `anthropic` is the
person's own account; the `*-tee` presets (a logging proxy on port 11500) are left out unless asked for. Ollama places
are `ready` only when the caller passed Ollama's installed models and the preset's model is among them, so a menu can
grey out the eleven builtin models nobody has pulled. The comparison test runs cctabs' `listBackendSpecs` in a child
process with `HOME` on a throwaway config and gets the same presets, env and models.

**Measured (13 Dec 2026, Claude Code 2.1.346, Ollama 0.40.21): a Claude Code conversation moves to Ollama and back by
`--resume` alone.** A session started on the person's own account (Opus) read a file and answered with the word in it.
Resumed with `ANTHROPIC_BASE_URL=http://localhost:11434` and `--model qwen3:0.6b`, the request carried the whole earlier
conversation (8 messages: the tool call and its result, and Claude Code's `system`-role entries with `tool_addition` /
`tool_removal` blocks), Ollama accepted it, and the 0.6B model gave the word from the conversation in 20 seconds without
a tool call. Resumed back on the account, it answered with the word again. Two things a launcher has to do:

- **Name the model when going back.** Resumed on the account without `--model`, Claude Code kept the session's last
  model (`qwen3:0.6b`) and the API answered 404. A move to a Claude account passes its own `--model`.
- Claude Code warns that it does not know an Ollama model's context window and assumes 1M tokens. Harmless for a
  short conversation; a long one moved to a small local model will be cut by Ollama, not compacted by Claude Code.

So for Claude Code, *Continue on Ollama* needs no handover: the same record, the place's env and model, `--resume`.
A handover (`handover::handover_text`) is still what moves a conversation between Claude Code and Codex.

## How cctabs could load it

**A. napi-rs, prebuilt binary per platform.** The usual layout is one npm package per platform
(`@generativereality/cctabs-core-darwin-arm64`, `-darwin-x64`, `-linux-x64-gnu`, `-win32-x64-msvc`, `-win32-arm64-msvc`,
…) holding one `.node` file each, listed as `optionalDependencies` of cctabs, plus a small loader that picks the one
for `process.platform`/`process.arch`. npm installs only the package whose `os`/`cpu` fields match. Consequences:

- Every release publishes N+1 packages, built in CI on a matrix (or cross-compiled). The current release workflow
  publishes one.
- An install with `--no-optional`, `--omit=optional`, or on a platform with no prebuilt package gets no binary, so
  cctabs must keep a working TypeScript path, or fail clearly, wherever it calls the core.
- Bun loads napi modules too (the comparison test runs under Bun), so `bun run` in development keeps working.
- Calls are in-process and cheap, so it suits functions called often (the title index, slugs during discovery).

**B. A helper binary.** A small Rust CLI (`cctabs-core <command> --json`) shipped the same way (per-platform optional
packages, or downloaded on first use), called with `execFileSync`. Consequences:

- One process start per call (milliseconds), fine for a move or a handover, poor for anything called per file.
- No Node ABI concern at all, and the same binary can serve other callers (a shell script, the Tabby plugin).
- The same per-platform packaging work as A, and the same need for a fallback when it is missing.

A is the better fit for the functions in this slice; B is worth it only if something other than Node needs the core.


## Using it from another Rust project

Both crates are `publish = false` while the API still changes. Depend on a commit:
`cctabs-core = { git = "https://github.com/generativereality/cctabs", rev = "<sha>" }`.

## A proposed order for moving cctabs onto it

One function per change, each behind a check that the binding loaded, with the TypeScript kept as the fallback until
the prebuilt packages have shipped for a release or two:

1. `pathToProjectSlug` to `projectSlug`. Smallest change, and it fixes the long-path case. Keep `resolve()` (or call
   a binding for `real_dir`) at the call sites.
2. `isMetadataOnlyTranscript` / `isTrailerFile`, then `locateTranscriptFile` to `locateClaude`, passing the preset
   folders as `extra` so it sees the same folders as today plus the unlisted `~/.claude-*` accounts.
3. `resolveCopyTargetCwd` and `stripBridgePointers`, then the copy half of `executeSessionCopy` to `copyRecord`
   (`overwrite` from `--force`). `removeSourceSession`, `sweepMetadataStub` and `archiveProjectDir` move after, as a
   new core function.
4. `accountNameProblem` and `defaultAccountConfigDir` (already identical; done for one source of truth), and an
   `accounts` listing in `cctabs account`.
5. `scanCodexLines` to `codexReading`, then a statusline command for cctabs' own tabs if it wants the 5-hour and
   weekly windows (only a statusline command receives them).
6. New features from the core rather than ports: the pane limit and sign-in readers for `cctabs sessions`, and
   `handoverText` for moving a session between Claude Code and Codex.
