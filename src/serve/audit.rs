//! Local append-only JSONL audit log for `llm-sessions serve`.
//!
//! Every matched API route records timestamp, method, bounded path (never the
//! query string, so `?token=` and search terms never hit disk), HTTP status,
//! auth kind, key id/name when a scoped key matched, and any auth/scope denial
//! reason. Writes run on a blocking thread and rotate at [`MAX_LOG_BYTES`] so
//! the log cannot stall async workers or grow without bound.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::router::App;

/// Owner-only permissions for the audit log file.
const AUDIT_FILE_MODE: u32 = 0o600;

/// Maximum UTF-8 bytes stored for `route` per audit entry.
const MAX_ROUTE_BYTES: usize = 256;

/// Rotate `api-audit.jsonl` to `api-audit.jsonl.1` once it reaches 10 MiB,
/// bounding total disk usage to ~20 MiB.
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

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

struct WriterState {
    path: PathBuf,
    warned: bool,
}

/// Append-only JSONL audit sink. `None` disables disk writes (e.g. `--read-only`
/// or unit tests).
#[derive(Default)]
pub(super) struct AuditLog {
    writer: Option<Arc<Mutex<WriterState>>>,
}

impl AuditLog {
    /// Default path: `$XDG_STATE_HOME/llm-sessions/api-audit.jsonl`.
    pub fn default_path(home: &Path) -> PathBuf {
        crate::state_home(home).join("llm-sessions/api-audit.jsonl")
    }

    pub fn to_file(path: PathBuf) -> Self {
        Self {
            writer: Some(Arc::new(Mutex::new(WriterState {
                path,
                warned: false,
            }))),
        }
    }

    pub fn disabled() -> Self {
        Self { writer: None }
    }

    async fn record(&self, entry: &AuditEntry<'_>) {
        let Some(mutex) = self.writer.as_ref().map(Arc::clone) else {
            return;
        };
        let Ok(mut line) = serde_json::to_string(entry) else {
            return;
        };
        line.push('\n');
        let _ = tokio::task::spawn_blocking(move || {
            let mut state = mutex.lock().unwrap_or_else(PoisonError::into_inner);
            if let Err(error) = append_line(&state.path, line.as_bytes()) {
                if !state.warned {
                    eprintln!(
                        "llm-sessions: audit log {} failed: {error}",
                        state.path.display()
                    );
                    state.warned = true;
                }
            } else {
                state.warned = false;
            }
        })
        .await;
    }
}

fn append_line(path: &Path, line: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len().saturating_add(line.len() as u64) > MAX_LOG_BYTES
    {
        let mut rotated = path.as_os_str().to_os_string();
        rotated.push(".1");
        let _ = std::fs::rename(path, PathBuf::from(rotated));
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(AUDIT_FILE_MODE)
        .open(path)?;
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
/// scanner traffic and `/v1/healthz` probes cannot fill the audit log.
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
    app.audit.record(&entry).await;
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
}
