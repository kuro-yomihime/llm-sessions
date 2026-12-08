//! Scoped API keys for `llm-sessions serve`.
//!
//! Plaintext keys are printed once at creation and never stored. Only their
//! SHA-256 digests live in `$XDG_CONFIG_HOME/llm-sessions/api-keys.json`
//! (mode `0600`), alongside metadata (`id`, `name`, `created_at`, `scopes`,
//! optional `expires_at`, `enabled`).
//!
//! [`WatchedKeys`] reloads the file automatically whenever its inode, size, or
//! mtime changes (and at least every few seconds as a fallback for in-place
//! rewrites), so `llm-sessions keys revoke <id>` takes effect on a running
//! server immediately without a restart. A corrupted or unreadable file fails
//! closed: all API-key auth is rejected until the file is fixed.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;

use crate::error::{Error, Result, io};

/// File permissions for `api-keys.json`: owner read/write only.
const KEYS_FILE_MODE: u32 = 0o600;

/// Prefix on every minted plaintext API key so secret scanners can spot leaks.
const KEY_PREFIX: &str = "llms_";

/// Prefix on every generated key identifier.
const ID_PREFIX: &str = "k_";

/// Fallback poll interval for in-place edits that keep inode, length, and
/// mtime identical; atomic CLI saves change the inode and reload on the very
/// next request.
const RELOAD_TTL: Duration = Duration::from_secs(2);

/// One capability granted to an API key.
///
/// Stored as a plain string so future scopes deserialize cleanly without
/// breaking older readers (unknown scopes never match a route and fail closed).
/// CLI minting validates against [`Scope::KNOWN`] via [`Scope::parse_known`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Scope(String);

impl Scope {
    /// List sessions, inspect session metadata/status, hosts, and live stream.
    pub const SESSIONS_METADATA: &'static str = "sessions:metadata";
    /// Read full session transcripts (and search indexed bodies via `body:`).
    pub const SESSIONS_READ: &'static str = "sessions:read";
    /// Read aggregate activity and usage statistics.
    pub const STATS_READ: &'static str = "stats:read";

    /// Every scope this version can mint via the CLI, in canonical display order.
    pub const KNOWN: &'static [&'static str] = &[
        Self::SESSIONS_METADATA,
        Self::SESSIONS_READ,
        Self::STATS_READ,
    ];

    /// Parse one of [`Self::KNOWN`] (case-insensitive, trimmed).
    pub fn parse_known(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase();
        Self::KNOWN
            .iter()
            .find(|&&known| known == normalized)
            .map(|&known| Self(known.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Scope {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// One persisted API key entry. Never holds a plaintext key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyRecord {
    pub id: String,
    pub name: String,
    /// `sha256:<64 lowercase hex chars>` digest of the plaintext bearer key.
    pub hash: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub scopes: Vec<Scope>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
    pub enabled: bool,
}

impl ApiKeyRecord {
    pub fn is_expired(&self, now: OffsetDateTime) -> bool {
        self.expires_at.is_some_and(|at| now >= at)
    }

    pub fn is_active(&self, now: OffsetDateTime) -> bool {
        self.enabled && !self.is_expired(now)
    }

    /// Public view for CLI listings: omits the digest.
    pub fn public_view(&self) -> ApiKeyPublic {
        ApiKeyPublic {
            id: self.id.clone(),
            name: self.name.clone(),
            scopes: self.scopes.clone(),
            created_at: self.created_at,
            expires_at: self.expires_at,
            enabled: self.enabled,
        }
    }
}

/// Public summary of a stored key (`llm-sessions keys --json`), omitting `hash`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ApiKeyPublic {
    pub id: String,
    pub name: String,
    pub scopes: Vec<Scope>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
    pub enabled: bool,
}

/// A newly minted key: the persisted record plus the one-time plaintext secret.
///
/// Manual `Debug` redacts `plaintext` so a stray `{:?}` never leaks it.
#[derive(Clone, PartialEq, Eq)]
pub struct MintedKey {
    pub record: ApiKeyRecord,
    pub plaintext: String,
}

impl std::fmt::Debug for MintedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintedKey")
            .field("record", &self.record)
            .field("plaintext", &"<redacted>")
            .finish()
    }
}

/// The authenticated key identity attached to a verified request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedKey {
    pub id: String,
    pub name: String,
    /// SHA-256 digest of the credential authenticated at request/upgrade time
    /// (never plaintext), so live stream re-checks detect key replacement
    /// under the same `id`.
    pub digest: [u8; 32],
    pub scopes: Vec<Scope>,
    pub expires_at: Option<OffsetDateTime>,
}

