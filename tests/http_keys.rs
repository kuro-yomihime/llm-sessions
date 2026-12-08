#![cfg(all(feature = "serve", feature = "http"))]
//! End-to-end verification of scoped API keys against the real `llm-sessions`
//! binary: default-closed startup, per-scope authorization, whoami, stats,
//! `redacted` stub flag, hot revocation without restart, audit log, and
//! non-loopback bind warning.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Server {
    child: Child,
    url: String,
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_llm-sessions"));
    cmd.env("HOME", home)
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env_remove("LLMS_TOKEN")
        .env_remove("LLMS_BIND");
    cmd
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home).args(args).output().expect("run llm-sessions")
}

fn ok_json(home: &Path, args: &[&str]) -> Value {
    let output = run(home, args);
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid JSON output")
}

fn omp_session(home: &Path, id: &str, text: &str) {
    let store = home.join(".omp/agent/sessions/work");
    fs::create_dir_all(&store).unwrap();
    let header = json!({
        "type": "session",
        "version": 3,
        "id": id,
        "timestamp": "2026-06-01T00:00:00Z",
        "cwd": "/workspace/demo",
        "title": format!("Title {id}"),
    });
    let turn = json!({
        "type": "message",
        "id": "m1",
        "timestamp": "2026-06-01T00:00:01Z",
        "message": {
            "role": "user",
            "content": [{"type": "text", "text": text}],
        }
    });
    fs::write(
        store.join(format!("{id}.jsonl")),
        format!("{header}\n{turn}\n"),
    )
    .unwrap();
}

fn spawn_serve(home: &Path, extra_args: &[&str]) -> Server {
    let log = home.join("serve.log");
    let mut cmd = command(home);
    cmd.args(["serve", "--poll-secs", "1"])
        .args(extra_args)
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap());
    let mut child = cmd.spawn().expect("spawn serve");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = fs::read_to_string(&log)
            && let Some(rest) = text.split("on http://").nth(1)
            && let Some(address) = rest.split_whitespace().next()
        {
            return Server {
                child,
                url: format!("http://{address}"),
                log,
            };
        }
        if let Some(status) = child.try_wait().unwrap() {
            let output = fs::read_to_string(&log).unwrap_or_default();
            panic!("serve exited early ({status}): {output}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for serve: {}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn get(client: &reqwest::blocking::Client, url: &str, bearer: Option<&str>) -> (u16, Value) {
    let mut req = client.get(url);
    if let Some(token) = bearer {
        req = req.bearer_auth(token);
    }
    let response = req.send().expect("http request");
    let status = response.status().as_u16();
    let body = response.json::<Value>().unwrap_or(Value::Null);
    (status, body)
}

#[test]
fn fresh_config_refuses_to_serve_without_token_or_keys() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), &["serve", "--bind", "127.0.0.1:0"]);
    assert!(!output.status.success(), "server must be closed by default");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--token") && stderr.contains("keys create"),
        "{stderr}"
    );
}

