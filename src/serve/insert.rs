//! Insert mode over HTTP: `POST /v1/sessions/{id}/messages` hands one
//! message to a local session's agent through the TUI's local command
//! route, and `/v1/deliveries` reports what became of it.
//!
//! Opt-in (`--allow-insert`): the routes exist only then, so a server
//! started without the flag stays read-only by construction. The routing
//! policy is [`insert::route`], shared with the TUI's command harnesses —
//! one writer per conversation, subagents and remote rows refused —
//! proven against a fresh `/proc` read and a fresh listing at request
//! time, not the poller's last scan, by [`insert::reattribute`].
//! Configured gateway harnesses and SSH are the TUI's alone. The agent
//! writes the turn; this server only runs its CLI (or the pane delivery
//! script) and reports the exit.
//!
//! A delivery is `pending` until the agent exits, then `delivered` or
//! `failed`. The flip waits for a scan that began after the agent exited,
//! so a client that sees `delivered` and reads the transcript gets the turn
//! the agent wrote; while no such scan is published, it stays `pending`.
//! Finished records are kept for a while so a client that polls slowly
//! still finds its answer; pending ones are never dropped.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::watch;

use super::poll::{Rescan, lock};
use super::router::{ApiError, App, SessionQuery, qualifiers, resolve};
use crate::catalog::loader::local_scan;
use crate::model::{SessionKey, SessionSummary};
use crate::runtime::insert::{self, Delivery, Refusal};
use crate::runtime::live::Fleet;

/// Finished deliveries kept for `GET /v1/deliveries`; the oldest go first.
const RETAINED: usize = 64;

/// How often pending deliveries are checked on.
const REAP: Duration = Duration::from_millis(100);

/// How long a finished delivery waits for the rescan it asked for before
/// saying so and asking again. It is never reported without one.
const RESCAN_PATIENCE: Duration = Duration::from_secs(30);

/// Largest message body accepted, in bytes: far above any prompt a person
/// dictates, far below anything that would hurt to hold.
const MAX_BODY: usize = 1 << 20;

/// The routes, mounted only when inserts are allowed.
pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/v1/sessions/{id}/messages", post(post_message))
        .route("/v1/deliveries", get(deliveries))
        .route("/v1/deliveries/{id}", get(delivery))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Pending,
    Delivered,
    Failed,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }
}

/// One message and what became of it.
struct Record {
    id: u64,
    session: SessionKey,
    label: String,
    pid: Option<u32>,
    started: OffsetDateTime,
    outcome: Outcome,
    /// The agent CLI's last output line when it failed.
    reason: Option<String>,
    finished: Option<OffsetDateTime>,
    /// Held while the agent runs; taken once it has exited.
    handle: Option<Delivery>,
}

impl Record {
    fn json(&self) -> Value {
        let stamp = |at: OffsetDateTime| at.format(&Rfc3339).unwrap_or_default();
        json!({
            "id": self.id,
            "session": {
                "id": self.session.id,
                "source": self.session.source,
                "origin_id": self.session.origin_id,
            },
            "label": self.label,
            "pid": self.pid,
            "state": self.outcome.name(),
            "reason": self.reason,
            "started": stamp(self.started),
            "finished": self.finished.map(stamp),
        })
    }
}

#[derive(Default)]
struct Registry {
    next: u64,
    records: Vec<Record>,
}

impl Registry {
    /// Drop the oldest finished records beyond [`RETAINED`]; pending ones
    /// are never dropped.
    fn prune(&mut self) {
        let finished = self
            .records
            .iter()
            .filter(|record| record.outcome != Outcome::Pending)
            .count();
        let mut extra = finished.saturating_sub(RETAINED);
        self.records.retain(|record| {
            if extra > 0 && record.outcome != Outcome::Pending {
                extra -= 1;
                false
            } else {
                true
            }
        });
    }
}

/// A delivery whose agent has exited: its id and the agent's outcome, the
/// last line it printed when it failed.
type Exited = (u64, Result<(), String>);

/// Every delivery this server started, oldest first. Finished ones beyond
/// [`RETAINED`] are dropped, pending ones never.
#[derive(Default)]
pub(super) struct Deliveries {
    registry: Mutex<Registry>,
}

