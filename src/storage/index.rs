//! Persistent full-text search over session bodies.
//!
//! Tier-1 listing is deliberately cheap, but body search must otherwise parse
//! roughly 280 MB of JSONL and hundreds of thousands of `SQLite` parts on every
//! query. This cache is the sole database `llm-sessions` owns and writes; agent stores
//! remain read-only. [`RefreshStats::elapsed`] records the actual end-to-end
//! cold-build cost, including the other sources and FTS insertion.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::types::Type;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use time::OffsetDateTime;

use crate::error::{Error, Result, io, sql};
use crate::model::{Locator, SessionSummary, SourceId, Transcript, Usage};
use crate::source::Source;

const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS docs (
    source       TEXT NOT NULL,
    session_id   TEXT NOT NULL,
    locator_kind TEXT NOT NULL,
    locator_path TEXT NOT NULL,
    locator_id   TEXT,
    freshness    TEXT NOT NULL,
    title        TEXT,
    workspace    TEXT,
    updated      INTEGER NOT NULL,
    tokens_input INTEGER,
    tokens_output INTEGER,
    cost         REAL,
    turns        INTEGER,
    first_prompt TEXT,
    model_usage  TEXT NOT NULL DEFAULT '{}',
    body_truncated INTEGER NOT NULL DEFAULT 0,
    body_limit INTEGER,
    reader_version INTEGER NOT NULL DEFAULT 0,
    body_bytes INTEGER,
    UNIQUE (source, session_id)
);
CREATE VIRTUAL TABLE IF NOT EXISTS body USING fts5(text);
CREATE INDEX IF NOT EXISTS docs_updated ON docs (updated);";

/// Maximum queued writes per transaction during a refresh.
/// Keeps write transactions short so concurrent readers/writers are not held off
/// while amortizing `SQLite` commit overhead.
const WRITE_BATCH_MAX_OPS: usize = 128;

/// Maximum buffered body bytes per transaction during a refresh.
/// Bounds peak memory on large cold builds without holding writer locks across
/// slow transcript I/O.
const WRITE_BATCH_MAX_BYTES: usize = 8 * 1024 * 1024;

/// A cached body index kept outside every agent's store.
///
/// `body` is a plain FTS5 table rather than an external-content table. An
/// external-content table would need another copy of every body in `docs` to
/// provide `snippet()` text; storing it directly in FTS avoids that duplicate
/// while `docs.rowid` still gives a stable join key. Refreshes replace only the
/// changed row's FTS document.
pub struct Index {
    path: PathBuf,
    conn: Connection,
}

/// Cached transcript details needed by the fast digest path.
#[derive(Clone, Debug, Default)]
pub(crate) struct CachedDigest {
    /// First user prompt per indexed session that recorded one.
    pub prompts: HashMap<(SourceId, String), String>,
    /// Body-derived usage, for sessions tier 1 cannot price.
    pub usage: UsageCache,
}

/// Body-derived usage per indexed session, for agents that only record spend
/// inside the transcript.
///
/// This is the one place the precedence rule lives: tier-1 usage wins, the
/// index fills the gap, and a session neither side priced stays `None` so
/// missing accounting is never reported as a free session.
#[derive(Clone, Debug, Default)]
pub struct UsageCache {
    /// Keyed by source first so a lookup borrows the session id instead of
    /// cloning it into a tuple key.
    by_source: HashMap<SourceId, HashMap<String, Usage>>,
}

impl UsageCache {
    /// The session's own tier-1 usage, else the local index cache for local rows.
    pub fn resolve(&self, session: &SessionSummary) -> Option<Usage> {
        session.usage.or_else(|| {
            session
                .is_local()
                .then(|| self.get(session.source, &session.id))
                .flatten()
        })
    }

    /// Replace every session's usage with [`UsageCache::resolve`]'s answer.
    pub fn fill(&self, sessions: &mut [SessionSummary]) {
        if self.by_source.is_empty() {
            return;
        }
        for session in sessions {
            session.usage = self.resolve(session);
        }
    }

    fn get(&self, source: SourceId, id: &str) -> Option<Usage> {
        self.by_source.get(&source)?.get(id).copied()
    }

    fn insert(&mut self, source: SourceId, id: String, usage: Usage) {
        self.by_source.entry(source).or_default().insert(id, usage);
    }
}

/// One full-text match together with tier-1 metadata for presentation.
#[derive(Clone, Debug)]
pub struct Hit {
    pub source: SourceId,
    pub session_id: String,
    pub title: Option<String>,
    pub workspace: Option<PathBuf>,
    pub updated: OffsetDateTime,
    pub snippet: String,
}

/// Work performed by one incremental refresh.
#[derive(Clone, Copy, Debug, Default)]
pub struct RefreshStats {
    pub scanned: usize,
    pub reindexed: usize,
    pub removed: usize,
    pub failed: usize,
    pub elapsed: Duration,
}

/// Retention and body-size limits applied while refreshing the index.
#[derive(Clone, Debug, Default)]
pub struct RefreshOptions {
    /// Skip sessions older than this.
    pub since: Option<OffsetDateTime>,
    /// Truncate one indexed body to this many bytes at a UTF-8 boundary.
    pub max_body: Option<usize>,
    /// Drop the oldest indexed documents until indexed body text fits this cap.
    pub max_bytes: Option<u64>,
}

/// A point-in-time description of the local search cache.
#[derive(Clone, Debug)]
pub struct IndexStats {
    pub docs: usize,
    pub oldest: Option<OffsetDateTime>,
    pub newest: Option<OffsetDateTime>,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
struct DocumentState {
    locator_kind: String,
    locator_path: String,
    locator_id: Option<String>,
    freshness: String,
    title: Option<String>,
    workspace: Option<String>,
    updated: i64,
    tokens_input: Option<i64>,
    tokens_output: Option<i64>,
    cost: Option<f64>,
    derived: bool,
    body_truncated: bool,
    body_limit: Option<usize>,
    /// Which reader wrote the row; see [`READER_VERSION`].
    reader_version: i64,
}

impl DocumentState {
    fn apply_metadata(&mut self, update: &MetadataUpdate) {
        update.locator_kind.clone_into(&mut self.locator_kind);
        self.locator_path.clone_from(&update.locator_path);
        self.locator_id.clone_from(&update.locator_id);
        self.title.clone_from(&update.title);
        self.workspace.clone_from(&update.workspace);
        self.updated = update.updated;
        if let Some(input) = update.tokens_input {
            self.tokens_input = Some(input);
        }
        if let Some(output) = update.tokens_output {
            self.tokens_output = Some(output);
        }
        if let Some(cost) = update.cost {
            self.cost = Some(cost);
        }
    }
}

struct MetadataUpdate {
    source: &'static str,
    session_id: String,
    locator_kind: &'static str,
    locator_path: String,
    locator_id: Option<String>,
    title: Option<String>,
    workspace: Option<String>,
    updated: i64,
    tokens_input: Option<i64>,
    tokens_output: Option<i64>,
    cost: Option<f64>,
}

struct PreparedDocument {
    source: &'static str,
    session_id: String,
    locator_kind: &'static str,
    locator_path: String,
    locator_id: Option<String>,
    freshness: String,
    title: Option<String>,
    workspace: Option<String>,
    updated: i64,
    tokens_input: Option<i64>,
    tokens_output: Option<i64>,
    cost: Option<f64>,
    turns: i64,
    first_prompt: Option<String>,
    model_usage: String,
    body: String,
    body_truncated: bool,
    body_limit: Option<i64>,
    body_bytes: i64,
}

impl PreparedDocument {
    fn build(
        session: &SessionSummary,
        freshness: String,
        transcript: &Transcript,
        max_body: Option<usize>,
    ) -> Result<Self> {
        let (locator_kind, path, locator_id) = locator_parts(&session.locator);
        let workspace = session
            .workspace
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let usage = session.usage.or_else(|| transcript.usage());
        let turns = i64::try_from(transcript.turns.len()).unwrap_or(i64::MAX);
        let first_prompt = transcript.first_user_prompt().map(str::to_owned);
        let (body, body_truncated) = truncate_body_in_place(transcript.searchable_text(), max_body);
        let body_limit = max_body.map(|limit| i64::try_from(limit).unwrap_or(i64::MAX));
        let body_bytes = i64::try_from(body.len()).unwrap_or(i64::MAX);
        let model_usage = serde_json::to_string(&transcript.usage_by_model())?;
        Ok(Self {
            source: session.source.name(),
            session_id: session.id.clone(),
            locator_kind,
            locator_path: path.to_string_lossy().into_owned(),
            locator_id: locator_id.map(str::to_owned),
            freshness,
            title: session.title.clone(),
            workspace,
            updated: session.updated.unix_timestamp(),
            tokens_input: usage.map(|usage| i64::try_from(usage.input).unwrap_or(i64::MAX)),
            tokens_output: usage.map(|usage| i64::try_from(usage.output).unwrap_or(i64::MAX)),
            cost: stored_cost(session.source, usage).filter(|cost| !cost.is_nan()),
            turns,
            first_prompt,
            model_usage,
            body,
            body_truncated,
            body_limit,
            body_bytes,
        })
    }

    fn document_state(&self) -> DocumentState {
        DocumentState {
            locator_kind: self.locator_kind.to_owned(),
            locator_path: self.locator_path.clone(),
            locator_id: self.locator_id.clone(),
            freshness: self.freshness.clone(),
            title: self.title.clone(),
            workspace: self.workspace.clone(),
            updated: self.updated,
            tokens_input: self.tokens_input,
            tokens_output: self.tokens_output,
            cost: self.cost,
            derived: true,
            body_truncated: self.body_truncated,
            body_limit: self
                .body_limit
                .and_then(|limit| usize::try_from(limit).ok()),
            reader_version: READER_VERSION,
        }
    }
}

enum PendingWrite {
    UpdateMetadata(MetadataUpdate),
    ReplaceDocument(PreparedDocument),
}

impl Index {
    /// Default location, honouring `$XDG_CACHE_HOME`.
    pub fn default_path(home: &Path) -> PathBuf {
        crate::cache_home(home).join("llm-sessions/index.db")
    }

    /// Open or create the application's own cache database.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io(parent))?;
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(sql(path))?;
        conn.execute_batch(SCHEMA).map_err(sql(path))?;
        migrate_docs(&conn, path)?;
        Ok(Self {
            path: path.to_path_buf(),
            conn,
        })
    }

