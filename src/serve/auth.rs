//! Who may connect: the bind/token/key rules checked before listening, and
//! per-request authentication and scope enforcement.
//!
//! Default closed. A loopback bind still needs `--token` or an active scoped
//! API key unless `--no-auth` says otherwise, and `--no-auth` is refused
//! outright off loopback: every transcript holds code, paths and often secrets.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use time::OffsetDateTime;

use super::audit::AuditHandle;
use super::router::{ApiError, App};
use crate::storage::keys::{MatchedKey, Scope, Verification, constant_time_eq};

/// Auth attempts are not rate-limited, so anything shorter is brute force
/// at line speed. A floor, not a strength claim: the README's advice is
/// high entropy, `openssl rand -hex 32`.
const MIN_TOKEN_CHARS: usize = 16;

/// Server authentication policy resolved at startup.
///
/// Manual `Debug` redacts the shared token.
#[derive(Clone, PartialEq, Eq)]
pub enum AuthMode {
    /// `--no-auth` on loopback: no bearer credentials required.
    None,
    /// Authenticated: optional root `--token` plus hot-reloaded scoped keys.
    Enforced { token: Option<String> },
}

impl AuthMode {
    pub fn is_enforced(&self) -> bool {
        matches!(self, Self::Enforced { .. })
    }

    pub fn token(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Enforced { token } => token.as_deref(),
        }
    }
}

impl std::fmt::Debug for AuthMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("AuthMode::None"),
            Self::Enforced { token } => f
                .debug_struct("AuthMode::Enforced")
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .finish(),
        }
    }
}

/// Authenticated identity attached to a request by [`bearer`] / [`bearer_or_query`].
#[derive(Clone, Debug)]
pub(super) enum Principal {
    NoAuth,
    ServerToken,
    Key(MatchedKey),
}

impl Principal {
    /// Whether this principal holds `scope`.
    pub fn has_scope(&self, scope: &str) -> bool {
        match self {
            Self::NoAuth | Self::ServerToken => true,
            Self::Key(key) => key.has_scope(scope),
        }
    }

    /// Whether this principal may call server-level routes (federation
    /// protocol and `--allow-insert`). Scoped API keys are strictly read-only
    /// external-client credentials and never hold server privilege.
    pub fn is_server_privileged(&self) -> bool {
        matches!(self, Self::NoAuth | Self::ServerToken)
    }

    /// Key identifier and SHA-256 digest when authenticated with a scoped key.
    pub fn key_identity(&self) -> Option<(&str, [u8; 32])> {
        match self {
            Self::Key(key) => Some((key.id.as_str(), key.digest)),
            Self::NoAuth | Self::ServerToken => None,
        }
    }

    /// Effective scope list reported by `GET /v1/whoami`.
    pub fn reported_scopes(&self) -> Vec<&str> {
        match self {
            Self::NoAuth | Self::ServerToken => Scope::KNOWN.to_vec(),
            Self::Key(key) => key.scopes.iter().map(Scope::as_str).collect(),
        }
    }
}

/// The token to require, or `None` for an unauthenticated loopback server.
///
/// Retained for direct callers that do not check for configured scoped keys;
/// `serve` calls [`admit_with_keys`].
pub fn admit(
    bind: SocketAddr,
    token: Option<String>,
    no_auth: bool,
) -> Result<Option<String>, String> {
    match admit_with_keys(bind, token, no_auth, false)? {
        AuthMode::None => Ok(None),
        AuthMode::Enforced { token } => Ok(token),
    }
}

/// Resolve the startup authentication mode given `--bind`, `--token`,
/// `--no-auth`, and whether at least one active scoped API key is configured.
pub fn admit_with_keys(
    bind: SocketAddr,
    token: Option<String>,
    no_auth: bool,
    has_active_keys: bool,
) -> Result<AuthMode, String> {
    let loopback = bind.ip().to_canonical().is_loopback();
    match (token, no_auth) {
        (Some(_), true) => Err("--token and --no-auth contradict each other".into()),
        (Some(token), false) if token.trim().is_empty() => Err("--token must not be empty".into()),
        (Some(token), false) if token.chars().count() < MIN_TOKEN_CHARS => Err(format!(
            "--token is shorter than {MIN_TOKEN_CHARS} characters; \
             auth attempts are not rate-limited, so generate one with \
             `openssl rand -hex 32`"
        )),
        (Some(token), false) => Ok(AuthMode::Enforced { token: Some(token) }),
        (None, true) if loopback => Ok(AuthMode::None),
        (None, true) => Err(format!(
            "--no-auth is refused for {bind}: only a loopback address may serve without a token"
        )),
        (None, false) if has_active_keys => Ok(AuthMode::Enforced { token: None }),
        (None, false) => Err(format!(
            "serving {bind} needs --token (or LLMS_TOKEN) or an active API key (`llm-sessions keys create`){}",
            if loopback {
                "; --no-auth serves loopback without one"
            } else {
                ""
            }
        )),
    }
}