impl Deliveries {
    /// Run `command` for `session` and record it. Refused while an earlier
    /// message to the same session is still being delivered: two agent
    /// CLIs resuming one conversation would fork it.
    fn start(&self, session: &SessionSummary, command: &[String]) -> Result<Value, ApiError> {
        let key = session.identity();
        let mut registry = lock(&self.registry);
        if registry
            .records
            .iter()
            .any(|record| record.outcome == Outcome::Pending && record.session == key)
        {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "a message to this session is still being delivered",
            ));
        }
        let label = format!("{} {}", session.source, session.id);
        let handle = insert::send(
            label.clone(),
            command,
            insert::working_dir(session),
            insert::DEADLINE,
        );
        registry.next += 1;
        let record = Record {
            id: registry.next,
            session: key,
            label,
            pid: handle.pid,
            started: OffsetDateTime::now_utc(),
            outcome: Outcome::Pending,
            reason: None,
            finished: None,
            handle: Some(handle),
        };
        let json = record.json();
        registry.records.push(record);
        Ok(json)
    }

    /// Take the outcome of every agent that has exited. The records stay
    /// `pending` until [`Self::settle`]: a second message to that session
    /// is still refused while the turn it wrote is not yet scanned.
    fn reap(&self) -> Vec<Exited> {
        let mut registry = lock(&self.registry);
        let mut done = Vec::new();
        for record in &mut registry.records {
            if let Some(outcome) = record.handle.as_ref().and_then(Delivery::poll) {
                record.handle = None;
                done.push((record.id, outcome));
            }
        }
        done
    }

    /// Mark reaped deliveries done, once the scan that shows their turns
    /// is published.
    fn settle(&self, done: Vec<Exited>) {
        let now = OffsetDateTime::now_utc();
        let mut registry = lock(&self.registry);
        for (id, outcome) in done {
            if let Some(record) = registry.records.iter_mut().find(|record| record.id == id) {
                record.finished = Some(now);
                match outcome {
                    Ok(()) => record.outcome = Outcome::Delivered,
                    Err(reason) => {
                        record.outcome = Outcome::Failed;
                        record.reason = Some(reason);
                    }
                }
            }
        }
        registry.prune();
    }

    fn get(&self, id: u64) -> Option<Value> {
        lock(&self.registry)
            .records
            .iter()
            .find(|record| record.id == id)
            .map(Record::json)
    }

    /// Newest first.
    fn list(&self) -> Vec<Value> {
        lock(&self.registry)
            .records
            .iter()
            .rev()
            .map(Record::json)
            .collect()
    }
}

/// Watch the pending deliveries; each one that finishes asks for a rescan
/// and is reported once that scan is published.
pub(super) async fn reap_forever(
    deliveries: Arc<Deliveries>,
    rescan: Arc<Rescan>,
    stopped: watch::Receiver<bool>,
) {
    reap_every(deliveries, rescan, RESCAN_PATIENCE, stopped).await;
}

async fn reap_every(
    deliveries: Arc<Deliveries>,
    rescan: Arc<Rescan>,
    patience: Duration,
    mut stopped: watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(REAP);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = stopped.changed() => return,
        }
        let done = deliveries.reap();
        if done.is_empty() {
            continue;
        }
        // Asked only now that these agents have exited, so the scan that
        // answers began after they wrote their turns.
        let ticket = rescan.request();
        loop {
            tokio::select! {
                answered = tokio::time::timeout(patience, rescan.answered(ticket)) => {
                    if answered.is_ok() {
                        break;
                    }
                    eprintln!(
                        "llm-sessions: no rescan published in {}s; finished deliveries stay pending until one is",
                        patience.as_secs()
                    );
                    rescan.request();
                }
                _ = stopped.changed() => return,
            }
        }
        deliveries.settle(done);
    }
}

/// The registry behind the routes. They are mounted only with
/// `--allow-insert`, so a miss here is a route that does not exist.
fn deliveries_of(app: &App) -> Result<&Deliveries, ApiError> {
    app.deliveries
        .as_deref()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such route"))
}

#[derive(Deserialize)]
struct MessageBody {
    message: String,
}

