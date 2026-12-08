//! `llm-sessions keys`: mint, list, revoke, and remove scoped API keys
//! stored hashed in `$XDG_CONFIG_HOME/llm-sessions/api-keys.json`.

use std::path::Path;

use llm_sessions::storage::keys::{ApiKeyRecord, KeyStore, Scope};
use llm_sessions::{Error, Result};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::args::CreateKeyArgs;
use super::emit;

pub(super) fn list(home: &Path, json: bool) -> Result<()> {
    let store = editable(home)?;
    if json {
        let public: Vec<_> = store.keys.iter().map(ApiKeyRecord::public_view).collect();
        emit(&serde_json::to_string_pretty(&public)?);
        return Ok(());
    }
    if store.keys.is_empty() {
        eprintln!(
            "llm-sessions: no API keys ({})",
            KeyStore::default_path(home).display()
        );
        return Ok(());
    }
    let now = OffsetDateTime::now_utc();
    for key in &store.keys {
        let state = if !key.enabled {
            "revoked"
        } else if key.is_expired(now) {
            "expired"
        } else {
            "active"
        };
        let scopes = key
            .scopes
            .iter()
            .map(Scope::as_str)
            .collect::<Vec<_>>()
            .join(",");
        let expires = key.expires_at.map_or_else(
            || "never".to_owned(),
            |at| at.format(&Rfc3339).unwrap_or_default(),
        );
        emit(&format!(
            "{}  {:<7}  {}  [{}]  expires:{}",
            key.id, state, key.name, scopes, expires
        ));
    }
    Ok(())
}

pub(super) fn create(home: &Path, args: &CreateKeyArgs) -> Result<()> {
    let now = OffsetDateTime::now_utc();
    let expires_at = args
        .expires
        .as_deref()
        .map(|spec| {
            llm_sessions::clock::parse_until(spec, now).ok_or_else(|| Error::BadArgument {
                what: "--expires (use e.g. 24h, 7d, 30d, 2w, 1y, or RFC 3339)",
                got: spec.to_owned(),
            })
        })
        .transpose()?;

    let mut store = editable(home)?;
    let minted = store.mint(&args.name, &args.scopes, expires_at, now)?;
    store.save(home)?;

    if args.json {
        let payload = serde_json::json!({
            "id": minted.record.id,
            "name": minted.record.name,
            "key": minted.plaintext,
            "scopes": minted.record.scopes,
            "created_at": minted.record.created_at.format(&Rfc3339).unwrap_or_default(),
            "expires_at": minted.record.expires_at.and_then(|at| at.format(&Rfc3339).ok()),
            "enabled": minted.record.enabled,
        });
        emit(&serde_json::to_string_pretty(&payload)?);
    } else {
        let scopes = minted
            .record
            .scopes
            .iter()
            .map(Scope::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let expires = minted.record.expires_at.map_or_else(
            || "never".to_owned(),
            |at| at.format(&Rfc3339).unwrap_or_default(),
        );
        emit(&format!("id:      {}", minted.record.id));
        emit(&format!("name:    {}", minted.record.name));
        emit(&format!("scopes:  {scopes}"));
        emit(&format!("expires: {expires}"));
        emit(&format!("key:     {}", minted.plaintext));
        eprintln!(
            "llm-sessions: save this key now; only its hash was stored and it cannot be shown again"
        );
    }
    Ok(())
}

pub(super) fn revoke(home: &Path, id: &str) -> Result<()> {
    let mut store = editable(home)?;
    let revoked = store.revoke(id)?;
    store.save(home)?;
    eprintln!(
        "llm-sessions: revoked API key {} ({:?})",
        revoked.id, revoked.name
    );
    Ok(())
}

pub(super) fn remove(home: &Path, id: &str) -> Result<()> {
    let mut store = editable(home)?;
    let removed = store.remove(id)?;
    store.save(home)?;
    eprintln!(
        "llm-sessions: removed API key {} ({:?})",
        removed.id, removed.name
    );
    Ok(())
}

/// The current store, refusing to rewrite a file it could not parse so a
/// broken edit cannot silently wipe existing keys.
fn editable(home: &Path) -> Result<KeyStore> {
    match KeyStore::load_strict(home) {
        Ok(Some(store)) => Ok(store),
        Ok(None) => Ok(KeyStore::default()),
        Err(failure) => Err(Error::UnreadableConfig(failure)),
    }
}
