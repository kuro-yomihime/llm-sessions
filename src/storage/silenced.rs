//! Warnings the user has seen and chosen to ignore.
//!
//! A warning is a line a person reads: a status-bar count in the TUI, a
//! `llm-sessions: …` line on stderr. Some are permanent facts about a setup
//! (an old peer that cannot report processes) and repeating them on every run
//! buries the new ones. Each entry silences every warning containing it, so
//! `ar-2: federation protocol unavailable` covers all of that host's
//! complaints of that kind while other hosts still speak.
//!
//! Silencing is presentation only: machine output (`federation list`, the
//! API's `failures`) still carries every message, because the observer that
//! silenced a warning is not the one reading it there. `doctor` is
//! unaffected too — it is where one goes to see everything.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Silenced {
    #[serde(default)]
    pub silenced: Vec<String>,
}

impl Silenced {
    /// A user-authored setting, so it lives beside `hosts.json`.
    pub fn default_path(home: &Path) -> PathBuf {
        crate::config_home(home).join("llm-sessions/warnings.json")
    }

    /// Absent file silences nothing; an unreadable one silences nothing and
    /// says so, exactly like `hosts.json`.
    pub fn load(home: &Path) -> (Self, Option<String>) {
        Self::load_at(&Self::default_path(home))
    }

    pub(crate) fn load_at(path: &Path) -> (Self, Option<String>) {
        Self::parse(&read_at(path))
    }

    /// Entries are trimmed and blank ones dropped, so a hand-edited
    /// `" ar-2: "` matches, and is removed by, the same text the CLI takes.
    fn parse(read: &Read) -> (Self, Option<String>) {
        let text = match read {
            Ok(Some(text)) => text,
            Ok(None) => return (Self::default(), None),
            Err(failure) => return (Self::default(), Some(failure.clone())),
        };
        match serde_json::from_str::<Self>(text) {
            Ok(mut silenced) => {
                silenced.silenced.retain_mut(|entry| {
                    let trimmed = entry.trim();
                    if trimmed.len() != entry.len() {
                        *entry = trimmed.to_owned();
                    }
                    !entry.is_empty()
                });
                (silenced, None)
            }
            Err(e) => (Self::default(), Some(format!("warnings.json: {e}"))),
        }
    }

    pub fn save(&self, home: &Path) -> crate::Result<()> {
        self.save_at(&Self::default_path(home))
    }

    pub(crate) fn save_at(&self, path: &Path) -> crate::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(crate::Error::Json)?;
        super::write_atomic(path, (text + "\n").as_bytes())
    }

    /// Whether `message` contains any entry. Blank entries are ignored: an
    /// empty string is a substring of everything and would silence all.
    pub fn covers(&self, message: &str) -> bool {
        self.silenced
            .iter()
            .any(|entry| !entry.trim().is_empty() && message.contains(entry.as_str()))
    }

    /// Drop every covered message, keeping the rest in order.
    pub fn retain(&self, messages: &mut Vec<String>) {
        if !self.silenced.is_empty() {
            messages.retain(|message| !self.covers(message));
        }
    }

    /// Add an entry, trimmed like loaded ones; `false` when it is blank (it
    /// would cover everything, see [`Self::covers`]) or already present.
    pub fn add(&mut self, entry: &str) -> bool {
        let entry = entry.trim();
        if entry.is_empty() || self.silenced.iter().any(|known| known == entry) {
            return false;
        }
        self.silenced.push(entry.to_owned());
        true
    }

    /// Remove an entry, compared trimmed; `false` when it was not present.
    pub fn remove(&mut self, entry: &str) -> bool {
        let entry = entry.trim();
        let before = self.silenced.len();
        self.silenced.retain(|known| known != entry);
        self.silenced.len() != before
    }
}

/// The file's text, `None` when absent, or the read failure as a warning.
type Read = Result<Option<String>, String>;

fn read_at(path: &Path) -> Read {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("warnings.json: {e}")),
    }
}