/// Send one message. `202` with the delivery record; the agent's answer
/// lands in the transcript, not in this response.
async fn post_message(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Query(params): Query<SessionQuery>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let deliveries = deliveries_of(&app)?;
    let (origin, source) = qualifiers(&params)?;
    if body.len() > MAX_BODY {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("message body over {MAX_BODY} bytes"),
        ));
    }
    let body: MessageBody = serde_json::from_slice(&body).map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("expected a JSON object with a \"message\" string: {e}"),
        )
    })?;
    let message = body.message.trim().to_owned();
    if message.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "message is empty"));
    }
    let session = resolve(&app, &id, origin.as_deref(), source, true).await?;
    // Routing re-proves ownership now, against the kernel and the disk:
    // the poller's scan is a tick old, and a message must never resume a
    // session a live agent opened since — its own transcript or a
    // subagent's, even one spawned after that scan — nor one whose owners
    // cannot be seen. The listing is every local row, unfiltered: policy
    // decides what a client may see, never which processes hold a
    // conversation. The row routed and delivered is that listing's own, so
    // a transcript moved since the poll is judged, and run beside, where it
    // is now.
    let worker = app.clone();
    let (target, command) = tokio::task::spawn_blocking(move || {
        // The kernel first, the disk after: every transcript a process held
        // when the fleet was read existed by then, so this listing has its
        // row if one can be made of it; a subagent's that cannot is still
        // found by its path beneath the parent's artifact directory.
        let mut fleet = Fleet::default();
        fleet.refresh();
        let listed = local_scan(&worker.home, &worker.adapters).sessions;
        let target = insert::reattribute(&session, &listed, &fleet);
        let source = crate::source::find(&worker.adapters, target.source);
        let command = insert::route(&target, source, &fleet, &message)?;
        // A resume rests on the listing showing no holder. One that does
        // not show the session itself — its store failed to list, or it is
        // gone — shows none of its subagents either, so it proves nothing.
        if target.liveness.pid().is_none() && !listed.iter().any(|row| row.key() == target.key()) {
            return Err(Refusal::Unknown);
        }
        Ok((target, command))
    })
    .await
    .map_err(|e| ApiError::internal(format!("routing the message panicked: {e}")))?
    .map_err(|refusal| {
        let status = match refusal {
            Refusal::Remote | Refusal::Subagent => StatusCode::BAD_REQUEST,
            Refusal::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
            Refusal::Gone { .. } | Refusal::Unknown | Refusal::Unreachable { .. } => {
                StatusCode::CONFLICT
            }
        };
        ApiError::new(status, refusal.to_string())
    })?;
    let record = deliveries.start(&target, &command)?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "delivery": record }))))
}

async fn deliveries(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let deliveries = deliveries_of(&app)?;
    Ok(Json(json!({ "deliveries": deliveries.list() })))
}

