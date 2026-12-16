//! What one scan needs, assembled once, and the lookups every frontend runs
//! against its result.
//!
//! The CLI, the TUI and `serve` all list the same rows from the same inputs:
//! every local adapter, the archive overlay, the configured remote hosts.
//! A [`Loader`] owns those inputs, so a one-shot command builds it, scans
//! once and exits, while a long-running server keeps it and rescans on a
//! timer without rebuilding anything.
//!
//! Assembly lives here too: a listing is a local scan, stamped with this
//! machine's origin, extended through peers under a guarded request's own
//! branch, and merged — the one sequence behind `list`, the TUI's refresh
//! and both federation endpoints.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::thread;

use crate::catalog::query::Query;
use crate::catalog::scan::{Scan, scan_with};
use crate::error::{Error, Result};
use crate::federation::{DiscoveryContext, Guard};
use crate::model::{SessionSummary, SourceId, Transcript};
use crate::runtime::live::Fleet;
use crate::source::{self, Source, remote};
use crate::storage::index::Index;
use crate::storage::overlay::Overlay;

/// Whether a scan may fill blank tier-1 usage from the index cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cached {
    /// Presentation: show the best number available.
    Borrow,
    /// Index refresh: the cache is the output, so reading it back in would
    /// make a stale value immortal. Codex's corrected token split survived
    /// three full rebuilds this way before the loop was cut.
    Ignore,
}

/// Whether this scan waits on SSH or lists this machine only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remote {
    /// CLI: one blocking fetch per host, rows inline. A hung host costs at
    /// most its connect timeout, then becomes a failure line.
    Inline,
    /// Local rows only. The TUI's `remote::Cache` refreshes hosts
    /// off-thread so no frame ever blocks on a socket; `serve` publishes
    /// this machine's sessions and nothing it reaches over the network.
    Skip,
}

/// The inputs of a scan: adapters, archive state, remote hosts.
pub struct Loader {
    home: PathBuf,
    /// Every local adapter, for listing and for opening what a scan listed.
    pub sources: Vec<Box<dyn Source>>,
    /// Local archive state, when the state directory is usable.
    pub overlay: Option<Overlay>,
    /// Every configured remote host, whether or not a scan contacts it.
    pub hosts: Vec<remote::Host>,
    /// Why `hosts.json` could not be read, repeated in every scan's failures.
    config_failure: Option<String>,
}

