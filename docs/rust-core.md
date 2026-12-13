# The Rust core (`crates/cctabs-core`)

cctabs (TypeScript) and the Augmented Mind apps (Rust, in a separate monorepo) both run Claude Code and Codex
sessions, and both had grown their own code for the same jobs: Claude accounts, finding a session's record, moving a
session to another account, reading a transcript, quota, and reading what a pane says. The two copies had started to
disagree. This crate is the first slice of one shared implementation. cctabs is meant to move onto it one function at
a time, not in a rewrite.

This page is for contributors. It is excluded from the docs site (`srcExclude` in `docs/.vitepress/config.ts`).

## What is in it

`crates/cctabs-core` is a plain library: no async runtime, no tmux, no terminal. Every path (home folder, config
folders) is an argument, so the same code runs on macOS, Linux and Windows. Dependencies: `serde`, `serde_json`,
`chrono` (without default features).

| Module | What it does | Ported from (monorepo) | TS counterpart in cctabs |
|---|---|---|---|
| `accounts` | Account name rule (`account_name_problem`, with cctabs' wording), `~/.claude-<name>`, which file holds a sign-in (`state_file`), whether it is signed in, the accounts in a home folder, `account_of` (config folder to account name) | `core-lib/src/services/session_hosts.rs`, `decisions/src/session_meter.rs` | `src/core/account.ts` |
| `records` | Claude Code's project folder slug, `real_dir`, `projects_root`, every config folder, finding a record by id, metadata trailers, the folder a record worked in, the folder to file a copy under, removing bridge lines, copying a record and its sidecar, finding a Codex rollout | `core-lib/src/services/account_move.rs`, `core-lib/src/integrations/claude/transcript.rs`, `decisions/src/herd.rs` (`project_slug`) | `src/core/session.ts`, `session-copy.ts`, `transcript.ts`, `transcript-kind.ts`, `config-dirs.ts`, `worktree.ts` (`repoRootOf`) |
| `transcript` | A record's last messages (the agent's words and one line per tool call, never tool results), for Claude and Codex; `clip`, `tool_line`, `parse_iso`, reading a file's tail | `decisions/src/round_transcript.rs`, `decisions/src/naf_ask.rs` (`parse_iso`) | partly `src/core/transcript.ts` (`parseAssistantTurns` reads text only) |
| `handover` | The summary one engine's session is given to carry on another engine's conversation, and the prompt it starts with | `decisions/src/handover.rs` (unchanged) | none |
| `quota` | `Reading` / `Window` from Claude Code's statusline stdin JSON and from a Codex rollout's `token_count`; an account's current quota; the one-line pane status | `decisions/src/session_meter.rs` (the screen words `rows`, `banner`, `accounts` stay in the monorepo: they use its translations) | Codex context only: `scanCodexLines` in `src/core/context-usage.ts` |
| `backends` | Places to run a session: cctabs' builtin presets and its `[backends.<name>]` config sections (same line parser, same merge over a builtin), then `places`: the person's own Claude account, every `~/.claude-<name>` account with the preset that points at it, folders only a preset names, Codex, then model presets (local Ollama, Ollama Cloud, other endpoints), each with the env to launch it and whether it is ready (signed in; model installed, from Ollama's `/api/tags`) | none (new: for the brand apps' *Continue on…* menus) | `src/core/backends.ts` (`listBackendSpecs`, `mergeBackendSpec`) |
| `pane` | Signed out, login expired, the usage and weekly limit line and when it lifts, the limit menu's wait row, Claude Code is waiting out a limit, the two questions Claude Code asks about a conversation moved to another account, `strip_ansi` | `core-lib/src/integrations/claude/harness.rs`, `decisions/src/pane_link.rs` (`strip_ansi`) | none |

Every function kept its monorepo tests, with the captured pane text and record lines beside them. Two API changes from
the monorepo, both so the code is pure: `pane::parse_reset_time` and `pane::claude_read_limit` take the current local
time as an argument (the monorepo read `Local::now()` inside; `claude_read_limit_now` keeps the old shape), and
`quota::codex_reading` lost its unused `home` argument. One fixture changed: the account-move pane carried a real
email address, replaced with `someone@example.org` because this repository is public.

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

## Where the TypeScript and Rust versions disagreed

Each entry says which one is right and the evidence. "Measured" means run on this Mac (Claude Code 2.1.346, Codex CLI
0.164.0, 13 Dec 2026); "read" means from the code only.

### 1. The project folder slug (both were wrong in different places)

cctabs: `resolve(dir).replace(/[^A-Za-z0-9-]/g, '-')`. Monorepo: each `char` that is not ASCII alphanumeric or `-`
becomes `-`, no `resolve`.

- **Paths whose slug is longer than 200 characters: both wrong.** Measured by running `claude -p` in a folder whose
  path is 301 characters: Claude Code filed the session under the first 200 characters of the slug, then `-86qfkj`.
  That suffix is the base-36 of the absolute value of the 32-bit `h = (h << 5) - h + charCode` hash of the original
  path (reproduced exactly; the same hash of the slug gives `fjrp63`, which is not it). Neither version cut or hashed,
  so for a long path cctabs' `findSessionFileById`, `hasPriorSessions` and `planSessionCopy` look in, or file into, a
  folder Claude Code never uses. `records::project_slug` does both; the comparison test pins the measured name.
