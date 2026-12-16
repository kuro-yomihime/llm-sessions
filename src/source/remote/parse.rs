//! The shell transport's records, turned back into rows: framing, bounded
//! heads, sqlite3 JSON and the base64 that carries them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;
use time::OffsetDateTime;

use crate::model::{LiveOwner, Liveness, Locator, PathTrust, SessionSummary, SourceId, Usage};
use crate::runtime::tmux::Pane;
use crate::source;

/// A file the shell transport found, before its head arrived.
#[derive(Debug)]
struct FileRow {
    source: SourceId,
    updated: OffsetDateTime,
    size: u64,
    /// The path relative to the home as the source's layout names it, which
    /// the physical path need not (a store directory reached by a symlink).
    logical: String,
    head: Option<Vec<u8>>,
}

/// What one directory's `OpenClaw` index says of the transcripts in it:
/// the subagents' session ids, or `None` for an index that arrived
/// unreadable — too large to ship, cut short, not JSON.
type ChildIndex = Option<HashSet<String>>;

/// Turn the shell transport's records into rows.
///
/// Framing is one record per line:
/// `F\t<agent>\t<path>\t<mtime>\t<size>\t<logical path>`,
/// `H\t<path>\t<base64 head>`, `S\t<agent>\t<base64 sqlite3 json>`,
/// `X\t<agent>\t<index path>\t<base64 index>`. Anything
/// else is ignored rather than reported: a host may print a warning of its
/// own, and a warning must not cost the whole listing.
pub fn parse_shell_listing(
    raw: &str,
    host: &str,
    dbs: &HashMap<SourceId, PathBuf>,
) -> Vec<SessionSummary> {
    let mut files: HashMap<String, FileRow> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut sessions: Vec<SessionSummary> = Vec::new();
    let mut indexes: HashMap<PathBuf, ChildIndex> = HashMap::new();

    for line in raw.lines() {
        let mut fields = line.split('\t');
        match fields.next() {
            Some("F") => {
                let (Some(agent), Some(path), Some(stamp), Some(size), Some(logical)) = (
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                ) else {
                    continue;
                };
                let Some(source) = SourceId::parse(agent) else {
                    continue;
                };
                let Some(updated) = stamp.parse::<f64>().ok().and_then(from_unix_float) else {
                    continue;
                };
                // `find`'s `*` crosses directory separators, so two globs of
                // one source can match the same deep file; a transcript is
                // one row no matter how many patterns saw it.
                if files.contains_key(path) {
                    continue;
                }
                order.push(path.to_owned());
                files.insert(
                    path.to_owned(),
                    FileRow {
                        source,
                        updated,
                        size: size.parse().unwrap_or(0),
                        logical: logical.to_owned(),
                        head: None,
                    },
                );
            }
            Some("H") => {
                let (Some(path), Some(encoded)) = (fields.next(), fields.next()) else {
                    continue;
                };
                if let Some(row) = files.get_mut(path) {
                    row.head = decode_base64(encoded);
                }
            }
            Some("X") => {
                let (Some(agent), Some(path), Some(encoded)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                let Some(dir) = Path::new(path).parent() else {
                    continue;
                };
                if SourceId::parse(agent) == Some(SourceId::OpenClaw) {
                    let children =
                        decode_base64(encoded).and_then(|raw| source::openclaw::subagent_ids(&raw));
                    indexes.insert(dir.to_path_buf(), children);
                }
            }
            Some("S") => {
                let (Some(agent), Some(encoded)) = (fields.next(), fields.next()) else {
                    continue;
                };
                let (Some(source), Some(decoded)) =
                    (SourceId::parse(agent), decode_base64(encoded))
                else {
                    continue;
                };
                let Ok(rows) = serde_json::from_slice::<Vec<Value>>(&decoded) else {
                    continue;
                };
                let db = dbs.get(&source);
                for row in &rows {
                    if let Some(summary) = summary_from_sql(source, host, db, row) {
                        sessions.push(summary);
                    }
                }
            }
            _ => {}
        }
    }

    for path in order {
        let Some(row) = files.get(&path) else {
            continue;
        };
        if let Some(summary) = summary_from_head(row, host, &path, &indexes) {
            sessions.push(summary);
        }
    }
    sessions
}

/// One `P` record: a process holding a transcript open, with the tmux pane
/// its ancestry resolved to (`0` when it runs outside tmux).
#[derive(Debug)]
pub(super) struct OwnerClaim {
    pub(super) pid: u32,
    pub(super) pane_pid: u32,
    pub(super) path: PathBuf,
}

/// The `T` (pane) and `P` (process claim) records of one host's live-owner
/// inventory, framed exactly like the listing's own records so both can
/// share one `sh -s` channel — or none at all, on a host with nothing
/// running.
#[derive(Debug, Default)]
pub(super) struct OwnerInventory {
    pub(super) panes: HashMap<u32, Pane>,
    pub(super) claims: Vec<OwnerClaim>,
}

/// Turn the inventory records into panes and claims. Malformed lines are
/// skipped, never fatal, for the same reason as the listing: a host may
/// print anything it likes around our records.
pub(super) fn parse_owner_inventory(raw: &str) -> OwnerInventory {
    let mut inventory = OwnerInventory::default();
    for line in raw.lines() {
        let mut fields = line.split('\t');
        match fields.next() {
            Some("T") => {
                let (Some(session), Some(window), Some(pane), Some(pid), Some(command)) = (
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                ) else {
                    continue;
                };
                let Ok(pid) = pid.parse() else {
                    continue;
                };
                // A path may legitimately contain a tab, so it takes the
                // remainder — same rule as the local pane parser.
                let path = fields.collect::<Vec<_>>().join("\t");
                inventory.panes.insert(
                    pid,
                    Pane {
                        address: format!("{session}:{window}.{pane}"),
                        session: session.to_owned(),
                        window: window.to_owned(),
                        pid,
                        command: command.to_owned(),
                        path: PathBuf::from(path),
                    },
                );
            }
            Some("P") => {
                let (Some(pid), Some(pane_pid)) = (fields.next(), fields.next()) else {
                    continue;
                };
                let (Ok(pid), Ok(pane_pid)) = (pid.parse(), pane_pid.parse()) else {
                    continue;
                };
                let path = fields.collect::<Vec<_>>().join("\t");
                if path.is_empty() {
                    continue;
                }
                inventory.claims.push(OwnerClaim {
                    pid,
                    pane_pid,
                    path: PathBuf::from(path),
                });
            }
            _ => {}
        }
    }
    inventory
}

/// Attach owners to `origin`'s own OMP rows: an exact fd↔file join, so the
/// association is the session file itself, never a cwd. A claim whose pane
/// is unknown still marks the row live — that much is exact — but states no
/// owner, and rows another origin forwarded through this host are never
/// touched: this host's `/proc` says nothing about them.
pub(super) fn apply_owners(sessions: &mut [SessionSummary], owners: &OwnerInventory, origin: &str) {
    let mut by_path: HashMap<&Path, &OwnerClaim> = HashMap::new();
    for claim in &owners.claims {
        by_path.entry(claim.path.as_path()).or_insert(claim);
    }
    for session in sessions {
        if session.live_owner.is_some()
            || session.origin_id.as_deref() != Some(origin)
            || session.source != SourceId::Omp
        {
            continue;
        }
        let Locator::File { path } = &session.locator else {
            continue;
        };
        let Some(claim) = by_path.get(path.as_path()) else {
            continue;
        };
        session.liveness = Liveness::Live { pid: claim.pid };
        if let Some(pane) = owners.panes.get(&claim.pane_pid) {
            session.live_owner = Some(LiveOwner {
                pid: claim.pid,
                pane: pane.clone(),
            });
        }
    }
}

/// The records of a remote open: `R\t<name>\t<base64 sqlite3 json>`, one
/// per named query. An empty payload (no rows, or a failed query) is an
/// empty list; unframed lines are ignored as in the listing.
pub(super) fn parse_open_rows(raw: &str) -> HashMap<String, Vec<Value>> {
    let mut rows = HashMap::new();
    for line in raw.lines() {
        let mut fields = line.split('\t');
        let (Some("R"), Some(name), Some(encoded)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let parsed = decode_base64(encoded)
            .filter(|decoded| !decoded.is_empty())
            .and_then(|decoded| serde_json::from_slice::<Vec<Value>>(&decoded).ok())
            .unwrap_or_default();
        rows.insert(name.to_owned(), parsed);
    }
    rows
}

/// One row of a remote store's eleven-column listing.
fn summary_from_sql(
    source: SourceId,
    host: &str,
    db: Option<&PathBuf>,
    row: &Value,
) -> Option<SessionSummary> {
    let id = row.get("id")?.as_str()?.to_owned();
    // Most stores report an epoch; Copilot's `sessions` table keeps RFC 3339
    // text in `updated_at`/`created_at` and calls its title `summary`.
    let updated = number(row.get("updated_epoch"))
        .and_then(from_unix_float)
        .or_else(|| rfc3339(row.get("updated_at")))?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "float-to-int `as` saturates: fractions truncate, negatives and NaN were clamped to 0 above, and huge counts pin to u64::MAX"
    )]
    let (input, output) = (
        number(row.get("input")).unwrap_or(0.0).max(0.0) as u64,
        number(row.get("output")).unwrap_or(0.0).max(0.0) as u64,
    );
    let cost = number(row.get("cost"));
    let priced = row.get("input").is_some_and(|v| !v.is_null())
        || row.get("output").is_some_and(|v| !v.is_null())
        || cost.is_some();

    Some(SessionSummary {
        id: id.clone(),
        source,
        origin_label: Some(host.to_owned()),
        origin_id: None,
        routes: Vec::new(),
        workspace: None,
        recorded_cwd: if source == SourceId::Agy {
            source::cursor::file_uri_path(
                row.get("workspace_uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
        } else {
            text(row.get("cwd")).map(PathBuf::from)
        },
        trust: PathTrust::Recorded,
        title: text(row.get("title"))
            .or_else(|| text(row.get("summary")))
            .as_deref()
            .and_then(source::clean_title),
        created: rfc3339(row.get("created_at")),
        updated,
        model: text(row.get("model")),
        branch: text(row.get("branch")),
        parent: text(row.get("parent")),
        subagent: source == SourceId::Agy
            && (row
                .get("parent")
                .and_then(Value::as_str)
                .is_some_and(|p| !p.is_empty())
                || number(row.get("nesting_depth")).unwrap_or_default() != 0.0),
        archived: number(row.get("archived")).is_some_and(|flag| flag != 0.0),
        usage: priced.then_some(Usage {
            input,
            output,
            cost: cost.unwrap_or(0.0),
        }),
        change: None,
        size_bytes: None,
        locator: Locator::Row {
            db: db.cloned().unwrap_or_default(),
            id,
        },
        // The shell transport cannot see the host's `/proc`, and an inferred
        // badge dressed as a fact is worse than no badge.
        liveness: Liveness::Stale,
        live_owner: None,
    })
}

/// One row from a bounded head.
///
/// Deliberately generic: this is the declared "less precise" mode, and it
/// does not reimplement nine schemas. It reads the few field names every
/// agent happens to agree on and leaves everything else empty.
fn summary_from_head(
    row: &FileRow,
    host: &str,
    path: &str,
    indexes: &HashMap<PathBuf, ChildIndex>,
) -> Option<SessionSummary> {
    let head = row.head.as_deref().unwrap_or_default();
    let records: Vec<Value> = source::head_records(head).collect();
    let field = |keys: &[&str]| -> Option<String> {
        for record in &records {
            for key in keys {
                if let Some(found) = record.get(*key).and_then(Value::as_str) {
                    return Some(found.to_owned());
                }
            }
        }
        // A single-document store (Gemini) is one object larger than the
        // head, so nothing parses; scan the bytes for the same keys.
        keys.iter().find_map(|key| scan_string(head, key))
    };

    let id = field(&["sessionId", "session_id", "id"]);
    let title = field(&["title", "aiTitle", "description", "label"]);
    let cwd = field(&["cwd", "working_dir", "directory"]);
    // Not a transcript at all: no complete JSON object and no field we know.
    if records.is_empty() && id.is_none() && title.is_none() && cwd.is_none() {
        return None;
    }
    // OMP keeps a subagent's transcript in the artifact directory beside its
    // parent's session file, one level below the bucket. Such a file is a
    // child even when its directory names no parse-able parent: the process
    // holding it is the parent's, so it must never inherit a route of its own.
    let (subagent, parent) = match row.source {
        SourceId::Omp if omp_artifact_child(&row.logical) => (
            true,
            Path::new(path)
                .parent()
                .and_then(source::omp::artifact_parent_id),
        ),
        SourceId::OpenClaw => (openclaw_child(indexes, path, id.as_deref()), None),
        _ => (false, None),
    };

    Some(SessionSummary {
        id: id.unwrap_or_else(|| stem(path)),
        source: row.source,
        origin_label: Some(host.to_owned()),
        origin_id: None,
        routes: Vec::new(),
        workspace: None,
        recorded_cwd: cwd.map(PathBuf::from),
        trust: PathTrust::Recorded,
        title: title.as_deref().and_then(source::clean_title),
        created: None,
        updated: row.updated,
        model: None,
        branch: None,
        parent,
        subagent,
        archived: false,
        usage: None,
        change: None,
        size_bytes: Some(row.size),
        locator: Locator::File {
            path: PathBuf::from(path),
        },
        liveness: Liveness::Stale,
        live_owner: None,
    })
}

/// Whether `logical`, an OMP transcript's home-relative layout path, lies
/// deeper than `sessions/<bucket>/<file>` — `find`'s `*` crosses `/`, so the
/// glob alone does not say.
fn omp_artifact_child(logical: &str) -> bool {
    logical
        .strip_prefix(".omp/agent/sessions/")
        .is_some_and(|below| below.split('/').filter(|part| !part.is_empty()).count() > 2)
}

/// Whether an `OpenClaw` transcript is a subagent's, by the `sessions.json`
/// beside it — the index `OpenClaw::list` reads. The index names a
/// transcript by file stem; the head's own id is checked as well. An index
/// that arrived unreadable clears nothing beside it, so every transcript
/// there is taken for a child: never a delivery target. No index at all
/// classifies nothing, exactly as natively.
fn openclaw_child(indexes: &HashMap<PathBuf, ChildIndex>, path: &str, id: Option<&str>) -> bool {
    let Some(index) = Path::new(path).parent().and_then(|dir| indexes.get(dir)) else {
        return false;
    };
    index.as_ref().is_none_or(|children| {
        children.contains(&stem(path)) || id.is_some_and(|id| children.contains(id))
    })
}

fn stem(path: &str) -> String {
    Path::new(path).file_stem().map_or_else(
        || path.to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    )
}

/// `"key": "value"` anywhere in a buffer, without requiring valid JSON.
fn scan_string(bytes: &[u8], key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let at = bytes
        .windows(needle.len())
        .position(|window| window == needle.as_bytes())?;
    let mut rest = bytes[at + needle.len()..].iter().copied();
    loop {
        match rest.next()? {
            b' ' | b'\t' | b'\n' | b'\r' | b':' => {}
            b'"' => break,
            _ => return None,
        }
    }
    let mut value = String::new();
    let mut escaped = false;
    for byte in rest {
        match byte {
            b'\\' if !escaped => escaped = true,
            b'"' if !escaped => return Some(value),
            byte => {
                escaped = false;
                value.push(byte as char);
            }
        }
    }
    None
}

fn rfc3339(value: Option<&Value>) -> Option<OffsetDateTime> {
    value?.as_str().and_then(source::parse_rfc3339)
}

fn text(value: Option<&Value>) -> Option<String> {
    value?.as_str().map(str::to_owned)
}

/// sqlite3's JSON emits numbers, but a column may also arrive as a string.
fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn from_unix_float(seconds: f64) -> Option<OffsetDateTime> {
    if !seconds.is_finite() {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "float-to-int `as` saturates; out-of-range results are rejected below"
    )]
    let nanos = (seconds * 1_000_000_000.0) as i128;
    OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()
}

pub(super) fn decode_base64(encoded: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(encoded.len() / 4 * 3);
    let mut accumulator: u32 = 0;
    let mut bits = 0;
    for byte in encoded.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "the decoded byte is the low eight bits; older bits are spent"
            )]
            out.push((accumulator >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPOCH: i64 = 1_700_000_000;

    fn listing(records: &[String]) -> Vec<SessionSummary> {
        let dbs: HashMap<SourceId, PathBuf> = [(
            SourceId::OpenCode,
            PathBuf::from("/home/x/.local/share/opencode/opencode.db"),
        )]
        .into_iter()
        .collect();
        parse_shell_listing(&records.join("\n"), "nx-1", &dbs)
    }

    fn head_records_for(head: &str, path: &str) -> Vec<String> {
        let encoded = encode_base64(head.as_bytes());
        vec![
            format!(
                "F\tomp\t{path}\t{EPOCH}.0000000\t{}\t{}",
                head.len(),
                path.strip_prefix("/home/x/").unwrap_or(path)
            ),
            format!("H\t{path}\t{encoded}"),
        ]
    }

    /// Mirror of the host-side `base64`, for fixtures only.
    fn encode_base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let mut buffer = [0u8; 3];
            buffer[..chunk.len()].copy_from_slice(chunk);
            let triple =
                (u32::from(buffer[0]) << 16) | (u32::from(buffer[1]) << 8) | u32::from(buffer[2]);
            for index in 0..4 {
                if index <= chunk.len() {
                    out.push(ALPHABET[((triple >> (18 - 6 * index)) & 0x3f) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn a_head_without_json_is_not_a_session() {
        let rows = listing(&head_records_for("not json at all", "/home/x/a.jsonl"));
        assert!(rows.is_empty(), "{rows:?}");
    }

    #[test]
    fn a_bounded_head_yields_id_title_and_cwd() {
        let head = r#"{"type":"session","id":"01a0","title":"Fix the thing","cwd":"/work/thing"}"#;
        let rows = listing(&head_records_for(head, "/home/x/.omp/a.jsonl"));

        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.id, "01a0");
        assert_eq!(row.title.as_deref(), Some("Fix the thing"));
        assert_eq!(row.recorded_cwd.as_deref(), Some(Path::new("/work/thing")));
        assert_eq!(row.origin_label.as_deref(), Some("nx-1"));
        assert_eq!(row.updated.unix_timestamp(), EPOCH);
        assert_eq!(row.source, SourceId::Omp);
    }

    #[test]
    fn a_sqlite_json_row_becomes_a_summary() {
        let json = r#"[{"id":"ses_1","title":"t","cwd":"/w","updated_epoch":1700000000,
            "model":null,"input":null,"output":null,"cost":null,"parent":null,
            "archived":1,"branch":null}]"#;
        let rows = listing(&[format!("S\topencode\t{}", encode_base64(json.as_bytes()))]);

        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert!(row.archived);
        assert_eq!(
            row.locator,
            Locator::Row {
                db: PathBuf::from("/home/x/.local/share/opencode/opencode.db"),
                id: "ses_1".into(),
            }
        );
        assert_eq!(row.usage, None, "no counted tokens is not zero tokens");
        assert_eq!(row.updated.unix_timestamp(), EPOCH);
    }

    #[test]
    fn agy_shell_listing_preserves_child_and_workspace() {
        let json = r#"[{"id":"child","workspace_uri":"file:///a%20b","parent":"main","updated_at":"2026-01-02T03:04:05+00:00"}]"#;
        let rows = listing(&[format!("S\tagy\t{}", encode_base64(json.as_bytes()))]);
        assert!(rows[0].subagent);
        assert_eq!(rows[0].recorded_cwd, Some(PathBuf::from("/a b")));
    }

    #[test]
    fn a_copilot_json_row_uses_rfc3339_and_summary() {
        let json = r#"[{"id":"0688","cwd":"/tmp","summary":" Fix it ",
            "created_at":"2023-11-14T22:13:10Z","updated_at":"2023-11-14T22:13:20Z"}]"#;
        let dbs: HashMap<SourceId, PathBuf> = [(
            SourceId::Copilot,
            PathBuf::from("/home/x/.copilot/session-store.db"),
        )]
        .into_iter()
        .collect();
        let raw = format!("S\tcopilot\t{}", encode_base64(json.as_bytes()));
        let rows = parse_shell_listing(&raw, "ar-2", &dbs);

        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.source, SourceId::Copilot);
        assert_eq!(row.title.as_deref(), Some("Fix it"));
        assert_eq!(row.recorded_cwd.as_deref(), Some(Path::new("/tmp")));
        assert_eq!(row.updated.unix_timestamp(), EPOCH);
        assert_eq!(
            row.created.map(OffsetDateTime::unix_timestamp),
            Some(EPOCH - 10)
        );
        assert_eq!(
            row.locator,
            Locator::Row {
                db: PathBuf::from("/home/x/.copilot/session-store.db"),
                id: "0688".into(),
            }
        );
    }

    fn owned_session(path: &str, origin: &str) -> SessionSummary {
        let mut session = SessionSummary::new(
            "held".into(),
            SourceId::Omp,
            OffsetDateTime::from_unix_timestamp(EPOCH).unwrap(),
            Locator::File {
                path: PathBuf::from(path),
            },
        );
        session.origin_id = Some(origin.into());
        session
    }

    #[test]
    fn owner_records_join_on_the_exact_session_file() {
        let raw = "T\twork\t0\t1\t900\tomp\t/w\
                   \nP\t42\t900\t/remote/.omp/agent/sessions/w/held.jsonl\
                   \nP\t43\t0\t/remote/.omp/agent/sessions/w/bare.jsonl";
        let inventory = parse_owner_inventory(raw);
        assert_eq!(inventory.panes.len(), 1);
        assert_eq!(inventory.claims.len(), 2);

        let mut sessions = vec![
            owned_session("/remote/.omp/agent/sessions/w/held.jsonl", "B"),
            owned_session("/remote/.omp/agent/sessions/w/bare.jsonl", "B"),
            owned_session("/remote/.omp/agent/sessions/w/other.jsonl", "B"),
        ];
        apply_owners(&mut sessions, &inventory, "B");

        assert_eq!(
            sessions[0].live_owner,
            Some(LiveOwner {
                pid: 42,
                pane: Pane {
                    address: "work:0.1".into(),
                    session: "work".into(),
                    window: "0".into(),
                    pid: 900,
                    command: "omp".into(),
                    path: PathBuf::from("/w"),
                },
            }),
            "the fd names the file, the pane names the terminal"
        );
        assert_eq!(sessions[0].liveness, Liveness::Live { pid: 42 });
        assert_eq!(
            sessions[1].liveness,
            Liveness::Live { pid: 43 },
            "live outside tmux is still the truth"
        );
        assert!(sessions[1].live_owner.is_none());
        assert_eq!(
            sessions[2].liveness,
            Liveness::Stale,
            "no fd, no claim: an unrelated session is never assigned an owner"
        );
    }

    #[test]
    fn recovery_fills_missing_owners_without_replacing_reported_owners() {
        let mut sessions = vec![
            owned_session("/remote/held.jsonl", "B"),
            owned_session("/remote/other.jsonl", "B"),
        ];
        let reported = parse_owner_inventory(
            "T\twork\t0\t1\t900\tomp\t/w\nP\t42\t900\t/remote/held.jsonl\nP\t43\t900\t/remote/other.jsonl",
        );
        apply_owners(&mut sessions, &reported, "B");
        let held_owner = sessions[0].live_owner.clone();
        let other_owner = sessions[1].live_owner.clone();
        sessions.push(owned_session("/remote/missing.jsonl", "B"));
        let recovery = parse_owner_inventory(
            "T\tnew\t0\t0\t901\tomp\t/w\nP\t99\t0\t/remote/held.jsonl\nP\t100\t901\t/remote/other.jsonl\nP\t44\t901\t/remote/missing.jsonl",
        );
        apply_owners(&mut sessions, &recovery, "B");
        assert_eq!(sessions[0].liveness, Liveness::Live { pid: 42 });
        assert_eq!(sessions[0].live_owner, held_owner);
        assert_eq!(sessions[1].liveness, Liveness::Live { pid: 43 });
        assert_eq!(sessions[1].live_owner, other_owner);
        assert_eq!(sessions[2].liveness, Liveness::Live { pid: 44 });
        let recovered = sessions[2].live_owner.as_ref().unwrap();
        assert_eq!(recovered.pid, 44);
        assert_eq!(recovered.pane.pid, 901);
    }

    #[test]
    fn owner_records_never_cross_origin_or_agent() {
        let raw = "P\t42\t900\t/remote/.omp/agent/sessions/w/held.jsonl";
        let inventory = parse_owner_inventory(raw);
        let mut forwarded = owned_session("/remote/.omp/agent/sessions/w/held.jsonl", "C");
        forwarded.liveness = Liveness::Stale;
        let mut other_agent = SessionSummary::new(
            "held".into(),
            SourceId::Claude,
            OffsetDateTime::from_unix_timestamp(EPOCH).unwrap(),
            Locator::File {
                path: PathBuf::from("/remote/.omp/agent/sessions/w/held.jsonl"),
            },
        );
        other_agent.origin_id = Some("B".into());
        let mut sessions = vec![forwarded, other_agent];
        apply_owners(&mut sessions, &inventory, "B");
        assert!(
            sessions[0].live_owner.is_none(),
            "this host's /proc says nothing about a row another origin forwarded"
        );
        assert!(
            sessions[1].live_owner.is_none(),
            "only OMP is measured to keep its transcript open"
        );
    }

    #[test]
    fn malformed_owner_records_are_skipped_not_fatal() {
        let raw = "T\twork\t0\t1\tnot-a-pid\tomp\t/w\
                   \nP\t\
                   \nP\tx\t900\t/remote/held.jsonl\
                   \nP\t7\t900\
                   \nnoise from a login banner";
        let inventory = parse_owner_inventory(raw);
        assert!(inventory.panes.is_empty());
        assert!(inventory.claims.is_empty());

        let mut sessions = vec![owned_session("/remote/held.jsonl", "B")];
        apply_owners(&mut sessions, &inventory, "B");
        assert_eq!(sessions[0].liveness, Liveness::Stale);
        assert!(sessions[0].live_owner.is_none());
    }

    #[test]
    fn a_pane_path_may_contain_tabs() {
        let raw = "T\twork\t0\t1\t900\tomp\t/w\twith\ttabs\
                   \nP\t42\t900\t/remote/held.jsonl";
        let inventory = parse_owner_inventory(raw);
        let mut sessions = vec![owned_session("/remote/held.jsonl", "B")];
        apply_owners(&mut sessions, &inventory, "B");
        assert_eq!(
            sessions[0].live_owner.as_ref().unwrap().pane.path,
            PathBuf::from("/w\twith\ttabs")
        );
    }
}
