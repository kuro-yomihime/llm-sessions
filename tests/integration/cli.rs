//! The actual binary against an isolated home: subcommand surfaces whose
//! behavior is the contract.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn run(home: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_llm-sessions"))
        .args(arguments)
        .env("HOME", home)
        .env_remove("T3CODE_HOME")
        .env_remove("LLMS_T3")
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        // No ssh on PATH: a configured host is reported, never contacted.
        .env("PATH", "/nonexistent")
        .output()
        .expect("run actual CLI")
}

fn ok(home: &Path, arguments: &[&str]) -> String {
    let output = run(home, arguments);
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn t3_discovery_keeps_instances_separate_and_settings_private() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let args = ["sources", "--t3", "--json"];
    assert_eq!(ok(home, &args).trim(), "[]");
    assert!(!home.join(".t3").exists());
    let data = home.join(".t3/userdata");
    let root = data.join(concat!(
        "providers/antigravity/",
        "c1a9e44a482971b672b7f9a0ef35dad8f943f7d5bc73859a9de21eb7db7dc810/antigravity-acp"
    ));
    fs::create_dir_all(&root).unwrap();
    let settings = data.join("settings.json");
    let config = json!({"providerInstances": {
        "agy_work": {"driver":"antigravity","enabled":true,"config":{"key":"private"}},
        "agy_other": {"driver":"antigravity","enabled":false},
        "custom": {"driver":"acpRegistry"}
    }});
    fs::write(&settings, config.to_string()).unwrap();
    let rows: Value = serde_json::from_str(&ok(home, &args)).unwrap();
    assert_eq!(rows[0]["enabled"], false);
    assert!(rows[0]["root"].is_null());
    assert_eq!(rows[1]["root"], json!(root));
    assert_eq!(rows[2]["driver"], "acpRegistry");
    assert!(!rows.to_string().contains("private"));
    assert!(!ok(home, &["sources", "--json"]).contains("antigravity-acp"));
    let scan = || {
        let output = Command::new(env!("CARGO_BIN_EXE_llm-sessions"))
            .args(["--read-only", "sources", "--json"])
            .env_clear()
            .env("HOME", home.join("isolated"))
            .env("T3CODE_HOME", home.join(".t3"))
            .env("LLMS_T3", "1")
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(scan().contains("antigravity-acp"));
    let mut disabled = config;
    disabled["providerInstances"]["agy_work"]["enabled"] = json!(false);
    fs::write(&settings, disabled.to_string()).unwrap();
    assert!(!scan().contains("antigravity-acp"));
    fs::write(settings, r#"{"providerInstances":"private"}"#).unwrap();
    let output = run(home, &args);
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private"));
}

fn omp_session(home: &Path, id: &str, text: &str) {
    let directory = home.join(".omp/agent/sessions/workspace");
    fs::create_dir_all(&directory).unwrap();
    let records = [
        json!({"type":"session","version":3,"id":id,"timestamp":"2026-01-01T00:00:00Z","cwd":"/workspace","title":format!("Session {id}")}),
        json!({"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":[{"type":"text","text":text}]}}),
    ];
    let body: Vec<String> = records.iter().map(Value::to_string).collect();
    fs::write(
        directory.join(format!("{id}.jsonl")),
        body.join("\n") + "\n",
    )
    .unwrap();
}

fn hit_ids(stdout: &str) -> Vec<String> {
    let hits: Vec<Value> = serde_json::from_str(stdout).unwrap();
    let mut ids: Vec<String> = hits
        .iter()
        .map(|hit| hit["session_id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn search_applies_list_filters_after_ranking_and_zero_means_no_limit() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    omp_session(home, "first", "needle in the first haystack");
    omp_session(home, "second", "needle in the second haystack");
    ok(home, &["index"]);

    let all = ["first", "second"];
    assert_eq!(
        hit_ids(&ok(home, &["search", "needle", "--json", "--limit", "0"])),
        all
    );
    assert_eq!(
        hit_ids(&ok(home, &["search", "needle", "--json", "--limit", "1"])).len(),
        1
    );
    assert!(
        hit_ids(&ok(
            home,
            &["search", "needle", "--json", "--source", "codex"]
        ))
        .is_empty()
    );

    // Archived sessions leave search exactly as they leave list.
    ok(home, &["archive", "first"]);
    assert_eq!(
        hit_ids(&ok(home, &["search", "needle", "--json"])),
        ["second"]
    );
    assert_eq!(
        hit_ids(&ok(home, &["search", "needle", "--json", "--archived"])),
        all
    );
    // A filter that admits one session still fills the limit from the rest
    // of the ranking rather than from the unfiltered top hit.
    assert_eq!(
        hit_ids(&ok(
            home,
            &[
                "search",
                "needle",
                "--json",
                "--archived",
                "--limit",
                "1",
                "-q",
                "first"
            ]
        )),
        ["first"]
    );
}

#[test]
fn hosts_and_sources_report_separately_with_pins() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let config = home.join(".config/llm-sessions");
    fs::create_dir_all(&config).unwrap();
    let pinned = "00000000-0000-4000-8000-0000000000aa";
    fs::write(
        config.join("hosts.json"),
        json!({"hosts":[
            {"name":"pinned","ssh":"pinned.example","origin_id":pinned},
            {"name":"fresh","ssh":"fresh.example"},
        ]})
        .to_string(),
    )
    .unwrap();

    let hosts: Vec<Value> = serde_json::from_str(&ok(home, &["hosts", "--json"])).unwrap();
    let origins: Vec<(&str, &Value)> = hosts
        .iter()
        .map(|host| (host["name"].as_str().unwrap(), &host["origin_id"]))
        .collect();
    assert_eq!(
        origins,
        [("pinned", &json!(pinned)), ("fresh", &Value::Null)]
    );
    let table = ok(home, &["hosts"]);
    assert!(
        table
            .lines()
            .any(|line| line.starts_with("pinned") && line.contains(pinned))
    );
    assert!(
        table
            .lines()
            .any(|line| line.starts_with("fresh") && line.contains("unpinned"))
    );

    // `sources` is this machine's stores: hosts are `hosts`' business.
    let sources = ok(home, &["sources"]);
    assert!(!sources.contains("pinned.example"), "{sources}");
    let stores: Vec<Value> = serde_json::from_str(&ok(home, &["sources", "--json"])).unwrap();
    assert!(stores.iter().any(|store| store["agent"] == "omp"));
    assert!(
        stores
            .iter()
            .all(|store| store.get("destination").is_none())
    );
}

struct RestorePermissions(Vec<(std::path::PathBuf, fs::Permissions)>);

impl RestorePermissions {
    fn lock(&mut self, path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;

        let original = fs::metadata(path).unwrap().permissions();
        self.0.push((path.to_path_buf(), original));
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

impl Drop for RestorePermissions {
    fn drop(&mut self) {
        for (path, permissions) in self.0.drain(..).rev() {
            let _ = fs::set_permissions(path, permissions);
        }
    }
}

#[test]
fn fresh_home_read_commands_never_create_index_and_preserve_missing_index_errors() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    omp_session(home, "fresh-one", "needle in a fresh home");

    let cache_dir = home.join(".cache/llm-sessions");
    let index_path = cache_dir.join("index.db");

    // Read-only browsing and report commands succeed without creating index.db.
    for args in [
        &["list", "--json"][..],
        &["--read-only", "list", "--json"],
        &["workspaces", "--json"],
        &["--read-only", "workspaces", "--json"],
        &["digest", "--since", "3650d", "--json"],
        &["--read-only", "digest", "--since", "3650d", "--json"],
        &["usage", "--json"],
        &["--read-only", "usage", "--json"],
        &["doctor", "--json"],
        &["--read-only", "doctor", "--json"],
    ] {
        let stdout = ok(home, args);
        assert!(!stdout.trim().is_empty(), "{args:?}");
        assert!(!cache_dir.exists(), "{args:?} created cache dir");
        assert!(!index_path.exists(), "{args:?} created index.db");
    }

    // `list -q body:` reports missing index on stderr and returns empty list without creating index.db.
    for args in [
        &["list", "--json", "-q", "body:needle"][..],
        &["--read-only", "list", "--json", "-q", "body:needle"],
    ] {
        let output = run(home, args);
        assert!(output.status.success(), "{args:?}");
        let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert!(rows.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("no index") && stderr.contains("llm-sessions index"),
            "{args:?}: {stderr}"
        );
        assert!(!cache_dir.exists(), "{args:?} created cache dir");
    }

    // Explicit index reads fail with missing-index errors and create nothing.
    for args in [
        &["search", "needle"][..],
        &["--read-only", "search", "needle"],
        &["search", "needle", "--json"],
        &["index", "--stats"],
        &["--read-only", "index", "--stats"],
    ] {
        let output = run(home, args);
        assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("no index"), "{args:?}: {stderr}");
        assert!(!cache_dir.exists(), "{args:?} created cache dir");
    }

    // `--read-only` still refuses destructive index flags even alongside `--stats`.
    let output = run(home, &["--read-only", "index", "--stats", "--rebuild"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--read-only refuses indexing"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!cache_dir.exists());
}

#[test]
fn read_only_index_and_legacy_schema_work_without_mutation() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    omp_session(home, "legacy-one", "preserved needle in session");

    let cache_dir = home.join(".cache/llm-sessions");
    let index_path = cache_dir.join("index.db");
    fs::create_dir_all(&cache_dir).unwrap();
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE docs (
            source TEXT NOT NULL, session_id TEXT NOT NULL, locator_kind TEXT NOT NULL,
            locator_path TEXT NOT NULL, locator_id TEXT, freshness TEXT NOT NULL,
            title TEXT, workspace TEXT, updated INTEGER NOT NULL,
            UNIQUE (source, session_id)
         );
         CREATE VIRTUAL TABLE body USING fts5(text);
         INSERT INTO docs VALUES ('omp', 'legacy-one', 'file',
             'legacy-one.jsonl', NULL, 'file:0:0', 'Session legacy-one', '/workspace', 1767225600);
         INSERT INTO body(rowid, text) VALUES (1, 'preserved needle in session');",
    )
    .unwrap();
    drop(conn);

    let mut guard = RestorePermissions(Vec::new());
    guard.lock(&index_path, 0o444);
    guard.lock(&cache_dir, 0o555);

    let listed: Vec<Value> = serde_json::from_str(&ok(
        home,
        &["--read-only", "list", "--json", "-q", "body:preserved"],
    ))
    .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], "legacy-one");

    assert_eq!(
        hit_ids(&ok(home, &["--read-only", "search", "preserved", "--json"])),
        ["legacy-one"]
    );
    let stats = ok(home, &["--read-only", "index", "--stats"]);
    assert!(stats.contains("1 document(s)"), "{stats}");
    let digest: Vec<Value> = serde_json::from_str(&ok(
        home,
        &["--read-only", "digest", "--since", "3650d", "--json"],
    ))
    .unwrap();
    assert_eq!(digest.len(), 1);
    let usage: Vec<Value> =
        serde_json::from_str(&ok(home, &["--read-only", "usage", "--json"])).unwrap();
    assert_eq!(usage.len(), 1);

    drop(guard);
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    let columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('docs')")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(columns.len(), 9, "read paths must not migrate legacy docs");
}

