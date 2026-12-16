//! Antigravity CLI 1.5: summary index plus one `SQLite` trajectory per cascade.
//! ACP uses a different application directory even under the same Gemini home.

mod steps;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result, sql};
use crate::model::{Locator, SessionSummary, SourceId, Transcript};
use crate::source::{Source, clean_title, cursor::file_uri_path, file_locator, parse_rfc3339};
use crate::storage::sqlite;

const SUMMARIES: &str = "conversation_summaries.db";
const PROVIDERS: &str = ".t3/userdata/providers/antigravity";
const NATIVE: &str = ".gemini/antigravity-cli";

#[derive(Deserialize)]
struct Settings {
    #[serde(rename = "providerInstances")]
    instances: HashMap<String, Provider>,
}

#[derive(Deserialize)]
struct Provider {
    driver: Option<String>,
}

#[derive(Debug)]
pub struct Agy {
    home: PathBuf,
}

struct Store {
    root: PathBuf,
    profile: Option<String>,
}

fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

impl Store {
    fn key(&self, id: &str) -> String {
        self.profile
            .as_ref()
            .map_or_else(|| id.to_owned(), |digest| format!("{id}@{digest}"))
    }

    fn body(&self, id: &str) -> PathBuf {
        self.root.join("conversations").join(format!("{id}.db"))
    }

    fn list(&self, label: Option<&str>, out: &mut Vec<SessionSummary>) -> Result<()> {
        let db = self.root.join(SUMMARIES);
        if !db.is_file() {
            return Ok(());
        }
        let (conn, _) = sqlite::open(&db)?;
        let mut stmt = conn.prepare("SELECT conversation_id,title,workspace_uris,last_modified_time,parent_conversation_id,nesting_depth FROM conversation_summaries").map_err(sql(&db))?;
        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                let mut stamp: String = row.get(3)?;
                if stamp.as_bytes().get(10) == Some(&b' ') {
                    stamp.replace_range(10..11, "T");
                }
                let Some(updated) = parse_rfc3339(&stamp) else {
                    return Ok(None);
                };
                if !uuid(&id) {
                    return Ok(None);
                }
                let uris: String = row.get(2)?;
                let recorded_cwd = serde_json::from_str::<Vec<String>>(&uris)
                    .ok()
                    .and_then(|uris| file_uri_path(uris.first()?));
                let parent: String = row.get(4)?;
                let title = clean_title(&row.get::<_, String>(1)?);
                let title = match label {
                    Some(name) => Some(format!("[{name}] {}", title.as_deref().unwrap_or(&id))),
                    None => title,
                };
                Ok(Some(SessionSummary {
                    recorded_cwd,
                    title,
                    subagent: !parent.is_empty() || row.get::<_, i64>(5)? != 0,
                    parent: uuid(&parent).then(|| self.key(&parent)),
                    ..SessionSummary::new(
                        self.key(&id),
                        SourceId::Agy,
                        updated,
                        Locator::File {
                            path: self.body(&id),
                        },
                    )
                }))
            })
            .map_err(sql(&db))?;
        for row in rows {
            out.extend(row.map_err(sql(&db))?);
        }
        Ok(())
    }
}

impl Agy {
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.to_owned(),
        }
    }

    fn stores(&self) -> Vec<Store> {
        let mut stores = vec![Store {
            root: self.home.join(NATIVE),
            profile: None,
        }];
        if let Ok(entries) = std::fs::read_dir(self.home.join(PROVIDERS)) {
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name.len() == 64
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    && entry.file_type().is_ok_and(|t| t.is_dir())
                {
                    stores.push(Store {
                        root: entry.path().join("antigravity-acp"),
                        profile: Some(name),
                    });
                }
            }
        }
        stores
    }

    // Only the native CLI can use --conversation. ACP's --app-data-dir
    // is not a top-level flag, and GEMINI_HOME alone does not select it.
    fn command(&self, id: &str) -> Option<Vec<String>> {
        if !uuid(id) || !self.home.is_absolute() {
            return None;
        }
        let root = self.home.join(NATIVE);
        let db = root.join("conversations").join(format!("{id}.db"));
        if db.canonicalize().ok()? != db || !matches!(trajectory(&db, id), Ok((_, false))) {
            return None;
        }
        let (conn, false) = sqlite::open(&root.join(SUMMARIES)).ok()? else {
            return None;
        };
        conn.query_row("SELECT 1 FROM conversation_summaries WHERE conversation_id=?1 AND parent_conversation_id='' AND nesting_depth=0 AND not_fully_idle=0 AND killed=0 AND status='CASCADE_RUN_STATUS_IDLE' AND app_data_dir='antigravity-cli'", [id], |_| Ok(())).ok()?;
        Some(vec![
            "env".into(),
            "-u".into(),
            "GEMINI_HOME".into(),
            format!("HOME={}", self.home.to_str()?),
            "agy".into(),
            format!("--conversation={id}"),
        ])
    }
}

