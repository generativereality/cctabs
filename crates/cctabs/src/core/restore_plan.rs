//! Port of `src/core/restore-plan.ts`: the planning half of `cctabs restore`.
//!
//! Restore has two entry points — an explicit `--manifest` and a bare `cctabs restore [dir]` that scans the window's
//! own tabs — but only one set of decisions to make. Both funnel their input into `RestoreEntry` lists and run them
//! through [`plan_restore`], so attach/spawn/skip/close is decided in exactly one place.
//!
//! Everything here is READ-ONLY by construction: planning never mutates a tab. That is what makes `--dry`
//! trustworthy — a dry run executes the same planner against the same live terminal state and prints the same
//! decisions a real run would act on, rather than a separate, more optimistic guess.
//!
//! The TS `PlanDeps` interface is a struct of closures here. `confirm_empty` must be `Sync`: the empty-scrollback
//! re-reads run on scoped threads, as the TS ran them under `Promise.all` (see pass 2).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::core::codex::Engine;
use crate::types::{PermissionMode, SessionStatus};

/// `color` keeps "absent" (`None`) apart from "recorded as no colour" (`Some(None)`).
mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(v: &Option<Option<String>>, s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
        Ok(Some(Option::<String>::deserialize(d)?))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreEntry {
    /// Preset naming the config dir the session lives in (`SessionOrigin.backend`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The config dir, when it isn't the default one (`SessionOrigin.configDir`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    /// Tab title / Claude session `--name`.
    pub name: String,
    /// Directory to resume in. Manifest entries carry it; scan entries carry it only when the user scoped the restore
    /// to a directory. When absent, the session lookup determines the directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Session id (possibly a prefix) recorded in a manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Permission mode the tab was in when it was captured, to be handed back via `claude --permission-mode`. Absent
    /// means "not recorded" — the tab was unreadable at capture, or the manifest predates the field — and the
    /// configured `claude.flags` decide instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    /// Tab colour to restore, as a CSS colour string (or `Some(None)` for "no colour").
    ///
    /// Absent means "not recorded", and the launch falls back to the colour the config implies for this entry's
    /// backend. Present-and-null is different: it is a tab that was deliberately uncoloured, and stays that way.
    ///
    /// This has to be carried rather than left to Tabby: Tabby does persist a tab's colour across a restart, but
    /// `restore` *recreates* a dead tab — closes it and spawns a new one — and a fresh tab starts uncoloured.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub color: Option<Option<String>>,
    /// Scan mode only: the existing tab this entry was derived from. A bound entry belongs to that one tab and skips
    /// name→tab resolution, which is what lets two empty tabs sharing a name be told apart (one restored, the extra
    /// closed) instead of collapsing into a single ambiguous match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    /// Bring this entry back as a suspended placeholder rather than a running Claude (see core/suspend). Set by
    /// `restore --suspended`, or carried by a manifest entry that was suspended when it was captured. Only honoured
    /// for an entry with a session to resume — a fresh Claude has nothing to suspend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspended: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestoreAction {
    /// The tab we're running in already satisfies this entry.
    CurrentTab,
    /// A live Claude is already in the matching tab.
    AlreadyRunning,
    /// More than one tab matches the name.
    Ambiguous,
    /// The matching tab has no terminal in it.
    NoTerminal,
    /// A tab exists but no session could be found to resume in it.
    NoSession,
    /// The tab's output could not be read, but its process is alive — so we cannot say what is in it and must not
    /// touch it. Reported, never acted on.
    Unreadable,
    /// Send `claude --resume` into the matching tab's live shell.
    Attach,
    /// The matching tab's shell is gone — close it and spawn a replacement.
    Recreate,
    /// An earlier entry already claimed this name; close this leftover empty tab.
    Duplicate,
    /// An earlier entry already restores this SESSION, under another name. Two entries on one id is a manifest
    /// listing one session twice — the measured cause was a stale spawn-time `--name` — and acting on both puts two
    /// Claudes on one transcript.
    DuplicateSession,
    /// A Claude is already running this session somewhere — its argv says `--resume <id>` — so restoring it again
    /// would start a second process on a live transcript. Reported, never acted on.
    SessionLive,
    /// No tab exists — create one.
    Spawn,
    /// No tab exists and --create-missing wasn't passed.
    Missing,
    /// The matching tab is a suspended placeholder. Left asleep: waking it is `send`'s or `resume`'s job, and a
    /// restore that woke every suspended tab would undo the point of suspending them.
    Suspended,
}

impl RestoreAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            RestoreAction::CurrentTab => "current-tab",
            RestoreAction::AlreadyRunning => "already-running",
            RestoreAction::Ambiguous => "ambiguous",
            RestoreAction::NoTerminal => "no-terminal",
            RestoreAction::NoSession => "no-session",
            RestoreAction::Unreadable => "unreadable",
            RestoreAction::Attach => "attach",
            RestoreAction::Recreate => "recreate",
            RestoreAction::Duplicate => "duplicate",
            RestoreAction::DuplicateSession => "duplicate-session",
            RestoreAction::SessionLive => "session-live",
            RestoreAction::Spawn => "spawn",
            RestoreAction::Missing => "missing",
            RestoreAction::Suspended => "suspended",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedEntry {
    pub entry: RestoreEntry,
    pub action: RestoreAction,
    /// Existing tab this entry resolved to, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    /// Terminal block within `tab_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    /// Tab to close as part of executing this entry: the empty tab being replaced ('recreate') or the redundant
    /// duplicate ('duplicate'). Never set for an entry whose tab is owned by a different entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_tab_id: Option<String>,
    /// Session to resume; absent on a 'spawn' means start a fresh Claude.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Permission mode to relaunch with, when the entry recorded one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    /// Tab colour to restore, when the entry recorded one. See [`RestoreEntry::color`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<Option<String>>,
    /// Directory Claude must be launched from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Restore as a suspended placeholder rather than a running Claude.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suspended: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
}

impl PlannedEntry {
    fn new(entry: &RestoreEntry, action: RestoreAction) -> Self {
        PlannedEntry {
            entry: entry.clone(),
            action,
            tab_id: None,
            block_id: None,
            close_tab_id: None,
            session_id: None,
            permission_mode: None,
            color: None,
            dir: None,
            suspended: None,
            backend: None,
            config_dir: None,
        }
    }
}

/// Session lookup result: the id to resume, the directory to resume it in, and which Claude config dir / backend it
/// belongs to. The origin has to travel with the id — resuming it against the wrong config dir silently starts a
/// fresh conversation rather than failing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedSession {
    pub id: String,
    pub dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
}

