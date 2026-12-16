//! The routes: GET only, plus the one WebSocket upgrade — and, only with
//! `--allow-insert`, the message routes of [`super::insert`].

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::watch;

use super::audit::{self, AuditHandle, AuditLog};
use super::auth::{self, AuthMode, Principal};
use super::cors;
use super::poll::{FactsCache, Key, Row, Snapshot, lock, policy_filter, status_now};
use super::stream;
use crate::catalog::loader::{self, Resolved, body_hits, guarded_scan};
use crate::catalog::query::{self, Filters};
use crate::federation::{Guard, Invalid, MAX_HOPS, valid_origin};
use crate::model::{SessionSummary, SourceId, Usage, normalize_origin};
use crate::source::{Source, remote};
use crate::storage::keys::{Scope, WatchedKeys};

/// Rows `/v1/sessions` returns without `limit`, as `list` prints.
const DEFAULT_LIMIT: usize = 50;

/// Serialized transcripts kept for repeat reads. Small: a transcript is
/// opened on request, never in the poll loop, and can run to megabytes.
const CACHED_TRANSCRIPTS: usize = 16;

pub(super) struct App {
    pub auth: AuthMode,
    pub keys: Arc<WatchedKeys>,
    pub audit: Arc<AuditLog>,
    pub host: String,
    pub home: PathBuf,
    /// Local adapters, for opening what the snapshot lists.
    pub adapters: Vec<Box<dyn Source>>,
    pub snapshot: watch::Receiver<Arc<Snapshot>>,
    pub facts: Arc<FactsCache>,
    pub transcripts: TranscriptCache,
    /// Flips once, on shutdown; open streams close on it.
    pub stopped: watch::Receiver<bool>,
    /// Gateway mode: federation discovery may contact the configured
    /// peers. Local-only (the default) answers with this machine's rows
    /// whatever the peer configuration says.
    pub federate: bool,
    /// The base query every published row matches, as on the command line.
    pub base: Arc<query::Query>,
    /// The `--source` allow-list; empty for all.
    pub sources: Vec<SourceId>,
    /// `--cors-origin`: exact origins whose pages may read responses.
    pub cors_origins: Vec<String>,
    /// `--allow-insert`: the deliveries started over HTTP. `None` mounts
    /// no write route at all.
    pub deliveries: Option<Arc<super::insert::Deliveries>>,
    /// `--dashboard`: answer `/` with the web page.
    #[cfg(feature = "dashboard")]
    pub dashboard: bool,
}

pub(super) fn router(app: Arc<App>) -> Router {
    let metadata = Router::new()
        .route("/v1/sessions", get(sessions))
        .route("/v1/hosts", get(hosts))
        .route("/v1/sessions/{id}", get(session))
        .route_layer(middleware::from_fn(|req, next| {
            auth::require_scope(Scope::SESSIONS_METADATA, req, next)
        }));
    let transcripts = Router::new()
        .route("/v1/sessions/{id}/transcript", get(transcript))
        .route_layer(middleware::from_fn(|req, next| {
            auth::require_scope(Scope::SESSIONS_READ, req, next)
        }));
    let stats_route =
        Router::new()
            .route("/v1/stats", get(stats))
            .route_layer(middleware::from_fn(|req, next| {
                auth::require_scope(Scope::STATS_READ, req, next)
            }));
    let mut privileged = Router::new()
        .route("/v1/federation/capabilities", get(federation_capabilities))
        .route("/v1/federation/list", get(federation_list));
    if app.deliveries.is_some() {
        privileged = privileged.merge(super::insert::routes());
    }
    let privileged = privileged.route_layer(middleware::from_fn(auth::require_server_privilege));
    let rest = Router::new()
        .route("/v1/whoami", get(whoami))
        .merge(metadata)
        .merge(transcripts)
        .merge(stats_route)
        .merge(privileged)
        .route_layer(middleware::from_fn_with_state(app.clone(), auth::bearer));
    let stream = Router::new()
        .route("/v1/stream", get(stream))
        .route_layer(middleware::from_fn(|req, next| {
            auth::require_scope(Scope::SESSIONS_METADATA, req, next)
        }))
        .route_layer(middleware::from_fn_with_state(
            app.clone(),
            auth::bearer_or_query,
        ));
    let api = Router::new()
        .merge(rest)
        .merge(stream)
        .route_layer(middleware::from_fn_with_state(
            app.clone(),
            audit::log_request,
        ));
    let routes = Router::new().route("/v1/healthz", get(healthz)).merge(api);
    // The page is public, like healthz: it carries no data or secret.
    #[cfg(feature = "dashboard")]
    let routes = if app.dashboard {
        routes.route("/", get(super::dashboard::page))
    } else {
        routes
    };
    routes
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "no such route") })
        .layer(middleware::from_fn_with_state(
            app.clone(),
            auth::valid_host,
        ))
        // Outermost: a preflight never reaches auth, and every answer,
        // errors and the fallback included, carries the allow headers.
        .layer(middleware::from_fn_with_state(app.clone(), cors::cors))
        .with_state(app)
}

/// `{"error": "..."}` with a status code.
#[derive(Debug)]
pub(super) struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub(super) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized")
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    pub(super) fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// `insert` says whether `POST /v1/sessions/{id}/messages` exists, so a
/// client can offer sending only where it works.
async fn healthz(State(app): State<Arc<App>>) -> Json<serde_json::Value> {
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "host": app.host,
        "insert": app.deliveries.is_some(),
    }))
}

/// Caller identity and granted scopes so clients know what they may call.
async fn whoami(Extension(principal): Extension<Principal>) -> Json<serde_json::Value> {
    let scopes = principal.reported_scopes();
    match &principal {
        Principal::Key(key) => Json(json!({
            "auth": "key",
            "id": key.id,
            "name": key.name,
            "scopes": scopes,
            "expiresAt": key.expires_at.and_then(|at| at.format(&Rfc3339).ok()),
        })),
        Principal::ServerToken => Json(json!({
            "auth": "token",
            "id": serde_json::Value::Null,
            "name": "server-token",
            "scopes": scopes,
            "expiresAt": serde_json::Value::Null,
        })),
        Principal::NoAuth => Json(json!({
            "auth": "none",
            "id": serde_json::Value::Null,
            "name": serde_json::Value::Null,
            "scopes": scopes,
            "expiresAt": serde_json::Value::Null,
        })),
    }
}

#[derive(Deserialize)]
struct StatsQuery {
    since: Option<String>,
    tz: Option<String>,
}

#[derive(Default)]
struct Bucket {
    sessions: usize,
    live: usize,
    with_usage: usize,
    usage: Usage,
}

impl Bucket {
    fn add(&mut self, live: bool, usage: Option<Usage>) {
        self.sessions += 1;
        if live {
            self.live += 1;
        }
        if let Some(usage) = usage {
            self.with_usage += 1;
            self.usage.input = self.usage.input.saturating_add(usage.input);
            self.usage.output = self.usage.output.saturating_add(usage.output);
            self.usage.cost += usage.cost;
        }
    }
}

