//! **cctabs-core**: the Claude Code / Codex session plumbing that cctabs (TypeScript) and the Augmented Mind apps
//! (Rust) both need, in one place. Pure functions plus plain file IO: no async runtime, no terminal multiplexer, and
//! every path given as an argument, so it behaves the same on macOS, Linux and Windows.
//!
//! - [`accounts`]: an account is its own config folder `~/.claude-<name>`; its name rule; whether it is signed in.
//! - [`backends`]: places to run a session (Claude accounts, Codex, Ollama and other presets) from cctabs' config.
//! - [`records`]: Claude Code's project folder slug, finding a session's record by id across accounts, the folder it
//!   worked in, copying it into another account.
//! - [`transcript`]: a record's last messages (Claude and Codex).
//! - [`handover`]: a summary of one engine's conversation for the other engine to carry on from.
//! - [`quota`]: context and 5-hour / weekly windows from Claude Code's statusline input and Codex rollouts.
//! - [`pane`]: what a Claude Code pane says (signed out, limits, the account-move questions).
//!
//! See `docs/rust-core.md` in the cctabs repo for where each piece came from and where the TypeScript and Rust
//! versions disagreed.

pub mod accounts;
pub mod backends;
pub mod handover;
pub mod pane;
pub mod quota;
pub mod records;
pub mod transcript;