/// Every dependency the planner has. All reads.
pub struct PlanDeps<'a> {
    /// Tab cctabs itself is running in ('' when unknown).
    pub current_tab_id: String,
    /// Tab ids in scope (the current workspace).
    pub scope_tab_ids: HashSet<String>,
    /// Name → matching tab ids. Must be exact-name matching (see tab_match.rs).
    pub match_tabs: Box<dyn Fn(&str) -> Vec<String> + 'a>,
    /// First terminal block in a tab, if any.
    pub term_block_of: Box<dyn Fn(&str) -> Option<String> + 'a>,
    pub status_of: Box<dyn Fn(&str) -> SessionStatus + 'a>,
    /// Read-only re-check that a terminal with no readable output is not merely slow to report. Only called for
    /// 'unreadable' tabs.
    ///
    /// Note what this can and cannot settle: it re-reads the same capture, so it confirms the capture is still empty
    /// and nothing more. If the backend never captured this tab's output at all, polling it again returns empty
    /// forever. That is why liveness is decided by `has_live_process` and not by this.
    pub confirm_empty: Box<dyn Fn(&str) -> bool + Sync + 'a>,
    /// Does this tab have a running process?
    ///
    /// `Some(true)`/`Some(false)` when the backend reports pids, `None` when it cannot tell — an older plugin, or a
    /// backend without the notion. Only `Some(false)` may be read as "no shell here"; `None` puts us back on the
    /// scrollback heuristic alone.
    pub has_live_process: Box<dyn Fn(&str) -> Option<bool> + 'a>,
    /// Find the session to resume for an entry, or `None` when there is none.
    pub resolve_session: Box<dyn Fn(&RestoreEntry) -> Option<ResolvedSession> + 'a>,
    /// Pids of live Claude processes launched on this session id, from the process table. Optional: a backend with
    /// no process table to read leaves it out, and the planner then only de-duplicates within the manifest.
    pub live_session_pids: Option<Box<dyn Fn(&str) -> Vec<u32> + 'a>>,
    /// Whether entries with no existing tab may be spawned.
    pub create_missing: bool,
    /// Does the suspended-tab registry say this session was suspended? Such an entry is restored as a placeholder
    /// even when its manifest entry doesn't say so — the case being a Tabby restart, after which a placeholder tab
    /// can come back as a bare shell, and resuming it would wake the whole fleet.
    pub registered_suspended: Option<Box<dyn Fn(&str) -> bool + 'a>>,
}

/// Where a planned entry's session must be relaunched from.
///
/// An entry that names its own backend (a manifest that recorded one) wins over what discovery inferred — the
/// manifest is a deliberate statement about which account the tab belongs to, and it may name a config dir whose
/// transcript hasn't been copied to this machine yet.
fn origin_for(entry: &RestoreEntry, session: Option<&ResolvedSession>) -> (Option<String>, Option<String>) {
    if entry.backend.as_deref().is_some_and(|s| !s.is_empty()) || entry.config_dir.as_deref().is_some_and(|s| !s.is_empty()) {
        return (entry.backend.clone(), entry.config_dir.clone());
    }
    (session.and_then(|s| s.backend.clone()), session.and_then(|s| s.config_dir.clone()))
}

/// Actions that leave a tab running this entry's session.
fn keeps_tab(a: RestoreAction) -> bool {
    matches!(
        a,
        RestoreAction::CurrentTab
            | RestoreAction::AlreadyRunning
            // A tab we can't read still owns its name. Letting a later entry claim it would spawn a second copy of a
            // session that may well be running right there.
            | RestoreAction::Unreadable
            | RestoreAction::Attach
            | RestoreAction::Recreate
            | RestoreAction::Spawn
            | RestoreAction::Suspended
    )
}

struct Pending {
    early: Option<RestoreAction>,
    tab_id: Option<String>,
    block_id: Option<String>,
    status: Option<SessionStatus>,
}

