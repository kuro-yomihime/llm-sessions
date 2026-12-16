use std::path::Path;

use llm_sessions::Result;
use llm_sessions::source::t3;

use super::emit;

pub(super) fn discover(home: &Path, json: bool) -> Result<()> {
    let rows = t3::discover(home)?;
    if json {
        emit(&serde_json::to_string_pretty(&rows)?);
    } else {
        for row in rows {
            let state = match row.enabled {
                Some(true) => "enabled",
                Some(false) => "disabled",
                None => "unspecified",
            };
            let driver = row.driver.escape_default();
            let id = row.id.escape_default();
            let location = row.profile.map_or_else(String::new, |profile| {
                format!("  {}", profile.root.to_string_lossy().escape_default())
            });
            emit(&format!("{id}  {driver}  {state}{location}"));
        }
    }
    Ok(())
}