- **Characters outside the Basic Multilingual Plane (emoji): the monorepo was wrong, cctabs right.** Measured: a
  session started in `…/emoji-😀-dir` was filed as `…-emoji----dir`, two dashes for the emoji, because Claude Code is
  JavaScript and the emoji is two UTF-16 code units. The monorepo's per-`char` rule gave one dash. The crate counts
  UTF-16 code units. Characters inside the BMP (`·`, `å`) are one unit and one `char`, so both agreed there.
- **Symlinks: neither matched Claude Code.** Measured: a session started from `/tmp/…/symlinked` (on macOS `/tmp`
  links to `/private/tmp`) recorded `cwd` `/private/tmp/…` and was filed as `-private-tmp-…`. cctabs' `resolve()`
  makes a path absolute but does not follow links, and the monorepo did neither. The crate's `project_slug` takes the
  path as given (pass a recorded `cwd`, which is already real), and `records::real_dir` resolves a folder the way
  Claude Code does (and drops Windows' `\\?\` prefix).
- On every other folder both rules agreed: of the 99 project folders under `~/.claude-gapminder` and `~/.claude-dal`
  on this Mac, 87 had a readable `cwd`, and the same 86 matched under both rules. The one that matched neither was a
  session whose first 200 lines only recorded its worktree root, not the subfolder it started in: a sampling gap in
  the check, not a rule difference.

### 2. Finding a record by id (cctabs right)

Monorepo `find_claude_transcript`: config folders in order (the daemon's own first), and in each the first project
folder, in directory-listing order, that holds `<id>.jsonl`. No check for metadata trailers. cctabs
`locateTranscriptFile`: every project folder in every config folder, metadata trailers skipped, newest modification
time wins.

cctabs is right, for two reasons. A trailer (the short `custom-title`/`agent-name` lines a closing Claude Code writes
back to a record's old path) matches by id and cannot be resumed; cctabs measured three such stubs sending a restore
into empty conversations (`src/core/transcript-kind.ts`). And the monorepo's own move copies a record and leaves the
original, so after a move the id exists in two accounts; first-found returns whichever folder is listed first, which
is the old account's whenever that is the daemon's own. Read, not measured: the monorepo's `locate` also returns its
cached `record.path` while that file exists, and after a move the original still exists, so a moved session's
Progress would keep reading the pre-move record. `records::locate_claude` follows cctabs.

cctabs itself has a third rule: `locateSessionById` prefers the *default* config folder when one id is in two. That
is about which account to resume a bare id under, not which file is newest, but it can pick the stale copy for the
same reason. Worth aligning when that function moves to the core.

### 3. Which config folders exist (each missed some)

Monorepo: `CLAUDE_CONFIG_DIR`, `~/.claude`, and every `~/.claude-<name>` folder in the home folder. cctabs:
`~/.claude`, each backend preset's `env_CLAUDE_CONFIG_DIR` from cctabs' config, and `CLAUDE_CONFIG_DIR`. An account
folder with no preset was invisible to cctabs; a preset pointing outside `~/.claude-*` (`cctabs account add x
--config-dir /elsewhere`) was invisible to the monorepo. `records::claude_config_dirs` takes the union: the
environment's, `~/.claude`, the `~/.claude-*` accounts, then the caller's extra folders (cctabs passes its presets'),
each once. Order only matters for a tie in modification time.

Related: `accounts::account_of` names an account by its folder (`~/.claude-x` is `x`), while cctabs names it by its
preset, and the two can differ for a preset made with `--config-dir`.

### 4. Whether an account is signed in (different methods, not compared)

cctabs runs `claude auth status --json` (`parseAuthStatus`). The monorepo reads `oauthAccount` from the account's
state file. The crate reads the file: no process to start, and it works for an account whose Claude Code is not on
`PATH`. Measured where that file is: `~/.claude.json` for the person's own account (not `~/.claude/.claude.json`,
which does not exist) and `<dir>/.claude.json` for `CLAUDE_CONFIG_DIR=<dir>`. The monorepo's `account_signed_in(dir)`
always read `<dir>/.claude.json`, which is only right for account folders; `accounts::state_file` handles both.
A file read says "signed in" for a saved login the server no longer accepts; `pane::claude_reads_login_expired` is
what catches that. Not measured: whether `claude auth status` reports such a login as logged in, so the two were not
compared on that case.

### 5. The folder a copy is filed under (both kept)

Both took the newest recorded `cwd` that still exists (cctabs checks `existsSync`, which a file would also pass; the
crate checks for a folder). The crate now takes the **first** one that still exists, and reads a Codex rollout's
`payload.cwd` as well as Claude Code's `cwd` (the monorepo's change of 13 Dec 2026, `1e84d23a1`): Claude Code files a
conversation under the folder it started in, so that is the one a resume matches, and a vault session that had `cd`'d
into `Notes/life/home-maintenance` was handed to Codex there, outside the vault's instructions, under the newest rule.
cctabs' `resolveCopyTargetCwd` still takes the newest until it calls the crate. When none exists, cctabs falls back to the repo root of the newest one (a deleted
worktree) and then to a folder the caller names; the monorepo refuses the move. cctabs' comment says the fallback was
needed because an older Claude Code could not `--resume` an id filed under a slug whose folder was gone, and its
CLAUDE.md records that 2.1.280 finds an id across all project folders, so today the fallback decides where the
resumed session works rather than whether it resumes. The crate offers both: `record_cwd` (monorepo) and
`copy_target_cwd` (cctabs, same reasons, test-compared).

### 6. Copying a record

- **A record already at the target:** cctabs refuses unless `--force`; the monorepo overwrote. Both are right for
  their flow: the monorepo's move back to an account a session already ran under (A to B to A) has to overwrite the
  stale copy left in A. `copy_record` takes `overwrite`.
- **Writing:** cctabs copies the bytes when there is no bridge line and writes in place otherwise; the monorepo always
  writes beside and renames. The crate writes beside and renames, so no reader sees half a record. Like the monorepo
  it reads the record as UTF-8 text, so a record that is not valid UTF-8 fails the copy where cctabs' byte copy would
  not. Claude Code writes JSON lines, so this has not come up.
- **Bridge lines:** the same rule in both (only lines whose `type` is `bridge-session`); the comparison test gets
  byte-identical output.
- **Removing the source (`--move`) and sweeping the trailer a closing Claude Code writes back:** cctabs only. Not
  ported in this slice.

### 7. Codex context

cctabs counts `input_tokens + output_tokens` when `last_token_usage` has no `total_tokens`; the monorepo then gave no
reading. Codex 0.164 writes `total_tokens` (measured in a real rollout), so they agreed in practice; the crate adds
cctabs' fallback. cctabs rounds the percentage; `Reading` keeps the float. For Claude, the two read context from
different sources (cctabs from the transcript's `usage` and the model's window; the monorepo from the statusline
input's `used_percentage`), which only a statusline command receives.

## Places to run, and resuming a conversation on Ollama

`backends::places` is the one list both sides offer: cctabs for `-b <preset>`, the brand apps for *Continue on…*. An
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

## How the monorepo would depend on it

**A git dependency pinned to a commit:**
`cctabs-core = { git = "https://github.com/generativereality/cctabs", rev = "<sha>" }`. No publishing step; an update is
changing the `rev`; `Cargo.lock` pins it either way. Costs: every build that does not have it cached fetches the
repository (the whole cctabs repo, not just the crate), the Windows cross-builds need network access or a vendored
copy, and a pin to a commit that is not on a branch can be lost if that history is rewritten. Until this branch is
merged, the pin is to a branch commit.

**crates.io:** `cctabs-core = "0.1"`. Versioned, cached, small download, and the usual semver rules. Costs: a
publishing step and a public crate whose API then needs care, and `publish = false` in `Cargo.toml` has to go. Both
crates carry `publish = false` now so nothing is published by accident.

A git pin is the cheaper start while the API is still moving; crates.io once both sides depend on it and it changes
less often.

The monorepo side is a mechanical swap: `clerk_decisions::round_transcript::{clip, recent_messages, Engine,
Message}`, `handover`, the `session_meter` reading functions and `account_of`, the harness's limit and sign-in
readers, and `account_move`'s record functions become re-exports or calls into `cctabs_core`, keeping their own
names where other code uses them. Two call-site changes: `parse_reset_time`/`claude_read_limit` gain a `now`
argument, and `copy_record` gains `overwrite` (pass `true` to keep today's behaviour).

## A proposed order for moving cctabs onto it

One function per change, each behind a check that the binding loaded, with the TypeScript kept as the fallback until
the prebuilt packages have shipped for a release or two:

1. `pathToProjectSlug` to `projectSlug`. Smallest change, and it fixes the long-path case. Keep `resolve()` (or call
   a binding for `real_dir`) at the call sites.
2. `isMetadataOnlyTranscript` / `isTrailerFile`, then `locateTranscriptFile` to `locateClaude`, passing the preset
   folders as `extra` so it sees the same folders as today plus the unlisted `~/.claude-*` accounts.
3. `resolveCopyTargetCwd` and `stripBridgePointers`, then the copy half of `executeSessionCopy` to `copyRecord`
   (`overwrite` from `--force`). `removeSourceSession`, `sweepMetadataStub` and `archiveProjectDir` move after, as a
   new core function, since the monorepo has no counterpart yet.
4. `accountNameProblem` and `defaultAccountConfigDir` (already identical; done for one source of truth), and an
   `accounts` listing in `cctabs account`.
5. `scanCodexLines` to `codexReading`, then a statusline command for cctabs' own tabs if it wants the 5-hour and
   weekly windows (only a statusline command receives them).
6. New features from the core rather than ports: the pane limit and sign-in readers for `cctabs sessions`, and
   `handoverText` for moving a session between Claude Code and Codex.
