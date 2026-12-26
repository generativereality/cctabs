//! Dead tabs in a fleet about to be restarted.
//!
//! A tab whose program has ended reports no folder and no process, so the fleet save could not say what to restore in
//! it and refused the whole restart. One dead tab among 81 held up a Tabby restart (26 Dec 2026). Its name is still
//! known, and so is the newest conversation of that name: the same lookup a plain `cctabs restore` makes.

use std::collections::{HashMap, HashSet};

use crate::core::session::TabSession;
use crate::core::session_lookup::SessionLookup;
use crate::core::session_rows::{SessionRow, SessionSource};

/// What becomes of a dead tab in the save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeadFate {
    /// Saved with the newest conversation of its name.
    Rebuilt { session_id: String, dir: String },
    /// That conversation is open in another tab (named when known), so this one is a leftover.
    OpenElsewhere { session_id: String, tab: Option<String> },
    /// The folder its conversation ran in no longer exists.
    FolderGone { session_id: String, dir: String },
    /// No conversation has its name.
    NoConversation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadTab {
    pub name: String,
    pub fate: DeadFate,
}

impl DeadTab {
    pub fn describe(&self) -> String {
        let short = |id: &str| id.chars().take(8).collect::<String>();
        let what = match &self.fate {
            DeadFate::Rebuilt { session_id, dir } => {
                format!("comes back with the newest conversation of its name, {}… ({dir})", short(session_id))
            }
            DeadFate::OpenElsewhere { session_id, tab: Some(tab) } => {
                format!("not brought back, because its conversation {}… is open in \"{tab}\"", short(session_id))
            }
            DeadFate::OpenElsewhere { session_id, tab: None } => {
                format!("not brought back, because its conversation {}… is running outside these tabs", short(session_id))
            }
            DeadFate::FolderGone { session_id, dir } => format!(
                "not brought back, because its folder {dir} is gone. The conversation is still on disk: `claude --resume {session_id}`"
            ),
            DeadFate::NoConversation => "not brought back, because no conversation has its name".into(),
        };
        format!("{}: its program has ended; {what}", self.name)
    }
}