/// Decide what to do with every entry. Pure with respect to the terminal: it only reads tab state (including the
/// still read-only empty-scrollback confirmation) and returns decisions for the caller to execute — or, under --dry,
/// to print and discard.
pub fn plan_restore(entries: &[RestoreEntry], deps: &PlanDeps) -> Vec<PlannedEntry> {
    // Pass 1: resolve each entry to a tab and read that tab's status.
    let mut pending: Vec<Pending> = entries
        .iter()
        .map(|entry| {
            let in_scope = |tid: &str| deps.scope_tab_ids.contains(tid);
            let none = || Pending { early: None, tab_id: None, block_id: None, status: None };

            // A bound (scan-mode) entry is about one specific tab; an unbound (manifest) entry has to find its tab by
            // name.
            let all_matches: Vec<String> = match &entry.tab_id {
                Some(t) => {
                    if in_scope(t) {
                        vec![t.clone()]
                    } else {
                        vec![]
                    }
                }
                None => (deps.match_tabs)(&entry.name).into_iter().filter(|t| in_scope(t)).collect(),
            };

            // The current tab can't be replaced — we're running inside it. Filtering it out below would make an entry
            // naming it look "missing", and --create-missing would then spawn a duplicate of the very tab driving the
            // restore.
            if all_matches.len() == 1 && all_matches[0] == deps.current_tab_id {
                return Pending {
                    early: Some(RestoreAction::CurrentTab),
                    tab_id: Some(deps.current_tab_id.clone()),
                    ..none()
                };
            }

            let matches: Vec<String> = all_matches.into_iter().filter(|t| *t != deps.current_tab_id).collect();
            if matches.len() > 1 {
                return Pending { early: Some(RestoreAction::Ambiguous), ..none() };
            }
            if matches.is_empty() {
                return none();
            }

            let tab_id = matches[0].clone();
            let Some(block_id) = (deps.term_block_of)(&tab_id) else {
                return Pending { early: Some(RestoreAction::NoTerminal), tab_id: Some(tab_id), ..none() };
            };

            let status = (deps.status_of)(&block_id);
            if status == SessionStatus::Active || status == SessionStatus::Idle {
                return Pending {
                    early: Some(RestoreAction::AlreadyRunning),
                    tab_id: Some(tab_id),
                    block_id: Some(block_id),
                    status: None,
                };
            }
            if status == SessionStatus::Suspended {
                return Pending {
                    early: Some(RestoreAction::Suspended),
                    tab_id: Some(tab_id),
                    block_id: Some(block_id),
                    status: None,
                };
            }
            Pending { early: None, tab_id: Some(tab_id), block_id: Some(block_id), status: Some(status) }
        })
        .collect();

    // Pass 2 (parallel): re-read the tabs whose output came back empty. confirm_empty sleeps between polls, so
    // overlapping them costs ~one poll window in total rather than one per tab.
    let to_confirm: Vec<String> = pending
        .iter()
        .filter(|p| p.early.is_none() && p.status == Some(SessionStatus::Unreadable))
        .filter_map(|p| p.block_id.clone())
        .collect();
    let mut empty_by_block: HashMap<String, bool> = HashMap::new();
    if !to_confirm.is_empty() {
        let confirm = &deps.confirm_empty;
        let results: Vec<(String, bool)> = std::thread::scope(|s| {
            let handles: Vec<_> = to_confirm
                .iter()
                .map(|b| s.spawn(move || (b.clone(), confirm(b))))
                .collect();
            handles.into_iter().map(|h| h.join().expect("confirm_empty panicked")).collect()
        });
        empty_by_block.extend(results);
    }

    // Pass 3: resolve sessions and settle on an action, claiming names as we go so a name is only ever restored once.
    //
    // `claimed_names` covers every entry that ends up owning a tab for that name, including ones we merely leave
    // alone — an empty tab must not be restored into a second copy of a session that is already live somewhere in
    // the bar. `restored_names` is the narrower set we're willing to CLOSE a leftover tab for: only when this
    // restore actively brought that name back up.
    let mut claimed_names: HashSet<String> = HashSet::new();
    // name → the session id of each entry that claimed it (None: unknown).
    let mut name_owners: HashMap<String, Vec<Option<String>>> = HashMap::new();
    fn claim(
        claimed: &mut HashSet<String>,
        owners: &mut HashMap<String, Vec<Option<String>>>,
        name: &str,
        session_id: Option<String>,
    ) {
        claimed.insert(name.to_string());
        owners.entry(name.to_string()).or_default().push(session_id);
    }
    let mut restored_names: HashSet<String> = HashSet::new();
    let mut claimed_tabs: HashSet<String> = HashSet::new();
    // Session ids some entry will resume. Names are not identity — one session can reach a manifest under two names —
    // so this is checked separately.
    let mut claimed_sessions: HashSet<String> = HashSet::new();
    let mut planned: Vec<PlannedEntry> = Vec::new();

    for (entry, p) in entries.iter().zip(pending.iter_mut()) {
        // A name is not an identity. Two different sessions can carry the same name (2026-10-10: two `naf-release`
        // sessions in different repos), and a manifest entry naming its own session id that no earlier claimant of
        // the name holds is a separate tab, not a duplicate. It can't have the tab the name resolved to — that
        // belongs to the claimant — so it gets its own.
        let mut session: Option<Option<ResolvedSession>> = None;
        let mut shares_name_only = false;
        if claimed_names.contains(&entry.name)
            && entry.tab_id.is_none()
            && entry.session_id.as_deref().is_some_and(|s| !s.is_empty())
        {
            let s = (deps.resolve_session)(entry);
            shares_name_only = s.as_ref().is_some_and(|s| distinct_from_owners(name_owners.get(&entry.name).map(|v| v.as_slice()), &s.id));
            session = Some(s);
            if shares_name_only {
                p.early = None;
                p.tab_id = None;
                p.block_id = None;
                p.status = None;
            }
        }

        if let Some(early) = p.early {
            let mut out = PlannedEntry::new(entry, early);
            out.tab_id = p.tab_id.clone();
            out.block_id = p.block_id.clone();
            // A tab that stays put still owns its name, so a later duplicate entry can't restore over it.
            if keeps_tab(early) {
                claim(&mut claimed_names, &mut name_owners, &entry.name, entry.session_id.clone());
                if let Some(t) = &p.tab_id {
                    claimed_tabs.insert(t.clone());
                }
            }
            planned.push(out);
            continue;
        }

        // Someone else already has this name. A scan entry bound to its own leftover empty tab is closed, but only
        // when the name was actually restored — an empty tab shadowed by an already-running one is reported and left
        // for the user, since nothing here put that session back on screen.
        let tab_claimed = p.tab_id.as_ref().is_some_and(|t| claimed_tabs.contains(t));
        if !shares_name_only && (claimed_names.contains(&entry.name) || tab_claimed) {
            let owns_tab = entry.tab_id.is_some() && p.tab_id == entry.tab_id && !tab_claimed;
            let mut out = PlannedEntry::new(entry, RestoreAction::Duplicate);
            out.tab_id = p.tab_id.clone();
            out.block_id = p.block_id.clone();
            out.close_tab_id = if owns_tab && restored_names.contains(&entry.name) { p.tab_id.clone() } else { None };
            planned.push(out);
            continue;
        }

        let session: Option<ResolvedSession> = match session {
            Some(s) => s,
            None => (deps.resolve_session)(entry),
        };

        let with_tab = |action: RestoreAction| {
            let mut out = PlannedEntry::new(entry, action);
            out.tab_id = p.tab_id.clone();
            out.block_id = p.block_id.clone();
            out
        };

        if entry.engine == Some(Engine::Codex) && session.is_none() {
            planned.push(with_tab(RestoreAction::NoSession));
            continue;
        }
        if let Some(s) = &session {
            if claimed_sessions.contains(&s.id) {
                let mut out = with_tab(RestoreAction::DuplicateSession);
                out.session_id = Some(s.id.clone());
                planned.push(out);
                continue;
            }
        }
        // Checked before the tab branches below, so it holds for attach, recreate and spawn alike. The matched tab
        // may be the very one running it, with a screen that merely failed to read as Claude — typing a resume into
        // it would be worse than leaving it.
        let live_pids: Vec<u32> = match (&session, &deps.live_session_pids) {
            (Some(s), Some(f)) => f(&s.id),
            _ => vec![],
        };
        if let Some(s) = &session {
            if !live_pids.is_empty() {
                let mut out = with_tab(RestoreAction::SessionLive);
                out.session_id = Some(s.id.clone());
                planned.push(out);
                continue;
            }
            claimed_sessions.insert(s.id.clone());
        }
        let as_suspended = session.as_ref().is_some_and(|s| {
            entry.suspended == Some(true) || deps.registered_suspended.as_ref().is_some_and(|f| f(&s.id))
        });
        let (backend, config_dir) = origin_for(entry, session.as_ref());

        if let Some(tab_id) = p.tab_id.clone() {
            let no_output = p.status == Some(SessionStatus::Unreadable)
                && p.block_id.as_ref().and_then(|b| empty_by_block.get(b)) == Some(&true);

            // We couldn't read the tab, but something is running in it. Both of the things we could do here are
            // destructive on a false reading — sending `claude --resume` types into whatever is already there, and
            // recreating closes it — so do neither and say so. This is the case that cost a live 4,000-turn session
            // its tab: an empty capture was read as an empty tab, and the tab was closed and rebuilt underneath a
            // running Claude.
            if no_output && (deps.has_live_process)(&tab_id) == Some(true) {
                claim(&mut claimed_names, &mut name_owners, &entry.name, session.as_ref().map(|s| s.id.clone()));
                claimed_tabs.insert(tab_id.clone());
                planned.push(with_tab(RestoreAction::Unreadable));
                continue;
            }

            // Existing tab: without a session there's nothing to resume into it.
            let Some(s) = &session else {
                planned.push(with_tab(RestoreAction::NoSession));
                continue;
            };
            claim(&mut claimed_names, &mut name_owners, &entry.name, Some(s.id.clone()));
            restored_names.insert(entry.name.clone());
            claimed_tabs.insert(tab_id.clone());
            // Nothing captured AND no process: the shell really is gone, so the tab has to be rebuilt around the
            // resume rather than sent to. A process KNOWN to be gone means the same whatever the screen still shows
            // — e.g. a placeholder that died with its marker as the last output, which reads as a shell and would
            // otherwise be typed into.
            let live_process = (deps.has_live_process)(&tab_id);
            let dead = (no_output && live_process != Some(true)) || live_process == Some(false);
            let mut out = with_tab(if dead { RestoreAction::Recreate } else { RestoreAction::Attach });
            out.close_tab_id = if dead { Some(tab_id.clone()) } else { None };
            out.session_id = Some(s.id.clone());
            out.dir = Some(s.dir.clone());
            out.permission_mode = entry.permission_mode;
            out.color = entry.color.clone();
            if as_suspended {
                out.suspended = Some(true);
            }
            out.backend = backend;
            out.config_dir = config_dir;
            planned.push(out);
            continue;
        }

        // No tab at all.
        let mut out = PlannedEntry::new(entry, RestoreAction::Missing);
        out.session_id = session.as_ref().map(|s| s.id.clone());
        out.dir = session.as_ref().map(|s| s.dir.clone()).or_else(|| entry.dir.clone());
        out.permission_mode = entry.permission_mode;
        out.color = entry.color.clone();
        out.backend = backend;
        out.config_dir = config_dir;
        if !deps.create_missing {
            planned.push(out);
            continue;
        }
        claim(&mut claimed_names, &mut name_owners, &entry.name, session.as_ref().map(|s| s.id.clone()));
        restored_names.insert(entry.name.clone());
        // A spawn with no session starts a fresh Claude, which is still a restore of the tab itself — the manifest
        // asked for it to exist.
        out.action = RestoreAction::Spawn;
        if as_suspended {
            out.suspended = Some(true);
        }
        planned.push(out);
    }

    planned
}

