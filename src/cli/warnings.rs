//! `llm-sessions warnings`: the silenced-warning list in warnings.json.

use std::path::Path;

use llm_sessions::storage::silenced::Silenced;
use llm_sessions::{Error, Result};

use super::emit;

pub(super) fn list(home: &Path, json: bool) -> Result<()> {
    let (silenced, failure) = Silenced::load(home);
    if let Some(failure) = failure {
        eprintln!("llm-sessions: {failure}");
    }
    if json {
        emit(&serde_json::to_string_pretty(&silenced.silenced)?);
    } else if silenced.silenced.is_empty() {
        eprintln!(
            "llm-sessions: nothing silenced ({})",
            Silenced::default_path(home).display()
        );
    } else {
        for entry in &silenced.silenced {
            emit(entry);
        }
    }
    Ok(())
}

pub(super) fn silence(home: &Path, text: &str) -> Result<()> {
    let text = normalize(text);
    if text.is_empty() {
        return Err(Error::BadArgument {
            what: "warnings silence",
            got: text.to_owned(),
        });
    }
    let mut silenced = editable(home)?;
    if silenced.add(text) {
        silenced.save(home)?;
        eprintln!("llm-sessions: silenced warnings containing {text:?}");
    } else {
        eprintln!("llm-sessions: already silenced: {text:?}");
    }
    Ok(())
}

pub(super) fn unsilence(home: &Path, text: &str) -> Result<()> {
    let text = normalize(text);
    let mut silenced = editable(home)?;
    if silenced.remove(text) {
        silenced.save(home)?;
        eprintln!("llm-sessions: warnings containing {text:?} show again");
        Ok(())
    } else {
        Err(Error::BadArgument {
            what: "warnings unsilence: not an entry `llm-sessions warnings` lists",
            got: text.to_owned(),
        })
    }
}

/// `llm-sessions: ` is how every warning is printed, not part of it; pasting
/// the whole stderr line must match the same entry for both silence and
/// unsilence.
fn normalize(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("llm-sessions: ").unwrap_or(text)
}

/// The current list, refusing to rewrite a file it could not parse: saving
/// over it would drop every entry the user wrote.
fn editable(home: &Path) -> Result<Silenced> {
    match Silenced::load(home) {
        (silenced, None) => Ok(silenced),
        (_, Some(failure)) => Err(Error::UnreadableConfig(failure)),
    }
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn a_pasted_stderr_line_and_its_bare_text_name_the_same_entry() {
        let bare = "ar-2: federation protocol unavailable";
        assert_eq!(normalize(bare), bare);
        assert_eq!(normalize(&format!("  llm-sessions: {bare}\n")), bare);
    }
}