/// Filter and group by last update, assigning whole-session usage to that
/// day rather than estimating daily spend (`stats:read`).
///
/// `byWorkspace` exposes filesystem paths, so it is included only when the
/// caller also holds `sessions:metadata`; stats-only keys still receive
/// `totals.workspaces`.
async fn stats(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Principal>,
    Query(params): Query<StatsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let offset = match params.tz.as_deref() {
        None => time::UtcOffset::UTC,
        Some(text) => parse_offset(text).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("invalid tz {text:?}: use a UTC offset like +02:00 (send + as %2B)"),
            )
        })?,
    };
    let now_local = OffsetDateTime::now_utc().to_offset(offset);
    let since = match params.since.as_deref() {
        None => None,
        Some(text) => Some(crate::clock::parse_since(text, now_local).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("invalid since {text:?}: use today, yesterday, 24h, 7d, 2w, or RFC 3339"),
            )
        })?),
    };

    let snapshot = app.snapshot.borrow().clone();
    let mut totals = Bucket::default();
    let mut archived = 0usize;
    let mut subagents = 0usize;
    let mut by_agent: HashMap<&'static str, Bucket> = HashMap::new();
    let include_paths = principal.has_scope(Scope::SESSIONS_METADATA);
    let mut by_workspace = HashMap::new();
    let mut distinct_workspaces = std::collections::HashSet::new();
    let mut by_day: BTreeMap<String, Bucket> = BTreeMap::new();

    for session in snapshot
        .sessions
        .iter()
        .filter(|s| since.is_none_or(|cutoff| s.updated >= cutoff))
    {
        if session.subagent {
            subagents += 1;
            continue;
        }
        if session.archived {
            archived += 1;
            continue;
        }
        let live = session.liveness.is_running();
        totals.add(live, session.usage);
        by_agent
            .entry(session.source.name())
            .or_default()
            .add(live, session.usage);
        let ws = session
            .workspace
            .as_deref()
            .map_or_else(|| "—".into(), std::path::Path::to_string_lossy);
        if include_paths {
            by_workspace
                .entry(ws)
                .or_insert_with(Bucket::default)
                .add(live, session.usage);
        } else {
            distinct_workspaces.insert(ws);
        }
        let day = session.updated.to_offset(offset).date().to_string();
        by_day.entry(day).or_default().add(live, session.usage);
    }

    let mut agents: Vec<_> = by_agent.into_iter().collect();
    agents.sort_by(|a, b| b.1.sessions.cmp(&a.1.sessions).then_with(|| a.0.cmp(b.0)));

    let workspace_count = if include_paths {
        by_workspace.len()
    } else {
        distinct_workspaces.len()
    };

    let days: Vec<_> = by_day
        .into_iter()
        .rev()
        .map(|(day, bucket)| {
            json!({
                "day": day,
                "sessions": bucket.sessions,
                "priced": bucket.with_usage,
                "usageUnavailable": bucket.sessions - bucket.with_usage,
                "usage": bucket.usage,
            })
        })
        .collect();

    let mut body = serde_json::Map::from_iter([
        ("serverTime".into(), json!(now())),
        ("tz".into(), json!(format_offset(offset))),
        (
            "attribution".into(),
            json!({
                "since": "sessionUpdated",
                "byDay": "sessionUpdated",
                "usage": "wholeSession",
            }),
        ),
        (
            "since".into(),
            json!(since.and_then(|at| at.format(&Rfc3339).ok())),
        ),
        (
            "totals".into(),
            json!({
                "sessions": totals.sessions,
                "live": totals.live,
                "archived": archived,
                "subagents": subagents,
                "workspaces": workspace_count,
                "priced": totals.with_usage,
                "usageUnavailable": totals.sessions - totals.with_usage,
                "usage": totals.usage,
            }),
        ),
        (
            "byAgent".into(),
            json!(
                agents
                    .into_iter()
                    .map(|(agent, bucket)| json!({
                        "agent": agent,
                        "sessions": bucket.sessions,
                        "live": bucket.live,
                        "priced": bucket.with_usage,
                        "usageUnavailable": bucket.sessions - bucket.with_usage,
                        "usage": bucket.usage,
                    }))
                    .collect::<Vec<_>>()
            ),
        ),
        ("byDay".into(), json!(days)),
    ]);
    if include_paths {
        let mut workspaces: Vec<_> = by_workspace.into_iter().collect();
        workspaces.sort_by(|a, b| b.1.sessions.cmp(&a.1.sessions).then_with(|| a.0.cmp(&b.0)));
        body.insert(
            "byWorkspace".into(),
            json!(
                workspaces
                    .into_iter()
                    .map(|(workspace, bucket)| json!({
                        "workspace": workspace,
                        "sessions": bucket.sessions,
                        "live": bucket.live,
                        "priced": bucket.with_usage,
                        "usageUnavailable": bucket.sessions - bucket.with_usage,
                        "usage": bucket.usage,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    Ok(Json(serde_json::Value::Object(body)))
}

fn format_offset(offset: time::UtcOffset) -> String {
    format!(
        "{}{:02}:{:02}",
        if offset.is_negative() { '-' } else { '+' },
        offset.whole_hours().unsigned_abs(),
        offset.minutes_past_hour().unsigned_abs()
    )
}

/// The peer labels this server's rows can carry, sorted. In gateway mode
/// that is the configured peers plus labels further hops contributed; a
/// local-only server has none, since no peer row is ever published. This
/// machine is never among them: a peer configured under the name `local`
/// is still a peer, listed beside this machine, never merged into it.
fn peer_labels(snapshot: &Snapshot) -> std::collections::BTreeSet<&str> {
    snapshot
        .sessions
        .iter()
        .filter(|s| !s.is_local())
        .filter_map(|s| s.origin_label.as_deref())
        .chain(snapshot.peers.iter().map(String::as_str))
        .collect()
}

/// Which machines `host:` can name, so a client never has to guess one:
/// this machine first, then every peer.
async fn hosts(State(app): State<Arc<App>>) -> Json<serde_json::Value> {
    let snapshot = app.snapshot.borrow().clone();
    let hosts: Vec<_> =
        std::iter::once(json!({ "label": "local", "local": true, "hostname": app.host }))
            .chain(
                peer_labels(&snapshot)
                    .into_iter()
                    .map(|label| json!({ "label": label, "local": false })),
            )
            .collect();
    Json(json!({ "hosts": hosts }))
}

#[derive(Deserialize)]
struct ListQuery {
    q: Option<String>,
    /// A string on purpose: `limit=abc` must be a JSON 400 of our own, not
    /// axum's plain-text extractor rejection.
    limit: Option<String>,
    /// The UTC offset `today`/`yesterday` count from; UTC when absent.
    tz: Option<String>,
}

/// A UTC offset: `Z`, `UTC`, `+HH`, or `+HH:MM` (either sign). A leading
/// space is a `+` an unencoded query string turned into one.
fn parse_offset(text: &str) -> Option<time::UtcOffset> {
    if text.eq_ignore_ascii_case("z") || text.eq_ignore_ascii_case("utc") {
        return Some(time::UtcOffset::UTC);
    }
    let (sign, rest) = match text.as_bytes().first()? {
        b'+' | b' ' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return None,
    };
    let (hours, minutes) = rest.split_once(':').unwrap_or((rest, "00"));
    let digits = |part: &str| {
        (part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<i8>().ok())
            .flatten()
    };
    time::UtcOffset::from_hms(sign * digits(hours)?, sign * digits(minutes)?, 0).ok()
}

/// Serialize borrowed rows before releasing their snapshot. Keep encoding
/// failures on the API's JSON error path, not axum's plain-text fallback.
fn json_response(value: &impl Serialize) -> Result<Response, ApiError> {
    let body = serde_json::to_vec(value).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionList<'a> {
    server_time: String,
    tz: String,
    warnings: Vec<String>,
    sessions: SessionRows<'a>,
}

struct SessionRows<'a> {
    snapshot: &'a Snapshot,
    filters: Filters<'a>,
    limit: usize,
    include_content: bool,
}

impl Serialize for SessionRows<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rows = self
            .snapshot
            .sessions
            .iter()
            // Children resolve by id but never appear in listings.
            .filter(|s| !s.subagent)
            .filter_map(|s| {
                // Use the same visible title for matching and output: even a
                // bare-word probe must not reveal a conversation-derived title.
                let title = s.title.as_deref().filter(|_| self.include_content);
                if !query::eligible_with_title(s, &self.filters, title) {
                    return None;
                }
                Some(Row::new(s, title, self.snapshot.status(s)))
            })
            .take(self.limit);
        serializer.collect_seq(rows)
    }
}

/// `list --json` over HTTP: the same grammar, visibility and order, plus
/// `warnings` for any filter that cannot have meant what it says.
async fn sessions(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Principal>,
    audit: Option<Extension<AuditHandle>>,
    Query(params): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let limit = match params.limit.as_deref() {
        None => DEFAULT_LIMIT,
        Some(text) => match text.parse::<usize>() {
            Ok(0) => usize::MAX,
            Ok(n) => n,
            Err(_) => {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!("invalid limit {text:?}: use a non-negative integer"),
                ));
            }
        },
    };
    let offset = match params.tz.as_deref() {
        None => time::UtcOffset::UTC,
        Some(text) => parse_offset(text).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("invalid tz {text:?}: use a UTC offset like +02:00 (send + as %2B)"),
            )
        })?,
    };
    let text = params.q.unwrap_or_default();
    let query = query::Query::parse_at(&text, OffsetDateTime::now_utc().to_offset(offset));
    let hits = if query.needs_index() {
        // `body:` searches inside transcript content, so a metadata-only key
        // must not use it as a content oracle.
        if !principal.has_scope(Scope::SESSIONS_READ) {
            if let Some(Extension(audit)) = audit {
                audit.set_reason(format!("missing_scope:{}", Scope::SESSIONS_READ));
            }
            return Err(ApiError::forbidden(format!(
                "insufficient scope: body: queries require {}",
                Scope::SESSIONS_READ
            )));
        }
        let home = app.home.clone();
        let searched =
            tokio::task::spawn_blocking(move || body_hits(&home, &query::Query::parse(&text)))
                .await
                .map_err(|e| ApiError::internal(format!("body search panicked: {e}")))?;
        match searched {
            Some(Err(e)) => {
                // The error names the index file; that is server-side detail.
                eprintln!("llm-sessions: body search failed: {e}");
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "body: needs the index; run `llm-sessions index` on the server",
                ));
            }
            Some(Ok(hits)) => Some(hits),
            None => None,
        }
    } else {
        None
    };
    let filters = Filters {
        query: &query,
        hits: hits.as_ref(),
        show_archived: false,
        live_only: false,
    };
    let snapshot = app.snapshot.borrow().clone();
    let mut warnings = query.warnings().to_vec();
    let mut wanted = query.hosts().peekable();
    if wanted.peek().is_some() {
        let labels: Vec<&str> = std::iter::once("local")
            .chain(peer_labels(&snapshot))
            .collect();
        for value in wanted {
            if labels
                .iter()
                .any(|label| label.to_lowercase().starts_with(value))
            {
                continue;
            }
            let hint = if app.host.starts_with(value) {
                format!("; {value:?} is this server, which host:local names")
            } else {
                String::new()
            };
            warnings.push(format!(
                "host:{value} matches no known machine (known: {}){hint}",
                labels.join(", ")
            ));
        }
    }
    json_response(&SessionList {
        server_time: now(),
        tz: format_offset(offset),
        warnings,
        sessions: SessionRows {
            snapshot: &snapshot,
            filters,
            limit,
            include_content: principal.has_scope(Scope::SESSIONS_READ),
        },
    })
}