impl MatchedKey {
    pub fn has_scope(&self, required: &str) -> bool {
        self.scopes.iter().any(|scope| scope.as_str() == required)
    }
}

/// Outcome of verifying a bearer credential against a [`KeyStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verification {
    Valid(MatchedKey),
    Revoked { id: String, name: String },
    Expired { id: String, name: String },
    Unknown,
}

/// On-disk container for `$XDG_CONFIG_HOME/llm-sessions/api-keys.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyStore {
    #[serde(default)]
    pub keys: Vec<ApiKeyRecord>,
}

impl KeyStore {
    /// Default location: `$XDG_CONFIG_HOME/llm-sessions/api-keys.json`.
    pub fn default_path(home: &Path) -> PathBuf {
        crate::config_home(home).join("llm-sessions/api-keys.json")
    }

    /// Load the store, returning `Ok(None)` when the file does not exist and
    /// `Err` if it exists but cannot be read or parsed.
    pub fn load_strict(home: &Path) -> std::result::Result<Option<Self>, String> {
        Self::load_strict_at(&Self::default_path(home))
    }

    pub fn load_strict_at(path: &Path) -> std::result::Result<Option<Self>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("api-keys.json: {error}")),
        }
    }

    fn parse(text: &str) -> std::result::Result<Self, String> {
        let store: Self =
            serde_json::from_str(text).map_err(|error| format!("api-keys.json: {error}"))?;
        let mut seen_ids = BTreeSet::new();
        let mut seen_hashes = BTreeSet::new();
        for key in &store.keys {
            let Some(digest) = decode_hash(&key.hash) else {
                return Err(format!(
                    "api-keys.json: key {:?} has an invalid hash format (expected sha256:<64 hex>)",
                    key.id
                ));
            };
            if !seen_ids.insert(key.id.as_str()) {
                return Err(format!("api-keys.json: duplicate key id {:?}", key.id));
            }
            if !seen_hashes.insert(digest) {
                return Err(format!(
                    "api-keys.json: duplicate key hash for key {:?}",
                    key.id
                ));
            }
        }
        Ok(store)
    }

    pub fn save(&self, home: &Path) -> Result<()> {
        self.save_at(&Self::default_path(home))
    }

    pub fn save_at(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(Error::Json)?;
        super::write_atomic_mode(path, (text + "\n").as_bytes(), KEYS_FILE_MODE)
    }

    /// Whether at least one key is currently enabled and unexpired.
    pub fn has_active(&self, now: OffsetDateTime) -> bool {
        self.keys.iter().any(|key| key.is_active(now))
    }

    /// Mint a new key, storing only its hash and returning the plaintext once.
    pub fn mint(
        &mut self,
        name: &str,
        scopes: &[Scope],
        expires_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> Result<MintedKey> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::BadArgument {
                what: "key name",
                got: name.to_owned(),
            });
        }
        let deduped: Vec<Scope> = scopes
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if deduped.is_empty() {
            return Err(Error::BadArgument {
                what: "--scope (at least one scope is required)",
                got: String::new(),
            });
        }
        if let Some(at) = expires_at
            && at <= now
        {
            return Err(Error::BadArgument {
                what: "--expires (must be in the future)",
                got: at.to_string(),
            });
        }

        let mut id = generate_id()?;
        while self.keys.iter().any(|existing| existing.id == id) {
            id = generate_id()?;
        }
        let plaintext = generate_secret()?;
        let hash = hash_key(&plaintext);
        let record = ApiKeyRecord {
            id,
            name: name.to_owned(),
            hash,
            created_at: now,
            scopes: deduped,
            expires_at,
            enabled: true,
        };
        self.keys.push(record.clone());
        Ok(MintedKey { record, plaintext })
    }

    /// Disable a key by exact id or unique prefix.
    pub fn revoke(&mut self, id_or_prefix: &str) -> Result<ApiKeyRecord> {
        let index = self.resolve_index(id_or_prefix)?;
        self.keys[index].enabled = false;
        Ok(self.keys[index].clone())
    }

    /// Permanently delete a key record by exact id or unique prefix.
    pub fn remove(&mut self, id_or_prefix: &str) -> Result<ApiKeyRecord> {
        let index = self.resolve_index(id_or_prefix)?;
        Ok(self.keys.remove(index))
    }

    fn resolve_index(&self, id_or_prefix: &str) -> Result<usize> {
        let query = id_or_prefix.trim();
        if query.is_empty() {
            return Err(Error::BadArgument {
                what: "key id",
                got: query.to_owned(),
            });
        }
        if let Some(exact) = self.keys.iter().position(|key| key.id == query) {
            return Ok(exact);
        }
        let matches: Vec<usize> = self
            .keys
            .iter()
            .enumerate()
            .filter_map(|(idx, key)| key.id.starts_with(query).then_some(idx))
            .collect();
        match matches.as_slice() {
            [only] => Ok(*only),
            [] => Err(Error::BadArgument {
                what: "key id (no matching key)",
                got: query.to_owned(),
            }),
            many => Err(Error::BadArgument {
                what: "key id (ambiguous prefix; pass more characters)",
                got: format!("{query} (matches {} keys)", many.len()),
            }),
        }
    }

    /// Verify a bearer key against every stored digest in constant time.
    ///
    /// Scans all entries without short-circuiting so timing does not reveal
    /// which position matched.
    pub fn verify(&self, candidate: &str, now: OffsetDateTime) -> Verification {
        let digest: [u8; 32] = Sha256::digest(candidate.as_bytes()).into();
        let mut matched: Option<(&ApiKeyRecord, [u8; 32])> = None;
        for record in &self.keys {
            if let Some(expected) = decode_hash(&record.hash)
                && constant_time_eq(&digest, &expected)
            {
                matched = Some((record, expected));
            }
        }
        let Some((record, matched_digest)) = matched else {
            return Verification::Unknown;
        };
        if !record.enabled {
            return Verification::Revoked {
                id: record.id.clone(),
                name: record.name.clone(),
            };
        }
        if record.is_expired(now) {
            return Verification::Expired {
                id: record.id.clone(),
                name: record.name.clone(),
            };
        }
        Verification::Valid(MatchedKey {
            id: record.id.clone(),
            name: record.name.clone(),
            digest: matched_digest,
            scopes: record.scopes.clone(),
            expires_at: record.expires_at,
        })
    }
}