#[test]
fn scoped_keys_enforce_permissions_revoke_live_and_write_audit_log() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    omp_session(home, "s1", "hello from transcript body");

    // Mint metadata-only key and full-read key via CLI.
    let meta = ok_json(
        home,
        &[
            "keys",
            "create",
            "meta-bot",
            "--scope",
            "sessions:metadata",
            "--json",
        ],
    );
    let full = ok_json(
        home,
        &[
            "keys",
            "create",
            "grok-digest",
            "--scope",
            "sessions:metadata,sessions:read,stats:read",
            "--expires",
            "30d",
            "--json",
        ],
    );

    let meta_key = meta["key"].as_str().unwrap().to_owned();
    let meta_id = meta["id"].as_str().unwrap().to_owned();
    let full_key = full["key"].as_str().unwrap().to_owned();
    let full_id = full["id"].as_str().unwrap().to_owned();

    // Key store is owner-only and holds hashes, never plaintext keys.
    let keys_path = home.join(".config/llm-sessions/api-keys.json");
    let mode = fs::metadata(&keys_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let raw_keys = fs::read_to_string(&keys_path).unwrap();
    assert!(!raw_keys.contains(&meta_key));
    assert!(!raw_keys.contains(&full_key));

    // Listing omits hashes and plaintext keys.
    let listed = ok_json(home, &["keys", "--json"]);
    let items = listed.as_array().unwrap();
    assert_eq!(items.len(), 2);
    for item in items {
        assert!(item.get("hash").is_none());
        assert!(item.get("key").is_none());
    }

    // `--read-only` allows listing but refuses mutations.
    assert!(run(home, &["--read-only", "keys"]).status.success());
    let ro_create = run(
        home,
        &[
            "--read-only",
            "keys",
            "create",
            "blocked",
            "--scope",
            "stats:read",
        ],
    );
    assert!(!ro_create.status.success());
    assert!(String::from_utf8_lossy(&ro_create.stderr).contains("--read-only refuses"));

    // Start server using only the configured API keys (no --token).
    let server = spawn_serve(home, &["--bind", "127.0.0.1:0"]);
    let client = reqwest::blocking::Client::new();

    // 1. Metadata-only key: can list sessions & whoami, blocked (403) on transcript & stats.
    let (status, whoami) = get(
        &client,
        &format!("{}/v1/whoami", server.url),
        Some(&meta_key),
    );
    assert_eq!(status, 200);
    assert_eq!(whoami["name"], "meta-bot");
    assert_eq!(whoami["scopes"], json!(["sessions:metadata"]));

    let (status, list) = get(
        &client,
        &format!("{}/v1/sessions", server.url),
        Some(&meta_key),
    );
    assert_eq!(status, 200);
    assert_eq!(list["sessions"][0]["id"], "s1");

    assert_eq!(
        get(
            &client,
            &format!("{}/v1/sessions/s1/transcript", server.url),
            Some(&meta_key),
        )
        .0,
        403
    );
    assert_eq!(
        get(
            &client,
            &format!("{}/v1/stats", server.url),
            Some(&meta_key)
        )
        .0,
        403
    );

    // 2. Full key: reads transcript (with `redacted: false`), reads stats, whoami matches.
    let (status, whoami) = get(
        &client,
        &format!("{}/v1/whoami", server.url),
        Some(&full_key),
    );
    assert_eq!(status, 200);
    assert_eq!(whoami["name"], "grok-digest");
    assert_eq!(
        whoami["scopes"],
        json!(["sessions:metadata", "sessions:read", "stats:read"])
    );
    assert!(whoami["expiresAt"].is_string());

    let (status, transcript) = get(
        &client,
        &format!("{}/v1/sessions/s1/transcript", server.url),
        Some(&full_key),
    );
    assert_eq!(status, 200);
    assert_eq!(transcript["redacted"], false);
    assert_eq!(
        transcript["turns"][0]["blocks"][0]["text"],
        "hello from transcript body"
    );

    let (status, stats) = get(
        &client,
        &format!("{}/v1/stats", server.url),
        Some(&full_key),
    );
    assert_eq!(status, 200);
    assert_eq!(stats["totals"]["sessions"], 1);
    assert_eq!(stats["byAgent"][0]["agent"], "omp");

    // 3. Revoke full key by prefix without restarting the server -> immediate 401.
    let revoke = run(home, &["keys", "revoke", &full_id[..8]]);
    assert!(
        revoke.status.success(),
        "{}",
        String::from_utf8_lossy(&revoke.stderr)
    );
    assert_eq!(
        get(
            &client,
            &format!("{}/v1/sessions/s1/transcript", server.url),
            Some(&full_key),
        )
        .0,
        401,
        "revocation must take effect immediately without restart"
    );
    assert_eq!(
        get(
            &client,
            &format!("{}/v1/whoami", server.url),
            Some(&full_key)
        )
        .0,
        401
    );
    // Unrevoked key continues working.
    assert_eq!(
        get(
            &client,
            &format!("{}/v1/sessions", server.url),
            Some(&meta_key),
        )
        .0,
        200
    );

    // 4. Local audit log recorded every request with key id, route, timestamp, status,
    //    and never logged any plaintext secret.
    let audit_path = home.join(".local/state/llm-sessions/api-audit.jsonl");
    let audit_mode = fs::metadata(&audit_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(audit_mode, 0o600);
    let audit_raw = fs::read_to_string(&audit_path).unwrap();
    assert!(!audit_raw.contains(&meta_key));
    assert!(!audit_raw.contains(&full_key));
    let entries: Vec<Value> = audit_raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(entries.iter().any(|entry| {
        entry["key_id"] == meta_id
            && entry["route"] == "/v1/sessions/s1/transcript"
            && entry["status"] == 403
            && entry["timestamp"].is_string()
    }));
    assert!(entries.iter().any(|entry| {
        entry["key_id"] == full_id
            && entry["route"] == "/v1/sessions/s1/transcript"
            && entry["status"] == 200
    }));
    assert!(entries.iter().any(|entry| {
        entry["key_id"] == full_id
            && entry["route"] == "/v1/sessions/s1/transcript"
            && entry["status"] == 401
            && entry["reason"] == "revoked"
    }));
}

#[test]
fn binding_non_loopback_prints_a_startup_warning() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let _ = ok_json(
        home,
        &[
            "keys",
            "create",
            "remote-bot",
            "--scope",
            "sessions:metadata",
            "--json",
        ],
    );
    let server = spawn_serve(home, &["--bind", "0.0.0.0:0"]);
    let log = fs::read_to_string(&server.log).unwrap();
    assert!(
        log.contains("warning: binding non-loopback address"),
        "expected non-loopback warning in startup log: {log}"
    );
}