/// The one session `id` names in a row set. `origin` and `source`, when a
/// client sends them, narrow the pool first: federated rows can share an
/// agent and id with a local one, and the collision is answered, never
/// guessed.
fn find<'a>(
    sessions: &'a [SessionSummary],
    id: &str,
    origin: Option<&str>,
    source: Option<SourceId>,
) -> Result<&'a SessionSummary, ApiError> {
    let pool = sessions
        .iter()
        .filter(|s| origin.is_none_or(|want| s.origin_id.as_deref() == Some(want)))
        .filter(|s| source.is_none_or(|want| s.source == want));
    match loader::resolve(pool, id) {
        Resolved::One(session) => Ok(session),
        Resolved::Missing => Err(ApiError::new(StatusCode::NOT_FOUND, "no such session")),
        Resolved::Ambiguous(candidates) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "{id:?} matches {} sessions; send the origin and source, or more of the id",
                candidates.len()
            ),
        )),
    }
}

#[derive(Deserialize)]
pub(super) struct SessionQuery {
    origin: Option<String>,
    source: Option<String>,
}

/// The `origin`/`source` query parameters, validated once: a malformed
/// UUID or agent name is the client's mistake, not a missing session.
pub(super) fn qualifiers(
    params: &SessionQuery,
) -> Result<(Option<String>, Option<SourceId>), ApiError> {
    let origin = match &params.origin {
        Some(text) => {
            let id = normalize_origin(text);
            if valid_origin(&id) {
                Some(id)
            } else {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid origin: expected the peer's UUID origin identity",
                ));
            }
        }
        None => None,
    };
    let source = match &params.source {
        Some(name) => Some(SourceId::parse(&name.to_lowercase()).ok_or_else(|| {
            ApiError::new(StatusCode::BAD_REQUEST, format!("unknown source {name:?}"))
        })?),
        None => None,
    };
    Ok((origin, source))
}

/// Insert and transcript workers need an owned row outside the snapshot.
pub(super) async fn resolve(
    app: &Arc<App>,
    id: &str,
    origin: Option<&str>,
    source: Option<SourceId>,
    allow_discovery: bool,
) -> Result<SessionSummary, ApiError> {
    let snapshot = app.snapshot.borrow().clone();
    resolve_in(app, &snapshot, id, origin, source, allow_discovery)
        .await
        .map(Cow::into_owned)
}

/// A detail read's id resolution. The poll snapshot answers first; a miss
/// carrying both qualifiers — exactly what a discovery row hands a client —
/// is retried against one fresh, policy-filtered discovery, so a row first
/// seen through `/v1/federation/list` is readable before the next poll
/// tick. A less-qualified miss stays a miss: only a read that already
/// names its row pays for discovery, and the refreshed rows passed the
/// same publication policy, so nothing hidden becomes readable.
async fn resolve_in<'a>(
    app: &Arc<App>,
    snapshot: &'a Snapshot,
    id: &str,
    origin: Option<&str>,
    source: Option<SourceId>,
    allow_discovery: bool,
) -> Result<Cow<'a, SessionSummary>, ApiError> {
    match find(&snapshot.sessions, id, origin, source) {
        Ok(session) => Ok(Cow::Borrowed(session)),
        Err(miss) => {
            if !allow_discovery
                || miss.status != StatusCode::NOT_FOUND
                || origin.is_none()
                || source.is_none()
            {
                return Err(miss);
            }
            let worker = app.clone();
            // A discovery that itself failed is the answer, not a detail
            // to smooth over: its 503 or 500 reaches the client instead
            // of a miss that pretends the row is absent. A completed scan
            // answers on its own terms — its misses read exactly like the
            // snapshot's, and an ambiguity it introduced is an ambiguity
            // the client must see.
            let scan = tokio::task::spawn_blocking(move || discover(&worker, &Guard::default()))
                .await
                .map_err(|e| ApiError::internal(format!("federation discovery panicked: {e}")))
                .and_then(|scan| scan)?;
            find(&scan.sessions, id, origin, source)
                .cloned()
                .map(Cow::Owned)
        }
    }
}

/// One row, with a status even outside the watched set.
async fn session(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    Query(params): Query<SessionQuery>,
) -> Result<Response, ApiError> {
    let (origin, source) = qualifiers(&params)?;
    let snapshot = app.snapshot.borrow().clone();
    let session = resolve_in(
        &app,
        &snapshot,
        &id,
        origin.as_deref(),
        source,
        principal.is_server_privileged(),
    )
    .await?;
    let (session, status) = if let Some(status) = snapshot.status(&session) {
        (session, status)
    } else {
        // Only an unwatched row needs to cross the blocking worker boundary.
        let summary = session.into_owned();
        let (summary, facts) = tokio::task::spawn_blocking(move || {
            let facts = app.facts.get(&summary, || {
                loader::open(&app.home, &app.adapters, &summary)
            });
            (summary, facts)
        })
        .await
        .map_err(|e| ApiError::internal(format!("reading the transcript panicked: {e}")))?;
        let facts = facts.map_err(|e| {
            // The error carries the session's path on this machine.
            eprintln!("llm-sessions: opening {} failed: {e}", summary.id);
            ApiError::internal("transcript unreadable")
        })?;
        let status = status_now(summary.liveness.is_running(), facts, &summary);
        (Cow::Owned(summary), status)
    };
    let title = session
        .title
        .as_deref()
        .filter(|_| principal.has_scope(Scope::SESSIONS_READ));
    json_response(&Row::new(&session, title, Some(status)))
}

/// Normalized transcript plus `redacted`, reserved for a future redaction pass.
/// Additive on purpose: federation peers deserializing [`crate::Transcript`]
/// ignore unknown fields.
#[derive(Serialize)]
struct TranscriptResponse<'a> {
    #[serde(flatten)]
    transcript: &'a crate::model::Transcript,
    redacted: bool,
}

/// The normalized transcript, plus the `redacted` stub field.
async fn transcript(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    Query(params): Query<SessionQuery>,
) -> Result<Response, ApiError> {
    let (origin, source) = qualifiers(&params)?;
    let session = resolve(
        &app,
        &id,
        origin.as_deref(),
        source,
        principal.is_server_privileged(),
    )
    .await?;
    let config_revision = (!session.is_local())
        .then(|| remote::Config::revision(&app.home))
        .flatten();
    let body = if let Some(body) = app.transcripts.get(&session, config_revision) {
        body
    } else {
        let worker = app.clone();
        let summary = session.clone();
        let body = tokio::task::spawn_blocking(move || {
            let transcript =
                loader::open(&worker.home, &worker.adapters, &summary).map_err(|e| {
                    // The error carries the session's path on this machine.
                    eprintln!("llm-sessions: opening {} failed: {e}", summary.id);
                    "transcript unreadable".to_owned()
                })?;
            let payload = TranscriptResponse {
                transcript: &transcript,
                redacted: false,
            };
            let mut json = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
            json.push('\n');
            Ok::<_, String>(Bytes::from(json))
        })
        .await
        .map_err(|e| ApiError::internal(format!("reading the transcript panicked: {e}")))?
        .map_err(ApiError::internal)?;
        app.transcripts.put(&session, config_revision, body.clone());
        body
    };
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

/// This server's federation handshake: the protocol version and the stable
/// origin identity. A missing or unreadable marker is an explicit error —
/// never an invented identity.
async fn federation_capabilities(
    State(app): State<Arc<App>>,
) -> Result<Json<crate::federation::Capabilities>, ApiError> {
    let home = app.home.clone();
    let capabilities =
        tokio::task::spawn_blocking(move || crate::federation::Capabilities::own(&home))
            .await
            .map_err(|e| ApiError::internal(format!("reading the origin identity panicked: {e}")))?
            .map_err(|e| {
                // The error names this machine's state directory; that stays here.
                eprintln!("llm-sessions: federation identity unavailable: {e}");
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "federation identity unavailable on this server",
                )
            })?;
    Ok(Json(capabilities))
}

#[derive(Deserialize)]
struct FederationQuery {
    /// A JSON array of the UUIDs already visiting on this request's branch.
    path: Option<String>,
    /// The remaining hop budget, already decremented by the caller.
    hops: Option<String>,
}