/// Length is not secret; the bytes are compared without early exit.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// SHA-256 digest of a plaintext key, formatted as `sha256:<64 lowercase hex>`.
pub fn hash_key(plaintext: &str) -> String {
    let digest: [u8; 32] = Sha256::digest(plaintext.as_bytes()).into();
    format!("sha256:{}", hex_encode(&digest))
}

fn decode_hash(stored: &str) -> Option<[u8; 32]> {
    let hex = stored.strip_prefix("sha256:")?;
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, chunk) in hex.as_bytes().chunks_exact(2).enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[index] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(io("/dev/urandom"))?;
    Ok(bytes)
}

fn generate_id() -> Result<String> {
    let bytes = random_bytes::<6>()?;
    Ok(format!("{ID_PREFIX}{}", hex_encode(&bytes)))
}

fn generate_secret() -> Result<String> {
    let bytes = random_bytes::<32>()?;
    Ok(format!("{KEY_PREFIX}{}", hex_encode(&bytes)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

struct WatchedState {
    /// `None` for in-memory static stores used in unit tests.
    path: Option<PathBuf>,
    store: KeyStore,
    last_stamp: Option<FileStamp>,
    last_checked: Option<Instant>,
    last_error: Option<String>,
}

/// Read and parse `path`, taking the [`FileStamp`] from the exact same open
/// file descriptor so concurrent atomic saves can never pair stale contents
/// with a newer file's inode.
fn load_stamped(path: &Path) -> std::result::Result<Option<(KeyStore, FileStamp)>, String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("api-keys.json: {error}")),
    };
    let meta = file
        .metadata()
        .map_err(|error| format!("api-keys.json: {error}"))?;
    let stamp = FileStamp::from_metadata(&meta);
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("api-keys.json: {error}"))?;
    let store = KeyStore::parse(&text)?;
    Ok(Some((store, stamp)))
}

/// Hot-reloading key store shared across `serve` request handlers.
///
/// Atomic saves from `llm-sessions keys` replace the inode, so revocations and
/// newly minted keys take effect on the very next request. In-place edits that
/// preserve inode, size, and mtime are caught within 2 s.
pub struct WatchedKeys {
    state: Mutex<WatchedState>,
}

impl WatchedKeys {
    /// Load and validate `path` once, pairing the parsed store with the open
    /// file's stamp so startup cannot race a concurrent save.
    pub fn load_and_watch(path: PathBuf) -> std::result::Result<Self, String> {
        let (store, last_stamp) = match load_stamped(&path)? {
            Some((store, stamp)) => (store, Some(stamp)),
            None => (KeyStore::default(), None),
        };
        Ok(Self {
            state: Mutex::new(WatchedState {
                path: Some(path),
                store,
                last_stamp,
                last_checked: Some(Instant::now()),
                last_error: None,
            }),
        })
    }