/// Give each dead tab its conversation, or take it out. Pure: `find` is the search by name, `dir_ok` whether a session
/// can be resumed in a folder.
///
/// `dead` holds tab ids, `live` the sessions running on this computer. A conversation is never given to two tabs, nor
/// to a dead tab while it runs anywhere: that would put two Claudes on one transcript.
pub fn adopt_dead_tabs(
    rows: Vec<SessionRow>,
    dead: &HashSet<String>,
    live: &HashMap<String, Vec<u32>>,
    find: &mut dyn FnMut(&str) -> Option<TabSession>,
    dir_ok: &dyn Fn(&str) -> bool,
) -> (Vec<SessionRow>, Vec<DeadTab>) {
    let is_dead = |r: &SessionRow| dead.contains(&r.tab_id) && r.session_id.is_none();
    let mut open_in: HashMap<String, String> = rows
        .iter()
        .filter(|r| !is_dead(r))
        .filter_map(|r| Some((r.session_id.clone()?, r.name.clone())))
        .collect();
    let mut kept = Vec::with_capacity(rows.len());
    let mut report = Vec::new();
    for mut row in rows {
        if !is_dead(&row) {
            kept.push(row);
            continue;
        }
        let fate = match find(&row.name) {
            None => DeadFate::NoConversation,
            Some(s) if open_in.contains_key(&s.id) || live.contains_key(&s.id) => {
                DeadFate::OpenElsewhere { tab: open_in.get(&s.id).cloned(), session_id: s.id }
            }
            Some(s) if !dir_ok(&s.dir) => DeadFate::FolderGone { session_id: s.id, dir: s.dir },
            Some(s) => {
                open_in.insert(s.id.clone(), row.name.clone());
                row.session_id = Some(s.id.clone());
                row.session_lookup = SessionLookup::Found;
                row.session_source = Some(SessionSource::Transcript);
                row.cwd = s.dir.clone();
                row.backend = s.origin.backend;
                row.config_dir = s.origin.config_dir;
                DeadFate::Rebuilt { session_id: s.id, dir: s.dir }
            }
        };
        let back = matches!(fate, DeadFate::Rebuilt { .. });
        report.push(DeadTab { name: row.name.clone(), fate });
        if back {
            kept.push(row);
        }
    }
    (kept, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config_dirs::SessionOrigin;

    fn row(tab: &str, name: &str, session: Option<&str>) -> SessionRow {
        let mut r = SessionRow::new(&format!("b-{tab}"), tab, name, "", "gone", SessionLookup::NoCwd);
        r.session_id = session.map(str::to_string);
        r
    }
    fn ids(v: &[&str]) -> HashSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn session(id: &str, dir: &str) -> Option<TabSession> {
        Some(TabSession {
            id: id.into(),
            dir: dir.into(),
            origin: SessionOrigin { backend: Some("work".into()), config_dir: Some("/cfg".into()) },
        })
    }
    fn adopt(rows: Vec<SessionRow>, dead: &[&str], live: &[&str], found: &[(&str, &str, &str)]) -> (Vec<SessionRow>, Vec<DeadTab>) {
        let live = live.iter().map(|s| (s.to_string(), vec![7])).collect();
        adopt_dead_tabs(
            rows,
            &ids(dead),
            &live,
            &mut |n| found.iter().find(|f| f.0 == n).and_then(|f| session(f.1, f.2)),
            &|d| d != "/gone",
        )
    }
    fn names(rows: &[SessionRow]) -> Vec<&str> {
        rows.iter().map(|r| r.name.as_str()).collect()
    }

    #[test]
    fn a_dead_tab_gets_the_conversation_of_its_name_and_the_account_it_is_on() {
        let (rows, dead) = adopt(vec![row("1", "live", Some("s1")), row("2", "herder", None)], &["2"], &[], &[("herder", "s2", "/w/herder")]);
        assert_eq!(names(&rows), ["live", "herder"]);
        let r = &rows[1];
        assert_eq!((r.session_id.as_deref(), r.cwd.as_str()), (Some("s2"), "/w/herder"));
        assert_eq!((r.backend.as_deref(), r.config_dir.as_deref()), (Some("work"), Some("/cfg")));
        assert_eq!(dead[0].fate, DeadFate::Rebuilt { session_id: "s2".into(), dir: "/w/herder".into() });
    }

    #[test]
    fn a_leftover_of_an_open_conversation_is_left_out() {
        // Open in another tab, whatever that tab is called; and running where no tab here shows it.
        let found = [("old-name", "s1", "/w"), ("studio", "s9", "/w")];
        let (rows, dead) =
            adopt(vec![row("1", "old-name", None), row("2", "new-name", Some("s1")), row("3", "studio", None)], &["1", "3"], &["s9"], &found);
        assert_eq!(names(&rows), ["new-name"]);
        assert_eq!(dead[0].fate, DeadFate::OpenElsewhere { session_id: "s1".into(), tab: Some("new-name".into()) });
        assert_eq!(dead[1].fate, DeadFate::OpenElsewhere { session_id: "s9".into(), tab: None });
    }

    #[test]
    fn two_dead_tabs_of_one_name_come_back_as_one() {
        let (rows, dead) = adopt(vec![row("1", "twin", None), row("2", "twin", None)], &["1", "2"], &[], &[("twin", "s1", "/w")]);
        assert_eq!(rows.iter().map(|r| r.tab_id.as_str()).collect::<Vec<_>>(), ["1"]);
        assert_eq!(dead[1].fate, DeadFate::OpenElsewhere { session_id: "s1".into(), tab: Some("twin".into()) });
    }

    #[test]
    fn a_dead_tab_without_a_conversation_or_a_folder_does_not_hold_up_the_rest() {
        let (rows, dead) = adopt(vec![row("1", "empty", None), row("2", "moved", None)], &["1", "2"], &[], &[("moved", "s2", "/gone")]);
        assert!(rows.is_empty());
        assert_eq!(dead[0].fate, DeadFate::NoConversation);
        assert_eq!(dead[1].fate, DeadFate::FolderGone { session_id: "s2".into(), dir: "/gone".into() });
        assert!(dead[1].describe().contains("claude --resume s2"));
    }

    #[test]
    fn a_tab_not_known_to_be_dead_is_left_as_it_was() {
        let before = vec![row("1", "ssh", None), row("2", "asleep", Some("s2"))];
        let (rows, dead) = adopt(before.clone(), &["2"], &[], &[("ssh", "s1", "/w"), ("asleep", "s3", "/w")]);
        assert_eq!(rows, before);
        assert!(dead.is_empty());
    }
}
