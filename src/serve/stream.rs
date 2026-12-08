//! `GET /v1/stream`: the watched rows, pushed when they change.
//!
//! ```text
//! {"type":"snapshot","serverTime":"…","sessions":[Row…]}   on connect, then on change
//! {"type":"ping","serverTime":"…"}                         every 20 s
//! ```
//!
//! Every snapshot frame is the full watched list; clients diff. Changes are
//! debounced so a burst of ticks costs one frame, and a change that reverted
//! inside the window costs none. Client frames are ignored.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::watch;

use super::poll::Snapshot;
use crate::storage::keys::{Scope, WatchedKeys};

const DEBOUNCE: Duration = Duration::from_millis(500);
const PING_EVERY: Duration = Duration::from_secs(20);
/// Cap each WebSocket frame write so a stalled client cannot block the ping
/// and key-revocation check indefinitely.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

fn server_time() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// `watched` / `watched_metadata` is already a serialized JSON array.
fn snapshot_frame(snapshot: &Snapshot, include_content: bool) -> String {
    format!(
        r#"{{"type":"snapshot","serverTime":"{}","sessions":{}}}"#,
        server_time(),
        snapshot.watched_payload(include_content)
    )
}

pub(super) async fn push(
    mut socket: WebSocket,
    mut rx: watch::Receiver<Arc<Snapshot>>,
    mut stopped: watch::Receiver<bool>,
    include_content: bool,
    key_guard: Option<(Arc<WatchedKeys>, String, [u8; 32])>,
) {
    let required_scopes: &[&str] = if include_content {
        &[Scope::SESSIONS_METADATA, Scope::SESSIONS_READ]
    } else {
        &[Scope::SESSIONS_METADATA]
    };
    let still_active = || {
        key_guard.as_ref().is_none_or(|(keys, id, digest)| {
            keys.verify_digest(id, digest, required_scopes, OffsetDateTime::now_utc())
        })
    };
    let mut sent = rx.borrow_and_update().clone();
    if !still_active() {
        close(&mut socket).await;
        return;
    }
    if !send(&mut socket, snapshot_frame(&sent, include_content)).await {
        return;
    }
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    loop {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    return;
                }
                // Trailing debounce: changes inside the window coalesce.
                tokio::time::sleep(DEBOUNCE).await;
                let latest = rx.borrow_and_update().clone();
                if !still_active() {
                    close(&mut socket).await;
                    return;
                }
                if latest.watched_payload(include_content) != sent.watched_payload(include_content) {
                    if !send(&mut socket, snapshot_frame(&latest, include_content)).await {
                        return;
                    }
                    sent = latest;
                }
            }
            _ = ping.tick() => {
                if !still_active() {
                    close(&mut socket).await;
                    return;
                }
                let frame = format!(r#"{{"type":"ping","serverTime":"{}"}}"#, server_time());
                if !send(&mut socket, frame).await {
                    return;
                }
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            _ = stopped.changed() => {
                close(&mut socket).await;
                return;
            }
        }
    }
}

async fn send(socket: &mut WebSocket, frame: String) -> bool {
    matches!(
        tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Text(frame.into()))).await,
        Ok(Ok(()))
    )
}

async fn close(socket: &mut WebSocket) {
    let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Close(None))).await;
}
