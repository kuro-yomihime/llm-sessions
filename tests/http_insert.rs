#![cfg(all(feature = "serve", feature = "http"))]
//! `serve --allow-insert` against a real server and a fake `omp` on PATH:
//! a message goes through the agent's CLI, the agent writes the turn, and
//! the transcript the client reads after `delivered` already has it.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TOKEN: &str = "fixture-http-insert-token";
const ORIGIN: &str = "00000000-0000-4000-8000-000000000001";

struct Server {
    child: Child,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Stands in for `omp --print --resume ID -- MESSAGE`: appends the user
/// turn and an answer to the session file, like the agent would, after
/// `FAKE_OMP_DELAY` seconds. A message of `fail` exits like a broken CLI.
/// Every invocation is logged to `$HOME/omp-invocations` first.
const FAKE_OMP: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/omp-invocations"
[ "$1" = --print ] && [ "$2" = --resume ] && [ "$4" = -- ] || { echo "bad argv: $*" >&2; exit 2; }
file="$HOME/.omp/agent/sessions/work/$3.jsonl"
[ -f "$file" ] || { echo "session not found" >&2; exit 3; }
sleep "${FAKE_OMP_DELAY:-0}"
[ "$5" = fail ] && { echo "agent refused"; echo "model unavailable" >&2; exit 3; }
printf '{"type":"message","id":"m2","timestamp":"2026-01-01T00:00:02Z","message":{"role":"user","content":[{"type":"text","text":"%s"}]}}\n' "$5" >> "$file"
printf '{"type":"message","id":"m3","timestamp":"2026-01-01T00:00:03Z","message":{"role":"assistant","content":[{"type":"text","text":"echo: %s"}]}}\n' "$5" >> "$file"
"#;

fn home(root: &Path) -> PathBuf {
    let home = root.join("home");
    let state = home.join(".local/state/llm-sessions");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("origin-id"), ORIGIN).unwrap();
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let omp = bin.join("omp");
    fs::write(&omp, FAKE_OMP).unwrap();
    fs::set_permissions(&omp, fs::Permissions::from_mode(0o755)).unwrap();
    home
}

fn session(home: &Path, id: &str, title: &str) {
    let store = home.join(".omp/agent/sessions/work");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join(format!("{id}.jsonl")), format!("{}\n{}\n",
        json!({"type":"session","version":3,"id":id,"timestamp":"2026-01-01T00:00:00Z","cwd":"/workspace","title":title}),
        json!({"type":"message","id":"m1","timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":[{"type":"text","text":title}]}})
    )).unwrap();
}

fn command(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_llm-sessions"));
    cmd.env("HOME", home)
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env(
            "PATH",
            format!(
                "{}:/usr/bin:/bin",
                home.parent().unwrap().join("bin").display()
            ),
        )
        .env_remove("LLMS_TOKEN")
        .env_remove("LLMS_BIND")
        // Never the tmux this suite runs in: a fixture owner descends from
        // that pane, so the server would route the message to it.
        .env(
            "TMUX",
            format!("{},0,0", home.parent().unwrap().join("no-tmux").display()),
        )
        .env_remove("TMUX_PANE");
    cmd
}

