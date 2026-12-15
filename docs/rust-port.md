# Porting cctabs to Rust (contributors)

cctabs becomes one Rust program, `crates/cctabs` (binary `cctabs`), with no Node. Every TypeScript file in `src/` has a
Rust file of the same name: `src/core/tab-match.ts` → `crates/cctabs/src/core/tab_match.rs`,
`src/commands/send.ts` → `crates/cctabs/src/commands/send.rs`. The Tabby plugin (`tabby-plugin/`) stays JavaScript:
it runs inside Tabby, and the program reaches it over local HTTP as before.

## The rules of the port

1. **Same behaviour, same words.** Every message, every output line, every exit code, every file written stays as the
   TypeScript has it: scripts, the skill and people read them. Port the comments that explain *why* (they hold
   measurements and incidents); drop the ones that only describe TypeScript mechanics.
2. **Port the tests.** `foo.test.ts` becomes a `#[cfg(test)] mod tests` at the end of `foo.rs` (or
   `crates/cctabs/tests/foo.rs` when it runs the program). Same cases, same inputs, same expected outputs. A test that
   only exercised a TypeScript-only mechanism (gunshi's tokenizer, a Node API) is dropped with a one-line note in the
   module doc saying why.
3. **Names.** `fooBar` → `foo_bar`, `FooBar` stays `FooBar`, constants `SCREAMING_CASE`. Interfaces become structs
   with the same fields in snake_case; anything serialised to JSON keeps its TS field names
   (`#[serde(rename_all = "camelCase")]` or per-field `rename`) so files on disk and `--json` output do not change.
4. **No async.** Everything is blocking: `std::process::Command` for child processes, `ureq` for HTTP (Tabby's local
   plugin, Ollama), `std::thread::sleep` for waits. A TS `Promise.all` over independent reads may stay sequential
   unless the TS comment says the parallelism matters for timing; then use `std::thread::scope`.
5. **Errors.** Functions that can fail return `anyhow::Result<T>` (or `Option` where TS returned null/undefined). A
   command that did `consola.error(m); process.exit(1)` calls `crate::log::fail(m)`. `consola.*` maps to
   `crate::log::{success, info, warn, error, log, start}` (same output as consola without a TTY). `console.log` is
   `println!`, `console.error` is `eprintln!`, `process.stdout.write` is `print!` + flush.
6. **Paths and platforms.** `homedir()` is `crate::core::config::home_dir()`. Keep every `process.platform` branch
   (`cfg!(target_os = "macos")`, `cfg!(windows)`) — cctabs ships on macOS, Linux and Windows with full parity.
7. **Reuse `cctabs-core`.** Where `docs/rust-core.md` says the crate already has a function (accounts, records, project
   slug, transcripts, quota, pane), call it instead of porting the TypeScript again, *unless* the TS behaviour differs
   and a test pins the TS behaviour: then keep the TS behaviour and note it.
8. **Commands.** A command file exports `pub const COMMAND: crate::cli::Command` with the same name, description and
   args as its gunshi `define` (see `crates/cctabs/src/cli.rs`: `Arg::string("file", "…").short('f')`). Read
   arguments with `ctx.pos(1)`, `ctx.str("file")`, `ctx.flag("force")`, `ctx.bool_opt("enter")`, `ctx.num("lines")`;
   the raw argv is `ctx.raw` (what `process.argv.slice(2)` was). A file with two commands exports two consts
   (`RESTART_APP`, `RESTART_TABBY`, …). Positional args the TS read from `ctx.positionals[n]` but did not declare
   are simply read with `ctx.pos(n)`; a declared positional that may be missing uses `.optional()`.
9. **Shared types** are in `crates/cctabs/src/types.rs` (`Block`, `AllData`, `Config`, `SessionStatus`,
   `PermissionMode`); config in `core/config.rs`. `AllData.tab_order` keeps the order a TS `Map` iterated in.
10. **Self-invocation.** Where TS ran `[process.execPath, process.argv[1], …]` to start cctabs again, use
    `std::env::current_exe()`.

## Where the old TS-only pieces went

| TS | Rust |
|---|---|
| gunshi, `core/cli-argv.ts`, `core/unknown-options.ts`, `core/argv-text.ts` | `cli.rs` (a parser with gunshi's observable behaviour, minus its tokenizer bugs) |
| consola, `core/log-format.ts` | `log.rs` |
| `update-notifier`, `core/version-check.ts` | `core/version_check.rs` |
| `src/index.ts`, `src/commands/index.ts` | `main.rs`, `commands/mod.rs` |
