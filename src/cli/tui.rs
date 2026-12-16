use std::path::Path;

use llm_sessions::runtime::resume;
use llm_sessions::storage::index::Index;
use llm_sessions::tui::app::App;
use llm_sessions::{Result, tui};

use super::{Cached, Liveliness, Loaded, Remote, emit, scan_all_with};

/// The default command: the interactive browser, printing the resume command
/// the user picked, if any, for the shell to run.
pub(super) fn run(home: &Path, read_only: bool) -> Result<()> {
    // Remote rows belong to the App's background cache: scanning them inline
    // here would duplicate every host the moment the cache filled.
    let Loaded {
        loader,
        fleet,
        scan,
    } = scan_all_with(home, Liveliness::Needed, Cached::Borrow, Remote::Skip);
    let index = open_index(&Index::default_path(home));
    let mut app = App::new_with_mode(
        home,
        loader.sources,
        scan.sessions,
        scan.failures,
        loader.overlay,
        index,
        fleet,
        read_only,
    );
    if let Some(command) = tui::run(&mut app)? {
        emit(&resume::shell_line(&command));
    }
    Ok(())
}

fn open_index(path: &Path) -> Option<Index> {
    Index::open_read_only(path).ok()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use llm_sessions::runtime::live::Fleet;

    use super::*;

    struct RestorePermissions(Vec<(PathBuf, std::fs::Permissions)>);

    impl RestorePermissions {
        fn lock(&mut self, path: &Path, mode: u32) {
            use std::os::unix::fs::PermissionsExt as _;

            let original = std::fs::metadata(path).unwrap().permissions();
            self.0.push((path.to_path_buf(), original));
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            for (path, permissions) in self.0.drain(..).rev() {
                let _ = std::fs::set_permissions(path, permissions);
            }
        }
    }

    #[test]
    fn tui_index_open_does_not_create_missing_db_and_reads_read_only_legacy_db() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache/llm-sessions");
        let missing = cache_dir.join("index.db");
        assert!(open_index(&missing).is_none());
        assert!(!cache_dir.exists());

        std::fs::create_dir_all(&cache_dir).unwrap();
        let conn = rusqlite::Connection::open(&missing).unwrap();
        conn.execute_batch(
            "CREATE TABLE docs (
                source TEXT NOT NULL, session_id TEXT NOT NULL, locator_kind TEXT NOT NULL,
                locator_path TEXT NOT NULL, locator_id TEXT, freshness TEXT NOT NULL,
                title TEXT, workspace TEXT, updated INTEGER NOT NULL,
                UNIQUE (source, session_id)
             );
             CREATE VIRTUAL TABLE body USING fts5(text);
             INSERT INTO docs VALUES ('omp', 's', 'row', 'fixture.db', 's',
                 'row:0', 'legacy', '/workspace', 0);
             INSERT INTO body(rowid, text) VALUES (1, 'preserved needle');",
        )
        .unwrap();
        drop(conn);

        let mut guard = RestorePermissions(Vec::new());
        guard.lock(&missing, 0o444);
        guard.lock(&cache_dir, 0o555);

        let index = open_index(&missing);
        assert!(index.is_some());
        let app = App::new_with_mode(
            dir.path(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            index,
            Fleet::default(),
            true,
        );
        drop(app);
    }
}
