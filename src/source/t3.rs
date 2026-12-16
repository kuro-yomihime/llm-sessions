//! T3 Code provider inventory. Ignore credentials and launch arguments.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::Result;
use crate::error::io;

#[derive(Deserialize)]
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
pub struct Instance {
    pub id: String,
    pub driver: String,
    pub enabled: Option<bool>,
    #[serde(flatten)]
    pub profile: Option<Profile>,
}

#[derive(Serialize)]
pub struct Profile {
    pub root: PathBuf,
    #[serde(skip)]
    pub digest: String,
}

pub fn discover(home: &Path) -> Result<Vec<Instance>> {
    let base = std::env::var_os("T3CODE_HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(|| home.join(".t3"), PathBuf::from);
    read(&base.join("userdata"))
}

pub(super) fn read(data: &Path) -> Result<Vec<Instance>> {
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
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io(path)(error)),
    };
    Ok(settings
        .instances
        .into_iter()
        .map(|(id, provider)| {
            let profile = (provider.driver == "antigravity")
                .then(|| {
                    let digest = format!("{:x}", Sha256::digest(id.as_bytes()));
                    let root = data
                        .join("providers/antigravity")
                        .join(&digest)
                        .join("antigravity-acp");
                    Profile { root, digest }
                })
                .filter(|profile| profile.root.is_dir());
            Instance {
                id,
                driver: provider.driver,
                enabled: provider.enabled,
                profile,
            }
        })
        .collect())
}
