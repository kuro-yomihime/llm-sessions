//! `llm-sessions serve`: this machine's sessions over a token- or
//! scoped-key-authenticated HTTP and WebSocket API — read-only unless
//! `--allow-insert`.
//!
//! ```text
//! GET /v1/healthz                       no auth: {"ok", "version", "host", "insert"}
//! GET /v1/whoami                        any auth: caller name, id, scopes, expiry
//! GET /v1/hosts                         sessions:metadata: {"hosts": [{"label", "local", "hostname"?}]}
//! GET /v1/sessions?q=&limit=N&tz=±HH:MM sessions:metadata (body: needs sessions:read)
//! GET /v1/sessions/{id}                 sessions:metadata: Row
//! GET /v1/sessions/{id}/transcript      sessions:read: Transcript + {"redacted": false}
//! GET /v1/stats?since=&tz=±HH:MM        stats:read: aggregate counts and usage
//! GET /v1/federation/capabilities       server token: {"version", "origin_id"}
//! GET /v1/federation/list?path=&hops=   server token: FederationScan
//! GET /v1/stream                        sessions:metadata: WebSocket watched snapshots
//!
//! --allow-insert only (server token):
//! POST /v1/sessions/{id}/messages       {"message"} in, 202 {"delivery": Delivery} out
//! GET /v1/deliveries                    {"deliveries": [Delivery]}, newest first
//! GET /v1/deliveries/{id}               {"delivery": Delivery}
//! ```
//!
//! `origin`/`source` query parameters qualify the detail routes when
//! federated rows collide with local ids. Federation discovery is opt-in
//! (`--federate`): without it the server lists this machine only, even
//! with peers configured, and never contacts one.
//!
//! A Row is a [`crate::SessionSummary`] exactly as `list --json` prints it,
//! plus `status`: `{"status", "waitingReason", "statusSince"}` from
//! [`crate::runtime::status`] for watched sessions, `null` for the rest.
//! Watched means live, or written within `--status-window`: status needs
//! the transcript tail, and reading every body in a listing would break the
//! tier-1 rule.
//!
//! A Delivery is `{"id", "session": {"id", "source", "origin_id"}, "label",
//! "pid", "state", "reason", "started", "finished"}`; `state` is `pending`,
//! `delivered` or `failed`, and `reason` the agent CLI's last line when it
//! failed. The `insert` module owns it.
//!
//! Read-only by construction, not by a flag: without `--allow-insert` the
//! router registers GET routes and one WebSocket route, nothing else, so
//! there is no request that archives, indexes, edits hosts or reaches a
//! terminal. With it, the one write is the TUI's insert mode — a message
//! handed to the session's own agent CLI — and nothing else. Ids are
//! resolved against the latest scan and a session is opened through the
//! locator its own adapter produced; nothing a client sends becomes a path
//! or shell text. No resume command crosses the wire.
//!
//! Architecture: one poller owns a [`Loader`] and a persistent [`Fleet`],
//! rescans on a timer on a blocking thread, and publishes an immutable
//! snapshot through a `watch` channel. Handlers only read the
//! latest snapshot; the library is never re-entered from async code.
//!
//! Liveness reads `/proc`, so this is Linux-only like the rest of the
//! binary; `main` captures the local offset before this starts threads.

mod audit;
mod auth;
mod cors;
#[cfg(feature = "dashboard")]
mod dashboard;
mod insert;
mod poll;
mod router;
mod stream;

use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;
use tokio::sync::watch;

pub use self::auth::{AuthMode, admit, admit_with_keys};
pub use self::cors::parse_origin;
use crate::catalog::loader::Loader;
use crate::catalog::query::Query;
use crate::error::{Error, Result};
use crate::model::SourceId;
use crate::runtime::live::Fleet;
use crate::source;
use crate::storage::keys::{KeyStore, WatchedKeys};