/// `warnings.json` for a long-running reader (`serve`), reparsed only when
/// its contents change. The file is a few lines, so comparing the text each
/// tick is cheap and, unlike mtime and length, misses no edit.
#[derive(Debug, Default)]
pub struct Watched {
    pub current: Silenced,
    /// What the last [`Self::refresh`] read; `None` before the first call.
    last: Option<Read>,
}

impl Watched {
    /// Reload if the file changed since the last call; returns the load
    /// failure only on the call that first saw it.
    pub fn refresh(&mut self, path: &Path) -> Option<String> {
        let read = read_at(path);
        if self.last.as_ref() == Some(&read) {
            return None;
        }
        let (current, failure) = Silenced::parse(&read);
        self.current = current;
        self.last = Some(read);
        failure
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_silences_every_warning_containing_it_and_nothing_else() {
        let silenced = Silenced {
            silenced: vec!["ar-2: federation protocol unavailable".into(), "  ".into()],
        };
        let mut messages = vec![
            "ar-2: federation protocol unavailable: cannot query local-only processes".into(),
            "ar-2: unreachable: ssh exited 255".into(),
            "ar-3: federation protocol unavailable: cannot query local-only processes".into(),
        ];
        silenced.retain(&mut messages);
        assert_eq!(
            messages,
            [
                "ar-2: unreachable: ssh exited 255",
                "ar-3: federation protocol unavailable: cannot query local-only processes",
            ],
            "a blank entry must not silence everything"
        );
    }

    #[test]
    fn a_saved_list_loads_back_and_a_broken_file_silences_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/warnings.json");
        assert_eq!(Silenced::load_at(&path), (Silenced::default(), None));

        let mut silenced = Silenced::default();
        assert!(silenced.add("ar-2: federation"));
        assert!(!silenced.add("ar-2: federation"));
        silenced.save_at(&path).unwrap();
        assert_eq!(Silenced::load_at(&path), (silenced.clone(), None));
        assert!(silenced.remove("ar-2: federation"));
        assert!(!silenced.remove("ar-2: federation"));

        std::fs::write(&path, "{").unwrap();
        let (loaded, failure) = Silenced::load_at(&path);
        assert_eq!(loaded, Silenced::default());
        assert!(failure.unwrap().starts_with("warnings.json: "));
    }

    #[test]
    fn a_blank_entry_is_never_added() {
        let mut silenced = Silenced::default();
        assert!(!silenced.add("  "));
        assert!(silenced.silenced.is_empty());
    }

    #[test]
    fn a_watched_file_reloads_on_change_and_reports_a_break_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("warnings.json");
        let mut watched = Watched::default();
        assert_eq!(watched.refresh(&path), None);

        let mut silenced = Silenced::default();
        silenced.add("ar-2: ");
        silenced.save_at(&path).unwrap();
        assert_eq!(watched.refresh(&path), None);
        assert_eq!(watched.current, silenced);

        std::fs::write(&path, "{").unwrap();
        assert!(watched.refresh(&path).is_some());
        assert_eq!(watched.current, Silenced::default());
        assert_eq!(
            watched.refresh(&path),
            None,
            "an unchanged break is not re-reported"
        );
    }

    /// Same length, written within one mtime tick: a stat-based check
    /// would have missed it.
    #[test]
    fn a_watched_file_sees_a_same_length_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("warnings.json");
        let mut watched = Watched::default();
        std::fs::write(&path, r#"{"silenced":["ar-2"]}"#).unwrap();
        assert_eq!(watched.refresh(&path), None);
        std::fs::write(&path, r#"{"silenced":["ar-3"]}"#).unwrap();
        assert_eq!(watched.refresh(&path), None);
        assert_eq!(watched.current.silenced, ["ar-3"]);
    }

    #[test]
    fn a_hand_edited_entry_is_trimmed_so_the_cli_text_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("warnings.json");
        std::fs::write(&path, r#"{ "silenced": ["  ar-2: federation ", "   "] }"#).unwrap();
        let (mut silenced, failure) = Silenced::load_at(&path);
        assert_eq!(failure, None);
        assert_eq!(silenced.silenced, ["ar-2: federation"]);
        assert!(silenced.remove("ar-2: federation"));
    }
}