fn trajectory(db: &Path, id: &str) -> Result<(rusqlite::Connection, bool)> {
    let (conn, stale) = sqlite::open(db)?;
    let matches: bool = conn
        .query_row(
            "SELECT count(*)=1 AND count(*) FILTER (WHERE cascade_id=?1)=1 FROM trajectory_meta",
            [id],
            |row| row.get(0),
        )
        .map_err(sql(db))?;
    if !matches {
        return Err(Error::MissingRow {
            db: db.to_owned(),
            id: id.to_owned(),
        });
    }
    Ok((conn, stale))
}

impl Source for Agy {
    fn remote_layout(&self) -> crate::source::RemoteLayout {
        // Shell-only peers can list the native index. Opening a separate
        // trajectory DB requires a peer that understands the protobuf format.
        crate::source::RemoteLayout {
            files: &[],
            sql: Some((
                ".gemini/antigravity-cli/conversation_summaries.db",
                &[
                    "SELECT conversation_id AS id, title, replace(last_modified_time,' ','T') AS updated_at, \
                 CASE WHEN json_valid(workspace_uris) THEN json_extract(workspace_uris,'$[0]') END AS workspace_uri, \
                 nullif(parent_conversation_id,'') AS parent, nesting_depth FROM conversation_summaries",
                ],
            )),
        }
    }
    fn id(&self) -> SourceId {
        SourceId::Agy
    }
    fn roots(&self) -> Vec<PathBuf> {
        self.stores()
            .into_iter()
            .map(|s| s.root.join(SUMMARIES))
            .collect()
    }

    fn list(&self) -> Result<Vec<SessionSummary>> {
        let stores = self.stores();
        let mut labels = HashMap::new();
        if stores.len() > 1
            && let Ok(file) = std::fs::File::open(self.home.join(".t3/userdata/settings.json"))
            && let Ok(settings) = serde_json::from_reader::<_, Settings>(file)
        {
            for (name, provider) in settings.instances {
                if provider.driver.as_deref() == Some("antigravity") {
                    labels.insert(format!("{:x}", Sha256::digest(name.as_bytes())), name);
                }
            }
        }
        let mut rows = Vec::new();
        for store in stores {
            let label = store
                .profile
                .as_ref()
                .map(|digest| labels.get(digest).map_or(&digest[..12], String::as_str));
            store.list(label, &mut rows)?;
        }
        Ok(rows)
    }

    fn open(&self, locator: &Locator) -> Result<Transcript> {
        let db = file_locator(self.id(), locator)?;
        let id = db.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let Some(store) = self
            .stores()
            .into_iter()
            .find(|store| uuid(id) && store.body(id) == db)
        else {
            return Err(Error::MissingRow {
                db: db.to_owned(),
                id: id.to_owned(),
            });
        };
        let (conn, _) = trajectory(db, id)?;
        let mut transcript = Transcript::new(store.key(id), self.id());
        steps::read(&conn, &mut transcript).map_err(sql(db))?;
        Ok(transcript)
    }

    fn resume_command(&self, id: &str) -> Option<Vec<String>> {
        self.command(id)
    }
    fn insert_command(&self, id: &str, message: &str) -> Option<Vec<String>> {
        let mut argv = self.command(id)?;
        argv.push("--disable-slash-commands".into());
        argv.push(format!("--print={message}"));
        Some(argv)
    }
}
