use super::*;
use crate::model::Role;
use rusqlite::Connection;

const ID: &str = "11111111-1111-4111-8111-111111111111";
const CHILD: &str = "22222222-2222-4222-8222-222222222222";

fn fixture(root: &Path) -> Connection {
    std::fs::create_dir_all(root.join("conversations")).unwrap();
    let conn = Connection::open(root.join(SUMMARIES)).unwrap();
    conn.execute_batch("CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, last_modified_time TEXT, parent_conversation_id TEXT, nesting_depth INTEGER, status TEXT, not_fully_idle INTEGER, killed INTEGER, app_data_dir TEXT)").unwrap();
    for (id, parent) in [(ID, ""), (CHILD, ID)] {
        conn.execute("INSERT INTO conversation_summaries VALUES(?1,'Fixture','[\"file:///a%20b\"]','2026-01-02 03:04:05.123456789+00:00',?2,0,'CASCADE_RUN_STATUS_IDLE',0,0,?3)", (id,parent,root.file_name().unwrap().to_str().unwrap())).unwrap();
    }
    conn
}

#[test]
fn profiles_scope_children_and_only_native_idle_roots_are_writable() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join(".gemini/antigravity-cli");
    let summaries = fixture(&root);
    let digest = "50d858e0985ecc7f60418aaf0cc5ab587f42c2570a884095a9e8ccacd0f6545c";
    let data = home.join(".t3/userdata");
    fixture(
        &data
            .join("providers/antigravity")
            .join(digest)
            .join("antigravity-acp"),
    );
    std::fs::write(
        home.join(".t3/userdata/settings.json"),
        r#"{"providerInstances":{"example":{"driver":"antigravity"}}}"#,
    )
    .unwrap();
    assert_eq!(
        Agy::with_profiles(home, Ok(vec![])).list().unwrap().len(),
        2
    );
    let source = Agy::with_profiles(home, t3::read(&data));
    let rows = source.list().unwrap();
    assert_eq!(rows.len(), 4);
    let child = rows
        .iter()
        .find(|r| r.id == format!("{CHILD}@{digest}"))
        .unwrap();
    assert!(child.subagent);
    assert_eq!(child.parent, Some(format!("{ID}@{digest}")));
    assert_eq!(child.recorded_cwd.as_deref(), Some(Path::new("/a b")));
    assert!(child.title.as_ref().unwrap().contains("example"));
    assert!(source.resume_command(&format!("{ID}@{digest}")).is_none());
    assert!(source.resume_command(ID).is_none());
    let main = rows.iter().find(|r| r.id == ID).unwrap();
    let body = Connection::open(main.store_path()).unwrap();
    body.execute_batch("CREATE TABLE trajectory_meta(cascade_id TEXT); CREATE TABLE steps(idx INTEGER,step_type INTEGER,step_format INTEGER,step_payload BLOB);").unwrap();
    body.execute("INSERT INTO trajectory_meta VALUES(?1)", [ID])
        .unwrap();
    body.execute_batch("INSERT INTO steps VALUES (2,15,0,X'080fa201090a026f6b1a03626164'),(1,14,0,X'080e9a010412026869'),(3,14,0,X'ff')").unwrap();
    let transcript = source.open(&main.locator).unwrap();
    assert_eq!(transcript.id, ID);
    assert_eq!(transcript.turns[0].role, Role::User);
    assert_eq!(transcript.turns[0].blocks[0].searchable(), Some("hi"));
    assert_eq!(transcript.turns[1].role, Role::Assistant);
    assert_eq!(transcript.turns[1].blocks[0].searchable(), Some("ok"));
    assert_eq!(transcript.unknown_records, 1);
    let msg = "--help\n/command '$(false)'";
    let argv = source.insert_command(ID, msg).unwrap();
    assert_eq!(
        &argv[argv.len() - 2..],
        &["--disable-slash-commands", &format!("--print={msg}")]
    );
    assert!(source.insert_command(CHILD, msg).is_none());
    summaries
        .execute_batch("UPDATE conversation_summaries SET nesting_depth=1")
        .unwrap();
    assert!(source.insert_command(ID, msg).is_none());
    body.execute_batch("UPDATE trajectory_meta SET cascade_id='wrong'")
        .unwrap();
    assert!(source.open(&main.locator).is_err());
}