fn server(home: &Path, options: &[&str], delay: &str) -> Server {
    let log = home.join("server.log");
    let mut cmd = command(home);
    cmd.args([
        "serve",
        "--bind",
        "127.0.0.1:0",
        "--token",
        TOKEN,
        // Long: only the rescan a delivery asks for can refresh a row.
        "--poll-secs",
        "60",
    ])
    .args(options)
    .env("FAKE_OMP_DELAY", delay)
    .stdout(Stdio::null())
    .stderr(fs::File::create(&log).unwrap());
    let mut child = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let text = fs::read_to_string(&log).unwrap();
        if let Some(address) = text
            .rsplit_once('\n')
            .map(|(complete, _)| complete)
            .unwrap_or_default()
            .split("on http://")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
        {
            return Server {
                child,
                url: format!("http://{address}"),
            };
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("server exited {status}: {text}");
        }
        assert!(
            Instant::now() < deadline,
            "server readiness timeout: {text}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap()
}

fn get(server: &Server, path: &str) -> (u16, Value) {
    let response = client()
        .get(format!("{}{path}", server.url))
        .bearer_auth(TOKEN)
        .send()
        .unwrap();
    (response.status().as_u16(), response.json().unwrap())
}

fn post(server: &Server, id: &str, message: &str) -> (u16, Value) {
    let response = client()
        .post(format!("{}/v1/sessions/{id}/messages", server.url))
        .bearer_auth(TOKEN)
        .json(&json!({ "message": message }))
        .send()
        .unwrap();
    (response.status().as_u16(), response.json().unwrap())
}

fn settled(server: &Server, id: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, body) = get(server, &format!("/v1/deliveries/{id}"));
        assert_eq!(status, 200, "{body}");
        if body["delivery"]["state"] != "pending" {
            return body["delivery"].clone();
        }
        assert!(
            Instant::now() < deadline,
            "delivery {id} never settled: {body}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn texts(transcript: &Value) -> Vec<String> {
    transcript["turns"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|turn| turn["blocks"].as_array().unwrap())
        .filter_map(|block| block["text"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn a_message_reaches_the_agent_and_its_answer_is_readable_on_delivered() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    session(&home, "s1", "first question");
    session(&home, "s2", "another one");
    let server = server(&home, &["--allow-insert"], "1");
    assert_eq!(get(&server, "/v1/healthz").1["insert"], true);

    let (status, body) = post(&server, "s1", "run the tests");
    assert_eq!(status, 202, "{body}");
    let delivery = &body["delivery"];
    assert_eq!(delivery["state"], "pending");
    // The server qualifies its own rows with its origin.
    assert_eq!(
        delivery["session"],
        json!({"id": "s1", "source": "omp", "origin_id": ORIGIN})
    );
    assert_eq!(delivery["label"], "omp s1");
    let id = delivery["id"].as_u64().unwrap();

    // One writer per conversation, across requests; other sessions are free.
    let (status, body) = post(&server, "s1", "again");
    assert_eq!(status, 409, "{body}");
    assert_eq!(post(&server, "s2", "fail").0, 202);

    let done = settled(&server, id);
    assert_eq!(done["state"], "delivered", "{done}");
    assert_eq!(done["reason"], Value::Null);
    assert!(done["finished"].is_string());
    // Read right away: the rescan happened before the report, so the row's
    // `updated` moved and the transcript is the one the agent just wrote.
    let (status, transcript) = get(&server, "/v1/sessions/s1/transcript");
    assert_eq!(status, 200);
    assert_eq!(
        texts(&transcript),
        ["first question", "run the tests", "echo: run the tests"]
    );
    // The first session is free again once its agent exited.
    assert_eq!(post(&server, "s1", "follow-up").0, 202);

    let failed = settled(&server, 2);
    assert_eq!(failed["state"], "failed", "{failed}");
    assert_eq!(failed["reason"], "model unavailable");
    let (_, listed) = get(&server, "/v1/deliveries");
    let ids: Vec<u64> = listed["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["id"].as_u64().unwrap())
        .collect();
    assert_eq!(ids, [3, 2, 1], "newest first");
    assert_eq!(get(&server, "/v1/deliveries/9").0, 404);
}

#[test]
fn without_the_flag_the_server_stays_read_only() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    session(&home, "s1", "first question");
    let server = server(&home, &[], "0");
    assert_eq!(get(&server, "/v1/healthz").1["insert"], false);
    let (status, body) = post(&server, "s1", "hello");
    assert_eq!(status, 404);
    assert_eq!(body["error"], "no such route");
    assert_eq!(get(&server, "/v1/deliveries").0, 404);
    let (_, transcript) = get(&server, "/v1/sessions/s1/transcript");
    assert_eq!(texts(&transcript), ["first question"]);
}

/// An `omp` that started after the server's scan and holds `files` open,
/// killed when dropped.
struct Owner(Child);

impl Owner {
    fn holding(files: &[PathBuf]) -> Self {
        let script: String = (3..)
            .zip(files)
            .map(|(fd, _)| format!("exec {fd}<\"${}\"; ", fd - 2))
            .chain(std::iter::once("exec -a omp sleep 60".into()))
            .collect();
        let child = Command::new("bash")
            .arg("-c")
            .arg(script)
            .arg("owner")
            .args(files)
            .spawn()
            .unwrap();
        let fds = Path::new("/proc")
            .join(child.id().to_string())
            .join(format!("fd/{}", 2 + files.len()));
        let cmdline = Path::new("/proc")
            .join(child.id().to_string())
            .join("cmdline");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(fds.exists() && fs::read(&cmdline).unwrap_or_default().starts_with(b"omp\0")) {
            assert!(Instant::now() < deadline, "owner never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        Self(child)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A process holding another listed transcript before the target still owns
/// the target: the message is refused, and no agent CLI resumes it.
#[test]
fn a_session_its_owner_holds_second_is_not_resumed() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    session(&home, "other", "another one");
    session(&home, "target", "first question");
    let server = server(&home, &["--allow-insert"], "0");
    // Opened after the server's scan, so only the request-time check sees it.
    let store = home.join(".omp/agent/sessions/work");
    let _owner = Owner::holding(&[store.join("other.jsonl"), store.join("target.jsonl")]);

    let (status, body) = post(&server, "target", "hello");
    assert_eq!(status, 409, "{body}");
    assert_eq!(get(&server, "/v1/deliveries").1["deliveries"], json!([]));
    let (_, transcript) = get(&server, "/v1/sessions/target/transcript");
    assert_eq!(texts(&transcript), ["first question"]);
}

/// An OMP session id, and the stem OMP names its transcript and its
/// subagents' artifact directory with.
const PARENT: &str = "019e883b-9f77-7000-9e36-27694c4ef2a9";
const PARENT_STEM: &str = "2026-06-02T12-07-49-367Z_019e883b-9f77-7000-9e36-27694c4ef2a9";

/// An OMP session header recording `/workspace`.
fn header(id: &str, title: &str) -> String {
    format!(
        "{}\n",
        json!({"type":"session","version":3,"id":id,"timestamp":"2026-01-01T00:00:00Z","cwd":"/workspace","title":title})
    )
}

/// Write `PARENT`'s transcript into `store`.
fn parent(store: &Path) {
    fs::write(
        store.join(format!("{PARENT_STEM}.jsonl")),
        header(PARENT, "parent"),
    )
    .unwrap();
}

/// Write `PARENT`'s first subagent transcript into `store`, returning it.
fn subagent(store: &Path) -> PathBuf {
    let artifacts = store.join(PARENT_STEM);
    fs::create_dir(&artifacts).unwrap();
    let child = artifacts.join("1-FeaturesResearch.jsonl");
    fs::write(&child, header("child-1", "research")).unwrap();
    child
}

/// A base query that publishes a parent but hides its subagent hides only
/// the row: the subagent's transcript, held second by a process started
/// after the scan, still means the parent is running, so nothing resumes it.
#[test]
fn a_parent_whose_hidden_subagent_is_held_second_is_not_resumed() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    session(&home, "other", "another one");
    let store = home.join(".omp/agent/sessions/work");
    parent(&store);
    let child = subagent(&store);
    let query = format!("id:{PARENT}");
    let server = server(&home, &["--allow-insert", "-q", &query], "0");
    // The policy really does hide the subagent from clients.
    let (_, listed) = get(&server, "/v1/sessions");
    let ids: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, [PARENT], "{listed}");
    assert_eq!(get(&server, "/v1/sessions/child-1").0, 404);
    // Opened after the server's scan, so only the request-time check sees it.
    let _owner = Owner::holding(&[store.join("other.jsonl"), child]);

    let (status, body) = post(&server, PARENT, "hello");
    assert_eq!(status, 409, "{body}");
    assert_eq!(get(&server, "/v1/deliveries").1["deliveries"], json!([]));
    assert!(
        !home.join("omp-invocations").exists(),
        "no agent CLI may resume a parent whose subagent is running"
    );
}

/// A subagent spawned after the server's last scan is the parent's all the
/// same: the request lists the store afresh, so a process holding the new
/// child's transcript, second beside another session, makes the parent
/// running, and nothing resumes it while that process lives.
#[test]
fn a_parent_whose_subagent_appeared_after_the_scan_is_not_resumed() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    session(&home, "other", "another one");
    let store = home.join(".omp/agent/sessions/work");
    parent(&store);
    let server = server(&home, &["--allow-insert"], "0");
    // The server's scan lists the parent, and no subagent yet.
    assert_eq!(get(&server, &format!("/v1/sessions/{PARENT}")).0, 200);
    assert_eq!(get(&server, "/v1/sessions/child-1").0, 404);
    let child = subagent(&store);
    let mut owner = Owner::holding(&[store.join("other.jsonl"), child]);

    let (status, body) = post(&server, PARENT, "hello");
    assert_eq!(status, 409, "{body}");
    assert!(
        owner.0.try_wait().unwrap().is_none(),
        "the owner still runs"
    );
    assert_eq!(get(&server, "/v1/deliveries").1["deliveries"], json!([]));
    assert!(
        !home.join("omp-invocations").exists(),
        "no agent CLI may resume a parent whose subagent is running"
    );
    // Still the poller's scan: only the request listed the store afresh.
    assert_eq!(get(&server, "/v1/sessions/child-1").0, 404);
}

/// A held transcript beneath the parent's artifact directory makes the
/// parent running even when no listing can make a row of it: a child whose
/// header is still being written, or a subagent's own subagent a directory
/// deeper. Both appear after the server's scan; neither is resumed over.
#[test]
fn a_parent_whose_unlisted_subagent_transcript_is_held_is_not_resumed() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    session(&home, "other", "another one");
    let store = home.join(".omp/agent/sessions/work");
    parent(&store);
    let server = server(&home, &["--allow-insert"], "0");
    assert_eq!(get(&server, &format!("/v1/sessions/{PARENT}")).0, 200);
    let artifacts = store.join(PARENT_STEM);
    let nested = artifacts.join("1-FeaturesResearch");
    fs::create_dir_all(&nested).unwrap();
    let partial = artifacts.join("2-Scout.jsonl");
    fs::write(&partial, r#"{"type":"session","id":"#).unwrap();
    let deeper = nested.join("1-Deeper.jsonl");
    fs::write(&deeper, header("child-2", "deeper")).unwrap();

    for held in [partial, deeper] {
        let mut owner = Owner::holding(&[store.join("other.jsonl"), held.clone()]);
        let (status, body) = post(&server, PARENT, "hello");
        assert_eq!(status, 409, "{}: {body}", held.display());
        assert!(
            owner.0.try_wait().unwrap().is_none(),
            "the owner still runs"
        );
    }
    assert_eq!(get(&server, "/v1/deliveries").1["deliveries"], json!([]));
    assert!(
        !home.join("omp-invocations").exists(),
        "no agent CLI may resume a parent whose subagent is running"
    );
}

/// A session whose store bucket was renamed after the server's scan is
/// judged where it lies now: the request's own listing finds it in the
/// renamed bucket, so a process holding it there owns it, though nothing
/// holds the path the scan recorded, and nothing resumes it.
#[test]
fn a_session_moved_after_the_scan_is_judged_at_its_new_path() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    let sessions = home.join(".omp/agent/sessions");
    fs::create_dir_all(sessions.join("work")).unwrap();
    parent(&sessions.join("work"));
    let server = server(&home, &["--allow-insert"], "0");
    assert_eq!(get(&server, &format!("/v1/sessions/{PARENT}")).0, 200);
    fs::rename(sessions.join("work"), sessions.join("renamed-work")).unwrap();
    let moved = sessions.join(format!("renamed-work/{PARENT_STEM}.jsonl"));
    let mut owner = Owner::holding(&[moved]);

    let (status, body) = post(&server, PARENT, "hello");
    assert_eq!(status, 409, "{body}");
    assert!(
        owner.0.try_wait().unwrap().is_none(),
        "the owner still runs"
    );
    assert_eq!(get(&server, "/v1/deliveries").1["deliveries"], json!([]));
    assert!(
        !home.join("omp-invocations").exists(),
        "no agent CLI may resume a session its owner holds at its new path"
    );
}

/// An `OpenClaw` subagent is known only by its `sessions.json` key, which
/// names no parent. It is still a child: the gateway never takes a turn
/// for it, while the session beside it does.
#[test]
fn an_openclaw_subagent_known_only_by_its_index_key_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    let openclaw = root.path().join("bin/openclaw");
    fs::write(
        &openclaw,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$HOME/openclaw-invocations\"\n",
    )
    .unwrap();
    fs::set_permissions(&openclaw, fs::Permissions::from_mode(0o755)).unwrap();
    let sessions = home.join(".openclaw/agents/main/sessions");
    fs::create_dir_all(&sessions).unwrap();
    for id in ["main-id", "child-id"] {
        fs::write(
            sessions.join(format!("{id}.jsonl")),
            format!(
                "{}\n",
                json!({"type":"session","version":3,"id":id,"timestamp":"2026-01-01T00:00:00Z","cwd":"/workspace"})
            ),
        )
        .unwrap();
    }
    fs::write(
        sessions.join("sessions.json"),
        json!({
            "agent:main:main": {"sessionId": "main-id"},
            "agent:main:subagent:child-key": {"sessionId": "child-id"},
        })
        .to_string(),
    )
    .unwrap();
    let server = server(&home, &["--allow-insert"], "0");

    let (status, body) = post(&server, "child-id", "child-message-must-be-refused");
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("subagent"),
        "{body}"
    );
    assert_eq!(get(&server, "/v1/deliveries").1["deliveries"], json!([]));
    assert!(
        !home.join("openclaw-invocations").exists(),
        "no gateway turn may be sent to a subagent"
    );

    let (status, body) = post(&server, "main-id", "hello");
    assert_eq!(status, 202, "{body}");
    let id = body["delivery"]["id"].as_u64().unwrap();
    assert_eq!(settled(&server, id)["state"], "delivered");
    assert_eq!(
        fs::read_to_string(home.join("openclaw-invocations")).unwrap(),
        "agent --session-id main-id --message=hello\n"
    );
}

#[test]
fn allow_insert_is_refused_under_read_only_and_without_a_token() {
    let root = tempfile::tempdir().unwrap();
    let home = home(root.path());
    let output = command(&home)
        .args([
            "--read-only",
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--token",
            TOKEN,
            "--allow-insert",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--read-only refuses sending messages"),
        "{stderr}"
    );

    let output = command(&home)
        .args([
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--no-auth",
            "--allow-insert",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--allow-insert"), "{stderr}");
    assert!(stderr.contains("--no-auth"), "{stderr}");
}