    /// Open an existing cache database without creating directories, creating a
    /// file, or migrating its schema.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(Error::Io {
                    path: path.to_path_buf(),
                    source: std::io::Error::new(std::io::ErrorKind::NotFound, "no index"),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::Io {
                    path: path.to_path_buf(),
                    source: std::io::Error::new(std::io::ErrorKind::NotFound, "no index"),
                });
            }
            Err(error) => return Err(io(path)(error)),
        }
        let (conn, _stale) = crate::storage::sqlite::open(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            conn,
        })
    }

    /// Open an existing cache database read-only, returning `Ok(None)` when no
    /// index file exists yet. Other failures (permissions, corruption) still
    /// surface as errors.
    pub fn open_read_only_if_present(path: &Path) -> Result<Option<Self>> {
        match Self::open_read_only(path) {
            Ok(index) => Ok(Some(index)),
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Reindex only sessions whose freshness key changed, then drop vanished sessions.
    ///
    /// Files use their current `(size, mtime)` so a stale tier-1 size cannot
    /// hide a change. Database rows have no individual file, so their source's
    /// recorded `updated` timestamp is the freshness key instead.
    pub fn refresh(
        &mut self,
        sessions: &[SessionSummary],
        sources: &[Box<dyn Source>],
    ) -> Result<RefreshStats> {
        self.refresh_with(sessions, sources, &RefreshOptions::default())
    }

    /// Refresh the cache with explicit retention and indexed-body limits.
    ///
    /// A truncated body carries the limit that produced it. This lets an
    /// unchanged session remain incremental at the same cap while a larger cap
    /// (or no cap) reparses it and restores searchable text.
    pub fn refresh_with(
        &mut self,
        sessions: &[SessionSummary],
        sources: &[Box<dyn Source>],
        options: &RefreshOptions,
    ) -> Result<RefreshStats> {
        let started = Instant::now();
        let retained: Vec<&SessionSummary> = sessions
            .iter()
            .filter(|session| session.is_local())
            .filter(|session| options.since.is_none_or(|since| session.updated >= since))
            .collect();
        let mut stats = RefreshStats {
            scanned: retained.len(),
            ..RefreshStats::default()
        };
        let source_by_id: HashMap<SourceId, &dyn Source> = sources
            .iter()
            .map(|source| (source.id(), source.as_ref()))
            .collect();
        let mut present: HashMap<&str, HashSet<&str>> = HashMap::new();
        for session in &retained {
            present
                .entry(session.source.name())
                .or_default()
                .insert(session.id.as_str());
        }

        let mut existing = self.existing_docs()?;
        let mut pending = Vec::new();
        let mut pending_bytes = 0usize;

        for session in retained {
            let Some(source) = source_by_id.get(&session.source) else {
                stats.failed += 1;
                continue;
            };
            let Ok(freshness) = freshness(session) else {
                stats.failed += 1;
                continue;
            };

            let state = existing
                .get_mut(session.source.name())
                .and_then(|by_id| by_id.get_mut(&session.id));
            if let Some(state) = state.filter(|state| {
                state.derived
                    && state.reader_version == READER_VERSION
                    && state.freshness == freshness
                    && !needs_reindex_for_body_limit(state, options.max_body)
            }) {
                // Metadata can change independently of the body. Keeping it current
                // does not violate the no-reparse guarantee for an unchanged key,
                // while skipping writes when nothing actually changed.
                if let Some(update) = metadata_update(state, session) {
                    state.apply_metadata(&update);
                    pending.push(PendingWrite::UpdateMetadata(update));
                    if pending.len() >= WRITE_BATCH_MAX_OPS {
                        self.flush_writes(&mut pending, &[])?;
                        pending_bytes = 0;
                    }
                }
                continue;
            }

            let Ok(transcript) = source.open(&session.locator) else {
                stats.failed += 1;
                continue;
            };
            let doc = PreparedDocument::build(session, freshness, &transcript, options.max_body)?;
            pending_bytes = pending_bytes.saturating_add(doc.body.len());
            existing
                .entry(session.source.name().to_owned())
                .or_default()
                .insert(session.id.clone(), doc.document_state());
            pending.push(PendingWrite::ReplaceDocument(doc));
            stats.reindexed += 1;

            if pending.len() >= WRITE_BATCH_MAX_OPS || pending_bytes >= WRITE_BATCH_MAX_BYTES {
                self.flush_writes(&mut pending, &[])?;
                pending_bytes = 0;
            }
        }

        let mut vanished = Vec::new();
        for (source, by_id) in &existing {
            let present_ids = present.get(source.as_str());
            for session_id in by_id.keys() {
                if present_ids.is_none_or(|ids| !ids.contains(session_id.as_str())) {
                    vanished.push((source.as_str(), session_id.as_str()));
                }
            }
        }
        if !pending.is_empty() || !vanished.is_empty() {
            stats.removed += self.flush_writes(&mut pending, &vanished)?;
        }
        if let Some(max_bytes) = options.max_bytes {
            stats.removed += self.prune_to(max_bytes)?;
        }

        stats.elapsed = started.elapsed();
        Ok(stats)
    }

    /// Physical size of the `SQLite` database file, excluding a transient WAL.
    pub fn size_bytes(&self) -> Result<u64> {
        std::fs::metadata(&self.path)
            .map(|metadata| metadata.len())
            .map_err(io(&self.path))
    }

    /// Count documents, their age span, and the current file size.
    pub fn stats(&self) -> Result<IndexStats> {
        let (docs, oldest, newest): (i64, Option<i64>, Option<i64>) = self
            .conn
            .query_row(
                "SELECT COUNT(*), MIN(updated), MAX(updated) FROM docs",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .map_err(sql(&self.path))?;
        let date = |timestamp: Option<i64>| -> rusqlite::Result<Option<OffsetDateTime>> {
            timestamp
                .map(|timestamp| {
                    OffsetDateTime::from_unix_timestamp(timestamp)
                        .map_err(|_| invalid_index_value("updated timestamp"))
                })
                .transpose()
        };
        Ok(IndexStats {
            docs: usize::try_from(docs.max(0)).unwrap_or(usize::MAX),
            oldest: date(oldest).map_err(sql(&self.path))?,
            newest: date(newest).map_err(sql(&self.path))?,
            bytes: self.size_bytes()?,
        })
    }

    /// Rebuild `SQLite`'s pages only when a caller explicitly accepts the write
    /// pause. Refresh deletion merely makes pages reusable.
    pub fn vacuum(&mut self) -> Result<u64> {
        let before = self.size_bytes()?;
        self.conn.execute_batch("VACUUM").map_err(sql(&self.path))?;
        Ok(before.saturating_sub(self.size_bytes()?))
    }

    /// Search normalized transcript prose with FTS5 snippets for context.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>> {
        let Some(expression) = match_expression(query) else {
            return Ok(Vec::new());
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT docs.source, docs.session_id, docs.title, docs.workspace,
                        docs.updated, snippet(body, 0, '[', ']', '…', 16)
                 FROM body
                 JOIN docs ON docs.rowid = body.rowid
                 WHERE body MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            )
            .map_err(sql(&self.path))?;
        let rows = stmt
            .query_map(params![expression, limit], hit_from_row)
            .map_err(sql(&self.path))?;
        let mut hits = Vec::new();
        for row in rows {
            hits.push(row.map_err(sql(&self.path))?);
        }
        Ok(hits)
    }

    /// [`Index::search`] narrowed by `keep`, at most `limit` hits that pass.
    /// Ranking every match is cheap; a snippet is not — on a common word it
    /// is most of the cost — so only the hits that survive `keep` and the
    /// limit pay for one.
    pub fn search_where(
        &self,
        query: &str,
        limit: usize,
        keep: impl Fn(SourceId, &str) -> bool,
    ) -> Result<Vec<Hit>> {
        let Some(expression) = match_expression(query) else {
            return Ok(Vec::new());
        };
        let mut ranked = self
            .conn
            .prepare(
                "SELECT body.rowid, docs.source, docs.session_id
                 FROM body
                 JOIN docs ON docs.rowid = body.rowid
                 WHERE body MATCH ?1
                 ORDER BY rank",
            )
            .map_err(sql(&self.path))?;
        let mut kept = Vec::new();
        let rows = ranked
            .query_map(params![expression], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sql(&self.path))?;
        for row in rows {
            if kept.len() == limit {
                break;
            }
            let (rowid, source, session_id) = row.map_err(sql(&self.path))?;
            let source = SourceId::parse(&source)
                .ok_or_else(|| sql(&self.path)(invalid_index_value("source")))?;
            if keep(source, &session_id) {
                kept.push(rowid);
            }
        }
        let mut snippet = self
            .conn
            .prepare(
                "SELECT docs.source, docs.session_id, docs.title, docs.workspace,
                        docs.updated, snippet(body, 0, '[', ']', '…', 16)
                 FROM body
                 JOIN docs ON docs.rowid = body.rowid
                 WHERE body MATCH ?1 AND body.rowid = ?2",
            )
            .map_err(sql(&self.path))?;
        kept.into_iter()
            .map(|rowid| {
                snippet
                    .query_row(params![expression, rowid], hit_from_row)
                    .map_err(sql(&self.path))
            })
            .collect()
    }

    /// Every `(source, session_id)` whose indexed body matches `query`.
    ///
    /// Unlike [`Index::search`], this skips ranking, snippet extraction, and
    /// row limits so callers combining `body:` with metadata filters never
    /// lose matches past a fixed cap.
    pub fn search_keys(&self, query: &str) -> Result<HashSet<(SourceId, String)>> {
        let Some(expression) = match_expression(query) else {
            return Ok(HashSet::new());
        };
        let mut stmt = self
            .conn
            .prepare(
                "SELECT docs.source, docs.session_id
                 FROM body
                 JOIN docs ON docs.rowid = body.rowid
                 WHERE body MATCH ?1",
            )
            .map_err(sql(&self.path))?;
        let rows = stmt
            .query_map(params![expression], |row| {
                let source_name: String = row.get(0)?;
                let source =
                    SourceId::parse(&source_name).ok_or_else(|| invalid_index_value("source"))?;
                Ok((source, row.get::<_, String>(1)?))
            })
            .map_err(sql(&self.path))?;
        let mut keys = HashSet::new();
        for row in rows {
            keys.insert(row.map_err(sql(&self.path))?);
        }
        Ok(keys)
    }

    /// Cached per-session usage for sessions tier 1 cannot price.
    pub fn usage(&self) -> Result<UsageCache> {
        let columns = self.docs_columns()?;
        let query = if columns.is_empty() {
            "SELECT source, session_id, tokens_input, tokens_output, cost
             FROM docs
             WHERE tokens_input IS NOT NULL
                OR tokens_output IS NOT NULL
                OR cost IS NOT NULL"
                .to_owned()
        } else {
            let has_input = columns.contains("tokens_input");
            let has_output = columns.contains("tokens_output");
            let has_cost = columns.contains("cost");
            if !has_input && !has_output && !has_cost {
                return Ok(UsageCache::default());
            }
            let input_expr = if has_input { "tokens_input" } else { "NULL" };
            let output_expr = if has_output { "tokens_output" } else { "NULL" };
            let cost_expr = if has_cost { "cost" } else { "NULL" };
            let mut predicates = Vec::new();
            if has_input {
                predicates.push("tokens_input IS NOT NULL");
            }
            if has_output {
                predicates.push("tokens_output IS NOT NULL");
            }
            if has_cost {
                predicates.push("cost IS NOT NULL");
            }
            format!(
                "SELECT source, session_id, {input_expr}, {output_expr}, {cost_expr}
                 FROM docs
                 WHERE {}",
                predicates.join(" OR ")
            )
        };
        let mut stmt = self.conn.prepare(&query).map_err(sql(&self.path))?;
        let rows = stmt
            .query_map([], |row| {
                let source_name: String = row.get(0)?;
                let source =
                    SourceId::parse(&source_name).ok_or_else(|| invalid_index_value("source"))?;
                let input: Option<i64> = row.get(2)?;
                let output: Option<i64> = row.get(3)?;
                let cost: Option<f64> = row.get(4)?;
                Ok((source, row.get(1)?, cached_usage(input, output, cost)))
            })
            .map_err(sql(&self.path))?;
        let mut usage = UsageCache::default();
        for row in rows {
            let (source, id, value) = row.map_err(sql(&self.path))?;
            usage.insert(source, id, value);
        }
        Ok(usage)
    }

    /// Aggregate the cached per-turn usage by model across all indexed sessions.
    pub fn usage_by_model(&self) -> Result<HashMap<String, Usage>> {
        let mut totals = HashMap::new();
        for usage in self.model_usage_per_session()?.into_values() {
            for (model, usage) in usage {
                merge_usage(totals.entry(model).or_default(), usage);
            }
        }
        Ok(totals)
    }

    /// Cached per-model usage for each indexed session.
    pub fn model_usage_per_session(
        &self,
    ) -> Result<HashMap<(SourceId, String), BTreeMap<String, Usage>>> {
        let columns = self.docs_columns()?;
        if !columns.is_empty() && !columns.contains("model_usage") {
            return Ok(HashMap::new());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT source, session_id, model_usage FROM docs")
            .map_err(sql(&self.path))?;
        let rows = stmt
            .query_map([], |row| {
                let source_name: String = row.get(0)?;
                let source =
                    SourceId::parse(&source_name).ok_or_else(|| invalid_index_value("source"))?;
                let raw: String = row.get(2)?;
                Ok(((source, row.get(1)?), model_usage_from_json(&raw)?))
            })
            .map_err(sql(&self.path))?;
        let mut usage = HashMap::new();
        for row in rows {
            let (key, value) = row.map_err(sql(&self.path))?;
            usage.insert(key, value);
        }
        Ok(usage)
    }

    /// Total spend and tokens per workspace, for the workspace pane.
    pub fn usage_by_workspace(&self) -> Result<HashMap<PathBuf, Usage>> {
        let columns = self.docs_columns()?;
        let query = if columns.is_empty() {
            "SELECT workspace, SUM(tokens_input), SUM(tokens_output), SUM(cost)
             FROM docs
             WHERE workspace IS NOT NULL
               AND (tokens_input IS NOT NULL
                    OR tokens_output IS NOT NULL
                    OR cost IS NOT NULL)
             GROUP BY workspace"
                .to_owned()
        } else {
            let has_input = columns.contains("tokens_input");
            let has_output = columns.contains("tokens_output");
            let has_cost = columns.contains("cost");
            if !has_input && !has_output && !has_cost {
                return Ok(HashMap::new());
            }
            let input_expr = if has_input {
                "SUM(tokens_input)"
            } else {
                "NULL"
            };
            let output_expr = if has_output {
                "SUM(tokens_output)"
            } else {
                "NULL"
            };
            let cost_expr = if has_cost { "SUM(cost)" } else { "NULL" };
            let mut predicates = Vec::new();
            if has_input {
                predicates.push("tokens_input IS NOT NULL");
            }
            if has_output {
                predicates.push("tokens_output IS NOT NULL");
            }
            if has_cost {
                predicates.push("cost IS NOT NULL");
            }
            format!(
                "SELECT workspace, {input_expr}, {output_expr}, {cost_expr}
                 FROM docs
                 WHERE workspace IS NOT NULL
                   AND ({})
                 GROUP BY workspace",
                predicates.join(" OR ")
            )
        };
        let mut stmt = self.conn.prepare(&query).map_err(sql(&self.path))?;
        let rows = stmt
            .query_map([], |row| {
                let workspace: String = row.get(0)?;
                let input: Option<i64> = row.get(1)?;
                let output: Option<i64> = row.get(2)?;
                let cost: Option<f64> = row.get(3)?;
                Ok((PathBuf::from(workspace), cached_usage(input, output, cost)))
            })
            .map_err(sql(&self.path))?;
        let mut usage = HashMap::new();
        for row in rows {
            let (workspace, value) = row.map_err(sql(&self.path))?;
            usage.insert(workspace, value);
        }
        Ok(usage)
    }

    /// Read indexed prompt and usage fields in one query. Digest callers use
    /// this rather than parsing transcript bodies, so the command stays fast.
    pub(crate) fn digest_data(&self) -> Result<CachedDigest> {
        let columns = self.docs_columns()?;
        let query = if columns.is_empty() {
            "SELECT source, session_id, first_prompt, tokens_input, tokens_output, cost
             FROM docs"
                .to_owned()
        } else {
            let prompt_expr = if columns.contains("first_prompt") {
                "first_prompt"
            } else {
                "NULL"
            };
            let input_expr = if columns.contains("tokens_input") {
                "tokens_input"
            } else {
                "NULL"
            };
            let output_expr = if columns.contains("tokens_output") {
                "tokens_output"
            } else {
                "NULL"
            };
            let cost_expr = if columns.contains("cost") {
                "cost"
            } else {
                "NULL"
            };
            if prompt_expr == "NULL"
                && input_expr == "NULL"
                && output_expr == "NULL"
                && cost_expr == "NULL"
            {
                return Ok(CachedDigest::default());
            }
            format!(
                "SELECT source, session_id, {prompt_expr}, {input_expr}, {output_expr}, {cost_expr}
                 FROM docs"
            )
        };
        let mut stmt = self.conn.prepare(&query).map_err(sql(&self.path))?;
        let rows = stmt
            .query_map([], |row| {
                let source_name: String = row.get(0)?;
                let source =
                    SourceId::parse(&source_name).ok_or_else(|| invalid_index_value("source"))?;
                let input: Option<i64> = row.get(3)?;
                let output: Option<i64> = row.get(4)?;
                let cost: Option<f64> = row.get(5)?;
                let usage = (input.is_some() || output.is_some() || cost.is_some())
                    .then(|| cached_usage(input, output, cost));
                let prompt: Option<String> = row.get(2)?;
                Ok((source, row.get::<_, String>(1)?, prompt, usage))
            })
            .map_err(sql(&self.path))?;
        let mut data = CachedDigest::default();
        for row in rows {
            let (source, id, prompt, usage) = row.map_err(sql(&self.path))?;
            match (prompt, usage) {
                (Some(prompt), Some(usage)) => {
                    data.prompts.insert((source, id.clone()), prompt);
                    data.usage.insert(source, id, usage);
                }
                (Some(prompt), None) => {
                    data.prompts.insert((source, id), prompt);
                }
                (None, Some(usage)) => data.usage.insert(source, id, usage),
                (None, None) => {}
            }
        }
        Ok(data)
    }

    fn docs_columns(&self) -> Result<HashSet<String>> {
        let mut present = HashSet::new();
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM pragma_table_info('docs')")
            .map_err(sql(&self.path))?;
        let columns = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql(&self.path))?;
        for column in columns {
            present.insert(column.map_err(sql(&self.path))?);
        }
        Ok(present)
    }

    /// Load every indexed row's freshness, metadata, and derived-column markers
    /// in one query so refreshes never issue per-session `SELECT`s or no-op
    /// `UPDATE`s.
    ///
    /// A database migrated from the pre-usage schema has a valid freshness
    /// key and empty derived columns. Treating that as up to date would leave
    /// `turns` and `first_prompt` `NULL` forever, so such a row is reparsed
    /// once — after which the freshness key alone governs again.
    fn existing_docs(&self) -> Result<HashMap<String, HashMap<String, DocumentState>>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT source, session_id, locator_kind, locator_path, locator_id,
                        freshness, title, workspace, updated, tokens_input, tokens_output,
                        cost, turns IS NOT NULL, model_usage, body_truncated, body_limit,
                        reader_version
                 FROM docs",
            )
            .map_err(sql(&self.path))?;
        let rows = stmt
            .query_map([], |row| {
                let body_limit: Option<i64> = row.get(15)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    DocumentState {
                        locator_kind: row.get(2)?,
                        locator_path: row.get(3)?,
                        locator_id: row.get(4)?,
                        freshness: row.get(5)?,
                        title: row.get(6)?,
                        workspace: row.get(7)?,
                        updated: row.get(8)?,
                        tokens_input: row.get(9)?,
                        tokens_output: row.get(10)?,
                        cost: row.get(11)?,
                        // Empty is the migration sentinel. A newly parsed session
                        // stores `{}` even when no turn named a model.
                        derived: row.get::<_, i64>(12)? != 0
                            && !row.get::<_, String>(13)?.is_empty(),
                        body_truncated: row.get::<_, i64>(14)? != 0,
                        body_limit: body_limit.and_then(|limit| usize::try_from(limit).ok()),
                        reader_version: row.get::<_, i64>(16)?,
                    },
                ))
            })
            .map_err(sql(&self.path))?;
        let mut docs: HashMap<String, HashMap<String, DocumentState>> = HashMap::new();
        for row in rows {
            let (source, session_id, state) = row.map_err(sql(&self.path))?;
            docs.entry(source).or_default().insert(session_id, state);
        }
        Ok(docs)
    }

    fn flush_writes(
        &mut self,
        pending: &mut Vec<PendingWrite>,
        vanished: &[(&str, &str)],
    ) -> Result<usize> {
        if pending.is_empty() && vanished.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction().map_err(sql(&self.path))?;
        let mut removed = 0usize;
        {
            let mut update_meta = tx
                .prepare_cached(
                    "UPDATE docs
                     SET locator_kind = ?3, locator_path = ?4, locator_id = ?5,
                         title = ?6, workspace = ?7, updated = ?8,
                         tokens_input = COALESCE(?9, tokens_input),
                         tokens_output = COALESCE(?10, tokens_output),
                         cost = COALESCE(?11, cost)
                     WHERE source = ?1 AND session_id = ?2",
                )
                .map_err(sql(&self.path))?;
            let mut find_rowid = tx
                .prepare_cached("SELECT rowid FROM docs WHERE source = ?1 AND session_id = ?2")
                .map_err(sql(&self.path))?;
            let mut delete_body = tx
                .prepare_cached("DELETE FROM body WHERE rowid = ?1")
                .map_err(sql(&self.path))?;
            let mut delete_doc = tx
                .prepare_cached("DELETE FROM docs WHERE rowid = ?1")
                .map_err(sql(&self.path))?;
            let mut insert_doc = tx
                .prepare_cached(
                    "INSERT INTO docs (
                        source, session_id, locator_kind, locator_path, locator_id,
                        freshness, title, workspace, updated, tokens_input, tokens_output,
                        cost, turns, first_prompt, model_usage, body_truncated, body_limit,
                        reader_version, body_bytes
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17, ?18, ?19
                     )",
                )
                .map_err(sql(&self.path))?;
            let mut insert_body = tx
                .prepare_cached("INSERT INTO body (rowid, text) VALUES (?1, ?2)")
                .map_err(sql(&self.path))?;

            for op in pending.iter() {
                match op {
                    PendingWrite::UpdateMetadata(update) => {
                        update_meta
                            .execute(params![
                                update.source,
                                update.session_id,
                                update.locator_kind,
                                update.locator_path,
                                update.locator_id,
                                update.title,
                                update.workspace,
                                update.updated,
                                update.tokens_input,
                                update.tokens_output,
                                update.cost,
                            ])
                            .map_err(sql(&self.path))?;
                    }
                    PendingWrite::ReplaceDocument(doc) => {
                        if let Some(old_rowid) = find_rowid
                            .query_row(params![doc.source, doc.session_id], |row| {
                                row.get::<_, i64>(0)
                            })
                            .optional()
                            .map_err(sql(&self.path))?
                        {
                            delete_body
                                .execute(params![old_rowid])
                                .map_err(sql(&self.path))?;
                            delete_doc
                                .execute(params![old_rowid])
                                .map_err(sql(&self.path))?;
                        }
                        insert_doc
                            .execute(params![
                                doc.source,
                                doc.session_id,
                                doc.locator_kind,
                                doc.locator_path,
                                doc.locator_id,
                                doc.freshness,
                                doc.title,
                                doc.workspace,
                                doc.updated,
                                doc.tokens_input,
                                doc.tokens_output,
                                doc.cost,
                                doc.turns,
                                doc.first_prompt,
                                doc.model_usage,
                                i64::from(doc.body_truncated),
                                doc.body_limit,
                                READER_VERSION,
                                doc.body_bytes,
                            ])
                            .map_err(sql(&self.path))?;
                        let rowid = tx.last_insert_rowid();
                        insert_body
                            .execute(params![rowid, doc.body])
                            .map_err(sql(&self.path))?;
                    }
                }
            }

            for &(source, session_id) in vanished {
                if let Some(old_rowid) = find_rowid
                    .query_row(params![source, session_id], |row| row.get::<_, i64>(0))
                    .optional()
                    .map_err(sql(&self.path))?
                {
                    delete_body
                        .execute(params![old_rowid])
                        .map_err(sql(&self.path))?;
                    delete_doc
                        .execute(params![old_rowid])
                        .map_err(sql(&self.path))?;
                    removed += 1;
                }
            }
        }
        tx.commit().map_err(sql(&self.path))?;
        pending.clear();
        Ok(removed)
    }

    fn prune_to(&mut self, max_bytes: u64) -> Result<usize> {
        let (total_bytes, null_count): (i64, i64) = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(body_bytes), 0), COUNT(*) - COUNT(body_bytes) FROM docs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(sql(&self.path))?;
        let total_bytes = u64::try_from(total_bytes).unwrap_or(0);
        let has_unmeasured = if null_count > 0 {
            self.conn
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1
                         FROM docs
                         JOIN body ON body.rowid = docs.rowid
                         WHERE docs.body_bytes IS NULL
                     )",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(sql(&self.path))?
                != 0
        } else {
            false
        };
        if !has_unmeasured && total_bytes <= max_bytes {
            return Ok(0);
        }

        let tx = self.conn.transaction().map_err(sql(&self.path))?;
        if has_unmeasured {
            tx.execute(
                "UPDATE docs
                 SET body_bytes = (
                     SELECT length(CAST(body.text AS BLOB))
                     FROM body
                     WHERE body.rowid = docs.rowid
                 )
                 WHERE body_bytes IS NULL
                   AND EXISTS (SELECT 1 FROM body WHERE body.rowid = docs.rowid)",
                [],
            )
            .map_err(sql(&self.path))?;
        }

        let total_bytes: i64 = tx
            .query_row("SELECT COALESCE(SUM(body_bytes), 0) FROM docs", [], |row| {
                row.get(0)
            })
            .map_err(sql(&self.path))?;
        let mut remaining = u64::try_from(total_bytes).unwrap_or(0);
        if remaining <= max_bytes {
            tx.commit().map_err(sql(&self.path))?;
            return Ok(0);
        }

        let mut to_remove = Vec::new();
        {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT rowid, body_bytes
                     FROM docs
                     WHERE body_bytes IS NOT NULL
                     ORDER BY updated, rowid",
                )
                .map_err(sql(&self.path))?;
            let mut rows = stmt.query([]).map_err(sql(&self.path))?;
            while remaining > max_bytes {
                let Some(row) = rows.next().map_err(sql(&self.path))? else {
                    break;
                };
                let rowid: i64 = row.get(0).map_err(sql(&self.path))?;
                let bytes: i64 = row.get(1).map_err(sql(&self.path))?;
                to_remove.push(rowid);
                remaining = remaining.saturating_sub(u64::try_from(bytes).unwrap_or(0));
            }
        }

        if !to_remove.is_empty() {
            let mut delete_body = tx
                .prepare_cached("DELETE FROM body WHERE rowid = ?1")
                .map_err(sql(&self.path))?;
            let mut delete_doc = tx
                .prepare_cached("DELETE FROM docs WHERE rowid = ?1")
                .map_err(sql(&self.path))?;
            for &rowid in &to_remove {
                delete_body
                    .execute(params![rowid])
                    .map_err(sql(&self.path))?;
                delete_doc
                    .execute(params![rowid])
                    .map_err(sql(&self.path))?;
            }
        }
        tx.commit().map_err(sql(&self.path))?;
        Ok(to_remove.len())
    }

    #[cfg(test)]
    fn indexed_body_bytes(&self) -> Result<u64> {
        let bytes: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(length(CAST(text AS BLOB))), 0) FROM body",
                [],
                |row| row.get(0),
            )
            .map_err(sql(&self.path))?;
        Ok(u64::try_from(bytes).unwrap_or(0))
    }
}