impl Loader {
    pub fn new(home: &Path) -> Self {
        let (config, config_failure) = remote::Config::load(home);
        Self {
            home: home.to_path_buf(),
            sources: source::all(home),
            // The overlay is optional: a read-only or unwritable state
            // directory must degrade to "no archive state", never to a
            // failed launch.
            overlay: Overlay::open(&Overlay::default_path(home)).ok(),
            hosts: config.hosts.into_iter().map(remote::Host::new).collect(),
            config_failure,
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// One tier-1 listing.
    ///
    /// `fleet` attributes running processes to sessions; `None` falls back
    /// to mtime-based liveness, which costs nothing.
    pub fn scan(&self, fleet: Option<&Fleet>, cached: Cached, remote: Remote) -> Scan {
        let hosts: &[remote::Host] = match remote {
            Remote::Inline => &self.hosts,
            Remote::Skip => &[],
        };
        let mut scan = scan_with(&self.sources, self.overlay.as_ref(), fleet);
        match crate::federation::read_origin(&self.home) {
            Ok(origin) => {
                extend_from_origin(&mut scan, &self.sources, hosts, origin, &Guard::default());
            }
            Err(error) => scan.failures.push(format!(
                "origin identity unavailable; federation disabled: {error}"
            )),
        }
        scan.assemble();
        if cached == Cached::Borrow {
            borrow_cached_usage(&self.home, &mut scan);
        }
        if let Some(failure) = &self.config_failure {
            scan.failures.push(failure.clone());
        }
        scan
    }

    /// Open a session this loader's scan listed.
    pub fn open(&self, session: &SessionSummary) -> Result<Transcript> {
        open(&self.home, &self.sources, session)
    }
}

/// One guarded federation listing, the pipeline behind both endpoints of
/// the protocol — `federation list` over SSH and `/v1/federation/list`
/// over HTTP: a fresh scan of this machine, fleet-probed and overlaid for
/// the request, stamped with this origin and extended through the given
/// peers under the caller's own ancestors and hop budget, then assembled
/// with the index cache's help. The caller decides how an unreadable
/// local identity fails, contributes its peers, and publishes the result
/// under its own policy.
pub fn guarded_scan(
    home: &Path,
    sources: &[Box<dyn Source>],
    hosts: &[remote::Host],
    origin: &str,
    guard: &Guard,
) -> Scan {
    let fleet = Fleet::probe();
    let overlay = Overlay::open(&Overlay::default_path(home)).ok();
    let mut scan = scan_with(sources, overlay.as_ref(), Some(&fleet));
    extend_from_origin(&mut scan, sources, hosts, origin.to_owned(), guard);
    scan.assemble();
    borrow_cached_usage(home, &mut scan);
    scan
}

/// This machine's rows as `sources` list them now, stamped with its origin
/// as every listing's are, and nothing more: no liveness, archive state,
/// peers or borrowed usage. For a check that must see what is on disk at
/// the moment it acts, a transcript written since the last published scan
/// included, rather than what that scan saw.
pub fn local_scan(home: &Path, sources: &[Box<dyn Source>]) -> Scan {
    let mut scan = scan_with(sources, None, None);
    // Unstamped when the identity is unreadable, exactly as `Loader::scan`
    // leaves its rows then, so the two observations key rows alike.
    if let Ok(origin) = crate::federation::read_origin(home) {
        scan.attribute(Some(&origin));
    }
    scan.assemble();
    scan
}

/// OMP and Claude only record spend inside the transcript, so tier 1 cannot
/// price them. `llm-sessions index` already parsed those bodies; borrow its answer
/// rather than reparsing 280 MB to fill a column.
fn borrow_cached_usage(home: &Path, scan: &mut Scan) {
    borrow_cached_usage_at(&Index::default_path(home), scan);
}

fn borrow_cached_usage_at(path: &Path, scan: &mut Scan) {
    let Ok(index) = Index::open_read_only(path) else {
        return;
    };
    let Ok(cached) = index.usage() else { return };
    cached.fill(&mut scan.sessions);
}

/// Open a session through its local adapter or preferred access route, with
/// the scan's title and workspace.
///
/// Only a [`SessionSummary`] a scan produced can be opened: its locator is
/// the adapter's own, never built from a caller's input.
pub fn open(
    home: &Path,
    sources: &[Box<dyn Source>],
    session: &SessionSummary,
) -> Result<Transcript> {
    let mut transcript = if session.is_local() {
        let reader = source::find(sources, session.source).ok_or(Error::Unsupported {
            agent: session.source,
            what: "reading transcripts",
        })?;
        reader.open(&session.locator)?
    } else {
        let hop = session
            .preferred_route()
            .and_then(|route| route.hops.first())
            .ok_or_else(|| Error::Remote {
                host: session
                    .origin_label
                    .clone()
                    .unwrap_or_else(|| "remote".into()),
                message: "session has no access route".into(),
            })?;
        remote::Host::from_route_hop(hop, home).open(session, home)?
    };
    // Tier 1 already resolved title and workspace authoritatively (Codex
    // titles live in `state_5.sqlite`, not in the rollout; the scan also
    // canonicalized the path and rolled worktrees up). Prefer them.
    transcript.title = transcript.title.take().or_else(|| session.title.clone());
    transcript.workspace = session
        .workspace
        .clone()
        .or_else(|| transcript.workspace.take());
    Ok(transcript)
}

/// What an id, or a prefix of one, names in a listing.
#[derive(Debug)]
pub enum Resolved<'a> {
    One(&'a SessionSummary),
    Missing,
    /// Every candidate, in listing order.
    Ambiguous(Vec<&'a SessionSummary>),
}

/// Resolve an id or unique prefix. An exact id wins over longer ids it
/// prefixes; ids repeated across agents are ambiguous. The pool arrives
/// as an iterator so a caller can qualify first — by origin and source,
/// say — without copying the rows it narrows to.
pub fn resolve<'a>(
    sessions: impl IntoIterator<Item = &'a SessionSummary>,
    needle: &str,
) -> Resolved<'a> {
    let sessions: Vec<&SessionSummary> = sessions.into_iter().collect();
    let exact: Vec<&SessionSummary> = sessions
        .iter()
        .filter(|s| s.id == needle)
        .copied()
        .collect();
    let mut candidates = if exact.is_empty() {
        sessions
            .iter()
            .filter(|s| s.id.starts_with(needle))
            .copied()
            .collect::<Vec<_>>()
    } else {
        exact
    };
    match candidates.len() {
        0 => Resolved::Missing,
        1 => Resolved::One(candidates.remove(0)),
        _ => Resolved::Ambiguous(candidates),
    }
}

/// Sessions matching the query's `body:` terms, or `None` when it has none.
///
/// The parser is shared by every frontend, so `body:` has to mean the same
/// thing everywhere; it is answered by the index and fails without one.
pub fn body_hits(home: &Path, query: &Query) -> Option<Result<HashSet<(SourceId, String)>>> {
    body_hits_at(&Index::default_path(home), query)
}

fn body_hits_at(path: &Path, query: &Query) -> Option<Result<HashSet<(SourceId, String)>>> {
    if !query.needs_index() {
        return None;
    }
    let expression = query.body_query()?;
    // A read must not build or migrate the index: `Index::open` would create an
    // empty one and the caller could not tell "no matches" from "no index".
    Some(Index::open_read_only(path).and_then(|index| index.search_keys(&expression)))
}

fn query_hosts<T: Send>(
    hosts: &[remote::Host],
    panic_message: &str,
    query: impl Fn(&remote::Host) -> Result<T> + Sync,
) -> Vec<Result<T>> {
    thread::scope(|scope| {
        let query = &query;
        let handles: Vec<_> = hosts
            .iter()
            .map(|host| (host.name(), scope.spawn(move || query(host))))
            .collect();
        handles
            .into_iter()
            .map(|(name, handle)| {
                handle.join().unwrap_or_else(|_| {
                    Err(Error::Remote {
                        host: name.to_owned(),
                        message: panic_message.to_owned(),
                    })
                })
            })
            .collect()
    })
}

/// Merge independent branches. A failure on one route never suppresses another.
fn extend_scan(
    scan: &mut Scan,
    sources: &[Box<dyn Source>],
    hosts: &[remote::Host],
    context: &DiscoveryContext,
) {
    if context.remaining_hops == 0 {
        // The budget is spent, and "truncated" is a claim about what it
        // cut off. A peer whose origin this branch already visited would
        // have answered nothing anyway — budget or not — so only a peer
        // outside the branch makes the claim true. Learning a peer's
        // origin costs the same probe a budgeted scan pays, in parallel
        // like one, and a probe never recurses. A peer that cannot even
        // answer its probe is reported for that, not claimed as truncated.
        let mut truncated = false;
        let probes = query_hosts(hosts, "origin probe panicked", |host| {
            host.origin_id()
                .map(|origin| !context.visited.iter().any(|visited| visited == origin))
        });
        for probe in probes {
            match probe {
                Ok(outside_branch) => {
                    truncated |= outside_branch;
                }
                Err(error) => scan.failures.push(error.to_string()),
            }
        }
        if truncated {
            scan.failures
                .push("federation discovery truncated at hop limit".into());
        }
        return;
    }
    let results = query_hosts(hosts, "remote listing panicked", |host| {
        host.list_with(sources, context)
    });
    for result in results {
        match result {
            Ok(branch) => scan.extend(branch),
            Err(error) => scan.failures.push(error.to_string()),
        }
    }
}

/// The shared discovery step of every listing: stamp the local scan with
/// this instance's origin, then extend it through the given peers under
/// the request's own branch and remaining depth.
fn extend_from_origin(
    scan: &mut Scan,
    sources: &[Box<dyn Source>],
    hosts: &[remote::Host],
    origin: String,
    guard: &Guard,
) {
    scan.attribute(Some(&origin));
    let mut context = DiscoveryContext {
        visited: guard.visited.clone(),
        remaining_hops: guard.hops,
    };
    context.visited.push(origin);
    extend_scan(scan, sources, hosts, &context);
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use time::OffsetDateTime;

    use super::*;
    use crate::model::Locator;

    fn row(source: SourceId, id: &str) -> SessionSummary {
        SessionSummary::new(
            id.into(),
            source,
            OffsetDateTime::UNIX_EPOCH,
            Locator::File {
                path: PathBuf::from(format!("/s/{id}.jsonl")),
            },
        )
    }

    #[test]
    fn an_exact_id_wins_over_the_longer_ids_it_prefixes() {
        let rows = [
            row(SourceId::Omp, "abc"),
            row(SourceId::Omp, "abcdef"),
            row(SourceId::Claude, "abd"),
        ];
        assert!(matches!(resolve(&rows, "abc"), Resolved::One(s) if s.id == "abc"));
        assert!(matches!(resolve(&rows, "abcd"), Resolved::One(s) if s.id == "abcdef"));
        assert!(matches!(resolve(&rows, "ab"), Resolved::Ambiguous(c) if c.len() == 3));
        assert!(matches!(resolve(&rows, "x"), Resolved::Missing));
    }

    /// Ids are unique within an agent, not across agents.
    #[test]
    fn an_id_two_agents_share_is_ambiguous() {
        let rows = [row(SourceId::Omp, "same"), row(SourceId::Codex, "same")];
        assert!(matches!(resolve(&rows, "same"), Resolved::Ambiguous(c) if c.len() == 2));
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
    fn cached_usage_and_body_hits_never_create_a_missing_index() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache/llm-sessions");
        let path = cache_dir.join("index.db");

        let mut scan = Scan {
            sessions: vec![row(SourceId::Omp, "one")],
            ..Scan::default()
        };
        borrow_cached_usage_at(&path, &mut scan);
        assert_eq!(scan.sessions[0].usage, None);
        assert!(!cache_dir.exists());
        assert!(!path.exists());

        assert!(body_hits_at(&path, &Query::parse("source:omp")).is_none());
        assert!(!cache_dir.exists());

        let result = body_hits_at(&path, &Query::parse("body:needle")).unwrap();
        assert!(matches!(
            result,
            Err(Error::Io { path: err_path, source })
                if err_path == path && source.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(!cache_dir.exists());
        assert!(!path.exists());
    }

    #[test]
    fn read_only_legacy_index_serves_body_hits_and_cached_usage_without_migration() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let path = cache_dir.join("index.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE docs (
                source TEXT NOT NULL, session_id TEXT NOT NULL, locator_kind TEXT NOT NULL,
                locator_path TEXT NOT NULL, locator_id TEXT, freshness TEXT NOT NULL,
                title TEXT, workspace TEXT, updated INTEGER NOT NULL,
                UNIQUE (source, session_id)
             );
             CREATE VIRTUAL TABLE body USING fts5(text);
             INSERT INTO docs VALUES ('omp', 'legacy-1', 'row', 'fixture.db', 'legacy-1',
                 'row:0', 'legacy', '/workspace', 0);
             INSERT INTO body(rowid, text) VALUES (1, 'preserved needle');",
        )
        .unwrap();
        drop(conn);

        let mut guard = RestorePermissions(Vec::new());
        guard.lock(&path, 0o444);
        guard.lock(&cache_dir, 0o555);

        let mut scan = Scan {
            sessions: vec![row(SourceId::Omp, "legacy-1")],
            ..Scan::default()
        };
        borrow_cached_usage_at(&path, &mut scan);
        assert_eq!(scan.sessions[0].usage, None);

        let hits = body_hits_at(&path, &Query::parse("body:preserved"))
            .unwrap()
            .unwrap();
        assert_eq!(
            hits,
            HashSet::from([(SourceId::Omp, "legacy-1".to_owned())])
        );
    }

    #[test]
    fn body_hits_keeps_the_5001st_hit_for_metadata_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        drop(Index::open(&path).unwrap());
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        let tx = conn.transaction().unwrap();
        {
            let mut insert_doc = tx
                .prepare(
                    "INSERT INTO docs (
                        source, session_id, locator_kind, locator_path, locator_id,
                        freshness, title, workspace, updated, turns, model_usage,
                        body_truncated, reader_version
                     ) VALUES (
                        ?1, ?2, 'row', 'fixture.db', ?2, 'row:0', ?2, '/workspace', 0, 1,
                        '{}', 0, 2
                     )",
                )
                .unwrap();
            let mut insert_body = tx
                .prepare("INSERT INTO body (rowid, text) VALUES (?1, ?2)")
                .unwrap();
            for i in 0..5000 {
                let id = format!("omp-{i:04}");
                insert_doc.execute(rusqlite::params!["omp", id]).unwrap();
                let rowid = tx.last_insert_rowid();
                insert_body
                    .execute(rusqlite::params![
                        rowid,
                        "commonneedle commonneedle commonneedle"
                    ])
                    .unwrap();
            }
            insert_doc
                .execute(rusqlite::params!["codex", "codex-5001"])
                .unwrap();
            let rowid = tx.last_insert_rowid();
            let diluted = format!("commonneedle {}", "filler ".repeat(120));
            insert_body
                .execute(rusqlite::params![rowid, diluted])
                .unwrap();
        }
        tx.commit().unwrap();
        drop(conn);

        let query = Query::parse("body:commonneedle source:codex");
        let hits = body_hits_at(&path, &query).unwrap().unwrap();
        assert_eq!(hits.len(), 5001);
        assert!(hits.contains(&(SourceId::Codex, "codex-5001".to_owned())));

        let sessions = [
            row(SourceId::Omp, "omp-0000"),
            row(SourceId::Codex, "codex-5001"),
        ];
        let filters = crate::catalog::query::Filters {
            query: &query,
            hits: Some(&hits),
            show_archived: false,
            live_only: false,
        };
        let matched: Vec<&str> = sessions
            .iter()
            .filter(|session| crate::catalog::query::eligible(session, &filters))
            .map(|session| session.id.as_str())
            .collect();
        assert_eq!(matched, ["codex-5001"]);
    }
}