/// Everything `llm-sessions serve` is told on its command line. No `Debug`:
/// it holds the token.
#[derive(Clone)]
pub struct Config {
    pub bind: SocketAddr,
    /// The shared secret; `None` only together with `no_auth`.
    pub token: Option<String>,
    /// Serve without a token. Refused unless `bind` is loopback.
    pub no_auth: bool,
    /// Reported by `/v1/healthz`; the system hostname when `None`.
    pub host_name: Option<String>,
    /// Time between rescans.
    pub poll: Duration,
    /// Sessions written this recently get a derived status even when no
    /// process is attached.
    pub status_window: Duration,
    /// Only these agents; empty for all.
    pub sources: Vec<SourceId>,
    /// A base query, in the `list -q` grammar, every published row matches.
    pub query: Option<String>,
    /// Gateway mode: also list the configured peers each scan and answer
    /// federation discovery through them. Default is this machine only.
    pub federate: bool,
    /// Browser origins, from [`parse_origin`], allowed to call the API
    /// cross-origin. Empty for none; refused together with `no_auth`.
    pub cors_origins: Vec<String>,
    /// `--allow-insert`: mount the message routes. Needs `--token`.
    pub insert: bool,
    /// Where to append JSONL audit entries (`None` disables file audit logging,
    /// e.g. under `--read-only`).
    pub audit_log: Option<PathBuf>,
    /// `--dashboard`: serve the web page at `/`.
    #[cfg(feature = "dashboard")]
    pub dashboard: bool,
}

/// Default audit log location (`$XDG_STATE_HOME/llm-sessions/api-audit.jsonl`).
pub fn default_audit_log(home: &Path) -> PathBuf {
    audit::AuditLog::default_path(home)
}

/// Serve until SIGINT or SIGTERM.
pub fn run(home: &Path, mut config: Config) -> Result<()> {
    let keys_path = KeyStore::default_path(home);
    let initial_keys = KeyStore::load_strict_at(&keys_path)
        .map_err(Error::Serve)?
        .unwrap_or_default();
    let has_active_keys = initial_keys.has_active(OffsetDateTime::now_utc());
    let auth = admit_with_keys(
        config.bind,
        config.token.take(),
        config.no_auth,
        has_active_keys,
    )
    .map_err(Error::Serve)?;
    if !auth.is_enforced() && !config.cors_origins.is_empty() {
        return Err(Error::Serve(
            "--cors-origin needs --token or an active API key: an allowed page would read every transcript without auth"
                .into(),
        ));
    }
    if auth.token().is_none() && config.insert {
        return Err(Error::Serve(
            "--allow-insert needs --token: anything that can reach the port would be able to message every agent"
                .into(),
        ));
    }
    let keys = Arc::new(WatchedKeys::watch(keys_path, initial_keys));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Serve(format!("starting the runtime: {e}")))?;
    let served = runtime.block_on(serve(home, config, auth, keys, has_active_keys));
    // A scan still running on a blocking thread must not hold the exit.
    runtime.shutdown_timeout(Duration::from_secs(1));
    served
}