    /// In-memory store that never touches disk (for unit tests).
    pub fn static_store(store: KeyStore) -> Self {
        Self {
            state: Mutex::new(WatchedState {
                path: None,
                store,
                last_stamp: None,
                last_checked: None,
                last_error: None,
            }),
        }
    }

    /// Reload if needed and verify `candidate`.
    pub fn verify(&self, candidate: &str, now: OffsetDateTime) -> Verification {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.refresh();
        state.store.verify(candidate, now)
    }

    /// Reload if needed and report whether any key is active.
    pub fn has_active(&self, now: OffsetDateTime) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.refresh();
        state.store.has_active(now)
    }

    /// Reload if needed and verify that the credential authenticated at
    /// WebSocket upgrade (matched by both `id` and `digest`) is still enabled,
    /// unexpired, and holds every scope in `required_scopes`.
    pub fn verify_digest(
        &self,
        id: &str,
        digest: &[u8; 32],
        required_scopes: &[&str],
        now: OffsetDateTime,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.refresh();
        state.store.keys.iter().any(|key| {
            key.id == id
                && decode_hash(&key.hash)
                    .is_some_and(|expected| constant_time_eq(digest, &expected))
                && key.is_active(now)
                && required_scopes
                    .iter()
                    .all(|&req| key.scopes.iter().any(|granted| granted.as_str() == req))
        })
    }
}

