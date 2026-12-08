//! Application-owned persistence and read-only agent database access.

pub mod alias;
pub mod index;
#[cfg(feature = "serve")]
pub mod keys;
pub mod overlay;
pub mod silenced;
pub(crate) mod sqlite;

/// Replace `path` with `contents` through a sibling temp file and a rename,
/// so a concurrent reader sees the old file or the new one, never a
/// truncated one. Creates the parent directory.
pub(crate) fn write_atomic(path: &std::path::Path, contents: &[u8]) -> crate::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(parent).map_err(crate::error::io(parent))?;
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = parent.join(name);
    std::fs::write(&tmp, contents).map_err(crate::error::io(&tmp))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        crate::error::io(path)(e)
    })
}

/// Like [`write_atomic`], creating the temporary file with explicit Unix
/// permissions (e.g. `0o600` for credential stores) before renaming it into
/// place, so the file is never readable by other users even briefly.
#[cfg(feature = "serve")]
pub(crate) fn write_atomic_mode(
    path: &std::path::Path,
    contents: &[u8],
    mode: u32,
) -> crate::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(parent).map_err(crate::error::io(parent))?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".")
        .suffix(".tmp")
        .permissions(std::fs::Permissions::from_mode(mode))
        .tempfile_in(parent)
        .map_err(crate::error::io(parent))?;
    temporary
        .write_all(contents)
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(crate::error::io(path))?;
    temporary
        .persist(path)
        .map_err(|error| crate::error::io(path)(error.error))?;
    Ok(())
}