/// Guarded discovery over HTTP, the same contract as `federation list`
/// over SSH: the caller's own ancestors and depth, never a cached gateway
/// snapshot. Local-only servers answer with this machine's rows alone,
/// whatever the peer configuration says.
async fn federation_list(
    State(app): State<Arc<App>>,
    Query(params): Query<FederationQuery>,
) -> Result<Json<crate::federation::FederationScan>, ApiError> {
    let bad = |what: &str| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "invalid {what}: use a JSON array of origin ids and hops of at most {MAX_HOPS}"
            ),
        )
    };
    let guard = Guard::parse(
        params.path.as_deref().unwrap_or("[]"),
        params.hops.as_deref(),
    )
    .map_err(|invalid| match invalid {
        Invalid::Path => bad("federation path"),
        Invalid::Hops => bad("hops"),
    })?;
    let worker = app.clone();
    let scan = tokio::task::spawn_blocking(move || discover(&worker, &guard))
        .await
        .map_err(|e| ApiError::internal(format!("federation discovery panicked: {e}")))?;
    Ok(Json(scan?))
}

/// One request-local discovery: a fresh scan under the caller's own branch
/// context, assembled by the same guarded pipeline as the SSH endpoint,
/// then narrowed to what this server's publication policy allows.
fn discover(
    app: &Arc<App>,
    guard: &Guard,
) -> std::result::Result<crate::federation::FederationScan, ApiError> {
    let origin = crate::federation::read_origin(&app.home).map_err(|e| {
        // The error names this machine's state directory; that stays here.
        eprintln!("llm-sessions: federation identity unavailable: {e}");
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "federation identity unavailable on this server",
        )
    })?;
    if guard.visited.contains(&origin) {
        return Ok(crate::federation::FederationScan::default());
    }
    let (hosts, failure) = if app.federate {
        configured_hosts(app)
    } else {
        (Vec::new(), None)
    };
    let mut scan = guarded_scan(&app.home, &app.adapters, &hosts, &origin, guard);
    if let Some(failure) = failure {
        // A broken hosts.json is part of the answer, not only the log:
        // the caller learns why this branch contributed no peers.
        scan.failures.push(failure);
    }
    let sessions = policy_filter(&app.home, &app.base, &app.sources, &mut scan);
    Ok(crate::federation::FederationScan {
        sessions,
        failures: scan.failures,
    })
}

/// The peers configured right now, not at startup: a host added after the
/// server started is discoverable without a restart. A malformed file is
/// reported, never swallowed.
fn configured_hosts(app: &Arc<App>) -> (Vec<remote::Host>, Option<String>) {
    let (config, failure) = remote::Config::load(&app.home);
    (
        config.hosts.into_iter().map(remote::Host::new).collect(),
        failure,
    )
}

async fn stream(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Principal>,
    ws: WebSocketUpgrade,
) -> Response {
    let snapshot = app.snapshot.clone();
    let stopped = app.stopped.clone();
    let include_content = principal.has_scope(Scope::SESSIONS_READ);
    let key_guard = principal
        .key_identity()
        .map(|(id, digest)| (app.keys.clone(), id.to_owned(), digest));
    ws.on_upgrade(move |socket| stream::push(socket, snapshot, stopped, include_content, key_guard))
}

/// Serialized transcripts remain valid only within one peer configuration.
struct CachedTranscript {
    key: Key,
    updated: OffsetDateTime,
    config_revision: Option<(std::time::SystemTime, u64)>,
    body: Bytes,
}

#[derive(Default)]
pub(super) struct TranscriptCache(Mutex<VecDeque<CachedTranscript>>);

impl TranscriptCache {
    fn get(
        &self,
        session: &SessionSummary,
        revision: Option<(std::time::SystemTime, u64)>,
    ) -> Option<Bytes> {
        lock(&self.0)
            .iter()
            .find(|entry| {
                entry.key == session.key()
                    && entry.updated == session.updated
                    && entry.config_revision == revision
            })
            .map(|entry| entry.body.clone())
    }