async fn delivery(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let deliveries = deliveries_of(&app)?;
    let id: u64 = id
        .parse()
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "no such delivery"))?;
    deliveries
        .get(id)
        .map(|record| Json(json!({ "delivery": record })))
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such delivery"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use axum::body::Body;
    use axum::http::{Method, Request, header};
    use tower::ServiceExt;

    use super::*;
    use crate::error::Result;
    use crate::model::{Liveness, Locator, SourceId, Transcript};
    use crate::serve::poll::Snapshot;
    use crate::serve::router::{TranscriptCache, router};
    use crate::source::Source;

    const TOKEN: &str = "s3cret";

    /// Lists `listed` (or fails to, when `None`) and resumes a session with
    /// `sh -c <script>`, so a test chooses how the store and the agent
    /// behave at request time; never opens anything.
    struct Fake {
        script: Option<&'static str>,
        listed: Option<Vec<SessionSummary>>,
    }

    impl Source for Fake {
        fn id(&self) -> SourceId {
            SourceId::Codex
        }
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn list(&self) -> Result<Vec<SessionSummary>> {
            self.listed.clone().ok_or_else(|| crate::Error::Io {
                path: PathBuf::from("/store"),
                source: std::io::ErrorKind::PermissionDenied.into(),
            })
        }
        fn open(&self, _locator: &Locator) -> Result<Transcript> {
            unreachable!("no route here opens a transcript")
        }
        fn insert_command(&self, id: &str, message: &str) -> Option<Vec<String>> {
            let script = self.script?;
            Some(vec![
                "sh".into(),
                "-c".into(),
                script.into(),
                "agent".into(),
                id.into(),
                message.into(),
            ])
        }
    }

    fn row(id: &str) -> SessionSummary {
        SessionSummary::new(
            id.into(),
            SourceId::Codex,
            OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap(),
            Locator::File {
                path: PathBuf::from(format!("/store/{id}.jsonl")),
            },
        )
    }

    fn harness(script: Option<&'static str>, allow: bool) -> (Arc<App>, Option<Arc<Deliveries>>) {
        let mut live = row("live-1");
        // pid 1 is never an agent CLI, so a fresh fleet never knows it.
        live.liveness = Liveness::Live { pid: 1 };
        let mut child = row("child");
        child.subagent = true;
        child.parent = Some("live-1".into());
        harness_with(
            script,
            allow,
            vec![live, row("idle-2"), row("idle-3"), child],
        )
    }

    /// A server whose last poll published `sessions`, as the store still
    /// lists them.
    fn harness_with(
        script: Option<&'static str>,
        allow: bool,
        sessions: Vec<SessionSummary>,
    ) -> (Arc<App>, Option<Arc<Deliveries>>) {
        let listed = Some(sessions.clone());
        app_with(Fake { script, listed }, allow, sessions)
    }

    fn app_with(
        store: Fake,
        allow: bool,
        sessions: Vec<SessionSummary>,
    ) -> (Arc<App>, Option<Arc<Deliveries>>) {
        let snapshot = Snapshot {
            sessions,
            ..Snapshot::default()
        };
        // Senders dropped: handlers only `borrow` the last value.
        let (_, rx) = watch::channel(Arc::new(snapshot));
        let (_, stopped) = watch::channel(false);
        let deliveries = allow.then(|| Arc::new(Deliveries::default()));
        let app = Arc::new(App {
            auth: super::super::auth::AuthMode::Enforced {
                token: Some(TOKEN.into()),
            },
            keys: Arc::new(crate::storage::keys::WatchedKeys::static_store(
                crate::storage::keys::KeyStore::default(),
            )),
            audit: Arc::new(super::super::audit::AuditLog::disabled()),
            host: "golden".into(),
            home: PathBuf::from("/nonexistent-home"),
            adapters: vec![Box::new(store)],
            snapshot: rx,
            facts: Arc::default(),
            transcripts: TranscriptCache::default(),
            stopped,
            federate: false,
            base: Arc::new(crate::catalog::query::Query::parse("")),
            sources: Vec::new(),
            cors_origins: Vec::new(),
            deliveries: deliveries.clone(),
            #[cfg(feature = "dashboard")]
            dashboard: false,
        });
        (app, deliveries)
    }

    async fn send(app: &Arc<App>, method: Method, uri: &str, body: &str) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = router(app.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn post(app: &Arc<App>, id: &str, message: &str) -> (StatusCode, Value) {
        let body = json!({ "message": message }).to_string();
        send(
            app,
            Method::POST,
            &format!("/v1/sessions/{id}/messages"),
            &body,
        )
        .await
    }

    async fn get(app: &Arc<App>, uri: &str) -> (StatusCode, Value) {
        send(app, Method::GET, uri, "").await
    }

    /// Poll the registry the way the reaper does until the agent exits.
    fn exited(deliveries: &Deliveries) -> Vec<Exited> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let done = deliveries.reap();
            if !done.is_empty() {
                return done;
            }
            assert!(Instant::now() < deadline, "the agent never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[tokio::test]
    async fn without_the_flag_there_is_no_write_route() {
        let (app, _) = harness(Some("exit 0"), false);
        let (status, body) = post(&app, "idle-2", "hello").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "no such route");
        assert_eq!(get(&app, "/v1/deliveries").await.0, StatusCode::NOT_FOUND);
        let (_, health) = get(&app, "/v1/healthz").await;
        assert_eq!(health["insert"], false);
    }

    #[tokio::test]
    async fn the_write_routes_need_the_token() {
        let (app, _) = harness(Some("exit 0"), true);
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/sessions/idle-2/messages")
            .body(Body::from(r#"{"message":"hi"}"#))
            .unwrap();
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let (_, health) = get(&app, "/v1/healthz").await;
        assert_eq!(health["insert"], true);
    }

    #[tokio::test]
    async fn a_bad_request_sends_nothing() {
        let (app, deliveries) = harness(Some("exit 0"), true);
        for (body, expected) in [
            ("", "expected a JSON object"),
            (r#"{"message":"   "}"#, "message is empty"),
            (r#"{"text":"hi"}"#, "expected a JSON object"),
        ] {
            let (status, answer) =
                send(&app, Method::POST, "/v1/sessions/idle-2/messages", body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            let error = answer["error"].as_str().unwrap();
            assert!(error.contains(expected), "{body}: {error}");
        }
        let oversized = json!({ "message": "x".repeat(MAX_BODY) }).to_string();
        let (status, answer) = send(
            &app,
            Method::POST,
            "/v1/sessions/idle-2/messages",
            &oversized,
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            answer["error"],
            format!("message body over {MAX_BODY} bytes")
        );
        let (status, _) = post(&app, "nope", "hello").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(deliveries.unwrap().list().is_empty());
    }

    #[tokio::test]
    async fn the_shared_routing_policy_refuses_over_http() {
        let (app, _) = harness(Some("exit 0"), true);
        let (status, body) = post(&app, "child", "hello").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["error"].as_str().unwrap().contains("subagent"));
        let (status, body) = post(&app, "live-1", "hello").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "session is open in pid 1, which is gone");

        let (app, _) = harness(None, true);
        let (status, body) = post(&app, "idle-2", "hello").await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["error"], "insert mode does not support codex yet");
    }

    /// A `codex` holding a transcript open, killed when dropped.
    struct Holder(std::process::Child);

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Start a `codex` that opens `path` and keeps it, once `/proc` shows
    /// both its name and the descriptor.
    async fn codex_holding(path: &std::path::Path) -> Holder {
        let owner = Holder(
            std::process::Command::new("bash")
                .args(["-c", r#"exec 3<"$1"; exec -a codex sleep 30"#, "bash"])
                .arg(path)
                .spawn()
                .unwrap(),
        );
        let pid = owner.0.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(std::fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|argv| argv.starts_with(b"codex\0"))
            && std::fs::read_link(format!("/proc/{pid}/fd/3")).is_ok_and(|held| held == path))
        {
            assert!(Instant::now() < deadline, "the owner never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        owner
    }

    /// A row idle at the last poll whose session an agent opened since is
    /// refused, not resumed: the request reattributes it against the
    /// kernel instead of trusting the poller's liveness.
    #[tokio::test]
    async fn a_session_opened_after_the_poll_is_not_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(dir.path())
            .unwrap()
            .join("opened-4.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let mut idle = row("opened-4");
        idle.locator = Locator::File { path: path.clone() };
        let (app, deliveries) = harness_with(Some("exit 0"), true, vec![idle]);

        // After that poll, a `codex` opens the transcript and keeps it.
        let owner = codex_holding(&path).await;
        let pid = owner.0.id();

        let (status, body) = post(&app, "opened-4", "hello").await;
        drop(owner);
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            format!("session is open in pid {pid}, which cannot take a message from here")
        );
        assert!(
            deliveries.unwrap().list().is_empty(),
            "no agent CLI was started"
        );
    }

    /// A transcript moved after the poll — its store bucket renamed — is
    /// judged where the request-time listing finds it: an agent holding it
    /// at its new path is refused, not resumed through the poller's stale
    /// locator, which nothing holds any more.
    #[tokio::test]
    async fn a_session_moved_after_the_poll_is_judged_where_it_is_now() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let old = root.join("work").join("moved-5.jsonl");
        std::fs::create_dir(root.join("work")).unwrap();
        std::fs::write(&old, "{}\n").unwrap();
        let mut polled = row("moved-5");
        polled.locator = Locator::File { path: old.clone() };

        // After that poll, the bucket is renamed and a `codex` opens the
        // transcript at its new path.
        std::fs::rename(root.join("work"), root.join("renamed-work")).unwrap();
        let path = root.join("renamed-work").join("moved-5.jsonl");
        let mut listed = polled.clone();
        listed.locator = Locator::File { path: path.clone() };
        let store = Fake {
            script: Some("exit 0"),
            listed: Some(vec![listed]),
        };
        let (app, deliveries) = app_with(store, true, vec![polled]);
        let owner = codex_holding(&path).await;
        let pid = owner.0.id();

        let (status, body) = post(&app, "moved-5", "hello").await;
        drop(owner);
        assert!(!old.exists(), "the polled locator names no file");
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            format!("session is open in pid {pid}, which cannot take a message from here")
        );
        assert!(
            deliveries.unwrap().list().is_empty(),
            "no agent CLI was started"
        );
    }

    /// A resume rests on the request-time listing showing no holder: a
    /// store that cannot list then shows none of the session's subagents
    /// either, so a row idle at the last poll is refused, not resumed.
    #[tokio::test]
    async fn a_session_its_store_cannot_list_now_is_not_resumed() {
        let store = Fake {
            script: Some("exit 0"),
            listed: None,
        };
        let (app, deliveries) = app_with(store, true, vec![row("idle-2")]);
        let (status, body) = post(&app, "idle-2", "hello").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "cannot tell whether a running agent holds the session, so it is not resumed"
        );
        assert!(
            deliveries.unwrap().list().is_empty(),
            "no agent CLI was started"
        );
    }

    #[tokio::test]
    async fn a_message_is_delivered_through_the_agent_and_reported() {
        let (app, deliveries) = harness(
            Some(r#"[ "$1" = idle-2 ] && [ "$2" = "run the tests" ] && exit 0; exit 9"#),
            true,
        );
        let deliveries = deliveries.unwrap();
        let (status, body) = post(&app, "idle-2", "  run the tests \n").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let record = &body["delivery"];
        assert_eq!(record["id"], 1);
        assert_eq!(record["state"], "pending");
        assert_eq!(record["session"]["id"], "idle-2");
        assert_eq!(record["session"]["source"], "codex");
        assert_eq!(record["label"], "codex idle-2");
        assert!(record["pid"].as_u64().is_some());

        let (status, body) = get(&app, "/v1/deliveries/1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["delivery"]["state"], "pending");

        let done = exited(&deliveries);
        assert_eq!(done, vec![(1, Ok(()))]);
        // Still pending until the rescan that shows the agent's turn.
        assert_eq!(deliveries.get(1).unwrap()["state"], "pending");
        deliveries.settle(done);
        let (_, body) = get(&app, "/v1/deliveries/1").await;
        assert_eq!(body["delivery"]["state"], "delivered");
        assert!(body["delivery"]["finished"].is_string());
        assert_eq!(body["delivery"]["reason"], Value::Null);

        let (status, body) = get(&app, "/v1/deliveries/2").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "no such delivery");
        assert_eq!(get(&app, "/v1/deliveries/x").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_failed_agent_reports_its_reason() {
        let (app, deliveries) = harness(Some("echo 'session not found' >&2; exit 3"), true);
        let deliveries = deliveries.unwrap();
        assert_eq!(post(&app, "idle-2", "hello").await.0, StatusCode::ACCEPTED);
        deliveries.settle(exited(&deliveries));
        let (_, body) = get(&app, "/v1/deliveries/1").await;
        assert_eq!(body["delivery"]["state"], "failed");
        assert_eq!(body["delivery"]["reason"], "session not found");
    }

    /// One writer per conversation holds across requests: a second message
    /// waits for the first agent to exit, while another session is free.
    #[tokio::test]
    async fn a_session_takes_one_message_at_a_time() {
        let (app, deliveries) = harness(Some("sleep 5"), true);
        let deliveries = deliveries.unwrap();
        assert_eq!(post(&app, "idle-2", "first").await.0, StatusCode::ACCEPTED);
        let (status, body) = post(&app, "idle-2", "second").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("still being delivered")
        );
        assert_eq!(
            post(&app, "idle-3", "elsewhere").await.0,
            StatusCode::ACCEPTED
        );
        let (_, body) = get(&app, "/v1/deliveries").await;
        let ids: Vec<u64> = body["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| record["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, [2, 1], "newest first");
        // Dropping the handles kills nothing; the fakes just sleep out.
        drop(deliveries);
    }

    /// Wait for delivery `id` to leave `pending`; its state then.
    async fn reported(deliveries: &Deliveries, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = deliveries.get(id).unwrap()["state"].clone();
            if state != "pending" {
                return state;
            }
            assert!(Instant::now() < deadline, "never reported");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Answer the reaper's request as the poller does: a scan begun now.
    fn scan(rescan: &Rescan) {
        let ticket = rescan.begin();
        rescan.published(ticket);
    }

    /// The reaper reports a delivery only after the poller published the
    /// scan it asked for, so the transcript a client reads next has the turn.
    #[tokio::test]
    async fn a_finished_delivery_is_reported_after_a_rescan() {
        let (app, deliveries) = harness(Some("exit 0"), true);
        let deliveries = deliveries.unwrap();
        let rescan = Arc::new(Rescan::default());
        let (_stop, stopped) = watch::channel(false);
        tokio::spawn(reap_forever(deliveries.clone(), rescan.clone(), stopped));
        assert_eq!(post(&app, "idle-2", "hello").await.0, StatusCode::ACCEPTED);

        // Stand in for the poller: answer the request after a visible delay.
        rescan.requested().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(deliveries.get(1).unwrap()["state"], "pending");
        scan(&rescan);
        assert_eq!(reported(&deliveries, 1).await, "delivered");
    }

    /// A scan already running when the agent exits may have read the
    /// session before its turn was written: publishing it answers nothing.
    /// Only the scan begun after the request does.
    #[tokio::test]
    async fn a_scan_in_flight_at_the_request_does_not_report_a_delivery() {
        let (app, deliveries) = harness(Some("exit 0"), true);
        let deliveries = deliveries.unwrap();
        let rescan = Arc::new(Rescan::default());
        let (_stop, stopped) = watch::channel(false);
        // An earlier request, already taken up: the scan for it begins,
        // and has read the rows, before the agent writes anything.
        rescan.request();
        rescan.requested().await;
        let in_flight = rescan.begin();
        tokio::spawn(reap_forever(deliveries.clone(), rescan.clone(), stopped));
        assert_eq!(post(&app, "idle-2", "hello").await.0, StatusCode::ACCEPTED);

        rescan.requested().await;
        rescan.published(in_flight);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(deliveries.get(1).unwrap()["state"], "pending");
        scan(&rescan);
        assert_eq!(reported(&deliveries, 1).await, "delivered");
    }

    /// A rescan that never comes leaves the delivery pending, and the reaper
    /// asks again, rather than reporting a turn no snapshot shows.
    #[tokio::test]
    async fn without_a_rescan_a_delivery_stays_pending() {
        let (app, deliveries) = harness(Some("exit 0"), true);
        let deliveries = deliveries.unwrap();
        let rescan = Arc::new(Rescan::default());
        let (_stop, stopped) = watch::channel(false);
        let patience = Duration::from_millis(100);
        tokio::spawn(reap_every(
            deliveries.clone(),
            rescan.clone(),
            patience,
            stopped,
        ));
        assert_eq!(post(&app, "idle-2", "hello").await.0, StatusCode::ACCEPTED);

        rescan.requested().await;
        for _ in 0..3 {
            tokio::time::timeout(Duration::from_secs(5), rescan.requested())
                .await
                .expect("asked again once its patience ran out");
        }
        assert_eq!(deliveries.get(1).unwrap()["state"], "pending");
        scan(&rescan);
        assert_eq!(reported(&deliveries, 1).await, "delivered");
    }

    #[test]
    fn finished_records_are_bounded_and_pending_ones_kept() {
        let deliveries = Deliveries::default();
        let slow = row("slow");
        let sleep: Vec<String> = vec!["sleep".into(), "5".into()];
        deliveries.start(&slow, &sleep).unwrap();
        let done: Vec<String> = vec!["true".into()];
        for n in 0..(RETAINED + 10) {
            deliveries.start(&row(&format!("s{n}")), &done).unwrap();
            // Settle each as it exits so the bound applies to finished ones.
            let finished = exited(&deliveries);
            deliveries.settle(finished);
        }
        let listed = deliveries.list();
        assert_eq!(listed.len(), RETAINED + 1);
        assert!(
            listed
                .iter()
                .any(|record| record["session"]["id"] == "slow")
        );
        assert!(
            deliveries.get(2).is_none(),
            "the oldest finished one is gone"
        );
    }
}