#[test]
fn list_body_query_with_metadata_filter_finds_5001st_hit_while_search_stays_ranked() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    omp_session(home, "high-rank", "commonneedle commonneedle commonneedle");
    let diluted = format!("commonneedle {}", "filler ".repeat(120));
    omp_session(home, "target-5001", &diluted);
    ok(home, &["index"]);

    let index_path = home.join(".cache/llm-sessions/index.db");
    let mut conn = rusqlite::Connection::open(&index_path).unwrap();
    let tx = conn.transaction().unwrap();
    {
        let mut insert_doc = tx
            .prepare(
                "INSERT INTO docs (
                    source, session_id, locator_kind, locator_path, locator_id,
                    freshness, title, workspace, updated, turns, model_usage,
                    body_truncated, reader_version
                 ) VALUES (
                    'omp', ?1, 'row', 'fixture.db', ?1, 'row:0', ?1, '/workspace', 1767225600, 1,
                    '{}', 0, 2
                 )",
            )
            .unwrap();
        let mut insert_body = tx
            .prepare("INSERT INTO body (rowid, text) VALUES (?1, ?2)")
            .unwrap();
        for i in 0..5000 {
            let id = format!("pad-{i:04}");
            insert_doc.execute(rusqlite::params![id]).unwrap();
            let rowid = tx.last_insert_rowid();
            insert_body
                .execute(rusqlite::params![
                    rowid,
                    "commonneedle commonneedle commonneedle"
                ])
                .unwrap();
        }
    }
    tx.commit().unwrap();
    drop(conn);

    // Metadata filter + body: must still find the 5001st low-ranked session.
    let listed: Vec<Value> = serde_json::from_str(&ok(
        home,
        &["list", "--json", "-q", "body:commonneedle id:target-5001"],
    ))
    .unwrap();
    let ids: Vec<&str> = listed
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["target-5001"]);

    // Normal ranked search with snippets still ranks the high-relevance session first.
    let hits: Vec<Value> = serde_json::from_str(&ok(
        home,
        &["search", "commonneedle", "--json", "--limit", "1"],
    ))
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["session_id"], "high-rank");
    assert!(
        hits[0]["snippet"]
            .as_str()
            .unwrap()
            .contains("[commonneedle]")
    );
}