/// Add cache fields in place so a large existing FTS index never needs a
/// rebuild merely to gain accounting metadata.
/// Bumped whenever an adapter changes what it produces for the same bytes.
///
/// Freshness alone cannot see this: the file did not change, the reader did.
/// Codex once reported `threads.tokens_used` as `input`, and correcting that
/// left 301 million phantom input tokens in every already-indexed row because
/// nothing asked for a reparse. A version mismatch does.
pub(crate) const READER_VERSION: i64 = 2;

fn migrate_docs(conn: &Connection, path: &Path) -> Result<()> {
    let mut present = HashSet::new();
    let mut statement = conn
        .prepare("SELECT name FROM pragma_table_info('docs')")
        .map_err(sql(path))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(sql(path))?;
    for column in columns {
        present.insert(column.map_err(sql(path))?);
    }
    drop(statement);
    for (name, sql_type) in [
        ("tokens_input", "INTEGER"),
        ("tokens_output", "INTEGER"),
        ("cost", "REAL"),
        ("turns", "INTEGER"),
        ("first_prompt", "TEXT"),
        // An empty value marks a migrated row whose body-derived model cache
        // must be populated once by `doc_state`.
        ("model_usage", "TEXT NOT NULL DEFAULT ''"),
        ("body_truncated", "INTEGER NOT NULL DEFAULT 0"),
        ("body_limit", "INTEGER"),
        // 0 marks a row written before reader versioning; it is reparsed once.
        ("reader_version", "INTEGER NOT NULL DEFAULT 0"),
        // NULL marks a migrated or externally inserted row whose UTF-8 body
        // byte length is backfilled from `body` once before byte-cap pruning.
        ("body_bytes", "INTEGER"),
    ] {
        if !present.contains(name) {
            conn.execute_batch(&format!("ALTER TABLE docs ADD COLUMN {name} {sql_type}"))
                .map_err(sql(path))?;
        }
    }
    Ok(())
}