    fn put(
        &self,
        session: &SessionSummary,
        config_revision: Option<(std::time::SystemTime, u64)>,
        body: Bytes,
    ) {
        let mut cache = lock(&self.0);
        let key = session.identity();
        cache.retain(|entry| entry.key != key);
        if cache.len() >= CACHED_TRANSCRIPTS {
            cache.pop_front();
        }
        cache.push_back(CachedTranscript {
            key,
            updated: session.updated,
            config_revision,
            body,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path as FsPath;

    use axum::body::Body;
    use axum::http::{Method, Request};
    use futures_util::StreamExt;
    use tower::ServiceExt;

    use super::*;
    use crate::error::Result;
    use crate::model::{Block, Liveness, Locator, Role, SourceId, Transcript, Turn};
    use crate::runtime::status::{Status, WaitingReason};
    use crate::serve::poll::{StatusBlock, publish};

    const TOKEN: &str = "s3cret";

    /// Opens whatever it is asked to and remembers the locator: a test of
    /// what the server may open, not of any agent format.
    struct Fake {
        opened: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl Source for Fake {
        fn id(&self) -> SourceId {
            SourceId::Codex
        }
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn list(&self) -> Result<Vec<SessionSummary>> {
            Ok(Vec::new())
        }
        fn open(&self, locator: &Locator) -> Result<Transcript> {
            let Locator::File { path } = locator else {
                unreachable!()
            };
            self.opened.lock().unwrap().push(path.clone());
            let stem = path.file_stem().unwrap().to_string_lossy();
            let mut transcript = Transcript::new(stem.as_ref(), SourceId::Codex);
            let mut call = Turn::new(Role::Assistant);
            call.blocks.push(Block::ToolCall {
                name: "bash".into(),
                input: serde_json::json!({"command": "cargo test"}),
            });
            transcript.push(call);
            let mut result = Turn::new(Role::Tool);
            result.blocks.push(Block::ToolResult {
                name: None,
                ok: false,
                output: "1 failed".into(),
            });
            transcript.push(result);
            Ok(transcript)
        }
    }

    fn row(id: &str) -> SessionSummary {
        SessionSummary {
            title: Some(format!("title {id}")),
            ..SessionSummary::new(
                id.into(),
                SourceId::Codex,
                OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap(),
                Locator::File {
                    path: PathBuf::from(format!("/store/{id}.jsonl")),
                },
            )
        }
    }

    fn snapshot(watched: &str) -> Snapshot {
        let mut live = row("live-1");
        live.liveness = Liveness::Live { pid: 7 };
        let mut archived = row("old-archived");
        archived.archived = true;
        let mut child = row("live-1-child");
        child.subagent = true;
        child.parent = Some("live-1".into());
        let block = StatusBlock {
            status: Status::Waiting,
            waiting_reason: Some(WaitingReason::Approval),
            status_since: OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap(),
        };
        Snapshot {
            sessions: vec![live, row("dead-2"), archived, child],
            statuses: HashMap::from([(
                crate::model::SessionKey {
                    origin_id: None,
                    source: SourceId::Codex,
                    id: "live-1".to_owned(),
                },
                block,
            )]),
            watched: watched.to_owned(),
            watched_metadata: watched.to_owned(),
            peers: Vec::new(),
        }
    }

    struct Harness {
        app: Arc<App>,
        tx: watch::Sender<Arc<Snapshot>>,
        opened: Arc<Mutex<Vec<PathBuf>>>,
        _stop: watch::Sender<bool>,
    }

    fn harness() -> Harness {
        harness_with(Some(TOKEN.into()), &[])
    }

    fn no_auth_harness() -> Harness {
        harness_with(None, &[])
    }

    fn harness_with(token: Option<String>, cors_origins: &[&str]) -> Harness {
        let auth = match token {
            Some(token) => AuthMode::Enforced { token: Some(token) },
            None => AuthMode::None,
        };
        harness_custom(
            auth,
            Arc::new(WatchedKeys::static_store(
                crate::storage::keys::KeyStore::default(),
            )),
            Arc::new(AuditLog::disabled()),
            cors_origins,
        )
    }

    fn harness_custom(
        auth: AuthMode,
        keys: Arc<WatchedKeys>,
        audit: Arc<AuditLog>,
        cors_origins: &[&str],
    ) -> Harness {
        let (tx, rx) = watch::channel(Arc::new(snapshot("[1]")));
        let (stop, stopped) = watch::channel(false);
        let opened = Arc::new(Mutex::new(Vec::new()));
        let app = Arc::new(App {
            auth,
            keys,
            audit,
            host: "golden".into(),
            home: FsPath::new("/nonexistent-home").into(),
            adapters: vec![Box::new(Fake {
                opened: opened.clone(),
            })],
            snapshot: rx,
            facts: Arc::default(),
            transcripts: TranscriptCache::default(),
            stopped,
            federate: false,
            base: Arc::new(query::Query::parse("")),
            sources: Vec::new(),
            cors_origins: cors_origins.iter().map(|&o| o.to_owned()).collect(),
            deliveries: None,
            #[cfg(feature = "dashboard")]
            dashboard: true,
        });
        Harness {
            app,
            tx,
            opened,
            _stop: stop,
        }
    }

    async fn call(app: &Arc<App>, method: Method, uri: &str, auth: Option<&str>) -> Response {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(auth) = auth {
            request = request.header(header::AUTHORIZATION, auth);
        }
        router(app.clone())
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn get(app: &Arc<App>, uri: &str) -> (StatusCode, serde_json::Value) {
        let response = call(app, Method::GET, uri, Some("Bearer s3cret")).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    async fn status_of(app: &Arc<App>, uri: &str, auth: Option<&str>) -> StatusCode {
        call(app, Method::GET, uri, auth).await.status()
    }

    async fn status_with_host(app: &Arc<App>, uri: &str, host: Option<&str>) -> StatusCode {
        let mut request = Request::builder().method(Method::GET).uri(uri);
        if let Some(host) = host {
            request = request.header(header::HOST, host);
        }
        router(app.clone())
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn every_route_but_healthz_needs_the_token() {
        let Harness { app, .. } = harness();
        for uri in [
            "/v1/sessions",
            "/v1/hosts",
            "/v1/sessions/live-1",
            "/v1/sessions/live-1/transcript",
            "/v1/federation/capabilities",
            "/v1/federation/list",
        ] {
            assert_eq!(
                status_of(&app, uri, None).await,
                StatusCode::UNAUTHORIZED,
                "{uri}"
            );
            assert_eq!(
                status_of(&app, uri, Some("Bearer s3cre")).await,
                StatusCode::UNAUTHORIZED,
                "{uri}"
            );
            assert_eq!(
                status_of(&app, uri, Some(TOKEN)).await,
                StatusCode::UNAUTHORIZED,
                "{uri}: the scheme is part of the header"
            );
        }
        assert_eq!(status_of(&app, "/v1/healthz", None).await, StatusCode::OK);
        assert_eq!(
            status_of(&app, "/v1/sessions", Some("Bearer s3cret")).await,
            StatusCode::OK
        );
    }

    /// Query-string tokens end up in proxy logs; only the WebSocket route,
    /// whose browser clients cannot set headers, takes one.
    #[tokio::test]
    async fn only_the_stream_accepts_a_query_string_token() {
        let Harness { app, .. } = harness();
        assert_eq!(
            status_of(&app, "/v1/sessions?token=s3cret", None).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_of(&app, "/v1/stream?token=wrong", None).await,
            StatusCode::UNAUTHORIZED
        );
        // Past auth, a plain GET is refused by the upgrade, not by auth.
        let past = status_of(&app, "/v1/stream?token=s3cret", None).await;
        assert!(past.is_client_error() && past != StatusCode::UNAUTHORIZED);
    }

    /// DNS rebinding puts the attacker's name in `Host`.
    #[tokio::test]
    async fn no_auth_answers_only_loopback_host_headers() {
        let Harness { app, .. } = no_auth_harness();
        for host in [
            None,
            Some("evil.com:8787"),
            Some("rebind.attacker.example:8787"),
            Some("localhost.evil.com"),
            Some("2130706433:8787"),
        ] {
            assert_eq!(
                status_with_host(&app, "/v1/healthz", host).await,
                StatusCode::FORBIDDEN,
                "{host:?}"
            );
            assert_eq!(
                status_with_host(&app, "/v1/sessions", host).await,
                StatusCode::FORBIDDEN,
                "{host:?}"
            );
            assert_eq!(
                status_with_host(&app, "/v1/stream", host).await,
                StatusCode::FORBIDDEN,
                "{host:?}"
            );
        }
        for host in ["localhost:8787", "127.0.0.1:8787", "[::1]:8787"] {
            assert_eq!(
                status_with_host(&app, "/v1/healthz", Some(host)).await,
                StatusCode::OK,
                "{host}"
            );
            assert_eq!(
                status_with_host(&app, "/v1/sessions", Some(host)).await,
                StatusCode::OK,
                "{host}"
            );
        }
    }

    fn cors_request(method: &Method, uri: &str, origin: &str, auth: Option<&str>) -> Request<Body> {
        let mut request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header(header::ORIGIN, origin);
        if *method == Method::OPTIONS {
            request = request
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization");
        }
        if let Some(auth) = auth {
            request = request.header(header::AUTHORIZATION, auth);
        }
        request.body(Body::empty()).unwrap()
    }

    async fn send(app: &Arc<App>, request: Request<Body>) -> Response {
        router(app.clone()).oneshot(request).await.unwrap()
    }

    fn allow_origin(response: &Response) -> Option<&str> {
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .map(|value| value.to_str().unwrap())
    }

    /// A browser's preflight carries no token, so a listed origin's is
    /// answered before auth; the GET that follows still needs the token.
    #[tokio::test]
    async fn a_listed_origin_passes_preflight_but_still_needs_the_token() {
        let Harness { app, .. } = harness_with(Some(TOKEN.into()), &["https://dash.example"]);
        let origin = "https://dash.example";

        let preflight = send(
            &app,
            cors_request(&Method::OPTIONS, "/v1/sessions", origin, None),
        )
        .await;
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(allow_origin(&preflight), Some(origin));
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "authorization, content-type"
        );
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET, POST"
        );

        let anonymous = send(
            &app,
            cors_request(&Method::GET, "/v1/sessions", origin, None),
        )
        .await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            allow_origin(&anonymous),
            Some(origin),
            "the page must be able to read why it was refused"
        );

        let authed = send(
            &app,
            cors_request(&Method::GET, "/v1/sessions", origin, Some("Bearer s3cret")),
        )
        .await;
        assert_eq!(authed.status(), StatusCode::OK);
        assert_eq!(allow_origin(&authed), Some(origin));
        assert_eq!(authed.headers()[header::VARY], "origin");
    }

    /// An unlisted origin, or any origin with CORS off, gets no allow
    /// header, so the browser withholds even a successful response.
    #[tokio::test]
    async fn unlisted_origins_and_the_default_get_no_allow_headers() {
        let Harness { app: listed, .. } =
            harness_with(Some(TOKEN.into()), &["https://dash.example"]);
        let Harness { app: off, .. } = harness();
        for (app, origin) in [
            (&listed, "https://evil.example"),
            (&listed, "https://dash.example.evil.example"),
            (&listed, "http://dash.example"),
            (&off, "https://dash.example"),
        ] {
            let preflight = send(
                app,
                cors_request(&Method::OPTIONS, "/v1/sessions", origin, None),
            )
            .await;
            assert_ne!(preflight.status(), StatusCode::NO_CONTENT, "{origin}");
            assert_eq!(allow_origin(&preflight), None, "{origin}");
            let authed = send(
                app,
                cors_request(&Method::GET, "/v1/sessions", origin, Some("Bearer s3cret")),
            )
            .await;
            assert_eq!(authed.status(), StatusCode::OK, "{origin}");
            assert_eq!(allow_origin(&authed), None, "{origin}");
        }
    }

    /// `q=body:` needs the index, and the server must not build it: creating
    /// an empty one answers an empty list the client cannot tell from "no
    /// matches", on a host that never asked for an index.
    #[tokio::test]
    async fn a_body_query_without_an_index_is_rejected_and_creates_nothing() {
        let home = std::env::temp_dir().join(format!("llms-serve-no-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (tx, rx) = watch::channel(Arc::new(snapshot("[1]")));
        let (stop, stopped) = watch::channel(false);
        let app = Arc::new(App {
            auth: AuthMode::Enforced {
                token: Some(TOKEN.into()),
            },
            keys: Arc::new(WatchedKeys::static_store(
                crate::storage::keys::KeyStore::default(),
            )),
            audit: Arc::new(AuditLog::disabled()),
            host: "golden".into(),
            home: home.clone(),
            adapters: Vec::new(),
            snapshot: rx,
            facts: Arc::default(),
            transcripts: TranscriptCache::default(),
            stopped,
            federate: false,
            base: Arc::new(query::Query::parse("")),
            sources: Vec::new(),
            cors_origins: Vec::new(),
            deliveries: None,
            #[cfg(feature = "dashboard")]
            dashboard: false,
        });
        let (status, body) = get(&app, "/v1/sessions?q=body:needle").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let printed = body["error"].as_str().unwrap();
        assert!(printed.contains("index"), "{printed}");
        assert!(
            !printed.contains(home.to_string_lossy().as_ref()),
            "error leaks the index location: {printed}"
        );
        assert!(
            !home.join(".cache").exists(),
            "the request created the index"
        );
        let _ = std::fs::remove_dir_all(&home);
        drop((tx, stop));
    }

    /// A limit the query string cannot deserialize used to answer axum's
    /// plain-text extractor rejection, breaking the error shape; the
    /// handler parses it now.
    #[tokio::test]
    async fn a_bad_limit_is_a_json_error_not_an_extractor_rejection() {
        let Harness { app, .. } = harness();
        for limit in ["abc", "-1", "99999999999999999999999"] {
            let response = call(
                &app,
                Method::GET,
                &format!("/v1/sessions?limit={limit}"),
                Some("Bearer s3cret"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{limit}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes)
                .expect("every error is a JSON object with an error field");
            assert!(body["error"].as_str().unwrap().contains("limit"), "{body}");
        }
    }

    /// RFC 7235 makes the auth scheme case-insensitive; clients in the
    /// wild send `bearer`, `BEARER`.
    #[tokio::test]
    async fn the_bearer_scheme_matches_case_insensitively() {
        let Harness { app, .. } = harness();
        for value in ["bearer s3cret", "BEARER s3cret", "BeArEr  s3cret"] {
            assert_eq!(
                status_of(&app, "/v1/sessions", Some(value)).await,
                StatusCode::OK,
                "{value}"
            );
        }
        // Still no scheme, no entry.
        assert_eq!(
            status_of(&app, "/v1/sessions", Some("s3cret")).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn no_method_but_get_reaches_any_route() {
        let Harness { app, opened, .. } = harness();
        for uri in [
            "/v1/healthz",
            "/v1/sessions",
            "/v1/sessions/live-1",
            "/v1/sessions/live-1/transcript",
            "/v1/sessions/live-1/input",
            "/v1/sessions/live-1/approve",
            "/v1/stream",
        ] {
            for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
                let status = call(&app, method.clone(), uri, Some("Bearer s3cret"))
                    .await
                    .status();
                assert!(
                    matches!(
                        status,
                        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_FOUND
                    ),
                    "{method} {uri}: {status}"
                );
            }
        }
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn listing_applies_the_query_grammar_and_hides_children_and_archived_rows() {
        let Harness { app, .. } = harness();
        let ids = |body: &serde_json::Value| -> Vec<String> {
            body["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let (status, body) = get(&app, "/v1/sessions").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body), ["live-1", "dead-2"]);
        assert_eq!(body["sessions"][0]["status"]["status"], "waiting");
        assert_eq!(body["sessions"][0]["status"]["waitingReason"], "approval");
        assert!(body["sessions"][1]["status"].is_null(), "not watched");
        // `list --json` fields are all there, unchanged.
        let parsed: SessionSummary =
            serde_json::from_value(body["sessions"][0].clone()).expect("a list row");
        assert_eq!(parsed.liveness, Liveness::Live { pid: 7 });

        assert_eq!(
            ids(&get(&app, "/v1/sessions?q=live:yes").await.1),
            ["live-1"]
        );
        assert_eq!(
            ids(&get(&app, "/v1/sessions?q=archived:yes").await.1),
            ["old-archived"]
        );
        assert_eq!(ids(&get(&app, "/v1/sessions?limit=1").await.1), ["live-1"]);
        assert_eq!(ids(&get(&app, "/v1/sessions?limit=0").await.1).len(), 2);
    }

    #[tokio::test]
    async fn hosts_are_listed_and_a_host_filter_matching_none_is_explained() {
        let Harness { app, tx, .. } = harness();
        tx.send(Arc::new(Snapshot {
            peers: vec!["t16".into(), "fe-1".into()],
            ..snapshot("[1]")
        }))
        .unwrap();

        let (status, body) = get(&app, "/v1/hosts").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["hosts"],
            json!([
                {"label": "local", "local": true, "hostname": "golden"},
                {"label": "fe-1", "local": false},
                {"label": "t16", "local": false},
            ])
        );

        let (_, body) = get(&app, "/v1/sessions?q=host:fe").await;
        assert_eq!(body["warnings"], json!([]), "a prefix of fe-1 is known");
        let (_, body) = get(&app, "/v1/sessions?q=host:AR3%20hots:x").await;
        assert_eq!(
            body["warnings"],
            json!([
                r#"unknown filter key "hots" in "hots:x"; searched as free text"#,
                "host:ar3 matches no known machine (known: local, fe-1, t16)",
            ])
        );
        let (_, body) = get(&app, "/v1/sessions?q=host:golden").await;
        let warning = body["warnings"][0].as_str().unwrap();
        assert!(warning.contains("host:local"), "{warning}");
    }

    #[tokio::test]
    async fn a_peer_named_local_is_listed_as_a_peer_not_as_this_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        std::fs::write(
            &path,
            r#"{"hosts":[{"name":"local","url":"http://127.0.0.1:9/"}]}"#,
        )
        .unwrap();
        let (config, failure) = remote::Config::load_at(&path);
        assert_eq!(failure, None, "the loader accepts the name");
        let Harness { app, tx, .. } = harness();
        tx.send(Arc::new(Snapshot {
            peers: config.hosts.iter().map(|host| host.name.clone()).collect(),
            ..snapshot("[1]")
        }))
        .unwrap();

        assert_eq!(
            get(&app, "/v1/hosts").await.1["hosts"],
            json!([
                {"label": "local", "local": true, "hostname": "golden"},
                {"label": "local", "local": false},
            ])
        );
    }

    #[tokio::test]
    async fn empty_and_unterminated_filters_are_warned_about() {
        let Harness { app, .. } = harness();
        for (q, warning) in [
            (
                "after:",
                r#"empty value in "after:"; searched as free text"#,
            ),
            (
                "after:%22unfinished",
                r#"unterminated quote in "after:unfinished"; searched as free text"#,
            ),
        ] {
            let (status, body) = get(&app, &format!("/v1/sessions?q={q}")).await;
            assert_eq!(status, StatusCode::OK, "{q}");
            assert_eq!(body["warnings"], json!([warning]), "{q}");
        }
        let (_, body) = get(&app, "/v1/sessions?q=plain%20%22words").await;
        assert_eq!(body["warnings"], json!([]), "free text stays quiet");
    }

    #[tokio::test]
    async fn the_calendar_offset_is_validated_and_echoed() {
        let Harness { app, .. } = harness();
        assert_eq!(get(&app, "/v1/sessions").await.1["tz"], "+00:00");
        for (tz, echoed) in [
            ("%2B02:00", "+02:00"),
            ("+05:30", "+05:30"),
            ("-03", "-03:00"),
        ] {
            let (status, body) = get(&app, &format!("/v1/sessions?tz={tz}")).await;
            assert_eq!(status, StatusCode::OK, "{tz}");
            assert_eq!(body["tz"], echoed, "{tz}");
        }
        for tz in ["Europe%2FWarsaw", "2", "%2B2:00", "%2B26:00"] {
            let (status, body) = get(&app, &format!("/v1/sessions?tz={tz}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{tz}");
            assert!(body["error"].as_str().unwrap().contains("tz"), "{tz}");
        }
    }

    #[tokio::test]
    async fn ids_resolve_like_show_and_unwatched_rows_get_a_status_on_request() {
        let Harness { app, .. } = harness();
        let (status, body) = get(&app, "/v1/sessions/dead").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "dead-2");
        // Not live, last event a failed tool result: derived on request.
        assert_eq!(body["status"]["status"], "failed");

        let (status, body) = get(&app, "/v1/sessions/live-1-child").await;
        assert_eq!(status, StatusCode::OK, "a subagent resolves by its own id");
        assert_eq!(body["parent"], "live-1");

        assert_eq!(get(&app, "/v1/sessions/live-1").await.1["id"], "live-1");
        assert_eq!(
            get(&app, "/v1/sessions/live").await.0,
            StatusCode::BAD_REQUEST,
            "a prefix of two ids"
        );
        assert_eq!(
            get(&app, "/v1/sessions/nope").await.0,
            StatusCode::NOT_FOUND
        );
    }

    /// The server opens only locators its own scan produced; an id is looked
    /// up, never turned into a path.
    #[tokio::test]
    async fn a_transcript_is_opened_only_through_a_listed_locator() {
        let Harness { app, opened, .. } = harness();
        for uri in [
            "/v1/sessions/..%2F..%2Fetc%2Fpasswd/transcript",
            "/v1/sessions/%2Fetc%2Fpasswd/transcript",
            "/v1/sessions/nope/transcript",
        ] {
            assert_eq!(get(&app, uri).await.0, StatusCode::NOT_FOUND, "{uri}");
        }
        assert!(opened.lock().unwrap().is_empty());

        let response = call(
            &app,
            Method::GET,
            "/v1/sessions/dead-2/transcript",
            Some("Bearer s3cret"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let transcript: Transcript = serde_json::from_slice(&body).unwrap();
        assert_eq!(transcript.title.as_deref(), Some("title dead-2"));
        assert_eq!(
            *opened.lock().unwrap(),
            [PathBuf::from("/store/dead-2.jsonl")]
        );

        // Unchanged since: served again without reopening.
        assert_eq!(
            get(&app, "/v1/sessions/dead-2/transcript").await.0,
            StatusCode::OK
        );
        assert_eq!(opened.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn no_auth_stream_requires_same_origin_when_present() {
        use tokio_tungstenite::tungstenite::{Error, client::IntoClientRequest};

        let Harness {
            app,
            tx: _tx,
            _stop,
            ..
        } = no_auth_harness();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router(app)).into_future());

        let url = format!("ws://{address}/v1/stream");
        let same = format!("http://{address}");
        let connect = async |origins: &[&str]| {
            let mut request = url.as_str().into_client_request().unwrap();
            for origin in origins {
                request
                    .headers_mut()
                    .append(header::ORIGIN, origin.parse().unwrap());
            }
            tokio_tungstenite::connect_async(request).await
        };
        for origin in [
            "https://foreign.example",
            "null",
            "",
            "not an origin",
            "http://127.0.0.1:1",
            &format!("http://localhost:{}", address.port()),
            &format!("https://{address}"),
            &format!("{same}/"),
            &format!("{same}:80"),
            &format!("{same}?query"),
            &format!("http://user@{address}"),
        ] {
            assert!(
                matches!(connect(&[origin]).await, Err(Error::Http(r)) if r.status() == StatusCode::FORBIDDEN),
                "{origin:?}"
            );
        }
        assert!(
            matches!(connect(&[&same, "null"]).await, Err(Error::Http(r)) if r.status() == StatusCode::FORBIDDEN)
        );
        for origins in [&[][..], &[same.as_str()][..]] {
            let (mut socket, _) = connect(origins).await.unwrap();
            let frame = socket.next().await.unwrap().unwrap();
            assert!(frame.to_text().unwrap().contains("snapshot"));
        }
    }

    #[tokio::test]
    async fn the_stream_sends_a_snapshot_then_only_changes() {
        // Held: a dropped stop sender reads as shutdown.
        let Harness { app, tx, _stop, .. } = harness();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router(app)).into_future());

        let (mut socket, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/v1/stream?token=s3cret"))
                .await
                .unwrap();
        let mut next_frame = async || -> serde_json::Value {
            let message = socket.next().await.unwrap().unwrap();
            serde_json::from_str(message.to_text().unwrap()).unwrap()
        };
        let first = next_frame().await;
        assert_eq!(first["type"], "snapshot");
        assert_eq!(first["sessions"], serde_json::json!([1]));

        // A rescan whose watched rows are unchanged wakes no one.
        publish(&tx, snapshot("[1]"));
        publish(&tx, snapshot("[2]"));
        let frame = tokio::time::timeout(Duration::from_secs(5), next_frame())
            .await
            .expect("a changed watch set is pushed");
        assert_eq!(frame["sessions"], serde_json::json!([2]));

        // A change that reverts inside the debounce window is no change.
        publish(&tx, snapshot("[3]"));
        publish(&tx, snapshot("[2]"));
        assert!(
            tokio::time::timeout(Duration::from_millis(1500), next_frame())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn stats_assign_whole_sessions_to_the_local_update_day() {
        let Harness {
            app, tx, opened, ..
        } = harness();
        let cutoff = OffsetDateTime::parse("2025-01-03T22:00:00Z", &Rfc3339).unwrap();
        let mut multi = row("multi");
        multi.created = Some(cutoff - time::Duration::days(2));
        multi.updated = cutoff;
        multi.workspace = Some("/project".into());
        multi.usage = Some(Usage {
            input: 20,
            output: 5,
            cost: 0.25,
        });
        let mut old = multi.clone();
        old.id = "excluded".into();
        old.updated -= time::Duration::SECOND;
        let mut zero = row("zero");
        zero.updated = cutoff + time::Duration::DAY;
        zero.usage = Some(Usage::default());
        let mut missing = row("missing");
        missing.updated = zero.updated + time::Duration::DAY;
        let mut snap = snapshot("[]");
        snap.sessions = vec![old, multi, zero, missing];
        publish(&tx, snap);

        let uri = "/v1/stats?since=2025-01-03T22:00:00Z&tz=%2B02:00";
        let (status, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["attribution"]["since"], "sessionUpdated");
        assert_eq!(body["attribution"]["byDay"], "sessionUpdated");
        assert_eq!(body["attribution"]["usage"], "wholeSession");
        let totals = &body["totals"];
        assert_eq!(totals["sessions"], 3);
        assert_eq!(totals["workspaces"], 2);
        assert_eq!(totals["priced"], 2);
        assert_eq!(totals["usageUnavailable"], 1);
        assert_eq!(body["byAgent"][0]["usageUnavailable"], 1);
        assert_eq!(body["byWorkspace"][0]["usageUnavailable"], 1);
        let days = &body["byDay"];
        assert_eq!(days[2]["day"], "2025-01-04");
        assert_eq!(days[2]["usage"], json!({"input":20,"output":5,"cost":0.25}));
        assert_eq!(totals["usage"], days[2]["usage"]);
        assert_eq!(days[1]["usage"], json!(Usage::default()));
        assert_eq!(days[1]["usageUnavailable"], 0);
        assert_eq!(days[0]["usage"], days[1]["usage"]);
        assert_eq!(days[0]["usageUnavailable"], 1);
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn title_visibility_applies_before_matching_and_limiting_rows() {
        use crate::storage::keys::KeyStore;

        let mut store = KeyStore::default();
        let meta = store
            .mint(
                "metadata",
                &[Scope::parse_known(Scope::SESSIONS_METADATA).unwrap()],
                None,
                OffsetDateTime::now_utc(),
            )
            .unwrap();
        let Harness { app, tx, .. } = harness_custom(
            AuthMode::Enforced {
                token: Some(TOKEN.into()),
            },
            Arc::new(WatchedKeys::static_store(store)),
            Arc::new(AuditLog::disabled()),
            &[],
        );
        let mut snap = snapshot("");
        snap.sessions[0].title = Some("private Zürich bad:filter".into());
        snap.sessions[1].workspace = Some("/work/Zürich".into());
        tx.send(Arc::new(snap)).unwrap();

        let auth = format!("Bearer {}", meta.plaintext);
        let metadata = async |uri: &str| {
            let response = call(&app, Method::GET, uri, Some(&auth)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };
        let uri = "/v1/sessions?q=codex%20Z%C3%9CRICH&limit=1";
        let listing = metadata(uri).await;
        assert_eq!(listing["sessions"][0]["id"], "dead-2");
        assert_eq!(listing["sessions"][0].get("title"), Some(&json!(null)));
        let full = get(&app, uri).await.1;
        assert_eq!(full["sessions"][0]["id"], "live-1");
        assert_eq!(full["sessions"][0]["title"], "private Zürich bad:filter");

        let malformed = metadata("/v1/sessions?q=bad:filter").await;
        assert_eq!(malformed["sessions"], json!([]));
        assert_eq!(malformed["warnings"].as_array().unwrap().len(), 1);
        for id in ["live-1", "dead-2", "live-1-child"] {
            let uri = format!("/v1/sessions/{id}");
            let redacted = metadata(&uri).await;
            let (status, mut expected) = get(&app, &uri).await;
            assert_eq!(status, StatusCode::OK);
            assert!(expected["title"].is_string());
            expected["title"] = json!(null);
            assert_eq!(redacted, expected);
        }
    }

    #[tokio::test]
    async fn scoped_keys_gate_body_queries_workspace_paths_federation_and_bounded_audit() {
        use crate::storage::keys::{KeyStore, Scope};

        let dir = tempfile::tempdir().unwrap();
        let keys_path = dir.path().join("api-keys.json");
        let audit_path = dir.path().join("api-audit.jsonl");
        let now = OffsetDateTime::now_utc();
        let mut store = KeyStore::default();
        let meta = store
            .mint(
                "meta-only",
                &[Scope::parse_known(Scope::SESSIONS_METADATA).unwrap()],
                None,
                now,
            )
            .unwrap();
        let stats_key = store
            .mint(
                "stats-only",
                &[Scope::parse_known(Scope::STATS_READ).unwrap()],
                None,
                now,
            )
            .unwrap();
        let full = store
            .mint(
                "grok-digest",
                &[
                    Scope::parse_known(Scope::SESSIONS_METADATA).unwrap(),
                    Scope::parse_known(Scope::SESSIONS_READ).unwrap(),
                    Scope::parse_known(Scope::STATS_READ).unwrap(),
                ],
                None,
                now,
            )
            .unwrap();
        store.save_at(&keys_path).unwrap();

        let Harness { app, tx, .. } = harness_custom(
            AuthMode::Enforced { token: None },
            Arc::new(WatchedKeys::load_and_watch(keys_path.clone()).unwrap()),
            Arc::new(AuditLog::to_file(audit_path.clone())),
            &[],
        );

        let get_with = |uri: String, key: Option<String>| {
            let app = app.clone();
            async move {
                let auth = key.map(|k| format!("Bearer {k}"));
                let response = call(&app, Method::GET, &uri, auth.as_deref()).await;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default(),
                )
            }
        };

        // Metadata-only keys must not see or bare-word-search conversation-
        // derived titles on list, detail, or stream; `sessions:read` restores them.
        let (status, meta_list) =
            get_with("/v1/sessions".into(), Some(meta.plaintext.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            meta_list["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["title"].is_null()),
            "metadata-only list must strip titles: {meta_list}"
        );
        let (status, meta_search) = get_with(
            "/v1/sessions?q=id:dead-2".into(),
            Some(meta.plaintext.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            meta_search["sessions"].as_array().unwrap().len(),
            1,
            "id: filter still matches metadata-only search"
        );
        let (status, title_probe) =
            get_with("/v1/sessions?q=title".into(), Some(meta.plaintext.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            title_probe["sessions"].as_array().unwrap().is_empty(),
            "bare-word search must not match stripped titles for metadata-only keys"
        );
        let (status, meta_detail) =
            get_with("/v1/sessions/dead-2".into(), Some(meta.plaintext.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert!(meta_detail["title"].is_null());

        let (status, full_search) =
            get_with("/v1/sessions?q=title".into(), Some(full.plaintext.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(full_search["sessions"].as_array().unwrap().len(), 2);
        let (status, full_detail) =
            get_with("/v1/sessions/dead-2".into(), Some(full.plaintext.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(full_detail["title"], "title dead-2");

        // Stream frames built through production `Snapshot::set_watched` strip
        // titles for metadata-only keys while preserving them for `sessions:read`.
        let mut titled_snap = snapshot("");
        let watched_row = titled_snap.sessions[0].clone();
        titled_snap.set_watched(&[&watched_row]);
        let initial_meta = titled_snap.watched_metadata.clone();
        tx.send(Arc::new(titled_snap)).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router(app.clone())).into_future());
        let (mut meta_ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/v1/stream?token={}",
            meta.plaintext
        ))
        .await
        .unwrap();
        let meta_frame: serde_json::Value =
            serde_json::from_str(meta_ws.next().await.unwrap().unwrap().to_text().unwrap())
                .unwrap();
        assert_eq!(meta_frame["sessions"][0]["id"], "live-1");
        assert!(meta_frame["sessions"][0]["title"].is_null());
        let (mut full_ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/v1/stream?token={}",
            full.plaintext
        ))
        .await
        .unwrap();
        let full_frame: serde_json::Value =
            serde_json::from_str(full_ws.next().await.unwrap().unwrap().to_text().unwrap())
                .unwrap();
        assert_eq!(full_frame["sessions"][0]["title"], "title live-1");

        // Downgrading the full key (dropping `sessions:read`) closes its open
        // content stream before sending a newly published title. Keep the
        // metadata payload byte-identical so `meta_ws` queues no extra frame.
        let mut downgraded = store.clone();
        downgraded
            .keys
            .iter_mut()
            .find(|k| k.id == full.record.id)
            .unwrap()
            .scopes = vec![Scope::parse_known(Scope::SESSIONS_METADATA).unwrap()];
        downgraded.save_at(&keys_path).unwrap();
        let mut next_snap = snapshot(r#"[{"id":"live-1","title":"later secret title"}]"#);
        next_snap.watched_metadata = initial_meta;
        publish(&tx, next_snap);
        let closed = tokio::time::timeout(Duration::from_secs(3), full_ws.next())
            .await
            .expect("downgraded stream closes promptly");
        assert!(
            matches!(
                closed,
                None | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_)))
            ),
            "downgraded content stream must not receive later titles: {closed:?}"
        );

        // Replacing a key's digest under the same id also closes an open stream.
        let mut rotated = downgraded.clone();
        rotated
            .keys
            .iter_mut()
            .find(|k| k.id == meta.record.id)
            .unwrap()
            .hash = crate::storage::keys::hash_key("llms_replacement_secret");
        rotated.save_at(&keys_path).unwrap();
        let mut third_snap = snapshot(r#"[{"id":"live-1","title":"third"}]"#);
        third_snap.watched_metadata = r#"[{"id":"live-1","title":null,"n":3}]"#.to_owned();
        publish(&tx, third_snap);
        let closed_meta = tokio::time::timeout(Duration::from_secs(3), meta_ws.next())
            .await
            .expect("rotated stream closes promptly");
        assert!(
            matches!(
                closed_meta,
                None | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_)))
            ),
            "replaced-digest stream must close instead of delivering frames: {closed_meta:?}"
        );

        // Restore original keys for the remaining HTTP assertions below.
        store.save_at(&keys_path).unwrap();

        // `body:` queries require `sessions:read` even on `/v1/sessions`, and
        // federation endpoints stay restricted to the root server token.
        for denied in [
            "/v1/sessions?q=body:secret",
            "/v1/federation/capabilities",
            "/v1/federation/list",
        ] {
            assert_eq!(
                get_with(denied.into(), Some(meta.plaintext.clone()))
                    .await
                    .0,
                StatusCode::FORBIDDEN,
                "{denied}"
            );
        }

        // Qualified miss with a scoped key returns 404 from snapshot instead of
        // invoking federation `discover()` (which would fail 503 without origin-id).
        assert_eq!(
            get_with(
                "/v1/sessions/missing?origin=00000000-0000-4000-8000-000000000001&source=codex"
                    .into(),
                Some(meta.plaintext.clone()),
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );

        assert_eq!(
            get_with("/v1/stats".into(), Some(meta.plaintext.clone()))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        // `stats:read` alone omits `byWorkspace` paths; combined with
        // `sessions:metadata` includes `byWorkspace`.
        let (status, stats_only_body) =
            get_with("/v1/stats".into(), Some(stats_key.plaintext.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stats_only_body["totals"]["sessions"], 2);
        assert_eq!(stats_only_body["totals"]["workspaces"], 1);
        assert!(
            stats_only_body.get("byWorkspace").is_none(),
            "stats-only key must not receive filesystem paths"
        );
        let (status, full_stats) = get_with("/v1/stats".into(), Some(full.plaintext.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(full_stats["totals"], stats_only_body["totals"]);
        assert_eq!(full_stats["byWorkspace"][0]["sessions"], 2);

        // Unauthenticated fallback 404s and `/v1/healthz` do not write to the audit log.
        assert_eq!(
            get_with("/no-such-fallback".into(), None).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(get_with("/v1/healthz".into(), None).await.0, StatusCode::OK);

        // Overlong matched API route is truncated in the audit log, and query
        // strings never appear.
        let long_id = "x".repeat(600);
        assert_eq!(
            get_with(
                format!("/v1/sessions/{long_id}"),
                Some(meta.plaintext.clone()),
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );

        app.audit.flush().await;
        let raw_log = std::fs::read_to_string(&audit_path).unwrap();
        assert!(!raw_log.contains(&meta.plaintext));
        assert!(!raw_log.contains("body:secret"));
        let entries: Vec<serde_json::Value> = raw_log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            !entries.iter().any(|entry| matches!(
                entry["route"].as_str(),
                Some("/no-such-fallback" | "/v1/healthz")
            )),
            "fallback and healthz must stay out of the audit log"
        );
        assert!(entries.iter().any(|entry| {
            entry["key_id"] == meta.record.id
                && entry["route"] == "/v1/sessions"
                && entry["status"] == 403
                && entry["reason"] == "missing_scope:sessions:read"
        }));
        assert!(entries.iter().any(|entry| {
            let route = entry["route"].as_str().unwrap_or_default();
            route.starts_with("/v1/sessions/xxxx") && route.ends_with('…') && route.len() <= 260
        }));
    }

    #[tokio::test]
    async fn scoped_keys_are_forbidden_on_insert_routes_even_when_enabled() {
        use crate::storage::keys::{KeyStore, Scope};

        let now = OffsetDateTime::now_utc();
        let mut store = KeyStore::default();
        let full = store
            .mint(
                "grok",
                &[
                    Scope::parse_known(Scope::SESSIONS_METADATA).unwrap(),
                    Scope::parse_known(Scope::SESSIONS_READ).unwrap(),
                    Scope::parse_known(Scope::STATS_READ).unwrap(),
                ],
                None,
                now,
            )
            .unwrap();
        let (tx, rx) = watch::channel(Arc::new(snapshot("[1]")));
        let (stop, stopped) = watch::channel(false);
        let app = Arc::new(App {
            auth: AuthMode::Enforced {
                token: Some(TOKEN.into()),
            },
            keys: Arc::new(WatchedKeys::static_store(store)),
            audit: Arc::new(AuditLog::disabled()),
            host: "golden".into(),
            home: FsPath::new("/nonexistent-home").into(),
            adapters: Vec::new(),
            snapshot: rx,
            facts: Arc::default(),
            transcripts: TranscriptCache::default(),
            stopped,
            federate: false,
            base: Arc::new(query::Query::parse("")),
            sources: Vec::new(),
            cors_origins: Vec::new(),
            deliveries: Some(Arc::new(super::super::insert::Deliveries::default())),
            #[cfg(feature = "dashboard")]
            dashboard: false,
        });
        let auth = format!("Bearer {}", full.plaintext);
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/v1/sessions/live-1/messages",
                Some(&auth)
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&app, Method::GET, "/v1/deliveries", Some(&auth))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        // The root server token still reaches deliveries.
        assert_eq!(
            call(&app, Method::GET, "/v1/deliveries", Some("Bearer s3cret"))
                .await
                .status(),
            StatusCode::OK
        );
        drop((tx, stop));
    }
}