async fn serve(
    home: &Path,
    config: Config,
    auth: AuthMode,
    keys: Arc<WatchedKeys>,
    has_active_keys: bool,
) -> Result<()> {
    // Bind before the first scan: a taken port should fail in milliseconds,
    // not after a quarter-second probe and a full listing.
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .map_err(|e| Error::Serve(format!("bind {}: {e}", config.bind)))?;
    let address = listener
        .local_addr()
        .map_err(|e| Error::Serve(format!("bind {}: {e}", config.bind)))?;

    let wanted = |sources: &mut Vec<Box<dyn source::Source>>| {
        if !config.sources.is_empty() {
            sources.retain(|source| config.sources.contains(&source.id()));
        }
    };
    let mut loader = Loader::new(home);
    wanted(&mut loader.sources);
    // Handlers open transcripts with their own adapters: the loader's
    // overlay holds a database connection, so it cannot be shared.
    let mut sources = source::all(home);
    wanted(&mut sources);
    let facts = Arc::new(poll::FactsCache::default());
    let base = Arc::new(Query::parse(config.query.as_deref().unwrap_or_default()));
    let mut poller = poll::Poller::new(
        loader,
        base.clone(),
        config.status_window,
        facts.clone(),
        config.federate,
        config.sources.clone(),
    );
    let (poller, first) = tokio::task::spawn_blocking(move || {
        poller.set_fleet(Fleet::probe());
        let first = poller.tick();
        (poller, first)
    })
    .await
    .map_err(|e| Error::Serve(format!("first scan panicked: {e}")))?;
    let listed = first.sessions.len();
    let (tx, rx) = watch::channel(Arc::new(first));
    let (stop, stopped) = watch::channel(false);
    let rescan = Arc::new(poll::Rescan::default());
    tokio::spawn(poll_forever(
        poller,
        tx,
        config.poll,
        rescan.clone(),
        stopped.clone(),
    ));
    let deliveries = config.insert.then(|| {
        let deliveries = Arc::new(insert::Deliveries::default());
        tokio::spawn(insert::reap_forever(
            deliveries.clone(),
            rescan,
            stopped.clone(),
        ));
        deliveries
    });

    if let Some(warning) = non_loopback_warning(address) {
        eprintln!("{warning}");
    }
    let host = config.host_name.clone().unwrap_or_else(system_hostname);
    let auth_label = match (&auth, has_active_keys) {
        (AuthMode::None, _) => "OFF",
        (AuthMode::Enforced { token: Some(_) }, true) => "by token and api keys",
        (AuthMode::Enforced { token: Some(_) }, false) => "by token",
        (AuthMode::Enforced { token: None }, _) => "by api keys",
    };
    eprintln!(
        "llm-sessions: serving {listed} session(s) on http://{address} as {host:?}, auth {auth_label}, {}{}",
        if config.federate {
            "federation gateway"
        } else {
            "local-only"
        },
        if config.insert {
            ", inserts allowed"
        } else {
            ""
        },
    );
    let audit = Arc::new(match config.audit_log {
        Some(path) => audit::AuditLog::to_file(path),
        None => audit::AuditLog::disabled(),
    });
    let app = Arc::new(router::App {
        auth,
        keys,
        audit,
        host,
        home: home.to_path_buf(),
        adapters: sources,
        snapshot: rx,
        facts,
        transcripts: router::TranscriptCache::default(),
        stopped,
        federate: config.federate,
        base,
        sources: config.sources.clone(),
        cors_origins: config.cors_origins.clone(),
        deliveries,
        #[cfg(feature = "dashboard")]
        dashboard: config.dashboard,
    });
    axum::serve(listener, router::router(app))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            eprintln!("llm-sessions: shutting down");
            // Streams and the poller watch this; open WebSockets would
            // otherwise hold a graceful shutdown forever.
            let _ = stop.send(true);
        })
        .await
        .map_err(|e| Error::Serve(e.to_string()))
}

/// Rescan every `every`, or sooner when `rescan` asks, publishing each
/// result. A panicking scan costs one tick, never the server.
async fn poll_forever(
    mut poller: poll::Poller,
    tx: watch::Sender<Arc<poll::Snapshot>>,
    every: Duration,
    rescan: Arc<poll::Rescan>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(every);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            () = rescan.requested() => interval.reset(),
            _ = stopped.changed() => return,
        }
        // Noted before the scan reads anything: what it publishes answers
        // the requests made by now, and only those.
        let ticket = rescan.begin();
        let joined = tokio::task::spawn_blocking(move || {
            let out = std::panic::catch_unwind(AssertUnwindSafe(|| poller.tick()));
            (poller, out)
        })
        .await;
        let Ok((back, out)) = joined else {
            eprintln!("llm-sessions: the poller was cancelled; serving the last scan");
            return;
        };
        poller = back;
        match out {
            Ok(snapshot) => {
                poll::publish(&tx, snapshot);
                rescan.published(ticket);
            }
            Err(_) => eprintln!("llm-sessions: a scan panicked; retrying next tick"),
        }
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let terminate = async {
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            // No SIGTERM handler: Ctrl-C still stops the server.
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
}

/// Warning line printed at startup when listening off loopback.
fn non_loopback_warning(address: SocketAddr) -> Option<String> {
    (!address.ip().to_canonical().is_loopback()).then(|| {
        format!(
            "llm-sessions: warning: binding non-loopback address {address} without TLS; put a TLS reverse proxy in front"
        )
    })
}

/// This machine's name, lowercased, for `/v1/healthz`.
fn system_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .ok()
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_loopback_warning_fires_only_off_loopback() {
        for loopback in ["127.0.0.1:8787", "[::1]:8787", "[::ffff:127.0.0.1]:8787"] {
            assert_eq!(non_loopback_warning(loopback.parse().unwrap()), None);
        }
        for exposed in ["0.0.0.0:8787", "[::]:8787", "192.168.1.5:8787"] {
            let warning = non_loopback_warning(exposed.parse().unwrap()).unwrap();
            assert!(warning.contains("non-loopback"), "{warning}");
            assert!(warning.contains(exposed), "{warning}");
        }
    }
}