fn cached_usage(input: Option<i64>, output: Option<i64>, cost: Option<f64>) -> Usage {
    Usage {
        input: u64::try_from(input.unwrap_or(0)).unwrap_or(0),
        output: u64::try_from(output.unwrap_or(0)).unwrap_or(0),
        cost: cost.filter(|cost| cost.is_finite()).unwrap_or(0.0),
    }
}

/// Codex records token totals but no dollar amount, so its cache cost remains
/// `NULL`; a numeric zero remains reserved for an agent that explicitly
/// recorded zero spend.
fn stored_cost(source: SourceId, usage: Option<Usage>) -> Option<f64> {
    (source != SourceId::Codex)
        .then(|| usage.map(|usage| usage.cost))
        .flatten()
}

fn freshness(session: &SessionSummary) -> Result<String> {
    match &session.locator {
        Locator::File { path } => {
            let metadata = std::fs::metadata(path).map_err(io(path))?;
            let modified = metadata.modified().map_err(io(path))?;
            let mtime = OffsetDateTime::from(modified).unix_timestamp_nanos();
            Ok(format!("file:{}:{mtime}", metadata.len()))
        }
        Locator::Row { .. } => Ok(format!("row:{}", session.updated.unix_timestamp_nanos())),
    }
}

fn locator_parts(locator: &Locator) -> (&'static str, &Path, Option<&str>) {
    match locator {
        Locator::File { path } => ("file", path, None),
        Locator::Row { db, id } => ("row", db, Some(id)),
    }
}

fn needs_reindex_for_body_limit(state: &DocumentState, max_body: Option<usize>) -> bool {
    match (max_body, state.body_limit) {
        // An unlimited refresh must restore a previously cut body.
        (None, _) => state.body_truncated,
        // A new lower cap has to be enforced even when the old body was short.
        (Some(_), None) => true,
        (Some(current), Some(previous)) if current < previous => true,
        // A larger cap matters only if the old cap actually cut text.
        (Some(current), Some(previous)) if current > previous => state.body_truncated,
        _ => false,
    }
}

fn metadata_update(existing: &DocumentState, session: &SessionSummary) -> Option<MetadataUpdate> {
    let (locator_kind, path, locator_id) = locator_parts(&session.locator);
    let locator_path = path.to_string_lossy();
    let workspace = session
        .workspace
        .as_ref()
        .map(|path| path.to_string_lossy());
    let updated = session.updated.unix_timestamp();
    let usage = session.usage;
    let tokens_input = usage.map(|usage| i64::try_from(usage.input).unwrap_or(i64::MAX));
    let tokens_output = usage.map(|usage| i64::try_from(usage.output).unwrap_or(i64::MAX));
    // SQLite binds NaN as NULL, so COALESCE(?11, cost) leaves `cost` unchanged.
    let cost = stored_cost(session.source, usage).filter(|cost| !cost.is_nan());

    let unchanged = existing.locator_kind == locator_kind
        && existing.locator_path == locator_path.as_ref()
        && existing.locator_id.as_deref() == locator_id
        && existing.title == session.title
        && existing.workspace.as_deref() == workspace.as_deref()
        && existing.updated == updated
        && tokens_input.is_none_or(|input| existing.tokens_input == Some(input))
        && tokens_output.is_none_or(|output| existing.tokens_output == Some(output))
        && cost.is_none_or(|cost| existing.cost == Some(cost));

    if unchanged {
        return None;
    }

    Some(MetadataUpdate {
        source: session.source.name(),
        session_id: session.id.clone(),
        locator_kind,
        locator_path: locator_path.into_owned(),
        locator_id: locator_id.map(str::to_owned),
        title: session.title.clone(),
        workspace: workspace.map(std::borrow::Cow::into_owned),
        updated,
        tokens_input,
        tokens_output,
        cost,
    })
}

/// Keep FTS input valid UTF-8: byte caps must never split a character.
fn truncate_body(text: &str, max_body: Option<usize>) -> (&str, bool) {
    let Some(limit) = max_body else {
        return (text, false);
    };
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn truncate_body_in_place(mut text: String, max_body: Option<usize>) -> (String, bool) {
    let (prefix, truncated) = truncate_body(&text, max_body);
    let len = prefix.len();
    if truncated {
        text.truncate(len);
    }
    (text, truncated)
}

fn merge_usage(total: &mut Usage, usage: Usage) {
    total.input = total.input.saturating_add(usage.input);
    total.output = total.output.saturating_add(usage.output);
    total.cost += usage.cost;
}

fn model_usage_from_json(raw: &str) -> rusqlite::Result<BTreeMap<String, Usage>> {
    if raw.is_empty() {
        return Ok(BTreeMap::new());
    }
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| invalid_index_value("model usage"))?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid_index_value("model usage"))?;
    let mut usage_by_model = BTreeMap::new();
    for (model, value) in object {
        let usage = value
            .as_object()
            .ok_or_else(|| invalid_index_value("model usage"))?;
        let input = usage
            .get("input")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| invalid_index_value("model usage"))?;
        let output = usage
            .get("output")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| invalid_index_value("model usage"))?;
        let cost = usage
            .get("cost")
            .and_then(serde_json::Value::as_f64)
            .filter(|cost| cost.is_finite())
            .ok_or_else(|| invalid_index_value("model usage"))?;
        usage_by_model.insert(
            model.clone(),
            Usage {
                input,
                output,
                cost,
            },
        );
    }
    Ok(usage_by_model)
}