impl WatchedState {
    fn refresh(&mut self) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.store = KeyStore::default();
                self.last_stamp = None;
                self.last_checked = Some(Instant::now());
                self.last_error = None;
                return;
            }
            Err(error) => {
                // Fail closed: never keep serving cached keys if the store
                // became unreadable.
                self.store = KeyStore::default();
                self.last_stamp = None;
                self.last_checked = Some(Instant::now());
                let message = format!("api-keys.json: {error}");
                if self.last_error.as_deref() != Some(message.as_str()) {
                    eprintln!("llm-sessions: {message}; refusing API key auth until fixed");
                    self.last_error = Some(message);
                }
                return;
            }
        };
        let stamp = FileStamp::from_metadata(&meta);
        let stale = self
            .last_checked
            .is_none_or(|checked| checked.elapsed() >= RELOAD_TTL);
        if self.last_stamp == Some(stamp) && !stale {
            return;
        }
        self.last_checked = Some(Instant::now());
        match load_stamped(path) {
            Ok(Some((store, loaded_stamp))) => {
                self.store = store;
                self.last_stamp = Some(loaded_stamp);
                self.last_error = None;
            }
            Ok(None) => {
                self.store = KeyStore::default();
                self.last_stamp = None;
                self.last_error = None;
            }
            Err(message) => {
                // Fail closed on corruption so a revoked key cannot survive a
                // malformed edit.
                self.store = KeyStore::default();
                self.last_stamp = Some(stamp);
                if self.last_error.as_deref() != Some(message.as_str()) {
                    eprintln!("llm-sessions: {message}; refusing API key auth until fixed");
                    self.last_error = Some(message);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
    }

    fn scope(name: &str) -> Scope {
        Scope::parse_known(name).unwrap()
    }

    #[test]
    fn minted_keys_verify_via_hash_and_redact_debug() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/api-keys.json");
        let mut store = KeyStore::default();
        let minted = store
            .mint(
                "grok-digest",
                &[scope("sessions:read"), scope("sessions:metadata")],
                None,
                now(),
            )
            .unwrap();

        assert!(minted.plaintext.starts_with(KEY_PREFIX));
        assert_eq!(minted.plaintext.len(), KEY_PREFIX.len() + 64);
        assert!(minted.record.id.starts_with(ID_PREFIX));
        assert!(minted.record.hash.starts_with("sha256:"));
        assert_ne!(minted.record.hash, minted.plaintext);
        assert!(!format!("{minted:?}").contains(&minted.plaintext));
        assert!(format!("{minted:?}").contains("<redacted>"));

        store.save_at(&path).unwrap();
        let loaded = KeyStore::load_strict_at(&path).unwrap().unwrap();
        assert_eq!(loaded, store);
        assert_eq!(
            loaded.verify(&minted.plaintext, now()),
            Verification::Valid(MatchedKey {
                id: minted.record.id.clone(),
                name: "grok-digest".into(),
                digest: decode_hash(&minted.record.hash).unwrap(),
                scopes: vec![scope("sessions:metadata"), scope("sessions:read")],
                expires_at: None,
            })
        );
        assert_eq!(loaded.verify("llms_wrong", now()), Verification::Unknown);
    }

    #[test]
    fn revoke_expiry_and_remove_invalidate_keys() {
        let mut store = KeyStore::default();
        let future = now() + time::Duration::hours(1);
        let minted = store
            .mint("temp", &[scope("stats:read")], Some(future), now())
            .unwrap();

        assert!(matches!(
            store.verify(&minted.plaintext, now()),
            Verification::Valid(_)
        ));
        assert!(matches!(
            store.verify(&minted.plaintext, future),
            Verification::Expired { .. }
        ));

        let prefix = &minted.record.id[..8];
        let revoked = store.revoke(prefix).unwrap();
        assert!(!revoked.enabled);
        assert!(matches!(
            store.verify(&minted.plaintext, now()),
            Verification::Revoked { .. }
        ));
        assert!(!store.has_active(now()));

        store.remove(&minted.record.id).unwrap();
        assert_eq!(
            store.verify(&minted.plaintext, now()),
            Verification::Unknown
        );
    }

    #[test]
    fn unknown_scopes_in_json_load_cleanly_and_never_match_known_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api-keys.json");
        let secret = "llms_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let payload = serde_json::json!({
            "keys": [{
                "id": "k_future000001",
                "name": "future-client",
                "hash": hash_key(secret),
                "created_at": "2026-01-01T00:00:00Z",
                "scopes": ["future:scope", "stats:read"],
                "expires_at": null,
                "enabled": true
            }]
        });
        std::fs::write(&path, payload.to_string()).unwrap();

        let loaded = KeyStore::load_strict_at(&path).unwrap().unwrap();
        let Verification::Valid(matched) = loaded.verify(secret, now()) else {
            panic!("expected valid key");
        };
        assert!(matched.has_scope(Scope::STATS_READ));
        assert!(!matched.has_scope(Scope::SESSIONS_READ));
        assert!(!matched.has_scope(Scope::SESSIONS_METADATA));
        assert!(Scope::parse_known("future:scope").is_none());
    }

    #[test]
    fn watched_keys_reloads_on_atomic_revoke_and_fails_closed_on_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api-keys.json");
        let mut store = KeyStore::default();
        let minted = store
            .mint("bot", &[scope("sessions:metadata")], None, now())
            .unwrap();
        store.save_at(&path).unwrap();

        let watched = WatchedKeys::load_and_watch(path.clone()).unwrap();
        assert!(matches!(
            watched.verify(&minted.plaintext, now()),
            Verification::Valid(_)
        ));

        // Revoke via atomic save: next verify sees the new inode immediately.
        store.revoke(&minted.record.id).unwrap();
        store.save_at(&path).unwrap();
        assert!(matches!(
            watched.verify(&minted.plaintext, now()),
            Verification::Revoked { .. }
        ));

        // Re-enable, verify it works, then corrupt the file: fails closed.
        store.keys[0].enabled = true;
        store.save_at(&path).unwrap();
        assert!(matches!(
            watched.verify(&minted.plaintext, now()),
            Verification::Valid(_)
        ));
        std::fs::write(&path, "{broken").unwrap();
        // Force past TTL check in case filesystem kept same inode/mtime/len.
        watched.state.lock().unwrap().last_checked = None;
        assert_eq!(
            watched.verify(&minted.plaintext, now()),
            Verification::Unknown,
            "corrupted key file must fail closed"
        );
    }

    #[test]
    fn duplicate_hashes_or_ids_are_rejected_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api-keys.json");
        let hash =
            hash_key("llms_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        let payload = serde_json::json!({
            "keys": [
                {
                    "id": "k_000000000001",
                    "name": "revoked",
                    "hash": hash,
                    "created_at": "2026-01-01T00:00:00Z",
                    "scopes": ["stats:read"],
                    "expires_at": null,
                    "enabled": false
                },
                {
                    "id": "k_000000000002",
                    "name": "duplicate",
                    "hash": hash,
                    "created_at": "2026-01-01T00:00:00Z",
                    "scopes": ["stats:read"],
                    "expires_at": null,
                    "enabled": true
                }
            ]
        });
        std::fs::write(&path, payload.to_string()).unwrap();
        let err = KeyStore::load_strict_at(&path).unwrap_err();
        assert!(err.contains("duplicate key hash"), "{err}");
    }

    #[test]
    fn mint_rejects_past_expiry_empty_name_and_empty_scopes() {
        let mut store = KeyStore::default();
        assert!(
            store
                .mint("  ", &[scope("stats:read")], None, now())
                .is_err()
        );
        assert!(store.mint("bot", &[], None, now()).is_err());
        assert!(
            store
                .mint(
                    "bot",
                    &[scope("stats:read")],
                    Some(now() - time::Duration::seconds(1)),
                    now()
                )
                .is_err()
        );
    }
}
