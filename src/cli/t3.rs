//! Read only the provider registry, never credentials or launch arguments.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use llm_sessions::Result;
use llm_sessions::error::io;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::emit;

#[derive(Default, Deserialize)]
struct Settings {
    #[serde(default, rename = "providerInstances")]
    instances: BTreeMap<String, Provider>,
}

#[derive(Deserialize)]
struct Provider {
    driver: String,
    enabled: Option<bool>,
}

#[derive(Serialize)]
struct Instance {
    id: String,
    driver: String,
    enabled: Option<bool>,
    root: Option<PathBuf>,
}

pub(super) fn discover(home: &Path, json: bool) -> Result<()> {
    let data = std::env::var_os("T3CODE_HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(|| home.join(".t3"), PathBuf::from)
        .join("userdata");
    let path = data.join("settings.json");
    let settings: Settings = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            // Serde type errors can include the rejected setting's value.
            let message = format!("invalid T3 settings at line {}", error.line());
            io(&path)(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                message,
            ))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(error) => return Err(io(path)(error)),
    };
    let mut rows = Vec::new();
    for (id, provider) in settings.instances {
        let root = (provider.driver == "antigravity")
            .then(|| {
                let hash = Sha256::digest(id.as_bytes());
                data.join(format!("providers/antigravity/{hash:x}/antigravity-acp"))
            })
            .filter(|dir| dir.is_dir());
        if json {
            rows.push(Instance {
                id,
                driver: provider.driver,
                enabled: provider.enabled,
                root,
            });
        } else {
            let state = match provider.enabled {
                Some(true) => "enabled",
                Some(false) => "disabled",
                None => "unspecified",
            };
            let driver = provider.driver.escape_default();
            let id = id.escape_default();
            let location = root.map_or_else(String::new, |dir| {
                format!("  {}", dir.to_string_lossy().escape_default())
            });
            emit(&format!("{id}  {driver}  {state}{location}"));
        }
    }
    if json {
        emit(&serde_json::to_string_pretty(&rows)?);
    }
    Ok(())
}
