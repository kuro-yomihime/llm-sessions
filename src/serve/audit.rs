//! Local append-only JSONL audit log for `llm-sessions serve`.
//!
//! Every matched authenticated API route records timestamp, method, bounded
//! path (never the query string, so `?token=` and search terms never hit disk),
//! HTTP status, auth kind, key id/name when a scoped key matched, and any
//! auth/scope denial reason. Public `/v1/healthz`, `/`, CORS preflights, and
//! unmatched 404 fallback requests are excluded.
//!
//! Writes flow through one dedicated writer thread fed by a bounded channel
//! (`AUDIT_QUEUE_CAPACITY`), so audit I/O never occupies Tokio's shared
//! blocking pool or stalls HTTP responses. Under overload, entries beyond the
//! channel bound are dropped with an atomic counter and stderr warning.
//! Files rotate at `MAX_LOG_BYTES` (propagating rotation errors instead of
//! appending past the cap) and enforce mode `0600` even on pre-existing files.

use std::fs::{OpenOptions, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::{mpsc, oneshot};

use super::router::App;

/// Owner-only permissions for the audit log file.
const AUDIT_FILE_MODE: u32 = 0o600;

/// Maximum UTF-8 bytes stored for `route` per audit entry.
const MAX_ROUTE_BYTES: usize = 256;

/// Rotate `api-audit.jsonl` to `api-audit.jsonl.1` once it reaches 10 MiB,
/// bounding total disk usage to ~20 MiB.
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

/// Bounded queue feeding the dedicated audit writer thread.
const AUDIT_QUEUE_CAPACITY: usize = 1024;

/// Per-request mutable audit details populated by auth and scope layers.
#[derive(Default)]
pub(super) struct AuditContext {
    pub auth: &'static str,
    pub key_id: Option<String>,
    pub key_name: Option<String>,
    pub reason: Option<String>,
}

/// Shared handle inserted into request extensions by [`log_request`].
#[derive(Clone, Default)]
pub(super) struct AuditHandle(Arc<Mutex<AuditContext>>);

impl AuditHandle {
    pub(super) fn set_actor(
        &self,
        auth: &'static str,
        key_id: Option<String>,
        key_name: Option<String>,
    ) {
        let mut ctx = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        ctx.auth = auth;
        ctx.key_id = key_id;
        ctx.key_name = key_name;
    }

    pub(super) fn set_reason(&self, reason: impl Into<String>) {
        let mut ctx = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        ctx.reason = Some(reason.into());
    }
}

#[derive(Serialize)]
struct AuditEntry<'a> {
    timestamp: String,
    method: &'a str,
    route: &'a str,
    status: u16,
    auth: &'a str,
    key_id: Option<&'a str>,
    key_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

enum AuditMessage {
    Write(String),
    Flush(oneshot::Sender<()>),
}

struct Sink {
    tx: mpsc::Sender<AuditMessage>,
    dropped: AtomicU64,
}

/// Append-only JSONL audit sink. `None` disables disk writes (e.g. `--read-only`
/// or unit tests).
#[derive(Default)]
pub(super) struct AuditLog {
    sink: Option<Sink>,
}

impl AuditLog {
    /// Default path: `$XDG_STATE_HOME/llm-sessions/api-audit.jsonl`.
    pub fn default_path(home: &Path) -> PathBuf {
        crate::state_home(home).join("llm-sessions/api-audit.jsonl")
    }

    pub fn to_file(path: PathBuf) -> Self {
        Self::to_file_with_limit(path, MAX_LOG_BYTES)
    }

    fn to_file_with_limit(path: PathBuf, max_bytes: u64) -> Self {
        let (tx, mut rx) = mpsc::channel::<AuditMessage>(AUDIT_QUEUE_CAPACITY);
        let spawned = std::thread::Builder::new()
            .name("llms-audit".into())
            .spawn(move || {
                let mut warned = false;
                while let Some(message) = rx.blocking_recv() {
                    match message {
                        AuditMessage::Write(line) => {
                            if let Err(error) = append_line(&path, line.as_bytes(), max_bytes) {
                                if !warned {
                                    eprintln!(
                                        "llm-sessions: audit log {} failed: {error}",
                                        path.display()
                                    );
                                    warned = true;
                                }
                            } else {
                                warned = false;
                            }
                        }
                        AuditMessage::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            });
        match spawned {
            Ok(_) => Self {
                sink: Some(Sink {
                    tx,
                    dropped: AtomicU64::new(0),
                }),
            },
            Err(error) => {
                eprintln!("llm-sessions: starting audit writer failed: {error}");
                Self { sink: None }
            }
        }
    }

    pub fn disabled() -> Self {
        Self { sink: None }
    }

    fn record(&self, entry: &AuditEntry<'_>) {
        let Some(sink) = &self.sink else {
            return;
        };
        let Ok(mut line) = serde_json::to_string(entry) else {
            return;
        };
        line.push('\n');
        if let Err(mpsc::error::TrySendError::Full(_)) = sink.tx.try_send(AuditMessage::Write(line))
        {
            let count = sink.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if count == 1 || count.is_power_of_two() {
                eprintln!("llm-sessions: audit log queue full; dropped {count} entry/entries");
            }
        }
    }

    /// Wait until previously enqueued audit entries have been written, bounded
    /// by a single `timeout` budget across enqueue and acknowledgment.
    pub(super) async fn drain(&self, timeout: Duration) {
        let Some(sink) = &self.sink else {
            return;
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let (tx, rx) = oneshot::channel();
        match tokio::time::timeout_at(deadline, sink.tx.send(AuditMessage::Flush(tx))).await {
            Ok(Ok(())) => match tokio::time::timeout_at(deadline, rx).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    eprintln!(
                        "llm-sessions: audit writer stopped before drain completed; recent entries may be lost"
                    );
                }
                Err(_) => {
                    eprintln!(
                        "llm-sessions: audit log drain timed out; recent entries may be lost"
                    );
                }
            },
            Ok(Err(_)) => {
                eprintln!(
                    "llm-sessions: audit writer disconnected before shutdown; recent entries may be lost"
                );
            }
            Err(_) => {
                eprintln!(
                    "llm-sessions: audit log queue full on shutdown; queued entries may be lost"
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn flush(&self) {
        self.drain(Duration::from_secs(5)).await;
    }
}

fn append_line(path: &Path, line: &[u8], max_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    // Serialize size-check, rotation, and append across processes sharing an
    // audit log path so two servers cannot race rotation and overwrite `.1`.
    let mut lock_name = path.as_os_str().to_os_string();
    lock_name.push(".lock");
    let lock_path = PathBuf::from(lock_name);
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(AUDIT_FILE_MODE)
        .open(&lock_path)?;
    lock_file.lock()?;

    if let Ok(meta) = std::fs::metadata(path)
        && meta.len().saturating_add(line.len() as u64) > max_bytes
    {
        // Tighten an insecure existing file BEFORE rotating so `.1` is never
        // archived world-readable.
        if (meta.permissions().mode() & 0o077) != 0 {
            std::fs::set_permissions(path, Permissions::from_mode(AUDIT_FILE_MODE))?;
        }
        let mut rotated = path.as_os_str().to_os_string();
        rotated.push(".1");
        // Propagate rotation errors rather than appending past the size cap.
        std::fs::rename(path, PathBuf::from(rotated))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(AUDIT_FILE_MODE)
        .open(path)?;
    // `OpenOptions::mode` applies only on creation; tighten any pre-existing
    // file whose permissions expose key/session ids to group or other users.
    let mode = file.metadata()?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        file.set_permissions(Permissions::from_mode(AUDIT_FILE_MODE))?;
    }
    file.write_all(line)
}

fn truncate_route(path: &str) -> String {
    if path.len() <= MAX_ROUTE_BYTES {
        return path.to_owned();
    }
    let mut end = MAX_ROUTE_BYTES;
    while !path.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &path[..end])
}

/// Record every matched authenticated API request after its response status is
/// known. Attached as a `route_layer` on API routes so unauthenticated 404
/// scanner traffic, `/v1/healthz` probes, and CORS preflights cannot fill the
/// audit log.
pub(super) async fn log_request(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Response {
    let method = request.method().as_str().to_owned();
    // Path only (never query parameters) and capped in length so a hostile
    // URL cannot leak `?token=` or inflate the log.
    let route = truncate_route(request.uri().path());
    let handle = AuditHandle::default();
    request.extensions_mut().insert(handle.clone());

    let response = next.run(request).await;

    let (auth, key_id, key_name, reason) = {
        let ctx = handle.0.lock().unwrap_or_else(PoisonError::into_inner);
        let auth = if ctx.auth.is_empty() {
            "anonymous"
        } else {
            ctx.auth
        };
        (
            auth,
            ctx.key_id.clone(),
            ctx.key_name.clone(),
            ctx.reason.clone(),
        )
    };
    let entry = AuditEntry {
        timestamp: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_default(),
        method: &method,
        route: &route,
        status: response.status().as_u16(),
        auth,
        key_id: key_id.as_deref(),
        key_name: key_name.as_deref(),
        reason: reason.as_deref(),
    };
    app.audit.record(&entry);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_truncation_respects_utf8_boundaries() {
        let long = format!("/v1/sessions/{}", "é".repeat(200));
        let truncated = truncate_route(&long);
        assert!(truncated.ends_with('…'));
        assert!(truncated.len() <= MAX_ROUTE_BYTES + '…'.len_utf8());
    }

    #[test]
    fn audit_log_tightens_existing_permissions_rotates_and_refuses_to_append_on_rotation_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api-audit.jsonl");

        // Pre-existing world-readable file is tightened to 0600 on append.
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        append_line(&path, b"new\n", 1024).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Exceeding `max_bytes` rotates cleanly to `.1`.
        append_line(&path, b"rotated-entry\n", 12).unwrap();
        let rotated = dir.path().join("api-audit.jsonl.1");
        assert!(rotated.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "rotated-entry\n");

        // A failing rotation (unusable `.1` destination) errors instead of
        // silently growing past the cap.
        std::fs::remove_file(&rotated).unwrap();
        std::fs::create_dir_all(&rotated).unwrap();
        std::fs::write(rotated.join("blocker"), b"x").unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(append_line(&path, b"over-cap\n", 12).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "failed rotation must not append past the size cap"
        );
        // First append triggering immediate rotation on an insecure pre-existing
        // file must tighten the archived `.1` file to 0600 too.
        let insecure_rotate = dir.path().join("rotate-first.jsonl");
        std::fs::write(&insecure_rotate, "1234567890\n").unwrap();
        std::fs::set_permissions(&insecure_rotate, Permissions::from_mode(0o644)).unwrap();
        append_line(&insecure_rotate, b"next\n", 12).unwrap();
        let archived = dir.path().join("rotate-first.jsonl.1");
        assert_eq!(
            std::fs::metadata(&archived).unwrap().permissions().mode() & 0o777,
            0o600,
            "rotated archive must be owner-only"
        );
    }
}