/// `Authorization: Bearer <token-or-key>` only.
pub(super) async fn bearer(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Response {
    match authenticate(&app, &request, false) {
        Ok(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(error) => error.into_response(),
    }
}

/// The bearer header, or `?token=` for WebSocket clients that cannot set
/// headers. A query-string token lands in proxy logs, so no other route
/// accepts one.
pub(super) async fn bearer_or_query(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Response {
    // Unlike HTTP reads, a browser WebSocket is not gated by CORS. A foreign
    // page can connect directly to loopback with a perfectly valid Host.
    if !app.auth.is_enforced() && !same_origin(request.headers()) {
        return ApiError::forbidden("untrusted WebSocket Origin").into_response();
    }
    match authenticate(&app, &request, true) {
        Ok(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(error) => error.into_response(),
    }
}

fn same_origin(headers: &axum::http::HeaderMap) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return true; // Non-browser client.
    };
    // serve speaks plain HTTP. Compare the entire authority, not just the
    // loopback address: even a different local port is a different origin.
    let Some(authority) = origin.to_str().ok().and_then(|s| s.strip_prefix("http://")) else {
        return false;
    };
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let Some((name, port)) = http_authority(authority) else {
        return false;
    };
    origins.next().is_none()
        && http_authority(host).is_some_and(|(target, target_port)| {
            name.eq_ignore_ascii_case(target) && port == target_port
        })
}

/// Require a specific scope on an already-authenticated request (`403` on miss).
pub(super) async fn require_scope(scope: &'static str, request: Request, next: Next) -> Response {
    let allowed = request
        .extensions()
        .get::<Principal>()
        .is_some_and(|principal| principal.has_scope(scope));
    if allowed {
        next.run(request).await
    } else {
        if let Some(audit) = request.extensions().get::<AuditHandle>() {
            audit.set_reason(format!("missing_scope:{scope}"));
        }
        ApiError::forbidden(format!("insufficient scope: requires {scope}")).into_response()
    }
}

/// Require the root server token (or `--no-auth`): scoped API keys get `403`.
pub(super) async fn require_server_privilege(request: Request, next: Next) -> Response {
    let allowed = request
        .extensions()
        .get::<Principal>()
        .is_some_and(Principal::is_server_privileged);
    if allowed {
        next.run(request).await
    } else {
        if let Some(audit) = request.extensions().get::<AuditHandle>() {
            audit.set_reason("server_token_required");
        }
        ApiError::forbidden("scoped API keys cannot access this route").into_response()
    }
}

fn authenticate(app: &App, request: &Request, allow_query: bool) -> Result<Principal, ApiError> {
    let audit = request.extensions().get::<AuditHandle>();
    let AuthMode::Enforced { token } = &app.auth else {
        if let Some(audit) = audit {
            audit.set_actor("none", None, None);
        }
        return Ok(Principal::NoAuth);
    };

    let offered = extract_bearer(request, allow_query);
    let Some(offered) = offered else {
        if let Some(audit) = audit {
            audit.set_actor("anonymous", None, None);
            audit.set_reason("missing_credentials");
        }
        return Err(ApiError::unauthorized());
    };

    if let Some(expected) = token.as_deref()
        && constant_time_eq(offered.as_bytes(), expected.as_bytes())
    {
        if let Some(audit) = audit {
            audit.set_actor("token", None, Some("server-token".into()));
        }
        return Ok(Principal::ServerToken);
    }

    match app.keys.verify(&offered, OffsetDateTime::now_utc()) {
        Verification::Valid(matched) => {
            if let Some(audit) = audit {
                audit.set_actor("key", Some(matched.id.clone()), Some(matched.name.clone()));
            }
            Ok(Principal::Key(matched))
        }
        Verification::Revoked { id, name } => {
            if let Some(audit) = audit {
                audit.set_actor("key", Some(id), Some(name));
                audit.set_reason("revoked");
            }
            Err(ApiError::unauthorized())
        }
        Verification::Expired { id, name } => {
            if let Some(audit) = audit {
                audit.set_actor("key", Some(id), Some(name));
                audit.set_reason("expired");
            }
            Err(ApiError::unauthorized())
        }
        Verification::Unknown => {
            if let Some(audit) = audit {
                audit.set_actor("anonymous", None, None);
                audit.set_reason("invalid_credentials");
            }
            Err(ApiError::unauthorized())
        }
    }
}

fn extract_bearer(request: &Request, allow_query: bool) -> Option<String> {
    let from_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, rest) = value.split_once(' ')?;
            // RFC 7235: the auth scheme is case-insensitive.
            scheme.eq_ignore_ascii_case("Bearer").then_some(rest)
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if from_header.is_some() {
        return from_header;
    }
    if !allow_query {
        return None;
    }
    Query::<TokenQuery>::try_from_uri(request.uri())
        .ok()
        .and_then(|Query(query)| query.token)
        .filter(|value| !value.is_empty())
}

/// Guards `--no-auth`: answers only requests whose `Host` names the
/// machine's loopback, 403 for the rest.
///
/// Loopback binds are still reachable from the browser: a page can point a
/// name it controls at 127.0.0.1 (DNS rebinding) and read transcripts
/// same-origin. Rebinding requires the attacker's hostname in `Host`. With auth
/// enforced the check is skipped: a reverse proxy legitimately rewrites `Host`.
pub(super) async fn valid_host(
    State(app): State<Arc<App>>,
    request: Request,
    next: Next,
) -> Response {
    if !app.auth.is_enforced() {
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|value| value.to_str().ok());
        if !host.is_some_and(loopback_host) {
            return ApiError::new(StatusCode::FORBIDDEN, "untrusted Host header").into_response();
        }
    }
    next.run(request).await
}