/// Is `session_id` a different session from every claimant of a name? An owner whose session is unknown might be
/// this very session, so it never counts as distinct — the duplicate skip stays the default. Manifest ids can be
/// prefixes, hence the two-way prefix test.
pub fn distinct_from_owners(owners: Option<&[Option<String>]>, session_id: &str) -> bool {
    let Some(owners) = owners.filter(|o| !o.is_empty()) else { return false };
    let id = session_id.to_lowercase();
    owners.iter().all(|o| match o.as_deref().filter(|s| !s.is_empty()) {
        None => false,
        Some(o) => {
            let other = o.to_lowercase();
            !id.starts_with(&other) && !other.starts_with(&id)
        }
    })
}

/// Work out the tab order to rebuild after execution.
///
/// The rule, for both modes: **tabs that were already in the bar keep their places, and tabs this restore created
/// are appended after them, in plan (manifest) order.** A recreated tab takes the slot of the one it replaced.
///
/// `base_order` is the bar as it was before the restore — every tab, including the one running it and anything the
/// restore didn't touch. It used to be scan-mode only; manifest mode passed just its own entries, and because the
/// terminal sorts a listed tab ahead of every unlisted one, each manifest run moved its own batch to the FRONT.
/// Measured: a full restore then a second `--suspended` one left the suspended batch at the top, ahead of the first
/// batch and of the tab that had run both.
///
/// `replacements` maps a pre-restore tab id to the tab that replaced it; ids mapped to `None` (closed duplicates,
/// failed recreates) drop out entirely.
pub fn build_desired_order(
    final_tab_ids: &[Option<String>],
    replacements: &HashMap<String, Option<String>>,
    base_order: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in base_order {
        match replacements.get(id) {
            None => out.push(id.clone()),
            Some(Some(r)) if !r.is_empty() => out.push(r.clone()),
            Some(_) => {}
        }
    }
    let mut placed: HashSet<String> = out.iter().cloned().collect();
    for id in final_tab_ids.iter().flatten() {
        if !id.is_empty() && !placed.contains(id) {
            out.push(id.clone());
            placed.insert(id.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tab_match::match_tabs_by_name;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct FakeTab {
        id: &'static str,
        name: &'static str,
        status: Option<SessionStatus>,
        /// For 'unreadable' tabs: does the re-read confirm nothing was captured?
        empty: Option<bool>,
        /// Does this tab have a running process? `None` models a backend that can't report pids at all.
        live: Option<bool>,
        /// A tab with no terminal in it (e.g. a web-view / settings tab).
        no_term: bool,
    }
    fn tab(id: &'static str, name: &'static str, status: SessionStatus) -> FakeTab {
        FakeTab { id, name, status: Some(status), ..Default::default() }
    }
    impl FakeTab {
        fn empty(mut self, e: bool) -> Self {
            self.empty = Some(e);
            self
        }
        fn live(mut self, l: bool) -> Self {
            self.live = Some(l);
            self
        }
        fn no_term(mut self) -> Self {
            self.no_term = true;
            self
        }
    }

    #[derive(Default)]
    struct Opts {
        current_tab_id: Option<&'static str>,
        create_missing: bool,
        /// Names with no resumable session.
        sessionless: Vec<&'static str>,
    }

    /// Every dependency the planner is allowed to have, plus a call log.
    fn make_deps<'a>(tabs: &[FakeTab], opts: Opts, calls: Option<&'a Mutex<Vec<String>>>) -> PlanDeps<'a> {
        let names: HashMap<String, String> = tabs.iter().map(|t| (t.id.to_string(), t.name.to_string())).collect();
        let ids: Vec<String> = tabs.iter().map(|t| t.id.to_string()).collect();
        let by_id: HashMap<String, FakeTab> = tabs.iter().map(|t| (t.id.to_string(), t.clone())).collect();
        let by_id2 = by_id.clone();
        let by_id3 = by_id.clone();
        let by_id4 = by_id.clone();
        let log = move |what: String| {
            if let Some(c) = calls {
                c.lock().unwrap().push(what);
            }
        };
        let sessionless: Vec<String> = opts.sessionless.iter().map(|s| s.to_string()).collect();
        PlanDeps {
            current_tab_id: opts.current_tab_id.unwrap_or("current").to_string(),
            scope_tab_ids: tabs.iter().map(|t| t.id.to_string()).collect(),
            match_tabs: Box::new(move |name| {
                log(format!("matchTabs:{name}"));
                match_tabs_by_name(name, &ids, &names, true)
            }),
            term_block_of: Box::new(move |tab_id| {
                if by_id.get(tab_id).is_some_and(|t| t.no_term) {
                    None
                } else {
                    Some(format!("block-{tab_id}"))
                }
            }),
            status_of: Box::new(move |block_id| {
                log(format!("statusOf:{block_id}"));
                by_id2
                    .get(block_id.strip_prefix("block-").unwrap_or(block_id))
                    .and_then(|t| t.status)
                    .unwrap_or(SessionStatus::Unreadable)
            }),
            has_live_process: Box::new(move |tab_id| by_id3.get(tab_id).and_then(|t| t.live)),
            confirm_empty: Box::new(move |block_id| {
                log(format!("confirmEmpty:{block_id}"));
                by_id4.get(block_id.strip_prefix("block-").unwrap_or(block_id)).and_then(|t| t.empty).unwrap_or(false)
            }),
            resolve_session: Box::new(move |entry| {
                log(format!("resolveSession:{}", entry.name));
                if sessionless.contains(&entry.name) {
                    return None;
                }
                Some(ResolvedSession {
                    id: format!("sess-{}", entry.name),
                    dir: format!("/dir/{}", entry.name),
                    ..Default::default()
                })
            }),
            live_session_pids: None,
            create_missing: opts.create_missing,
            registered_suspended: None,
        }
    }

    fn deps<'a>(tabs: &[FakeTab]) -> PlanDeps<'a> {
        make_deps(tabs, Opts::default(), None)
    }
    fn deps_with<'a>(tabs: &[FakeTab], opts: Opts) -> PlanDeps<'a> {
        make_deps(tabs, opts, None)
    }

    fn actions_of(plan: &[PlannedEntry]) -> HashMap<String, RestoreAction> {
        plan.iter().map(|p| (p.entry.name.clone(), p.action)).collect()
    }
    fn actions(plan: &[PlannedEntry]) -> Vec<RestoreAction> {
        plan.iter().map(|p| p.action).collect()
    }

    /// Manifest-style entry: named, with a directory, not bound to a tab.
    fn m_entry(name: &str) -> RestoreEntry {
        RestoreEntry { name: name.into(), dir: Some(format!("/dir/{name}")), ..Default::default() }
    }
    fn m_entry_id(name: &str, session_id: &str) -> RestoreEntry {
        RestoreEntry { session_id: Some(session_id.into()), ..m_entry(name) }
    }
    /// Scan-style entry: bound to the tab it was derived from.
    fn s_entry(name: &str, tab_id: &str) -> RestoreEntry {
        RestoreEntry { name: name.into(), tab_id: Some(tab_id.into()), ..Default::default() }
    }

    use RestoreAction as A;
    use SessionStatus as S;

    fn s(x: &str) -> Option<String> {
        Some(x.to_string())
    }

    // --- manifest entries ---

    #[test]
    fn attaches_to_a_tab_whose_shell_is_alive_but_has_no_claude() {
        let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Terminal)]));
        assert_eq!(plan[0].action, A::Attach);
        assert_eq!(plan[0].tab_id, s("t1"));
        assert_eq!(plan[0].block_id, s("block-t1"));
        assert_eq!(plan[0].session_id, s("sess-alpha"));
        assert_eq!(plan[0].dir, s("/dir/alpha"));
        assert!(plan[0].close_tab_id.is_none());
    }

    #[test]
    fn leaves_a_tab_that_is_already_running_claude_alone() {
        for status in [S::Active, S::Idle] {
            let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", status)]));
            assert_eq!(plan[0].action, A::AlreadyRunning);
            assert!(plan[0].close_tab_id.is_none());
        }
    }

    #[test]
    fn recreates_a_tab_with_no_captured_output_and_no_process() {
        let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Unreadable).empty(true).live(false)]));
        assert_eq!(plan[0].action, A::Recreate);
        assert_eq!(plan[0].close_tab_id, s("t1"));
        assert_eq!(plan[0].session_id, s("sess-alpha"));
    }

    #[test]
    fn never_closes_a_tab_it_could_not_read_while_its_process_is_alive() {
        // The career-strategy case: the backend had captured no output for this tab, so it read as empty — while a
        // 4,000-turn session ran inside it. Recreating means closing that session's tab; attaching means typing
        // `claude --resume` into it. Both are wrong, so we do neither.
        let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Unreadable).empty(true).live(true)]));
        assert_eq!(plan[0].action, A::Unreadable);
        assert_eq!(plan[0].tab_id, s("t1"));
        assert!(plan[0].close_tab_id.is_none());
        assert!(plan[0].session_id.is_none());
    }

    #[test]
    fn holds_the_name_of_an_unreadable_tab_so_nothing_spawns_a_second_copy() {
        let plan = plan_restore(
            &[m_entry("alpha"), m_entry("alpha")],
            &deps_with(&[tab("t1", "alpha", S::Unreadable).empty(true).live(true)], Opts { create_missing: true, ..Default::default() }),
        );
        assert_eq!(actions_of(&plan)["alpha"], A::Duplicate);
        assert!(!plan.iter().any(|p| p.action == A::Spawn));
        assert!(plan.iter().all(|p| p.close_tab_id.is_none()));
    }

    #[test]
    fn falls_back_to_the_scrollback_heuristic_when_the_backend_reports_no_pids() {
        let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Unreadable).empty(true)]));
        assert_eq!(plan[0].action, A::Recreate);
        assert_eq!(plan[0].close_tab_id, s("t1"));
    }

    #[test]
    fn attaches_instead_of_recreating_when_the_scrollback_turns_out_not_to_be_empty() {
        let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Unreadable).empty(false)]));
        assert_eq!(plan[0].action, A::Attach);
        assert!(plan[0].close_tab_id.is_none());
    }

    #[test]
    fn spawns_a_missing_tab_only_with_create_missing() {
        assert_eq!(plan_restore(&[m_entry("alpha")], &deps(&[]))[0].action, A::Missing);
        let plan = plan_restore(&[m_entry("alpha")], &deps_with(&[], Opts { create_missing: true, ..Default::default() }));
        assert_eq!(plan[0].action, A::Spawn);
        assert_eq!(plan[0].session_id, s("sess-alpha"));
        assert_eq!(plan[0].dir, s("/dir/alpha"));
    }

    #[test]
    fn spawns_a_fresh_claude_when_a_missing_tab_has_no_session_to_resume() {
        let plan = plan_restore(
            &[m_entry("alpha")],
            &deps_with(&[], Opts { create_missing: true, sessionless: vec!["alpha"], ..Default::default() }),
        );
        assert_eq!(plan[0].action, A::Spawn);
        assert!(plan[0].session_id.is_none());
        assert_eq!(plan[0].dir, s("/dir/alpha"));
    }

    // The restore-the-coordination-tab-twice bug: filtering the current tab out makes its entry look missing, and
    // --create-missing then clones it.
    #[test]
    fn recognises_the_tab_it_is_running_in_and_never_respawns_it() {
        let plan = plan_restore(
            &[m_entry("coord")],
            &deps_with(
                &[tab("current", "coord", S::Active)],
                Opts { current_tab_id: Some("current"), create_missing: true, ..Default::default() },
            ),
        );
        assert_eq!(plan[0].action, A::CurrentTab);
        assert_eq!(plan[0].tab_id, s("current"));
    }

    #[test]
    fn skips_a_name_that_matches_more_than_one_tab() {
        let plan = plan_restore(
            &[m_entry("alpha")],
            &deps(&[tab("t1", "alpha", S::Terminal), tab("t2", "alpha", S::Terminal)]),
        );
        assert_eq!(plan[0].action, A::Ambiguous);
        assert!(plan[0].tab_id.is_none());
    }

    #[test]
    fn skips_a_matching_tab_that_holds_no_terminal() {
        let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Terminal).no_term()]));
        assert_eq!(plan[0].action, A::NoTerminal);
        assert_eq!(plan[0].tab_id, s("t1"));
    }

    #[test]
    fn skips_an_existing_tab_when_no_session_can_be_found_for_it() {
        let plan = plan_restore(
            &[m_entry("alpha")],
            &deps_with(&[tab("t1", "alpha", S::Terminal)], Opts { sessionless: vec!["alpha"], ..Default::default() }),
        );
        assert_eq!(plan[0].action, A::NoSession);
    }

    #[test]
    fn ignores_tabs_outside_the_scope() {
        let mut d = deps_with(&[tab("t1", "alpha", S::Terminal)], Opts { create_missing: true, ..Default::default() });
        d.scope_tab_ids = HashSet::new();
        assert_eq!(plan_restore(&[m_entry("alpha")], &d)[0].action, A::Spawn);
    }

    #[test]
    fn never_restores_the_same_name_twice_and_never_closes_a_tab_it_does_not_own() {
        let plan = plan_restore(&[m_entry("alpha"), m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Terminal)]));
        assert_eq!(actions(&plan), vec![A::Attach, A::Duplicate]);
        assert!(plan[1].close_tab_id.is_none());
    }

    #[test]
    fn does_not_spawn_a_duplicate_for_a_repeated_missing_entry() {
        let plan = plan_restore(
            &[m_entry("alpha"), m_entry("alpha")],
            &deps_with(&[], Opts { create_missing: true, ..Default::default() }),
        );
        assert_eq!(actions(&plan), vec![A::Spawn, A::Duplicate]);
    }

    // --- scanned tabs ---

    #[test]
    fn binds_each_entry_to_its_own_tab_so_same_named_dead_tabs_are_told_apart() {
        let tabs = [tab("t1", "notes", S::Unreadable).empty(true), tab("t2", "notes", S::Unreadable).empty(true)];
        let plan = plan_restore(&[s_entry("notes", "t1"), s_entry("notes", "t2")], &deps(&tabs));
        assert_eq!(plan[0].action, A::Recreate);
        assert_eq!(plan[0].close_tab_id, s("t1"));
        // The extra dead tab is closed rather than resumed into a second copy of the same session.
        assert_eq!(plan[1].action, A::Duplicate);
        assert_eq!(plan[1].close_tab_id, s("t2"));
    }

    #[test]
    fn reports_a_live_tab_and_refuses_to_restore_a_dead_namesake_over_it() {
        let tabs = [tab("t1", "notes", S::Active), tab("t2", "notes", S::Terminal)];
        let plan = plan_restore(&[s_entry("notes", "t1"), s_entry("notes", "t2")], &deps(&tabs));
        assert_eq!(actions(&plan), vec![A::AlreadyRunning, A::Duplicate]);
        assert!(plan[1].close_tab_id.is_none());
    }

    #[test]
    fn plans_a_mixed_bar_in_one_pass() {
        let tabs = [
            tab("t1", "live", S::Active),
            tab("t2", "shell", S::Terminal),
            tab("t3", "dead", S::Unreadable).empty(true),
            tab("t4", "orphan", S::Terminal),
        ];
        let entries: Vec<RestoreEntry> = tabs.iter().map(|t| s_entry(t.name, t.id)).collect();
        let plan = plan_restore(&entries, &deps_with(&tabs, Opts { sessionless: vec!["orphan"], ..Default::default() }));
        let want: HashMap<String, RestoreAction> = [
            ("live".to_string(), A::AlreadyRunning),
            ("shell".to_string(), A::Attach),
            ("dead".to_string(), A::Recreate),
            ("orphan".to_string(), A::NoSession),
        ]
        .into_iter()
        .collect();
        assert_eq!(actions_of(&plan), want);
    }

    // --- dry-run parity ---

    #[test]
    fn takes_no_mutating_action_the_deps_surface_is_read_only() {
        let calls = Mutex::new(Vec::new());
        let tabs = [tab("t1", "alpha", S::Unreadable).empty(true), tab("t2", "alpha", S::Unreadable).empty(true)];
        plan_restore(&[s_entry("alpha", "t1"), s_entry("alpha", "t2")], &make_deps(&tabs, Opts::default(), Some(&calls)));
        let reads = ["matchTabs", "statusOf", "confirmEmpty", "resolveSession"];
        let calls = calls.into_inner().unwrap();
        assert!(!calls.is_empty());
        for c in &calls {
            assert!(reads.contains(&c.split(':').next().unwrap()), "{c}");
        }
    }

    #[test]
    fn reaches_identical_decisions_whether_or_not_the_caller_intends_to_execute() {
        let tabs = [
            tab("t1", "alpha", S::Unreadable).empty(true),
            tab("t2", "alpha", S::Unreadable).empty(true),
            tab("t3", "beta", S::Terminal),
        ];
        let entries = [s_entry("alpha", "t1"), s_entry("alpha", "t2"), s_entry("beta", "t3")];
        let dry = plan_restore(&entries, &deps(&tabs));
        let real = plan_restore(&entries, &deps(&tabs));
        assert_eq!(real, dry);
        assert_eq!(actions(&dry), vec![A::Recreate, A::Duplicate, A::Attach]);
    }

    // --- buildDesiredOrder ---

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn some_ids(v: &[&str]) -> Vec<Option<String>> {
        v.iter().map(|s| Some(s.to_string())).collect()
    }
    fn repl(v: &[(&str, Option<&str>)]) -> HashMap<String, Option<String>> {
        v.iter().map(|(a, b)| (a.to_string(), b.map(String::from))).collect()
    }

    #[test]
    fn with_no_base_order_lists_only_the_restored_tabs_in_manifest_order() {
        assert_eq!(
            build_desired_order(&some_ids(&["docs", "search", "lead"]), &repl(&[("old-search", Some("search"))]), &[]),
            ids(&["docs", "search", "lead"])
        );
    }

    #[test]
    fn rebuilds_the_pre_restore_bar_swapping_recreated_tabs_in_place() {
        let order = build_desired_order(
            &[],
            &repl(&[("dead1", Some("new1")), ("dead2", Some("new2"))]),
            &ids(&["live1", "dead1", "current", "dead2"]),
        );
        assert_eq!(order, ids(&["live1", "new1", "current", "new2"]));
    }

    #[test]
    fn drops_tabs_that_were_closed_without_a_replacement() {
        assert_eq!(build_desired_order(&[], &repl(&[("dupe", None)]), &ids(&["a", "dupe", "b"])), ids(&["a", "b"]));
    }

    #[test]
    fn keeps_a_tab_that_failed_to_be_recreated_out_of_the_order() {
        assert_eq!(build_desired_order(&[], &repl(&[("dead1", None)]), &ids(&["dead1", "live1"])), ids(&["live1"]));
    }

    #[test]
    fn leaves_untouched_tabs_alone() {
        assert_eq!(build_desired_order(&[], &HashMap::new(), &ids(&["a", "b", "c"])), ids(&["a", "b", "c"]));
    }

    #[test]
    fn uses_manifest_order_when_there_is_no_base_order() {
        let order = build_desired_order(&[s("t3"), None, s("t1")], &HashMap::new(), &[]);
        assert_eq!(order, ids(&["t3", "t1"]));
    }

    #[test]
    fn appends_spawned_tabs_after_the_existing_bar_keeping_the_invoking_tab_first() {
        let first = build_desired_order(&some_ids(&["a1", "a2"]), &HashMap::new(), &ids(&["coord"]));
        assert_eq!(first, ids(&["coord", "a1", "a2"]));
        let second = build_desired_order(&some_ids(&["b1", "b2"]), &HashMap::new(), &ids(&["coord", "a1", "a2"]));
        assert_eq!(second, ids(&["coord", "a1", "a2", "b1", "b2"]));
    }

    #[test]
    fn keeps_an_attached_tab_in_its_slot_and_a_recreated_one_in_its_predecessors() {
        let order =
            build_desired_order(&some_ids(&["x", "new", "s"]), &repl(&[("dead", Some("new"))]), &ids(&["dead", "coord", "x"]));
        assert_eq!(order, ids(&["new", "coord", "x", "s"]));
    }

    // --- session origin ---

    fn gapminder() -> ResolvedSession {
        ResolvedSession {
            id: "sess-alpha".into(),
            dir: "/dir/alpha".into(),
            backend: s("gapminder"),
            config_dir: s("/home/x/.claude-gapminder"),
        }
    }
    fn deps_with_origin<'a>(tabs: &[FakeTab], session: Option<ResolvedSession>, create_missing: bool) -> PlanDeps<'a> {
        let mut d = deps_with(tabs, Opts { create_missing, ..Default::default() });
        d.resolve_session = Box::new(move |_| session.clone());
        d
    }

    #[test]
    fn carries_the_backend_onto_an_attach() {
        let plan = plan_restore(&[m_entry("alpha")], &deps_with_origin(&[tab("t1", "alpha", S::Terminal)], Some(gapminder()), false));
        assert_eq!(plan[0].action, A::Attach);
        assert_eq!(plan[0].backend, s("gapminder"));
        assert_eq!(plan[0].config_dir, s("/home/x/.claude-gapminder"));
    }

    #[test]
    fn carries_the_backend_onto_a_recreate_and_a_spawn() {
        let recreate = plan_restore(
            &[m_entry("alpha")],
            &deps_with_origin(&[tab("t1", "alpha", S::Unreadable).empty(true)], Some(gapminder()), false),
        );
        assert_eq!(recreate[0].action, A::Recreate);
        assert_eq!(recreate[0].backend, s("gapminder"));
        let spawn = plan_restore(&[m_entry("alpha")], &deps_with_origin(&[], Some(gapminder()), true));
        assert_eq!(spawn[0].action, A::Spawn);
        assert_eq!(spawn[0].backend, s("gapminder"));
    }

    #[test]
    fn leaves_a_default_config_dir_session_with_no_backend() {
        let plain = ResolvedSession { id: "sess-alpha".into(), dir: "/dir/alpha".into(), ..Default::default() };
        let plan = plan_restore(&[m_entry("alpha")], &deps_with_origin(&[tab("t1", "alpha", S::Terminal)], Some(plain), false));
        assert!(plan[0].backend.is_none());
        assert!(plan[0].config_dir.is_none());
    }

    #[test]
    fn lets_a_manifest_override_what_discovery_inferred() {
        let entry = RestoreEntry { backend: s("other-account"), ..m_entry("alpha") };
        let plan = plan_restore(&[entry], &deps_with_origin(&[tab("t1", "alpha", S::Terminal)], Some(gapminder()), false));
        assert_eq!(plan[0].backend, s("other-account"));
        assert!(plan[0].config_dir.is_none());
    }

    #[test]
    fn keeps_a_manifest_config_dir_that_no_preset_names() {
        let entry = RestoreEntry { config_dir: s("/home/x/.claude-adhoc"), ..m_entry("alpha") };
        let plan = plan_restore(&[entry], &deps_with_origin(&[], Some(gapminder()), true));
        assert_eq!(plan[0].action, A::Spawn);
        assert_eq!(plan[0].config_dir, s("/home/x/.claude-adhoc"));
    }

    // --- one session, one Claude ---

    /// resolve_session keyed on the entry's recorded id, so two names can share one.
    fn by_id<'a>(tabs: &[FakeTab], live: HashMap<&'static str, Vec<u32>>, create_missing: bool) -> PlanDeps<'a> {
        let mut d = deps_with(tabs, Opts { create_missing, ..Default::default() });
        d.resolve_session = Box::new(|entry| {
            Some(ResolvedSession {
                id: entry.session_id.clone().unwrap_or_else(|| format!("sess-{}", entry.name)),
                dir: format!("/dir/{}", entry.name),
                ..Default::default()
            })
        });
        d.live_session_pids = Some(Box::new(move |id| live.get(id).cloned().unwrap_or_default()));
        d
    }

    #[test]
    fn restores_a_session_once_even_when_the_manifest_lists_it_under_two_names() {
        let plan = plan_restore(&[m_entry_id("new-name", "S1"), m_entry_id("old-name", "S1")], &by_id(&[], HashMap::new(), true));
        let want: HashMap<String, RestoreAction> =
            [("new-name".to_string(), A::Spawn), ("old-name".to_string(), A::DuplicateSession)].into_iter().collect();
        assert_eq!(actions_of(&plan), want);
    }

    #[test]
    fn restores_two_different_sessions_that_share_a_name_both_of_them() {
        let plan = plan_restore(&[m_entry_id("naf-release", "S1"), m_entry_id("naf-release", "S2")], &by_id(&[], HashMap::new(), true));
        let got: Vec<_> = plan.iter().map(|p| (p.action, p.session_id.clone())).collect();
        assert_eq!(got, vec![(A::Spawn, s("S1")), (A::Spawn, s("S2"))]);
    }

    #[test]
    fn gives_the_second_same_named_session_its_own_tab_rather_than_the_first_ones() {
        let plan = plan_restore(
            &[m_entry_id("naf-release", "S1"), m_entry_id("naf-release", "S2")],
            &by_id(&[tab("t1", "naf-release", S::Terminal)], HashMap::new(), true),
        );
        let got: Vec<_> = plan.iter().map(|p| (p.action, p.tab_id.clone(), p.session_id.clone())).collect();
        assert_eq!(got, vec![(A::Attach, s("t1"), s("S1")), (A::Spawn, None, s("S2"))]);
    }

    #[test]
    fn still_skips_a_same_named_entry_when_the_first_ones_session_is_unknown() {
        let plan = plan_restore(
            &[m_entry("naf-release"), m_entry_id("naf-release", "S2")],
            &by_id(&[tab("t1", "naf-release", S::Active)], HashMap::new(), true),
        );
        assert_eq!(actions(&plan), vec![A::AlreadyRunning, A::AlreadyRunning]);
    }

    #[test]
    fn spawns_a_same_named_session_beside_a_running_one_that_holds_a_different_session() {
        let plan = plan_restore(
            &[m_entry_id("naf-release", "S1"), m_entry_id("naf-release", "S2")],
            &by_id(&[tab("t1", "naf-release", S::Active)], HashMap::new(), true),
        );
        let got: Vec<_> = plan.iter().map(|p| (p.action, p.session_id.clone())).collect();
        assert_eq!(got, vec![(A::AlreadyRunning, None), (A::Spawn, s("S2"))]);
    }

    #[test]
    fn treats_a_session_id_prefix_as_the_same_session() {
        let plan = plan_restore(&[m_entry_id("a", "abcdef12-0000"), m_entry_id("a", "abcdef12")], &by_id(&[], HashMap::new(), true));
        assert_eq!(plan[1].action, A::Duplicate);
    }

    #[test]
    fn never_spawns_a_session_that_a_live_claude_is_already_running() {
        let plan = plan_restore(&[m_entry_id("alpha", "S1")], &by_id(&[], [("S1", vec![4242])].into_iter().collect(), true));
        assert_eq!(plan[0].action, A::SessionLive);
        assert_eq!(plan[0].session_id, s("S1"));
    }

    #[test]
    fn never_attaches_to_a_tab_whose_session_is_live_elsewhere() {
        let plan = plan_restore(
            &[m_entry_id("alpha", "S1")],
            &by_id(&[tab("t1", "alpha", S::Terminal)], [("S1", vec![4242])].into_iter().collect(), true),
        );
        assert_eq!(plan[0].action, A::SessionLive);
        assert!(plan[0].close_tab_id.is_none());
    }

    #[test]
    fn restores_normally_once_no_process_holds_the_session() {
        let plan = plan_restore(&[m_entry_id("alpha", "S1")], &by_id(&[tab("t1", "alpha", S::Terminal)], HashMap::new(), true));
        assert_eq!(plan[0].action, A::Attach);
    }

    #[test]
    fn works_unchanged_for_a_backend_with_no_process_table() {
        let mut d = by_id(&[], HashMap::new(), true);
        d.live_session_pids = None;
        assert_eq!(plan_restore(&[m_entry_id("alpha", "S1")], &d)[0].action, A::Spawn);
    }

    // --- suspended tabs ---

    fn suspended(e: RestoreEntry) -> RestoreEntry {
        RestoreEntry { suspended: Some(true), ..e }
    }

    #[test]
    fn leaves_a_suspended_tab_asleep_rather_than_attaching_a_resume_into_its_placeholder() {
        let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Suspended)]));
        assert_eq!(plan[0].action, A::Suspended);
        assert_eq!(plan[0].tab_id, s("t1"));
        assert!(plan[0].session_id.is_none());
    }

    #[test]
    fn never_spawns_a_second_copy_of_a_suspended_tab_for_a_repeated_entry() {
        let plan = plan_restore(
            &[m_entry("alpha"), m_entry("alpha")],
            &deps_with(&[tab("t1", "alpha", S::Suspended)], Opts { create_missing: true, ..Default::default() }),
        );
        assert_eq!(actions(&plan), vec![A::Suspended, A::Suspended]);
    }

    #[test]
    fn marks_spawn_attach_and_recreate_as_suspended_when_the_entry_asks_for_it() {
        let plan = plan_restore(
            &[suspended(m_entry("spawned")), suspended(m_entry("attached")), suspended(m_entry("rebuilt"))],
            &deps_with(
                &[tab("t1", "attached", S::Terminal), tab("t2", "rebuilt", S::Unreadable).empty(true).live(false)],
                Opts { create_missing: true, ..Default::default() },
            ),
        );
        let got: Vec<_> = plan.iter().map(|p| (p.action, p.suspended)).collect();
        assert_eq!(got, vec![(A::Spawn, Some(true)), (A::Attach, Some(true)), (A::Recreate, Some(true))]);
    }

    #[test]
    fn does_not_suspend_an_entry_with_no_session() {
        let plan = plan_restore(
            &[suspended(m_entry("fresh"))],
            &deps_with(&[], Opts { create_missing: true, sessionless: vec!["fresh"], ..Default::default() }),
        );
        assert_eq!(plan[0].action, A::Spawn);
        assert!(plan[0].suspended.is_none());
    }

    #[test]
    fn brings_a_registered_suspended_session_back_asleep_even_when_the_entry_does_not_say_so() {
        let mut d = deps(&[tab("t1", "alpha", S::Unreadable).empty(true).live(false)]);
        d.registered_suspended = Some(Box::new(|id| id == "sess-alpha"));
        let plan = plan_restore(&[m_entry("alpha")], &d);
        assert_eq!(plan[0].action, A::Recreate);
        assert_eq!(plan[0].suspended, Some(true));
    }

    #[test]
    fn recreates_a_tab_whose_process_is_known_dead_even_when_its_screen_still_reads_as_a_shell() {
        let plan = plan_restore(&[m_entry("alpha")], &deps(&[tab("t1", "alpha", S::Terminal).live(false)]));
        assert_eq!(plan[0].action, A::Recreate);
        assert_eq!(plan[0].close_tab_id, s("t1"));
    }

    #[test]
    fn leaves_an_already_running_tab_running_even_under_suspended() {
        let plan = plan_restore(&[suspended(m_entry("alpha"))], &deps(&[tab("t1", "alpha", S::Idle)]));
        assert_eq!(plan[0].action, A::AlreadyRunning);
    }

    #[test]
    fn codex_missing_rollouts_never_turn_into_fresh_spawns() {
        let e = RestoreEntry {
            name: "cx".into(),
            dir: s("/scratch"),
            session_id: s("missing"),
            engine: Some(Engine::Codex),
            ..Default::default()
        };
        let plan = plan_restore(&[e], &deps_with(&[], Opts { create_missing: true, sessionless: vec!["cx"], ..Default::default() }));
        assert_eq!(plan[0].action, A::NoSession);
    }

    #[test]
    fn codex_suspended_manifest_entries_preserve_the_engine_through_planning() {
        let e = RestoreEntry {
            name: "cx".into(),
            dir: s("/scratch"),
            session_id: s("id"),
            engine: Some(Engine::Codex),
            suspended: Some(true),
            ..Default::default()
        };
        let plan = plan_restore(&[e], &deps_with(&[], Opts { create_missing: true, ..Default::default() }));
        assert_eq!(plan[0].action, A::Spawn);
        assert_eq!(plan[0].suspended, Some(true));
        assert_eq!(plan[0].entry.engine, Some(Engine::Codex));
    }

    #[test]
    fn a_recorded_null_colour_survives_a_json_round_trip() {
        let e: RestoreEntry = serde_json::from_str(r#"{"name":"a","color":null}"#).unwrap();
        assert_eq!(e.color, Some(None));
        assert_eq!(serde_json::to_string(&e).unwrap(), r#"{"name":"a","color":null}"#);
        let e: RestoreEntry = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        assert_eq!(e.color, None);
    }
}