/// Turn arbitrary user input into quoted terms, rather than exposing FTS5's
/// query language. This makes operators and unmatched quotes harmless while
/// preserving the useful default that every typed word must match.
fn match_expression(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{term}\""))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" AND "))
}

fn hit_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
    let source_name: String = row.get(0)?;
    let source = SourceId::parse(&source_name).ok_or_else(|| invalid_index_value("source"))?;
    let updated: i64 = row.get(4)?;
    let updated = OffsetDateTime::from_unix_timestamp(updated)
        .map_err(|_| invalid_index_value("updated timestamp"))?;
    Ok(Hit {
        source,
        session_id: row.get(1)?,
        title: row.get(2)?,
        workspace: row.get::<_, Option<String>>(3)?.map(PathBuf::from),
        updated,
        snippet: row.get(5)?,
    })
}

fn invalid_index_value(field: &'static str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid {field} in search index"),
        )),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::error::Error;
    use crate::model::{Block, Role, Transcript, Turn};

    struct FakeSource {
        id: SourceId,
        bodies: BTreeMap<String, String>,
        usage: Option<Usage>,
        model: Option<String>,
        fails: bool,
    }

    impl Source for FakeSource {
        fn id(&self) -> SourceId {
            self.id
        }

        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn list(&self) -> Result<Vec<SessionSummary>> {
            Ok(Vec::new())
        }

        fn open(&self, locator: &Locator) -> Result<Transcript> {
            if self.fails {
                return Err(Error::Unsupported {
                    agent: self.id,
                    what: "fixture transcript",
                });
            }
            let id = match locator {
                Locator::Row { id, .. } => id,
                Locator::File { .. } => {
                    return Err(Error::Unsupported {
                        agent: self.id,
                        what: "fixture file transcript",
                    });
                }
            };
            let mut transcript = Transcript::new(id, self.id);
            let mut turn = Turn::new(Role::User);
            turn.blocks.push(Block::text(
                self.bodies.get(id).cloned().unwrap_or_default(),
            ));
            transcript.push(turn);
            if let Some(usage) = self.usage {
                let mut assistant = Turn::new(Role::Assistant);
                assistant.usage = Some(usage);
                assistant.model = self.model.clone();
                assistant.blocks.push(Block::text("answer"));
                transcript.push(assistant);
            }
            Ok(transcript)
        }
    }

    fn session(source: SourceId, id: &str, updated: OffsetDateTime) -> SessionSummary {
        SessionSummary {
            title: Some(format!("session {id}")),
            ..SessionSummary::new(
                id.to_owned(),
                source,
                updated,
                Locator::Row {
                    db: PathBuf::from("fixture.db"),
                    id: id.to_owned(),
                },
            )
        }
    }

    fn source(id: SourceId, bodies: &[(&str, &str)]) -> Box<dyn Source> {
        Box::new(FakeSource {
            id,
            bodies: bodies
                .iter()
                .map(|(id, body)| ((*id).to_owned(), (*body).to_owned()))
                .collect(),
            usage: None,
            model: None,
            fails: false,
        })
    }

    #[test]
    fn opening_legacy_docs_table_adds_cache_columns_without_losing_search_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE docs (
                source TEXT NOT NULL, session_id TEXT NOT NULL, locator_kind TEXT NOT NULL,
                locator_path TEXT NOT NULL, locator_id TEXT, freshness TEXT NOT NULL,
                title TEXT, workspace TEXT, updated INTEGER NOT NULL,
                UNIQUE (source, session_id)
             );
             CREATE VIRTUAL TABLE body USING fts5(text);
             INSERT INTO docs VALUES ('omp', 's', 'row', 'fixture.db', 's',
                 'row:0', 'legacy', '/workspace', 0);
             INSERT INTO body(rowid, text) VALUES (1, 'preserved needle');",
        )
        .unwrap();
        drop(conn);

        let index = Index::open(&path).unwrap();
        let columns: HashSet<String> = index
            .conn
            .prepare("SELECT name FROM pragma_table_info('docs')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(columns.is_superset(&HashSet::from([
            "tokens_input".to_owned(),
            "tokens_output".to_owned(),
            "cost".to_owned(),
            "turns".to_owned(),
            "first_prompt".to_owned(),
            "model_usage".to_owned(),
            "body_truncated".to_owned(),
            "body_limit".to_owned(),
            "reader_version".to_owned(),
            "body_bytes".to_owned(),
        ])));
        assert_eq!(index.search("preserved", 1).unwrap()[0].session_id, "s");
    }

    #[test]
    fn refresh_caches_authoritative_usage_per_session_and_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources = vec![source(SourceId::OpenCode, &[("one", "prompt text")])];
        let mut indexed = session(SourceId::OpenCode, "one", OffsetDateTime::UNIX_EPOCH);
        indexed.workspace = Some(PathBuf::from("/workspace"));
        indexed.usage = Some(Usage {
            input: 8,
            output: 13,
            cost: 1.25,
        });

        index.refresh(&[indexed], &sources).unwrap();

        assert_eq!(
            index.usage().unwrap().get(SourceId::OpenCode, "one"),
            Some(Usage {
                input: 8,
                output: 13,
                cost: 1.25,
            })
        );
        assert_eq!(
            index
                .usage_by_workspace()
                .unwrap()
                .get(&PathBuf::from("/workspace")),
            Some(&Usage {
                input: 8,
                output: 13,
                cost: 1.25,
            })
        );
    }

    #[test]
    fn refresh_caches_transcript_usage_and_first_prompt_when_tier_one_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources: Vec<Box<dyn Source>> = vec![Box::new(FakeSource {
            id: SourceId::Omp,
            bodies: BTreeMap::from([("one".to_owned(), "first prompt".to_owned())]),
            usage: Some(Usage {
                input: 21,
                output: 34,
                cost: 0.5,
            }),
            model: Some("model-a".to_owned()),
            fails: false,
        })];
        let session = session(SourceId::Omp, "one", OffsetDateTime::UNIX_EPOCH);

        index.refresh(&[session], &sources).unwrap();

        assert_eq!(
            index.usage().unwrap().get(SourceId::Omp, "one"),
            Some(Usage {
                input: 21,
                output: 34,
                cost: 0.5,
            })
        );
        assert_eq!(
            index
                .model_usage_per_session()
                .unwrap()
                .get(&(SourceId::Omp, "one".to_owned()))
                .and_then(|models| models.get("model-a")),
            Some(&Usage {
                input: 21,
                output: 34,
                cost: 0.5,
            })
        );
        assert_eq!(
            index
                .digest_data()
                .unwrap()
                .prompts
                .get(&(SourceId::Omp, "one".to_owned()))
                .map(String::as_str),
            Some("first prompt")
        );
    }

    #[test]
    fn unchanged_refresh_does_not_reparse_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources = vec![source(SourceId::Omp, &[("one", "alpha"), ("two", "beta")])];
        let sessions = vec![
            session(SourceId::Omp, "one", OffsetDateTime::UNIX_EPOCH),
            session(SourceId::Omp, "two", OffsetDateTime::UNIX_EPOCH),
        ];

        assert_eq!(index.refresh(&sessions, &sources).unwrap().reindexed, 2);
        let again = index.refresh(&sessions, &sources).unwrap();
        assert_eq!(again.reindexed, 0);
    }

    #[test]
    fn changing_one_freshness_key_reindexes_only_that_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources = vec![source(SourceId::Omp, &[("one", "alpha"), ("two", "beta")])];
        let initial = vec![
            session(SourceId::Omp, "one", OffsetDateTime::UNIX_EPOCH),
            session(SourceId::Omp, "two", OffsetDateTime::UNIX_EPOCH),
        ];
        index.refresh(&initial, &sources).unwrap();
        let changed = vec![
            session(
                SourceId::Omp,
                "one",
                OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1),
            ),
            session(SourceId::Omp, "two", OffsetDateTime::UNIX_EPOCH),
        ];

        assert_eq!(index.refresh(&changed, &sources).unwrap().reindexed, 1);
    }

    #[test]
    fn vanished_session_is_removed_from_search() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources = vec![source(SourceId::Omp, &[("gone", "vanishing needle")])];
        let sessions = vec![session(SourceId::Omp, "gone", OffsetDateTime::UNIX_EPOCH)];
        index.refresh(&sessions, &sources).unwrap();

        let stats = index.refresh(&[], &sources).unwrap();
        assert_eq!(stats.removed, 1);
        assert!(index.search("vanishing", 10).unwrap().is_empty());
    }

    #[test]
    fn unbalanced_quote_is_sanitized_before_fts() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources = vec![source(SourceId::Omp, &[("one", "needle in a haystack")])];
        let sessions = vec![session(SourceId::Omp, "one", OffsetDateTime::UNIX_EPOCH)];
        index.refresh(&sessions, &sources).unwrap();

        assert_eq!(index.search("\"needle", 10).unwrap().len(), 1);
    }

    #[test]
    fn failing_source_is_counted_without_aborting_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources: Vec<Box<dyn Source>> = vec![Box::new(FakeSource {
            id: SourceId::Claude,
            bodies: BTreeMap::new(),
            usage: None,
            model: None,
            fails: true,
        })];
        let sessions = vec![session(
            SourceId::Claude,
            "broken",
            OffsetDateTime::UNIX_EPOCH,
        )];

        let stats = index.refresh(&sessions, &sources).unwrap();
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.reindexed, 0);
    }
    #[test]
    fn larger_body_limit_reindexes_an_unchanged_truncated_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources = vec![source(
            SourceId::Omp,
            &[("one", "prefix 🦀 searchable-tail")],
        )];
        let sessions = vec![session(SourceId::Omp, "one", OffsetDateTime::UNIX_EPOCH)];

        let small = RefreshOptions {
            max_body: Some(10),
            ..RefreshOptions::default()
        };
        assert_eq!(
            index
                .refresh_with(&sessions, &sources, &small)
                .unwrap()
                .reindexed,
            1
        );
        assert!(index.search("searchable", 10).unwrap().is_empty());
        let indexed: String = index
            .conn
            .query_row("SELECT text FROM body", [], |row| row.get(0))
            .unwrap();
        assert_eq!(indexed, "prefix ");

        let large = RefreshOptions {
            max_body: Some(128),
            ..RefreshOptions::default()
        };
        assert_eq!(
            index
                .refresh_with(&sessions, &sources, &large)
                .unwrap()
                .reindexed,
            1
        );
        assert_eq!(index.search("searchable", 10).unwrap().len(), 1);
    }

    #[test]
    fn byte_cap_prunes_the_oldest_document_and_its_fts_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources = vec![source(
            SourceId::Omp,
            &[("old", "obsolete needle"), ("new", "lasting marker")],
        )];
        let sessions = vec![
            session(SourceId::Omp, "old", OffsetDateTime::UNIX_EPOCH),
            session(
                SourceId::Omp,
                "new",
                OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1),
            ),
        ];

        let options = RefreshOptions {
            max_bytes: Some(("lasting marker".len() + 1) as u64),
            ..RefreshOptions::default()
        };
        let stats = index.refresh_with(&sessions, &sources, &options).unwrap();
        assert_eq!(stats.removed, 1);
        assert!(index.search("obsolete", 10).unwrap().is_empty());
        assert_eq!(index.search("lasting", 10).unwrap().len(), 1);
        let docs: i64 = index
            .conn
            .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
            .unwrap();
        let bodies: i64 = index
            .conn
            .query_row("SELECT COUNT(*) FROM body", [], |row| row.get(0))
            .unwrap();
        assert_eq!((docs, bodies), (1, 1));
    }

    #[test]
    fn vacuum_reclaims_deleted_pages_without_breaking_remaining_search() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let discarded = "discarded ".repeat(30_000);
        let sources = vec![source(
            SourceId::Omp,
            &[("old", &discarded), ("keep", "durable search marker")],
        )];
        let sessions = vec![
            session(SourceId::Omp, "old", OffsetDateTime::UNIX_EPOCH),
            session(
                SourceId::Omp,
                "keep",
                OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1),
            ),
        ];
        index.refresh(&sessions, &sources).unwrap();
        index.refresh(&sessions[1..], &sources).unwrap();
        let before = index.size_bytes().unwrap();

        let reclaimed = index.vacuum().unwrap();

        assert!(reclaimed > 0);
        assert!(reclaimed < before);
        assert_eq!(index.search("durable", 10).unwrap().len(), 1);
    }

    #[test]
    fn usage_cache_is_local_only_even_with_an_absent_remote_display_label() {
        let cached = Usage {
            input: 12,
            output: 34,
            cost: 5.0,
        };
        let mut cache = UsageCache::default();
        cache.insert(SourceId::Omp, "same".into(), cached);
        let local = session(SourceId::Omp, "same", OffsetDateTime::UNIX_EPOCH);
        let mut remote = local.clone();
        remote.origin_label = Some("beta".into());
        remote.origin_id = Some("remote-origin".into());
        assert_eq!(cache.resolve(&local), Some(cached));
        assert_eq!(cache.resolve(&remote), None);
        let own_usage = Usage {
            input: 1,
            output: 2,
            cost: 3.0,
        };
        remote.usage = Some(own_usage);
        assert_eq!(cache.resolve(&remote), Some(own_usage));
        remote.origin_label = None;
        remote.usage = None;
        remote.routes.push(crate::model::AccessRoute {
            hops: vec![crate::model::RouteHop {
                origin_id: "remote-origin".into(),
                name: "beta".into(),
                ssh: "beta".into(),
                url: None,
                token_env: None,
                home: None,
            }],
        });
        let mut sessions = vec![local, remote];
        cache.fill(&mut sessions);
        assert_eq!(sessions[0].usage, Some(cached));
        assert_eq!(sessions[1].usage, None);
    }

    #[test]
    fn refresh_indexes_only_local_rows_and_ignores_colliding_remote_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let local = session(SourceId::Omp, "same", OffsetDateTime::UNIX_EPOCH);
        let mut remote = local.clone();
        remote.origin_label = Some("beta".into());
        remote.title = Some("remote snapshot".into());
        remote.updated += time::Duration::days(1);
        let sources = vec![source(SourceId::Omp, &[("same", "local secret")])];
        let stats = index.refresh(&[local, remote], &sources).unwrap();
        assert_eq!(stats.scanned, 1);
        assert_eq!(stats.reindexed, 1);
        let hits = index.search("secret", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title.as_deref(), Some("session same"));
        assert_eq!(hits[0].updated, OffsetDateTime::UNIX_EPOCH);
    }

    #[test]
    fn digest_prompts_and_model_usage_never_cross_into_remote_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let cached = Usage {
            input: 12,
            output: 34,
            cost: 5.0,
        };
        let sources: Vec<Box<dyn Source>> = vec![Box::new(FakeSource {
            id: SourceId::Omp,
            bodies: BTreeMap::from([("same".into(), "local secret".into())]),
            usage: Some(cached),
            model: Some("local-model".into()),
            fails: false,
        })];
        let mut local = session(SourceId::Omp, "same", OffsetDateTime::UNIX_EPOCH);
        local.origin_id = Some("local-origin".into());
        local.workspace = Some("/workspace".into());
        index
            .refresh(std::slice::from_ref(&local), &sources)
            .unwrap();
        let mut remote = local.clone();
        remote.origin_id = Some("remote-origin".into());
        remote.title = Some("remote title".into());
        remote.model = Some("remote-model".into());
        remote.routes.push(crate::model::AccessRoute {
            hops: vec![crate::model::RouteHop {
                origin_id: "remote-origin".into(),
                name: "beta".into(),
                ssh: "beta".into(),
                url: None,
                token_env: None,
                home: None,
            }],
        });
        let sessions = vec![local, remote];
        let digest =
            crate::output::digest::build(Some(&index), &sessions, OffsetDateTime::UNIX_EPOCH)
                .unwrap();
        let entries = &digest[0].1;
        let local_entry = entries
            .iter()
            .find(|entry| entry.title.as_deref() != Some("remote title"))
            .unwrap();
        let remote_entry = entries
            .iter()
            .find(|entry| entry.title.as_deref() == Some("remote title"))
            .unwrap();
        assert_eq!(local_entry.prompt.as_deref(), Some("local secret"));
        assert_eq!(local_entry.usage, Some(cached));
        assert_eq!(remote_entry.prompt.as_deref(), Some("remote title"));
        assert_eq!(remote_entry.usage, None);

        let rows = crate::output::usage::report(
            Some(&index),
            &sessions,
            crate::output::usage::Axis::Model,
            None,
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        let local_row = rows.iter().find(|row| row.key == "local-model").unwrap();
        let remote_row = rows.iter().find(|row| row.key == "remote-model").unwrap();
        assert_eq!(local_row.sessions, 1);
        assert_eq!(local_row.priced, 1);
        assert_eq!(local_row.usage, cached);
        assert_eq!(remote_row.sessions, 1);
        assert_eq!(remote_row.priced, 0);
        assert!(remote_row.usage.is_zero());
    }

    struct RestorePermissions(Vec<(PathBuf, std::fs::Permissions)>);

    impl RestorePermissions {
        fn lock(&mut self, path: &Path, mode: u32) {
            use std::os::unix::fs::PermissionsExt as _;

            let original = std::fs::metadata(path).unwrap().permissions();
            self.0.push((path.to_path_buf(), original));
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            for (path, permissions) in self.0.drain(..).rev() {
                let _ = std::fs::set_permissions(path, permissions);
            }
        }
    }

    #[test]
    fn open_read_only_missing_path_returns_not_found_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let missing_dir = dir.path().join("missing");
        let path = missing_dir.join("index.db");

        let error = Index::open_read_only(&path).err().unwrap();
        assert!(matches!(
            error,
            Error::Io { path: ref err_path, ref source }
                if err_path == &path && source.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(!missing_dir.exists());
        assert!(!path.exists());

        assert!(Index::open_read_only_if_present(&path).unwrap().is_none());
        assert!(!missing_dir.exists());

        // Existing corrupt files still surface as errors rather than missing.
        std::fs::create_dir_all(&missing_dir).unwrap();
        std::fs::write(&path, b"not a sqlite database").unwrap();
        assert!(matches!(
            Index::open_read_only_if_present(&path),
            Err(Error::Sqlite { .. })
        ));
    }

    #[test]
    fn open_read_only_reads_legacy_database_without_migrating_even_when_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let path = cache_dir.join("index.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE docs (
                source TEXT NOT NULL, session_id TEXT NOT NULL, locator_kind TEXT NOT NULL,
                locator_path TEXT NOT NULL, locator_id TEXT, freshness TEXT NOT NULL,
                title TEXT, workspace TEXT, updated INTEGER NOT NULL,
                UNIQUE (source, session_id)
             );
             CREATE VIRTUAL TABLE body USING fts5(text);
             INSERT INTO docs VALUES ('omp', 's', 'row', 'fixture.db', 's',
                 'row:0', 'legacy', '/workspace', 0);
             INSERT INTO body(rowid, text) VALUES (1, 'preserved needle');",
        )
        .unwrap();
        drop(conn);

        let mut guard = RestorePermissions(Vec::new());
        guard.lock(&path, 0o444);
        guard.lock(&cache_dir, 0o555);

        let index = Index::open_read_only(&path).unwrap();
        assert_eq!(index.stats().unwrap().docs, 1);
        assert_eq!(index.search("preserved", 10).unwrap()[0].session_id, "s");
        assert_eq!(
            index.search_where("preserved", 10, |_, _| true).unwrap()[0].session_id,
            "s"
        );
        assert_eq!(
            index.search_keys("preserved").unwrap(),
            HashSet::from([(SourceId::Omp, "s".to_owned())])
        );
        assert!(index.usage().unwrap().by_source.is_empty());
        assert!(index.usage_by_workspace().unwrap().is_empty());
        assert!(index.model_usage_per_session().unwrap().is_empty());
        assert!(index.usage_by_model().unwrap().is_empty());
        let digest = index.digest_data().unwrap();
        assert!(digest.prompts.is_empty());
        assert!(digest.usage.by_source.is_empty());

        let columns = index.docs_columns().unwrap();
        assert_eq!(columns.len(), 9);
        assert!(!columns.contains("tokens_input"));
        assert!(!columns.contains("first_prompt"));
        assert!(!columns.contains("model_usage"));
    }

    #[test]
    fn open_read_only_reads_wal_database_in_read_only_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let path = cache_dir.join("index.db");
        {
            let mut index = Index::open(&path).unwrap();
            index
                .conn
                .pragma_update(None, "journal_mode", "wal")
                .unwrap();
            let sources = vec![source(SourceId::OpenCode, &[("one", "wal needle")])];
            let mut indexed = session(SourceId::OpenCode, "one", OffsetDateTime::UNIX_EPOCH);
            indexed.usage = Some(Usage {
                input: 4,
                output: 6,
                cost: 0.25,
            });
            index.refresh(&[indexed], &sources).unwrap();
        }

        let mut guard = RestorePermissions(Vec::new());
        guard.lock(&path, 0o444);
        guard.lock(&cache_dir, 0o555);

        let index = Index::open_read_only(&path).unwrap();
        assert_eq!(index.stats().unwrap().docs, 1);
        assert_eq!(
            index.search_keys("needle").unwrap(),
            HashSet::from([(SourceId::OpenCode, "one".to_owned())])
        );
        assert_eq!(
            index.usage().unwrap().get(SourceId::OpenCode, "one"),
            Some(Usage {
                input: 4,
                output: 6,
                cost: 0.25,
            })
        );
    }

    #[test]
    fn search_keys_returns_all_matches_beyond_5000_while_search_preserves_ranking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        {
            let mut index = Index::open(&path).unwrap();
            let tx = index.conn.transaction().unwrap();
            {
                let mut insert_doc = tx
                    .prepare(
                        "INSERT INTO docs (
                            source, session_id, locator_kind, locator_path, locator_id,
                            freshness, title, workspace, updated, turns, model_usage,
                            body_truncated, reader_version
                         ) VALUES (
                            ?1, ?2, 'row', 'fixture.db', ?2, 'row:0', ?2, '/workspace', 0, 1,
                            '{}', 0, ?3
                         )",
                    )
                    .unwrap();
                let mut insert_body = tx
                    .prepare("INSERT INTO body (rowid, text) VALUES (?1, ?2)")
                    .unwrap();
                for i in 0..5000 {
                    let id = format!("omp-{i:04}");
                    insert_doc
                        .execute(params!["omp", id, READER_VERSION])
                        .unwrap();
                    let rowid = tx.last_insert_rowid();
                    insert_body
                        .execute(params![rowid, "commonneedle commonneedle commonneedle"])
                        .unwrap();
                }
                insert_doc
                    .execute(params!["codex", "codex-5001", READER_VERSION])
                    .unwrap();
                let rowid = tx.last_insert_rowid();
                let diluted = format!("commonneedle {}", "filler ".repeat(120));
                insert_body.execute(params![rowid, diluted]).unwrap();
            }
            tx.commit().unwrap();
        }

        let index = Index::open_read_only(&path).unwrap();
        let ranked = index.search("commonneedle", 5000).unwrap();
        assert_eq!(ranked.len(), 5000);
        assert!(ranked[0].snippet.contains("[commonneedle]"));
        assert!(
            ranked.iter().all(|hit| hit.session_id != "codex-5001"),
            "the diluted 5001st hit should rank below the 5000-row snippet cap"
        );

        let keys = index.search_keys("commonneedle").unwrap();
        assert_eq!(keys.len(), 5001);
        assert!(keys.contains(&(SourceId::Codex, "codex-5001".to_owned())));
        assert!(index.search_keys("").unwrap().is_empty());
        assert!(index.search_keys("---").unwrap().is_empty());
        assert_eq!(index.search_keys("\"commonneedle").unwrap().len(), 5001);
    }

    #[test]
    fn unchanged_refresh_skips_noop_metadata_writes_and_updates_only_changed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let mut index = Index::open(&path).unwrap();
        let sources: Vec<Box<dyn Source>> = vec![
            Box::new(FakeSource {
                id: SourceId::Omp,
                bodies: BTreeMap::from([
                    ("a".to_owned(), "alpha prompt".to_owned()),
                    ("b".to_owned(), "beta prompt".to_owned()),
                ]),
                usage: Some(Usage {
                    input: 10,
                    output: 20,
                    cost: 0.4,
                }),
                model: Some("model-x".to_owned()),
                fails: false,
            }),
            Box::new(FakeSource {
                id: SourceId::Codex,
                bodies: BTreeMap::from([("c".to_owned(), "gamma prompt".to_owned())]),
                usage: None,
                model: None,
                fails: false,
            }),
        ];
        let mut a = session(SourceId::Omp, "a", OffsetDateTime::UNIX_EPOCH);
        a.workspace = Some(PathBuf::from("/workspace/a"));
        let mut b = session(SourceId::Omp, "b", OffsetDateTime::UNIX_EPOCH);
        b.workspace = Some(PathBuf::from("/workspace/b"));
        let mut c = session(SourceId::Codex, "c", OffsetDateTime::UNIX_EPOCH);
        c.usage = Some(Usage {
            input: 7,
            output: 9,
            cost: 0.0,
        });
        let sessions = vec![a, b, c];

        assert_eq!(index.refresh(&sessions, &sources).unwrap().reindexed, 3);
        let total_bytes = index.indexed_body_bytes().unwrap();

        let observer = Connection::open(&path).unwrap();
        // Prime the observer's pager cache so PRAGMA data_version reflects commits.
        let _: i64 = observer
            .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
            .unwrap();
        let data_version = || -> i64 {
            observer
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .unwrap()
        };
        let total_changes = |conn: &Connection| -> i64 {
            conn.query_row("SELECT total_changes()", [], |row| row.get(0))
                .unwrap()
        };

        let dv_before = data_version();
        let changes_before = total_changes(&index.conn);
        let unchanged = index.refresh(&sessions, &sources).unwrap();
        assert_eq!(
            (unchanged.reindexed, unchanged.removed, unchanged.failed),
            (0, 0, 0)
        );
        assert_eq!(total_changes(&index.conn), changes_before);
        assert_eq!(data_version(), dv_before);

        let with_cap = index
            .refresh_with(
                &sessions,
                &sources,
                &RefreshOptions {
                    max_bytes: Some(total_bytes),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!(
            (with_cap.reindexed, with_cap.removed, with_cap.failed),
            (0, 0, 0)
        );
        assert_eq!(total_changes(&index.conn), changes_before);
        assert_eq!(data_version(), dv_before);

        // Changing metadata on only one row writes exactly that one row and preserves
        // its rowid and transcript-derived usage.
        let rowid_before: i64 = index
            .conn
            .query_row(
                "SELECT rowid FROM docs WHERE source = 'omp' AND session_id = 'a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut updated = sessions;
        updated[0].title = Some("renamed alpha".to_owned());
        let changes_before = total_changes(&index.conn);
        let stats = index.refresh(&updated, &sources).unwrap();
        assert_eq!((stats.reindexed, stats.removed, stats.failed), (0, 0, 0));
        assert_eq!(total_changes(&index.conn) - changes_before, 1);
        assert!(data_version() > dv_before);
        let rowid_after: i64 = index
            .conn
            .query_row(
                "SELECT rowid FROM docs WHERE source = 'omp' AND session_id = 'a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rowid_after, rowid_before);
        assert_eq!(
            index.search("alpha", 1).unwrap()[0].title.as_deref(),
            Some("renamed alpha")
        );
        assert_eq!(
            index.usage().unwrap().get(SourceId::Omp, "a"),
            Some(Usage {
                input: 10,
                output: 20,
                cost: 0.4,
            })
        );
    }

    #[test]
    fn refresh_batches_writes_without_holding_writer_lock_during_transcript_open() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct LockProbingSource {
            db_path: PathBuf,
            opens: AtomicUsize,
        }

        impl Source for LockProbingSource {
            fn id(&self) -> SourceId {
                SourceId::Omp
            }

            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }

            fn list(&self) -> Result<Vec<SessionSummary>> {
                Ok(Vec::new())
            }

            fn open(&self, locator: &Locator) -> Result<Transcript> {
                let id = match locator {
                    Locator::Row { id, .. } => id,
                    Locator::File { .. } => unreachable!(),
                };
                // A concurrent writer must be able to begin an IMMEDIATE transaction
                // without waiting while transcript I/O is in flight.
                let probe = Connection::open(&self.db_path).unwrap();
                probe.busy_timeout(Duration::ZERO).unwrap();
                probe
                    .execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
                    .expect("index writer lock must not be held during source.open");
                self.opens.fetch_add(1, Ordering::Relaxed);

                let mut transcript = Transcript::new(id, SourceId::Omp);
                let mut turn = Turn::new(Role::User);
                turn.blocks.push(Block::text(format!("batched body {id}")));
                transcript.push(turn);
                Ok(transcript)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index.db");
        let mut index = Index::open(&db_path).unwrap();
        // Exceed WRITE_BATCH_MAX_OPS so multiple batches flush mid-refresh.
        let count = WRITE_BATCH_MAX_OPS + 35;
        let sessions: Vec<SessionSummary> = (0..count)
            .map(|i| {
                session(
                    SourceId::Omp,
                    &format!("b-{i:04}"),
                    OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(i64::try_from(i).unwrap()),
                )
            })
            .collect();
        let sources: Vec<Box<dyn Source>> = vec![Box::new(LockProbingSource {
            db_path: db_path.clone(),
            opens: AtomicUsize::new(0),
        })];

        let stats = index.refresh(&sessions, &sources).unwrap();
        assert_eq!(stats.reindexed, count);
        assert_eq!(stats.failed, 0);
        assert_eq!(index.stats().unwrap().docs, count);
        assert_eq!(index.search("b-0150", 5).unwrap().len(), 1);
    }

    #[test]
    fn prune_to_preserves_exact_utf8_cap_empty_bodies_tie_order_and_indexed_plan() {
        struct OptionalBodySource {
            bodies: BTreeMap<String, String>,
        }

        impl Source for OptionalBodySource {
            fn id(&self) -> SourceId {
                SourceId::Omp
            }

            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }

            fn list(&self) -> Result<Vec<SessionSummary>> {
                Ok(Vec::new())
            }

            fn open(&self, locator: &Locator) -> Result<Transcript> {
                let id = match locator {
                    Locator::Row { id, .. } => id,
                    Locator::File { .. } => unreachable!(),
                };
                let mut transcript = Transcript::new(id, SourceId::Omp);
                if let Some(body) = self.bodies.get(id)
                    && !body.is_empty()
                {
                    let mut turn = Turn::new(Role::User);
                    turn.blocks.push(Block::text(body.clone()));
                    transcript.push(turn);
                }
                Ok(transcript)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();

        // Confirm the eviction query uses docs_updated without temp B-tree sorting
        // or scanning the FTS `body` table.
        let plan: Vec<String> = index
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT rowid, body_bytes
                 FROM docs
                 WHERE body_bytes IS NOT NULL
                 ORDER BY updated, rowid",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("docs_updated"),
            "expected docs_updated index scan, got: {joined}"
        );
        assert!(
            !joined.contains("TEMP B-TREE"),
            "eviction query must not sort in a temp B-tree: {joined}"
        );
        assert!(
            !joined.contains("body"),
            "eviction query must not scan FTS body table: {joined}"
        );

        let t0 = OffsetDateTime::UNIX_EPOCH;
        let t1 = t0 + time::Duration::seconds(10);
        let sources: Vec<Box<dyn Source>> = vec![Box::new(OptionalBodySource {
            bodies: BTreeMap::from([
                ("empty-oldest".to_owned(), String::new()), // 0 UTF-8 bytes
                ("tie-1".to_owned(), "🦀🦀".to_owned()),    // 8 + '\n' = 9 UTF-8 bytes
                ("tie-2".to_owned(), "ééé".to_owned()),     // 6 + '\n' = 7 UTF-8 bytes
                ("tie-3".to_owned(), "abcd".to_owned()),    // 4 + '\n' = 5 UTF-8 bytes
                ("newest".to_owned(), "xyz".to_owned()),    // 3 + '\n' = 4 UTF-8 bytes
            ]),
        })];
        let sessions = vec![
            session(SourceId::Omp, "empty-oldest", t0),
            session(SourceId::Omp, "tie-1", t0),
            session(SourceId::Omp, "tie-2", t0),
            session(SourceId::Omp, "tie-3", t0),
            session(SourceId::Omp, "newest", t1),
        ];

        // Total UTF-8 bytes = 0 + 9 + 7 + 5 + 4 = 25.
        let stats = index
            .refresh_with(
                &sessions,
                &sources,
                &RefreshOptions {
                    max_bytes: Some(25),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!(stats.removed, 0);
        assert_eq!(index.indexed_body_bytes().unwrap(), 25);

        // Cap of 16 bytes must evict empty-oldest (0) and tie-1 (9) in exact
        // (updated, rowid) order, leaving tie-2 (7) + tie-3 (5) + newest (4) = 16.
        let stats = index
            .refresh_with(
                &sessions,
                &sources,
                &RefreshOptions {
                    max_bytes: Some(16),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!(stats.removed, 2);
        assert_eq!(index.indexed_body_bytes().unwrap(), 16);
        let remaining: Vec<String> = index
            .conn
            .prepare("SELECT session_id FROM docs ORDER BY updated, rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(remaining, ["tie-2", "tie-3", "newest"]);

        // Cap of 15 bytes must evict tie-2 (7), leaving tie-3 (5) + newest (4) = 9.
        let stats = index
            .refresh_with(
                &sessions[2..],
                &sources,
                &RefreshOptions {
                    max_bytes: Some(15),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!(stats.removed, 1);
        assert_eq!(index.indexed_body_bytes().unwrap(), 9);
        let remaining: Vec<String> = index
            .conn
            .prepare("SELECT session_id FROM docs ORDER BY updated, rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(remaining, ["tie-3", "newest"]);

        // Cap of 0 bytes leaves only empty bodies if any (here evicts all non-empty).
        let stats = index
            .refresh_with(
                &sessions[3..],
                &sources,
                &RefreshOptions {
                    max_bytes: Some(0),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!(stats.removed, 2);
        assert_eq!(index.indexed_body_bytes().unwrap(), 0);
        assert_eq!(index.stats().unwrap().docs, 0);

        // With only a 0-byte doc and max_bytes = 0, nothing is evicted.
        let stats = index
            .refresh_with(
                &sessions[..1],
                &sources,
                &RefreshOptions {
                    max_bytes: Some(0),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!(stats.removed, 0);
        assert_eq!(index.stats().unwrap().docs, 1);
    }

    #[test]
    fn prune_to_backfills_pre_body_bytes_rows_once_without_reparsing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        // Create a pre-body_bytes schema database (with valid reader_version = READER_VERSION)
        // so rows should remain incremental without reparsing.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE docs (
                    source TEXT NOT NULL, session_id TEXT NOT NULL, locator_kind TEXT NOT NULL,
                    locator_path TEXT NOT NULL, locator_id TEXT, freshness TEXT NOT NULL,
                    title TEXT, workspace TEXT, updated INTEGER NOT NULL,
                    tokens_input INTEGER, tokens_output INTEGER, cost REAL,
                    turns INTEGER, first_prompt TEXT, model_usage TEXT NOT NULL DEFAULT '{{}}',
                    body_truncated INTEGER NOT NULL DEFAULT 0, body_limit INTEGER,
                    reader_version INTEGER NOT NULL DEFAULT 0,
                    UNIQUE (source, session_id)
                 );
                 CREATE VIRTUAL TABLE body USING fts5(text);
                 INSERT INTO docs VALUES (
                    'omp', 'old', 'row', 'fixture.db', 'old', 'row:0',
                    'session old', NULL, 0, NULL, NULL, NULL, 1, 'old body 🦀', '{{}}',
                    0, NULL, {READER_VERSION}
                 );
                 INSERT INTO body(rowid, text) VALUES (1, 'old body 🦀');
                 INSERT INTO docs VALUES (
                    'omp', 'new', 'row', 'fixture.db', 'new', 'row:1000000000',
                    'session new', NULL, 1, NULL, NULL, NULL, 1, 'keep me', '{{}}',
                    0, NULL, {READER_VERSION}
                 );
                 INSERT INTO body(rowid, text) VALUES (2, 'keep me');"
            ))
            .unwrap();
        }

        let mut index = Index::open(&path).unwrap();
        let failing_sources: Vec<Box<dyn Source>> = vec![Box::new(FakeSource {
            id: SourceId::Omp,
            bodies: BTreeMap::new(),
            usage: None,
            model: None,
            // Would fail if any row were reparsed.
            fails: true,
        })];
        let sessions = vec![
            session(SourceId::Omp, "old", OffsetDateTime::UNIX_EPOCH),
            session(
                SourceId::Omp,
                "new",
                OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1),
            ),
        ];

        // First refresh with a generous max_bytes backfills body_bytes without reparsing.
        let total = ("old body 🦀".len() + "keep me".len()) as u64;
        let first = index
            .refresh_with(
                &sessions,
                &failing_sources,
                &RefreshOptions {
                    max_bytes: Some(total),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!((first.reindexed, first.removed, first.failed), (0, 0, 0));
        let null_rows: i64 = index
            .conn
            .query_row(
                "SELECT COUNT(*) FROM docs WHERE body_bytes IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(null_rows, 0);

        // Second identical refresh performs zero writes.
        let changes_before: i64 = index
            .conn
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap();
        let second = index
            .refresh_with(
                &sessions,
                &failing_sources,
                &RefreshOptions {
                    max_bytes: Some(total),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!((second.reindexed, second.removed, second.failed), (0, 0, 0));
        let changes_after: i64 = index
            .conn
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap();
        assert_eq!(changes_after, changes_before);

        // Tighter cap evicts only the older migrated row without reparsing.
        let pruned = index
            .refresh_with(
                &sessions,
                &failing_sources,
                &RefreshOptions {
                    max_bytes: Some("keep me".len() as u64),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!((pruned.reindexed, pruned.removed, pruned.failed), (0, 1, 0));
        assert!(index.search("old", 10).unwrap().is_empty());
        assert_eq!(index.search("keep", 10).unwrap().len(), 1);
    }

    #[test]
    fn refresh_error_recovery_and_metadata_updated_order_hold_across_batches() {
        struct SelectiveSource {
            bodies: BTreeMap<String, String>,
            fail_ids: HashSet<String>,
        }

        impl Source for SelectiveSource {
            fn id(&self) -> SourceId {
                SourceId::Omp
            }

            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }

            fn list(&self) -> Result<Vec<SessionSummary>> {
                Ok(Vec::new())
            }

            fn open(&self, locator: &Locator) -> Result<Transcript> {
                let id = match locator {
                    Locator::Row { id, .. } => id.as_str(),
                    Locator::File { path } => path.file_stem().unwrap().to_str().unwrap(),
                };
                if self.fail_ids.contains(id) {
                    return Err(Error::Unsupported {
                        agent: SourceId::Omp,
                        what: "simulated read failure",
                    });
                }
                let mut transcript = Transcript::new(id, SourceId::Omp);
                let mut turn = Turn::new(Role::User);
                turn.blocks.push(Block::text(
                    self.bodies.get(id).cloned().unwrap_or_default(),
                ));
                transcript.push(turn);
                Ok(transcript)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();

        // Populate across more than one batch.
        let initial_count = WRITE_BATCH_MAX_OPS + 12;
        let mut bodies = BTreeMap::new();
        let mut initial_sessions = Vec::with_capacity(initial_count);
        for i in 0..initial_count {
            let id = format!("s-{i:04}");
            bodies.insert(id.clone(), format!("initial content {id}"));
            initial_sessions.push(session(
                SourceId::Omp,
                &id,
                OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(i64::try_from(i).unwrap()),
            ));
        }
        let initial_sources: Vec<Box<dyn Source>> = vec![Box::new(SelectiveSource {
            bodies: bodies.clone(),
            fail_ids: HashSet::new(),
        })];
        assert_eq!(
            index
                .refresh(&initial_sessions, &initial_sources)
                .unwrap()
                .reindexed,
            initial_count
        );

        // Next refresh: drop s-0000 (vanished), fail reindex on changed s-0001
        // (must keep old indexed content), succeed reindex on changed s-0002,
        // update title on unchanged s-0003, fail brand-new s-new-fail, and
        // include a session whose source is missing.
        let mut next_sessions = initial_sessions[1..].to_vec();
        next_sessions[0].updated += time::Duration::seconds(1000); // s-0001 changed -> fails open
        next_sessions[1].updated += time::Duration::seconds(1000); // s-0002 changed -> succeeds
        next_sessions[2].title = Some("edited title".to_owned()); // s-0003 metadata-only
        next_sessions.push(session(
            SourceId::Omp,
            "s-new-fail",
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(2000),
        ));
        next_sessions.push(session(
            SourceId::Claude,
            "missing-source",
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(2000),
        ));
        bodies.insert("s-0002".to_owned(), "updated marker two".to_owned());
        let next_sources: Vec<Box<dyn Source>> = vec![Box::new(SelectiveSource {
            bodies,
            fail_ids: HashSet::from(["s-0001".to_owned(), "s-new-fail".to_owned()]),
        })];

        let stats = index.refresh(&next_sessions, &next_sources).unwrap();
        assert_eq!(stats.reindexed, 1);
        assert_eq!(stats.removed, 1);
        assert_eq!(stats.failed, 3);
        assert!(index.search("s-0000", 5).unwrap().is_empty());
        assert_eq!(index.search("s-0001", 5).unwrap().len(), 1);
        assert_eq!(index.search("updated marker two", 5).unwrap().len(), 1);
        assert_eq!(
            index.search("s-0003", 5).unwrap()[0].title.as_deref(),
            Some("edited title")
        );
        let sum_recorded: i64 = index
            .conn
            .query_row("SELECT SUM(body_bytes) FROM docs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            u64::try_from(sum_recorded).unwrap(),
            index.indexed_body_bytes().unwrap()
        );

        // Verify metadata-only `updated` changes on file sessions are flushed before pruning.
        let file_dir = tempfile::tempdir().unwrap();
        let file_a = file_dir.path().join("file_a.jsonl");
        let file_b = file_dir.path().join("file_b.jsonl");
        std::fs::write(&file_a, "a").unwrap();
        std::fs::write(&file_b, "b").unwrap();
        let mut file_index = Index::open(&file_dir.path().join("index.db")).unwrap();
        let file_sources: Vec<Box<dyn Source>> = vec![Box::new(SelectiveSource {
            bodies: BTreeMap::from([
                ("file_a".to_owned(), "keep alpha".to_owned()),
                ("file_b".to_owned(), "drop bravo".to_owned()),
            ]),
            fail_ids: HashSet::new(),
        })];
        let mut sa = SessionSummary::new(
            "file_a".to_owned(),
            SourceId::Omp,
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(10),
            Locator::File { path: file_a },
        );
        let sb = SessionSummary::new(
            "file_b".to_owned(),
            SourceId::Omp,
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(20),
            Locator::File { path: file_b },
        );
        assert_eq!(
            file_index
                .refresh(&[sa.clone(), sb.clone()], &file_sources)
                .unwrap()
                .reindexed,
            2
        );
        // Bump file_a's metadata updated timestamp past file_b without modifying the file.
        sa.updated = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(30);
        let pruned = file_index
            .refresh_with(
                &[sa, sb],
                &file_sources,
                &RefreshOptions {
                    max_bytes: Some(("keep alpha".len() + 1) as u64),
                    ..RefreshOptions::default()
                },
            )
            .unwrap();
        assert_eq!(pruned.reindexed, 0);
        assert_eq!(pruned.removed, 1);
        assert_eq!(file_index.search("alpha", 5).unwrap().len(), 1);
        assert!(file_index.search("bravo", 5).unwrap().is_empty());
    }

    #[test]
    fn duplicate_session_keys_in_one_refresh_stay_consistent_in_batch() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = Index::open(&dir.path().join("index.db")).unwrap();
        let sources = vec![source(SourceId::Omp, &[("dup", "duplicate payload")])];
        let first = session(SourceId::Omp, "dup", OffsetDateTime::UNIX_EPOCH);
        let mut second = first.clone();
        second.title = Some("final title".to_owned());

        let stats = index.refresh(&[first, second], &sources).unwrap();
        assert_eq!(stats.reindexed, 1);
        assert_eq!(index.stats().unwrap().docs, 1);
        let hits = index.search("duplicate", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title.as_deref(), Some("final title"));
    }
}