/// Split `name` or `name:port`, leaving bracketed IPv6 names intact.
fn http_authority(value: &str) -> Option<(&str, u16)> {
    match value.rsplit_once(':') {
        Some((name, port)) if !value.ends_with(']') => {
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((name, port.parse().ok()?))
        }
        _ => Some((value, 80)),
    }
}

fn loopback_host(value: &str) -> bool {
    let Some((name, _)) = http_authority(value) else {
        return false;
    };
    if let Some(ip) = name.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| std::net::IpAddr::V6(ip).to_canonical().is_loopback());
    }
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(address: &str) -> SocketAddr {
        address.parse().unwrap()
    }

    #[test]
    fn browser_origins_compare_effective_http_ports() {
        for (host, origin) in [
            ("localhost:80", "http://localhost"),
            ("[::1]", "http://[::1]:80"),
            ("[::1]:8787", "http://[::1]:8787"),
        ] {
            assert!(loopback_host(host));
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            headers.insert(header::ORIGIN, origin.parse().unwrap());
            assert!(same_origin(&headers));
        }
    }

    #[test]
    fn a_token_is_required_unless_no_auth_is_explicit_on_loopback() {
        let token = || Some("s3cret-0123456789ab".to_owned());
        assert_eq!(
            admit(at("0.0.0.0:8787"), token(), false),
            Ok(Some("s3cret-0123456789ab".into()))
        );
        assert_eq!(admit(at("127.0.0.1:8787"), None, true), Ok(None));
        assert_eq!(admit(at("[::1]:8787"), None, true), Ok(None));
        assert_eq!(admit(at("[::ffff:127.0.0.1]:8787"), None, true), Ok(None));

        assert!(admit(at("127.0.0.1:8787"), None, false).is_err());
        assert!(admit(at("0.0.0.0:8787"), None, false).is_err());
        assert!(admit(at("0.0.0.0:8787"), None, true).is_err());
        assert!(admit(at("192.168.1.4:8787"), None, true).is_err());
        assert!(admit(at("[::]:8787"), None, true).is_err());
        assert!(admit(at("127.0.0.1:8787"), Some("  ".into()), false).is_err());
        assert!(admit(at("127.0.0.1:8787"), token(), true).is_err());
    }

    #[test]
    fn active_api_keys_allow_serving_off_loopback_without_a_shared_token() {
        assert_eq!(
            admit_with_keys(at("0.0.0.0:8787"), None, false, true),
            Ok(AuthMode::Enforced { token: None })
        );
    }

    /// Auth attempts are unrate-limited, so a short token falls to brute
    /// force; the floor is characters, not bytes.
    #[test]
    fn a_token_must_reach_the_minimum_length() {
        let bind = at("127.0.0.1:8787");
        let at_floor = "a".repeat(MIN_TOKEN_CHARS);
        assert_eq!(
            admit(bind, Some(at_floor.clone()), false),
            Ok(Some(at_floor))
        );
        assert!(admit(bind, Some("a".repeat(MIN_TOKEN_CHARS - 1)), false).is_err());
        // Counted in characters: 15 two-byte characters are 30 bytes and
        // still refused.
        let multibyte = "ä".repeat(MIN_TOKEN_CHARS - 1);
        assert_eq!(multibyte.chars().count(), MIN_TOKEN_CHARS - 1);
        assert!(multibyte.len() >= MIN_TOKEN_CHARS);
        assert!(admit(bind, Some(multibyte), false).is_err());
    }

    #[test]
    fn constant_time_eq_needs_every_byte() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }
}
