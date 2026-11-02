//! Application-owned persistence and read-only agent database access.

pub mod alias;
pub mod index;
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
