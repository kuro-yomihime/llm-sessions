//! Insert mode: deliver a user message through an agent CLI or its tmux pane.
//!
//! The agent writes the turn into its store itself; `llm-sessions` never
//! touches the session file. The command runs with stdin closed and output
//! captured, and is waited on off the UI thread, so the TUI keeps drawing and
//! the terminal is never shared with the child. It is fire-and-report, with
//! one exception: a child still running at its deadline is killed, so a hung
//! CLI cannot leave a delivery pending forever.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::model::{Liveness, Locator, SessionSummary, SourceId};
use crate::runtime::live::Fleet;
use crate::runtime::tmux::Pane;
use crate::source::Source;

/// Overall deadline for a harness's probes and one inserted turn; an agent
/// CLI still running then is killed. Generous: a turn that runs tools can
/// legitimately take many minutes, the pid is reported for anyone who wants
/// it gone sooner, and gateway admission may report delivery before the
/// model finishes.
pub const DEADLINE: Duration = Duration::from_mins(30);

/// Why no command may deliver a message to a session from this process.
/// Frontends print it as is, or add their own hint for what to do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The row belongs to another machine.
    Remote,
    /// A subagent takes its messages from its parent.
    Subagent,
    /// The agent has no headless command to resume a session with.
    Unsupported(SourceId),
    /// A process held (or may have held) the session, but has exited since
    /// the scan: the row is stale.
    Gone { pid: u32, held: &'static str },
    /// Nothing proves the session free: the process table, or the open
    /// descriptors of some process of its agent, could not be read.
    Unknown,
    /// A process holds (or may hold) the session and no command can hand it
    /// a message. `pane` is whether that process sits in a tmux pane.
    Unreachable {
        pid: u32,
        held: &'static str,
        pane: bool,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Remote => f.write_str("insert mode sends to local sessions only"),
            Self::Subagent => {
                f.write_str("a subagent takes messages from its parent, not from here")
            }
            Self::Unsupported(source) => write!(f, "insert mode does not support {source} yet"),
            Self::Gone { pid, held } => write!(f, "session {held} in pid {pid}, which is gone"),
            Self::Unknown => f.write_str(
                "cannot tell whether a running agent holds the session, so it is not resumed",
            ),
            Self::Unreachable { pid, held, .. } => write!(
                f,
                "session {held} in pid {pid}, which cannot take a message from here"
            ),
        }
    }
}

/// The command that delivers `message` to a local `session`, or why none may.
///
/// One writer per conversation: with any process attached — exact or
/// inferred, since an inferred owner may well hold it in memory — the
/// message must go through that process or not at all. Resuming is for
/// sessions nothing is running, and only when `fleet` could see every
/// process that might be. `fleet` is consulted for the attached process; a
/// pid it no longer knows is a stale row, not a free session.
/// An attached process with no programmatic route can still be typed to
/// when it is OMP in a tmux pane, but only on the exact (open-fd) join: an
/// inferred owner could be a different conversation entirely.
///
/// `session.liveness` is trusted as given: a caller whose row is older than
/// `fleet` passes it through [`reattribute`] first.
pub fn route(
    session: &SessionSummary,
    source: Option<&dyn Source>,
    fleet: &Fleet,
    message: &str,
) -> Result<Vec<String>, Refusal> {
    if !session.is_local() {
        return Err(Refusal::Remote);
    }
    if session.subagent {
        return Err(Refusal::Subagent);
    }
    let Some(pid) = session.liveness.pid() else {
        // agy can retain a conversation in memory without an open descriptor.
        if session.source == SourceId::Agy
            && fleet.processes().iter().any(|p| p.agent == SourceId::Agy)
        {
            return Err(Refusal::Unknown);
        }
        let command = source
            .and_then(|source| source.insert_command(&session.id, message))
            .ok_or(Refusal::Unsupported(session.source))?;
        return if fleet.owners_known(session.source) {
            Ok(command)
        } else {
            Err(Refusal::Unknown)
        };
    };
    let held = if matches!(session.liveness, Liveness::Live { .. }) {
        "is open"
    } else {
        "may be open"
    };
    let Some(process) = fleet.get(pid) else {
        return Err(Refusal::Gone { pid, held });
    };
    if let Some(command) =
        source.and_then(|source| source.live_insert_command(&session.id, message, &process.servers))
    {
        return Ok(command);
    }
    if let (Liveness::Live { .. }, Some(pane)) = (session.liveness, process.pane.as_ref())
        && let Some(command) = pane_command(pane, process.agent, process.pid, session, message)
    {
        return Ok(command);
    }
    Err(Refusal::Unreachable {
        pid,
        held,
        pane: process.pane.is_some(),
    })
}

/// [`route`] for the TUI, with the key that helps next.
pub fn local_command(
    session: &SessionSummary,
    sources: &[Box<dyn Source>],
    fleet: &Fleet,
    message: &str,
) -> Result<Vec<String>, String> {
    let source = crate::source::find(sources, session.source);
    route(session, source, fleet, message).map_err(|refusal| {
        let hint = match refusal {
            Refusal::Gone { .. } => "; Ctrl-R rescans",
            Refusal::Unreachable { pane: true, .. } => "; J jumps to its pane",
            _ => "",
        };
        format!("{refusal}{hint}")
    })
}

/// `session` as `fleet` attributes it now, rather than as the scan that
/// listed it did: a process may have opened the session since, and resuming
/// it then would fork the conversation behind that process's back.
///
/// Only ever a stronger claim: a process the scan attached and `fleet` no
/// longer backs leaves the row as the scan had it, which [`route`] refuses
/// as stale rather than taking for a free session.
///
/// `scan` is every local row, not only the ones a caller may show, as
/// listed after `fleet` was read: attribution needs all of them. An
/// inferred owner claims the newest session in its workspace, and a parent
/// is running while a subagent of it is — a filter that hides the subagent
/// must not hide that, and neither may a listing taken before the subagent
/// existed. A remote row is returned as is; `fleet` knows nothing about
/// another machine.
///
/// The row judged is the listing's own when it has one: a transcript moved
/// since the caller's row was read — its store bucket renamed, a symlink
/// retargeted — is held at the place the listing found it, and a check of
/// the old locator would see nobody there. Only a row the listing lacks is
/// judged as the caller had it.
///
/// Attribution credits each process with one session, so a process holding
/// another listed transcript first would leave this one looking free. Every
/// exact holder is therefore checked on its own: a process with the
/// session's file, or a subagent transcript under it, open makes the row
/// running in that process whatever attribution chose. A subagent counts
/// by path as well as by row, so one no listing shows — its header still
/// being written, or nested a directory deeper — is no free pass either.
/// Running, not `Live`: that process may be writing the other conversation
/// it holds, the one attribution credited it with, so its hold refuses a
/// resume but is no proof its pane would type into this session.
pub fn reattribute<'a>(
    session: &SessionSummary,
    scan: impl IntoIterator<Item = &'a SessionSummary>,
    fleet: &Fleet,
) -> SessionSummary {
    if !session.is_local() {
        return session.clone();
    }
    let key = session.identity();
    let mut fresh = None;
    let mut rows: Vec<SessionSummary> = Vec::new();
    for row in scan.into_iter().filter(|row| row.is_local()) {
        if row.identity() != key {
            rows.push(row.clone());
        } else if fresh.is_none() {
            fresh = Some(row.clone());
        }
    }
    rows.push(fresh.unwrap_or_else(|| session.clone()));
    // Every claim is recomputed: a stale one would leak into a parent.
    for row in &mut rows {
        row.liveness = Liveness::default();
    }
    fleet.attribute(&mut rows, time::OffsetDateTime::now_utc());
    let mut current = rows.pop().expect("the target was pushed last");
    let holders = exact_holders(&current, &rows, fleet);
    if let Some(&holder) = holders.first()
        && !matches!(current.liveness, Liveness::Live { pid } if holders.contains(&pid))
    {
        current.liveness = Liveness::Probably { pid: holder };
    }
    if !current.liveness.is_running() && session.liveness.is_running() {
        current.liveness = session.liveness;
    }
    current
}

/// The processes holding `session`'s own file open or, when none does, the
/// processes holding a transcript of one of its subagents (at any depth)
/// open: the conversation runs wherever any of them is written.
///
/// A subagent is found two ways. Any transcript held beneath the session's
/// artifact directory counts by its path alone, as the SSH idle guard
/// counts it: a child whose header is not written yet, or one a directory
/// deeper, is a row in no listing, yet its holder is running the parent.
/// A row naming the session as its parent counts too, wherever its own
/// transcript lives.
fn exact_holders(session: &SessionSummary, rows: &[SessionSummary], fleet: &Fleet) -> Vec<u32> {
    let held = |row: &SessionSummary| match &row.locator {
        Locator::File { path } => fleet.holders(path).collect(),
        Locator::Row { .. } => Vec::new(),
    };
    let mut holders: Vec<u32> = held(session);
    if !holders.is_empty() {
        return holders;
    }
    if let Locator::File { path } = &session.locator {
        for dir in artifact_dirs(path) {
            holders.extend(fleet.holders_beneath(&dir));
        }
    }
    let mut parents = vec![session.id.as_str()];
    let mut seen = vec![session.id.as_str()];
    while let Some(parent) = parents.pop() {
        for child in rows.iter().filter(|row| {
            row.subagent && row.source == session.source && row.parent.as_deref() == Some(parent)
        }) {
            if !seen.contains(&child.id.as_str()) {
                seen.push(&child.id);
                parents.push(&child.id);
                holders.extend(held(child));
            }
        }
    }
    holders
}

/// The directories `transcript`'s subagents are written beneath: the one
/// named after it without `.jsonl`, and, when a symlink leads to it, the one
/// beside the file it leads to. Either may exist; neither has to.
fn artifact_dirs(transcript: &Path) -> Vec<PathBuf> {
    if transcript
        .extension()
        .is_none_or(|extension| extension != "jsonl")
    {
        return Vec::new();
    }
    let mut dirs = vec![transcript.with_extension("")];
    if let Ok(physical) = std::fs::canonicalize(transcript) {
        let beside = physical.with_extension("");
        if !dirs.contains(&beside) {
            dirs.push(beside);
        }
    }
    dirs
}

/// Where the agent CLI runs: the agent resolves some sessions relative to
/// the project it was started in, so it runs where the session did, when
/// that still exists.
pub fn working_dir(session: &SessionSummary) -> Option<PathBuf> {
    [&session.recorded_cwd, &session.workspace]
        .into_iter()
        .flatten()
        .find(|dir| dir.is_dir())
        .cloned()
}

/// How often the waiting thread checks on the child.
const POLL: Duration = Duration::from_millis(50);

/// A message on its way. Poll it until it reports an outcome.
pub struct Delivery {
    /// What the status line calls the target, e.g. `omp 01a0-7b22`.
    pub label: String,
    /// The agent CLI's pid, so a user can find or kill it; `None` for gateway
    /// delivery or a command that never started.
    pub pid: Option<u32>,
    outcome: Receiver<Result<(), String>>,
}

impl Delivery {
    /// `Some` once the harness reports delivery or failure. Gateway admission
    /// does not imply completion of the model's response.
    pub fn poll(&self) -> Option<Result<(), String>> {
        match self.outcome.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("delivery thread vanished".into())),
        }
    }

    /// Run a non-process harness without blocking the terminal event loop.
    pub(crate) fn background(
        label: String,
        work: impl FnOnce() -> crate::Result<()> + Send + 'static,
    ) -> Self {
        let (tx, outcome) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(work().map_err(|error| error.to_string()));
        });
        Self {
            label,
            pid: None,
            outcome,
        }
    }
}

/// Start `command` in `cwd` and wait for it on a background thread, killing
/// it once `deadline` has passed.
pub fn send(
    label: String,
    command: &[String],
    cwd: Option<PathBuf>,
    deadline: Duration,
) -> Delivery {
    let (tx, outcome) = mpsc::channel();
    let pid = match spawn(command, cwd) {
        Ok((child, log)) => {
            let pid = child.id();
            std::thread::spawn(move || {
                // A closed receiver means the TUI quit; the agent still ran.
                let _ = tx.send(wait(child, log, deadline));
            });
            Some(pid)
        }
        Err(error) => {
            let _ = tx.send(Err(error));
            None
        }
    };
    Delivery {
        label,
        pid,
        outcome,
    }
}

/// The child writes stdout and stderr to one unlinked temporary file rather
/// than to pipes: a pipe reader waits for every writer to close, and an agent
/// CLI may leave a daemon behind holding it — `opencode run` can start the
/// background service. A file is readable the moment the child exits.
fn spawn(command: &[String], cwd: Option<PathBuf>) -> Result<(Child, File), String> {
    let (program, args) = command.split_first().ok_or("empty command")?;
    let log = scratch_file().map_err(|e| format!("cannot capture {program}'s output: {e}"))?;
    let clone = |file: &File| {
        file.try_clone()
            .map_err(|e| format!("cannot capture {program}'s output: {e}"))
    };
    let mut child = Command::new(program);
    child
        .args(args)
        .stdin(Stdio::null())
        .stdout(clone(&log)?)
        .stderr(clone(&log)?);
    if let Some(cwd) = cwd {
        child.current_dir(cwd);
    }
    let child = child
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    Ok((child, log))
}

fn wait(mut child: Child, mut log: File, deadline: Duration) -> Result<(), String> {
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < deadline => std::thread::sleep(POLL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "no answer after {}s; killed pid {}",
                    deadline.as_secs(),
                    child.id()
                ));
            }
            Err(e) => return Err(format!("cannot wait for pid {}: {e}", child.id())),
        }
    };
    if status.success() {
        return Ok(());
    }
    // CLIs put the reason last.
    let mut output = Vec::new();
    let _ = log
        .seek(SeekFrom::Start(0))
        .and_then(|_| log.read_to_end(&mut output));
    Err(String::from_utf8_lossy(&output)
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(|| status.to_string(), str::to_owned))
}

/// A fresh file nobody else can open: created exclusively, then unlinked,
/// so nothing is left in the temp dir whatever happens to this process.
fn scratch_file() -> std::io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "llm-sessions-insert-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

/// Delivery to a running agent's tmux pane, or `None` to fall through to
/// the caller's generic refusal.
///
/// The pane must currently foreground the agent itself: typing into a
/// shell prompt would run the message as a command, and a tool the agent
/// is running could take the text as its own input. Both are the agent's
/// business, not ours.
fn pane_command(
    pane: &Pane,
    agent: SourceId,
    pid: u32,
    session: &SessionSummary,
    message: &str,
) -> Option<Vec<String>> {
    if session.source != SourceId::Omp || agent != SourceId::Omp || pane.command != agent.name() {
        return None;
    }
    let Locator::File { path } = &session.locator else {
        // Exact liveness is an open-fd join on a file, so this is
        // unreachable; still, a non-file locator has nothing to verify.
        return None;
    };
    pane_delivery_argv(PANE_DELIVERY, pane, pid, &path.to_string_lossy(), message)
}

/// The argv that runs a `PANE_DELIVERY`-shaped `script` against `pane`,
/// shared by local delivery and the remote SSH route.
///
/// The script's positional contract is fixed — address, pane pid, agent
/// pid, expected foreground command, session path, message — so a remote
/// wrapper may prepend checks and `shift` before this text. Only an OMP
/// pane can be typed to, and control bytes are refused before any pane
/// hears of them: pasted control bytes are terminal commands, not message
/// content.
pub(crate) fn pane_delivery_argv(
    script: &str,
    pane: &Pane,
    agent_pid: u32,
    session_path: &str,
    message: &str,
) -> Option<Vec<String>> {
    if pane.command != SourceId::Omp.name() {
        return None;
    }
    if message
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return None;
    }
    Some(vec![
        "sh".into(),
        "-c".into(),
        script.into(),
        "llm-sessions-pane-delivery".into(),
        pane.address.clone(),
        pane.pid.to_string(),
        agent_pid.to_string(),
        pane.command.clone(),
        session_path.to_owned(),
        message.to_owned(),
    ])
}

/// Paste `$6` into pane `$1` and press Enter, after re-proving at delivery
/// time — not scan time — everything the route was chosen on.
///
/// Every fact is re-derived: the pane is resolved afresh from its
/// (possibly reused) address and pinned by its stable `%id`; its shell pid
/// and foreground command must be unchanged, so a closed pane whose
/// address a new one took, or a shell prompt left by an exited agent,
/// cannot receive the text. The agent pid must still live under that pane
/// and still hold the session file open — the same exact join the UI made.
/// The ancestry walk proving that is bounded — 32 hops, the ceiling
/// `pane_for` uses — and splits each stat line after the last `)`, since a
/// process name may itself contain one; a missing, malformed, self, or
/// looping parent stops the walk rather than spinning it.
/// A pane foregrounding `omp` is not yet proof that *this* `omp` reads the
/// keyboard: a second session may run in the foreground while the owner
/// sits suspended or backgrounded in the same pane, so the agent's process
/// group must be the foreground group of the pane shell's terminal. Nor is
/// sharing that group: a headless `omp` the pane's own agent started (a
/// resume it runs) inherits the group without reading the keyboard, so the
/// agent must lead it — be the very process tmux names as the pane's
/// command. The message travels as an argument and on through a tmux
/// buffer, never through a shell or a `send-keys` key name, so no part of
/// it can become a command, a key, or a flag. Bracketed paste keeps
/// newlines from submitting mid-message; only the final Enter is a
/// keypress. If any check fails the script says why and exits nonzero
/// without touching the pane.
pub(crate) const PANE_DELIVERY: &str = r#"set -eu
addr=$1 pane_pid=$2 agent_pid=$3 expected=$4 session_path=$5 message=$6
fail() { echo "$*" >&2; exit 1; }
info=$(tmux display-message -p -t "$addr" '#{pane_id} #{pane_pid} #{bracket_paste_flag} #{pane_current_command}') || fail "tmux pane $addr is gone"
pane_id=${info%% *}
info=${info#* }
got_pid=${info%% *}
info=${info#* }
paste=${info%% *}
command=${info#* }
[ "$got_pid" = "$pane_pid" ] || fail "pane $addr now belongs to pid $got_pid, not $pane_pid"
[ "$command" = "$expected" ] || fail "pane $addr now runs $command, not $expected"
[ "$paste" = "1" ] || fail "pane $addr does not accept pasted text safely"
[ -n "$(tr -d '\000' < "/proc/$agent_pid/cmdline" 2>/dev/null)" ] || fail "agent pid $agent_pid is gone"
walk=$agent_pid
found=0
hops=0
while [ "$hops" -lt 32 ]; do
    hops=$((hops + 1))
    if [ "$walk" = "$pane_pid" ]; then found=1; break; fi
    if [ "$walk" -le 1 ]; then break; fi
    line=$(cat "/proc/$walk/stat" 2>/dev/null) || break
    rest=${line##*) }
    parent=${rest#* }
    parent=${parent%% *}
    case "$parent" in ''|*[!0-9]*) break ;; esac
    [ "$parent" -gt 1 ] || break
    [ "$parent" -ne "$walk" ] || break
    walk=$parent
done
[ "$found" = 1 ] || fail "agent pid $agent_pid no longer runs in pane $addr"
held=0
for fd in /proc/$agent_pid/fd/*; do
    if [ "$(readlink "$fd" 2>/dev/null)" = "$session_path" ]; then held=1; break; fi
done
[ "$held" = 1 ] || fail "agent pid $agent_pid no longer holds $session_path open"
pane_stat=$(cat "/proc/$pane_pid/stat" 2>/dev/null) || fail "pane shell $pane_pid is gone"
agent_stat=$(cat "/proc/$agent_pid/stat" 2>/dev/null) || fail "agent pid $agent_pid is gone"
read -r _ _ _ _ _ foreground _ <<EOF
${pane_stat##*) }
EOF
read -r _ _ group _ <<EOF
${agent_stat##*) }
EOF
case "$foreground" in ''|*[!0-9]*) fail "pane $addr has no foreground process group" ;; esac
[ "$group" = "$foreground" ] || fail "agent pid $agent_pid is not the foreground job of pane $addr"
[ "$group" = "$agent_pid" ] || fail "agent pid $agent_pid runs inside the foreground job of pane $addr, not as it"
buffer="llm-sessions-insert-$$"
trap 'tmux delete-buffer -b "$buffer" 2>/dev/null || :' EXIT
printf '%s' "$message" | tmux load-buffer -b "$buffer" - \
    && tmux paste-buffer -p -d -b "$buffer" -t "$pane_id" \
    && tmux send-keys -t "$pane_id" Enter
"#;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Transcript;
    use crate::runtime::procfs::Proc;
    use std::os::unix::fs::PermissionsExt;

    /// Resumes idle sessions; reaches a live one only through a server.
    struct Agent;

    impl Source for Agent {
        fn id(&self) -> SourceId {
            SourceId::OpenCode
        }
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn list(&self) -> crate::error::Result<Vec<SessionSummary>> {
            Ok(Vec::new())
        }
        fn open(&self, _: &Locator) -> crate::error::Result<Transcript> {
            unreachable!()
        }
        fn insert_command(&self, id: &str, message: &str) -> Option<Vec<String>> {
            Some(vec!["resume".into(), id.into(), message.into()])
        }
        fn live_insert_command(
            &self,
            id: &str,
            message: &str,
            servers: &[u16],
        ) -> Option<Vec<String>> {
            let [port] = servers else { return None };
            Some(vec![format!("via {port}"), id.into(), message.into()])
        }
    }

    fn session(id: &str) -> SessionSummary {
        SessionSummary::new(
            id.into(),
            SourceId::OpenCode,
            time::OffsetDateTime::now_utc(),
            Locator::File {
                path: PathBuf::from(format!("/store/{id}.jsonl")),
            },
        )
    }

    /// A fleet of one `opencode` client, pid 70, with no server to reach,
    /// holding the transcripts `open` — or, for `None`, with descriptors
    /// nobody can read.
    fn fleet_with_client(dir: &std::path::Path, open: Option<&[&str]>) -> Fleet {
        let pid_dir = dir.join("70");
        std::fs::create_dir_all(&pid_dir).unwrap();
        if let Some(open) = open {
            std::fs::create_dir(pid_dir.join("fd")).unwrap();
            for (fd, path) in (3..).zip(open) {
                std::os::unix::fs::symlink(path, pid_dir.join(format!("fd/{fd}"))).unwrap();
            }
        }
        std::fs::write(pid_dir.join("cmdline"), b"/usr/bin/opencode\0").unwrap();
        std::fs::write(
            pid_dir.join("stat"),
            "(opencode) S 1 0 0 0 0 0 0 0 7 5 0 0\n",
        )
        .unwrap();
        let mut fleet = Fleet::default();
        fleet.refresh_from(&Proc::at(dir));
        assert!(fleet.get(70).is_some());
        fleet
    }

    #[test]
    fn an_idle_session_is_resumed_and_attached_ones_go_through_their_process() {
        let dir = tempfile::tempdir().unwrap();
        let fleet = fleet_with_client(dir.path(), Some(&[]));
        let idle = session("s1");
        assert_eq!(
            route(&idle, Some(&Agent), &fleet, "hi"),
            Ok(vec!["resume".into(), "s1".into(), "hi".into()])
        );

        let mut held = session("s2");
        held.liveness = Liveness::Probably { pid: 70 };
        assert_eq!(
            route(&held, Some(&Agent), &fleet, "hi"),
            Err(Refusal::Unreachable {
                pid: 70,
                held: "may be open",
                pane: false
            })
        );
        let mut stale = session("s3");
        stale.liveness = Liveness::Live { pid: 71 };
        let refusal = route(&stale, Some(&Agent), &fleet, "hi").unwrap_err();
        assert_eq!(
            refusal,
            Refusal::Gone {
                pid: 71,
                held: "is open"
            }
        );
        assert_eq!(
            refusal.to_string(),
            "session is open in pid 71, which is gone"
        );
    }

    /// A row idle at its scan whose session a process opened since is routed
    /// as the fleet sees it now — through that process, never resumed — and
    /// so is the parent of a subagent that process is writing.
    #[test]
    fn a_session_opened_since_its_scan_is_not_resumed() {
        let idle = session("s1");
        let parent = session("p1");
        let mut child = session("c1");
        child.subagent = true;
        child.parent = Some("p1".into());
        let scan = [idle.clone(), parent.clone(), child, session("other")];
        let opened = Err(Refusal::Unreachable {
            pid: 70,
            held: "is open",
            pane: false,
        });
        for (target, holds) in [(&idle, "/store/s1.jsonl"), (&parent, "/store/c1.jsonl")] {
            let dir = tempfile::tempdir().unwrap();
            let fleet = fleet_with_client(dir.path(), Some(&[holds]));
            // The scan said nobody held it; trusted as is, it would resume.
            assert!(route(target, Some(&Agent), &fleet, "hi").is_ok());
            let now = reattribute(target, &scan, &fleet);
            assert_eq!(now.liveness, Liveness::Live { pid: 70 }, "{}", target.id);
            assert_eq!(route(&now, Some(&Agent), &fleet, "hi"), opened);

            // A claim the scan made and the fleet no longer backs stays, so
            // the row is refused as stale rather than resumed.
            let mut released = session("other");
            released.liveness = Liveness::Live { pid: 71 };
            let now = reattribute(&released, &scan, &fleet);
            assert_eq!(now.liveness, Liveness::Live { pid: 71 });
            assert_eq!(
                route(&now, Some(&Agent), &fleet, "hi"),
                Err(Refusal::Gone {
                    pid: 71,
                    held: "is open"
                })
            );
        }
    }

    /// Attribution credits each process with one session; one holding
    /// another listed transcript first may still be running the target — or,
    /// for a parent, its subagent — and the target is not resumed.
    #[test]
    fn a_session_held_second_by_its_process_is_not_resumed() {
        let idle = session("s1");
        let parent = session("p1");
        let mut child = session("c1");
        child.subagent = true;
        child.parent = Some("p1".into());
        let scan = [session("other"), idle.clone(), parent.clone(), child];
        for (target, holds) in [(&idle, "/store/s1.jsonl"), (&parent, "/store/c1.jsonl")] {
            let mut process = Process::stub(70, SourceId::OpenCode, None);
            process.open_sessions = vec!["/store/other.jsonl".into(), holds.into()];
            let fleet = Fleet::of(vec![process]);
            // The display attribution alone leaves the target free.
            let mut rows = scan.to_vec();
            fleet.attribute(&mut rows, time::OffsetDateTime::now_utc());
            let row = rows.iter().find(|row| row.id == target.id).unwrap();
            assert!(!row.liveness.is_running(), "{}", target.id);

            let now = reattribute(target, &scan, &fleet);
            assert_eq!(
                now.liveness,
                Liveness::Probably { pid: 70 },
                "{}",
                target.id
            );
            assert_eq!(
                route(&now, Some(&Agent), &fleet, "hi"),
                Err(Refusal::Unreachable {
                    pid: 70,
                    held: "may be open",
                    pane: false
                })
            );
        }
    }

    /// The process attribution credited with another conversation holds the
    /// target too: enough to refuse resuming the target, no proof that its
    /// pane types into the target rather than into the conversation it runs.
    #[test]
    fn a_pane_credited_with_another_session_is_never_typed_to_for_the_target() {
        let omp = Omp::new(Path::new("/nonexistent-home"));
        let mut other = omp_session(Liveness::Stale);
        other.id = "other".into();
        other.locator = Locator::File {
            path: Path::new("/tmp/other.jsonl").into(),
        };
        let target = omp_session(Liveness::Stale);
        let scan = [other.clone(), target.clone()];
        let mut process = Process::stub(70, SourceId::Omp, Some(pane("omp")));
        process.open_sessions = vec!["/tmp/other.jsonl".into(), "/tmp/s.jsonl".into()];
        let fleet = Fleet::of(vec![process]);

        // The conversation the process is credited with still reaches it.
        let credited = reattribute(&other, &scan, &fleet);
        assert_eq!(credited.liveness, Liveness::Live { pid: 70 });
        assert!(route(&credited, Some(&omp), &fleet, "hi").is_ok());

        let now = reattribute(&target, &scan, &fleet);
        assert_eq!(now.liveness, Liveness::Probably { pid: 70 });
        assert_eq!(
            route(&now, Some(&omp), &fleet, "hi"),
            Err(Refusal::Unreachable {
                pid: 70,
                held: "may be open",
                pane: true
            })
        );
    }

    /// `/proc` names the file a descriptor holds by its physical path; a
    /// store reached through a symlink lists the same transcript by another,
    /// and its holder still keeps the session from being resumed.
    #[test]
    fn a_session_held_through_a_symlinked_store_is_not_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let physical = std::fs::canonicalize(dir.path()).unwrap().join("store");
        std::fs::create_dir(&physical).unwrap();
        std::fs::write(physical.join("s1.jsonl"), "{}\n").unwrap();
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&physical, &linked).unwrap();
        let mut listed = session("s1");
        listed.locator = Locator::File {
            path: linked.join("s1.jsonl"),
        };
        let held = physical.join("s1.jsonl");
        let fleet = fleet_with_client(&dir.path().join("proc"), Some(&[held.to_str().unwrap()]));

        let now = reattribute(&listed, [&listed], &fleet);
        assert_eq!(now.liveness, Liveness::Probably { pid: 70 });
        assert_eq!(
            route(&now, Some(&Agent), &fleet, "hi"),
            Err(Refusal::Unreachable {
                pid: 70,
                held: "may be open",
                pane: false
            })
        );
    }

    /// A transcript held beneath a session's artifact directory, which no
    /// row lists, runs the session wherever `/proc` names it from: a parent
    /// not written yet, listed through a symlinked store, or a transcript
    /// that is itself a link, with its subagents beside the file it leads to.
    #[test]
    fn a_subagent_held_beneath_an_aliased_artifact_directory_is_not_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let store = root.join("store");
        std::fs::create_dir(&store).unwrap();
        std::os::unix::fs::symlink(&store, root.join("linked")).unwrap();
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("real.jsonl"), "{}\n").unwrap();
        std::os::unix::fs::symlink(elsewhere.join("real.jsonl"), store.join("p2.jsonl")).unwrap();

        for (case, listed, artifacts) in [
            ("pending", root.join("linked/p1.jsonl"), store.join("p1")),
            ("linked", store.join("p2.jsonl"), elsewhere.join("real")),
        ] {
            let held = artifacts.join("1-Scout/1-Deeper.jsonl");
            std::fs::create_dir_all(held.parent().unwrap()).unwrap();
            std::fs::write(&held, "").unwrap();
            let mut parent = session("p");
            parent.locator = Locator::File { path: listed };
            let fleet = fleet_with_client(&root.join(case), Some(&[held.to_str().unwrap()]));

            let now = reattribute(&parent, [&parent], &fleet);
            assert_eq!(now.liveness, Liveness::Probably { pid: 70 }, "{case}");
        }
    }

    /// Resuming needs proof that nothing holds the session; a process table
    /// or an agent's descriptors that cannot be read are no proof.
    #[test]
    fn an_idle_session_is_not_resumed_when_ownership_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut blind = Fleet::default();
        blind.refresh_from(&Proc::at(dir.path().join("no-proc")));
        assert_eq!(
            route(&session("s1"), Some(&Agent), &blind, "hi"),
            Err(Refusal::Unknown)
        );

        let unreadable = fleet_with_client(dir.path(), None);
        let refusal = route(&session("s1"), Some(&Agent), &unreadable, "hi").unwrap_err();
        assert_eq!(refusal, Refusal::Unknown);
        assert_eq!(
            refusal.to_string(),
            "cannot tell whether a running agent holds the session, so it is not resumed"
        );
        // Another agent's process cannot hold this agent's session.
        let mut other = session("s1");
        other.source = SourceId::Omp;
        assert!(route(&other, Some(&Agent), &unreadable, "hi").is_ok());
    }

    #[test]
    fn partial_descriptors_preserve_exact_owners_but_block_idle_resume() {
        let dir = tempfile::tempdir().unwrap();
        let mut fleet = fleet_with_client(dir.path(), Some(&["/store/held.jsonl"]));
        let bad = dir.path().join("70/fd/4");
        std::fs::write(&bad, "").unwrap();
        let proc = Proc::at(dir.path());
        fleet.refresh_from(&proc);

        let held = session("held");
        let now = reattribute(&held, [&held], &fleet);
        assert_eq!(now.liveness, Liveness::Live { pid: 70 });
        assert!(matches!(
            route(&now, Some(&Agent), &fleet, "hi"),
            Err(Refusal::Unreachable { pid: 70, .. })
        ));
        let idle = session("idle");
        assert_eq!(
            route(&idle, Some(&Agent), &fleet, "hi"),
            Err(Refusal::Unknown)
        );
        assert!(fleet.owners_known(SourceId::Omp));

        std::fs::remove_file(bad).unwrap();
        fleet.refresh_from(&proc);
        assert!(route(&idle, Some(&Agent), &fleet, "hi").is_ok());
    }

    #[test]
    fn remote_rows_subagents_and_unsupported_agents_are_refused() {
        let fleet = Fleet::default();
        let mut remote = session("r1");
        remote.origin_label = Some("nx-1".into());
        assert_eq!(
            route(&remote, Some(&Agent), &fleet, "hi"),
            Err(Refusal::Remote)
        );
        let mut child = session("c1");
        child.subagent = true;
        assert_eq!(
            route(&child, Some(&Agent), &fleet, "hi"),
            Err(Refusal::Subagent)
        );
        let refusal = route(&session("u1"), None, &fleet, "hi").unwrap_err();
        assert_eq!(refusal, Refusal::Unsupported(SourceId::OpenCode));
        assert_eq!(
            refusal.to_string(),
            "insert mode does not support opencode yet"
        );
    }

    const GENEROUS: Duration = Duration::from_secs(10);

    fn wait_for(delivery: &Delivery) -> Result<(), String> {
        let deadline = Instant::now() + GENEROUS;
        loop {
            if let Some(outcome) = delivery.poll() {
                return outcome;
            }
            assert!(Instant::now() < deadline, "delivery never finished");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn a_failing_agent_reports_its_last_output_line() {
        let delivery = send(
            "x".into(),
            &sh("echo noise; echo 'session not found' >&2; exit 3"),
            None,
            GENEROUS,
        );
        assert_eq!(wait_for(&delivery), Err("session not found".into()));
    }

    #[test]
    fn a_missing_binary_is_an_error_not_a_hang() {
        let delivery = send(
            "x".into(),
            &["llm-sessions-no-such-agent".into()],
            None,
            GENEROUS,
        );
        assert_eq!(delivery.pid, None);
        assert!(
            wait_for(&delivery)
                .unwrap_err()
                .contains("llm-sessions-no-such-agent")
        );
    }

    /// A hung CLI is killed at its deadline instead of pending forever.
    #[test]
    fn a_hung_agent_is_killed_at_its_deadline() {
        let delivery = send(
            "x".into(),
            &sh("sleep 30"),
            None,
            Duration::from_millis(200),
        );
        let pid = delivery.pid.unwrap();
        let reason = wait_for(&delivery).unwrap_err();
        assert!(reason.contains(&format!("killed pid {pid}")), "{reason}");
        assert!(!PathBuf::from(format!("/proc/{pid}")).exists());
    }

    /// A daemon the CLI leaves behind keeps its output open; the delivery
    /// still resolves when the CLI itself exits.
    #[test]
    fn a_lingering_grandchild_does_not_hold_the_delivery_open() {
        let started = Instant::now();
        let delivery = send("x".into(), &sh("sleep 5 & exit 0"), None, GENEROUS);
        assert_eq!(wait_for(&delivery), Ok(()));
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    use crate::model::{Liveness, Locator, SessionSummary, SourceId};
    use crate::runtime::live::{Fleet, Process};
    use crate::runtime::tmux::Pane;
    use crate::source::omp::Omp;
    use std::path::Path;

    fn omp_session(liveness: Liveness) -> SessionSummary {
        let mut session = SessionSummary::new(
            "s".into(),
            SourceId::Omp,
            time::OffsetDateTime::now_utc(),
            Locator::File {
                path: Path::new("/tmp/s.jsonl").into(),
            },
        );
        session.liveness = liveness;
        session
    }

    fn pane(command: &str) -> Pane {
        Pane {
            address: "work:0.1".into(),
            session: "work".into(),
            window: "0".into(),
            pid: 4242,
            command: command.into(),
            path: Path::new("/w").into(),
        }
    }

    fn sources() -> Vec<Box<dyn crate::source::Source>> {
        vec![Box::new(Omp::new(Path::new("/nonexistent-home")))]
    }

    #[test]
    fn a_remote_or_subagent_session_is_refused() {
        let mut remote = omp_session(Liveness::Stale);
        remote.origin_label = Some("elsewhere".into());
        assert_eq!(
            local_command(&remote, &sources(), &Fleet::default(), "x"),
            Err("insert mode sends to local sessions only".into())
        );
        let mut sub = omp_session(Liveness::Stale);
        sub.subagent = true;
        assert_eq!(
            local_command(&sub, &sources(), &Fleet::default(), "x"),
            Err("a subagent takes messages from its parent, not from here".into())
        );
    }

    #[test]
    fn a_running_process_that_vanished_between_scan_and_send_is_refused() {
        let refusal = local_command(
            &omp_session(Liveness::Live { pid: 999_999 }),
            &sources(),
            &Fleet::default(),
            "x",
        )
        .unwrap_err();
        assert!(refusal.contains("which is gone"), "{refusal}");
    }

    /// An inferred owner may be a different conversation in the same
    /// worktree; typing into its pane would be a confident lie.
    #[test]
    fn an_inferred_omp_owner_is_never_typed_to() {
        let fleet = Fleet::of(vec![Process::stub(7, SourceId::Omp, Some(pane("omp")))]);
        let refusal = local_command(
            &omp_session(Liveness::Probably { pid: 7 }),
            &sources(),
            &fleet,
            "hello",
        )
        .unwrap_err();
        assert!(refusal.contains("may be open"), "{refusal}");
        assert!(refusal.contains("cannot take a message"), "{refusal}");
    }

    #[test]
    fn a_pane_foregrounding_a_shell_or_tool_is_refused() {
        for foreground in ["bash", "zsh", "python"] {
            let fleet = Fleet::of(vec![Process::stub(
                7,
                SourceId::Omp,
                Some(pane(foreground)),
            )]);
            assert!(
                local_command(
                    &omp_session(Liveness::Live { pid: 7 }),
                    &sources(),
                    &fleet,
                    "hello"
                )
                .is_err(),
                "{foreground} must not receive pasted text"
            );
        }
    }

    /// Terminal control bytes are not message content; they never reach a
    /// pane in any spelling of the route.
    #[test]
    fn control_bytes_are_refused_before_any_pane_hears_of_them() {
        let fleet = Fleet::of(vec![Process::stub(7, SourceId::Omp, Some(pane("omp")))]);
        for message in ["\x1b", "line one\r\nline two", "\x07ping\x1b[A"] {
            assert!(
                local_command(
                    &omp_session(Liveness::Live { pid: 7 }),
                    &sources(),
                    &fleet,
                    message
                )
                .is_err(),
                "{message:?} must be refused"
            );
        }
    }

    /// A stand-in `tmux` on PATH, so the delivery script's behavior can be
    /// tested against the real `/proc` without a server or a pane. A `cat`
    /// beside it serves `/proc/<pid>/stat` from a `stat-<pid>` file when one
    /// exists — a test process has no terminal whose foreground could be
    /// set — and reads the real file otherwise.
    struct FakeTmux {
        bin: PathBuf,
        log: PathBuf,
    }

    impl FakeTmux {
        fn new(dir: &Path) -> Self {
            let bin = dir.join("tmux");
            let log = dir.join("log");
            std::fs::write(
                &bin,
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$TMUX_LOG"
case "$1" in
    display-message) printf '%s\n' "$FAKE_REPORT" ;;
    load-buffer) cat > "$TMUX_LOG.buffer" ;;
    paste-buffer)
        { printf '\033[200~'; tr '\n' '\r' < "$TMUX_LOG.buffer"; printf '\033[201~'; } >> "$TMUX_LOG.input"
        ;;
    send-keys)
        for key; do :; done
        [ "$key" = Enter ] || exit 1
        printf '\r' >> "$TMUX_LOG.input"
        ;;
    delete-buffer) rm -f "$TMUX_LOG.buffer" ;;
    *) exit 1 ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let cat = dir.join("cat");
            std::fs::write(
                &cat,
                r#"#!/bin/sh
case "$1" in
    /proc/*/stat)
        pid=${1#/proc/}; pid=${pid%/stat}
        stub="$(dirname "$0")/stat-$pid"
        [ -f "$stub" ] && exec /bin/cat "$stub"
        ;;
esac
exec /bin/cat "$@"
"#,
            )
            .unwrap();
            std::fs::set_permissions(&cat, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { bin, log }
        }

        /// Make `group` the foreground process group of the terminal the
        /// pane shell `pane_pid` runs on.
        fn foreground(&self, pane_pid: &str, group: u32) {
            std::fs::write(
                self.bin.with_file_name(format!("stat-{pane_pid}")),
                format!("{pane_pid} (sh) S 1 {pane_pid} {pane_pid} 34816 {group} 4194560\n"),
            )
            .unwrap();
        }

        fn input(&self) -> Vec<u8> {
            std::fs::read(format!("{}.input", self.log.display())).unwrap_or_default()
        }

        fn log(&self) -> String {
            std::fs::read_to_string(&self.log).unwrap_or_default()
        }
    }

    fn run_delivery(tmux: &FakeTmux, report: &str, args: &[&str]) -> std::process::Output {
        let dir = tmux.bin.parent().unwrap();
        std::process::Command::new("sh")
            .arg("-c")
            .arg(PANE_DELIVERY)
            .arg("delivery")
            .args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .env("TMUX_LOG", &tmux.log)
            .env("FAKE_REPORT", report)
            .output()
            .expect("script runs")
    }

    /// A child standing in for the agent: alive, a descendant of this test,
    /// and (when `holds` names a file) holding it open.
    fn agent_child(holds: Option<&Path>) -> std::process::Child {
        let script = match holds {
            Some(path) => format!("exec sleep 60 9< '{}'", path.display()),
            None => "exec sleep 60".into(),
        };
        std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// A real agent stand-in that already holds `session` open when spawned
    /// and leads its own process group, as a shell's job would.
    fn owner(program: &Path, session: &Path) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        Command::new(program)
            .arg("60")
            .stdin(File::open(session).unwrap())
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn cleanup(mut child: std::process::Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn an_owned_pane_receives_one_literal_multiline_submission_with_a_parenthesis_in_comm() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        std::fs::write(&session, "{}").unwrap();
        let program = dir.path().join("omp) S 9999");
        // A link, not a copy: a freshly written executable can still be open
        // for writing in a sibling test's forked child, and exec then fails
        // with ETXTBSY. The kernel names the process after the link anyway.
        std::os::unix::fs::symlink("/bin/sleep", &program).unwrap();
        let agent = owner(&program, &session);
        let tmux = FakeTmux::new(dir.path());
        let parent = std::process::id().to_string();
        tmux.foreground(&parent, agent.id());
        let message = "-n 'literal' $(not-executed)\nsecond line \t with unicode λ";
        let output = run_delivery(
            &tmux,
            &format!("%7 {parent} 1 omp"),
            &[
                "work:0.1",
                &parent,
                &agent.id().to_string(),
                "omp",
                session.to_str().unwrap(),
                message,
            ],
        );
        cleanup(agent);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let received = tmux.input();
        let expected = format!("\x1b[200~{}\x1b[201~\r", message.replace('\n', "\r"));
        assert_eq!(
            received,
            expected.as_bytes(),
            "the entire message is one bracketed paste followed by one submission"
        );
    }

    /// Two sessions share one pane: A's owner was backgrounded and B now
    /// reads the keyboard. Both hold their own transcript and both descend
    /// from the pane shell, so only the terminal's foreground process group
    /// tells them apart — and A's message must never reach B's composer.
    #[test]
    fn a_backgrounded_owner_is_refused_while_another_session_holds_the_foreground() {
        let dir = tempfile::tempdir().unwrap();
        let a_session = dir.path().join("a.jsonl");
        let b_session = dir.path().join("b.jsonl");
        std::fs::write(&a_session, "{}").unwrap();
        std::fs::write(&b_session, "{}").unwrap();
        let sleep = Path::new("/bin/sleep");
        let a = owner(sleep, &a_session);
        let b = owner(sleep, &b_session);
        let tmux = FakeTmux::new(dir.path());
        let pane_pid = std::process::id().to_string();
        tmux.foreground(&pane_pid, b.id());
        let report = format!("%7 {pane_pid} 1 omp");
        let deliver = |agent: &std::process::Child, session: &Path, message: &str| {
            run_delivery(
                &tmux,
                &report,
                &[
                    "work:0.1",
                    &pane_pid,
                    &agent.id().to_string(),
                    "omp",
                    session.to_str().unwrap(),
                    message,
                ],
            )
        };
        let to_a = deliver(&a, &a_session, "MESSAGE_FOR_SESSION_A");
        let a_input = tmux.input();
        let to_b = deliver(&b, &b_session, "MESSAGE_FOR_SESSION_B");
        cleanup(a);
        cleanup(b);
        assert!(!to_a.status.success());
        let stderr = String::from_utf8_lossy(&to_a.stderr);
        assert!(stderr.contains("not the foreground job"), "{stderr}");
        assert!(
            a_input.is_empty(),
            "the foreground session heard A's message"
        );
        assert!(
            to_b.status.success(),
            "{}",
            String::from_utf8_lossy(&to_b.stderr)
        );
        assert_eq!(tmux.input(), b"\x1b[200~MESSAGE_FOR_SESSION_B\x1b[201~\r");
    }

    /// A headless `omp` the pane's agent started — a resume it runs — holds
    /// its own session and shares the agent's foreground process group, but
    /// the keyboard is the agent's: that session's message would land in the
    /// agent's conversation. Only the group's leader is typed to.
    #[test]
    fn an_owner_inside_the_foreground_job_but_not_leading_it_is_refused() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let agent_session = dir.path().join("agent.jsonl");
        let headless_session = dir.path().join("headless.jsonl");
        std::fs::write(&agent_session, "{}").unwrap();
        std::fs::write(&headless_session, "{}").unwrap();
        let sleep = Path::new("/bin/sleep");
        let agent = owner(sleep, &agent_session);
        let headless = Command::new(sleep)
            .arg("60")
            .stdin(File::open(&headless_session).unwrap())
            .process_group(i32::try_from(agent.id()).unwrap())
            .spawn()
            .unwrap();
        let tmux = FakeTmux::new(dir.path());
        let pane_pid = std::process::id().to_string();
        tmux.foreground(&pane_pid, agent.id());
        let report = format!("%7 {pane_pid} 1 omp");
        let deliver = |pid: u32, session: &Path, message: &str| {
            run_delivery(
                &tmux,
                &report,
                &[
                    "work:0.1",
                    &pane_pid,
                    &pid.to_string(),
                    "omp",
                    session.to_str().unwrap(),
                    message,
                ],
            )
        };
        let to_headless = deliver(headless.id(), &headless_session, "FOR_HEADLESS");
        let heard = tmux.input();
        let to_agent = deliver(agent.id(), &agent_session, "FOR_AGENT");
        cleanup(headless);
        cleanup(agent);
        assert!(!to_headless.status.success());
        let stderr = String::from_utf8_lossy(&to_headless.stderr);
        assert!(stderr.contains("not as it"), "{stderr}");
        assert!(
            heard.is_empty(),
            "the pane's agent heard another session's message"
        );
        assert!(
            to_agent.status.success(),
            "{}",
            String::from_utf8_lossy(&to_agent.stderr)
        );
        assert_eq!(tmux.input(), b"\x1b[200~FOR_AGENT\x1b[201~\r");
    }

    #[test]
    fn malformed_self_parent_and_cyclic_ancestry_refuse_without_hanging() {
        for kind in ["malformed", "self", "cycle"] {
            let dir = tempfile::tempdir().unwrap();
            let agent = agent_child(None);
            let tmux = FakeTmux::new(dir.path());
            let pid = agent.id();
            let parent = match kind {
                "malformed" => "bad".to_owned(),
                "self" => pid.to_string(),
                _ => "7".to_owned(),
            };
            std::fs::write(
                dir.path().join(format!("stat-{pid}")),
                format!("{pid} (odd) S 9999) S {parent} 0\n"),
            )
            .unwrap();
            std::fs::write(dir.path().join("stat-7"), "7 (cycle) S 8 0\n").unwrap();
            std::fs::write(dir.path().join("stat-8"), "8 (cycle) S 7 0\n").unwrap();
            let report = "%7 987654 1 omp";
            let argv = vec![
                "env".into(),
                format!("PATH={}:/usr/bin:/bin", dir.path().display()),
                format!("TMUX_LOG={}", tmux.log.display()),
                format!("FAKE_REPORT={report}"),
                "sh".into(),
                "-c".into(),
                PANE_DELIVERY.into(),
                "delivery".into(),
                "work:0.1".into(),
                "987654".into(),
                pid.to_string(),
                "omp".into(),
                "/unused/session.jsonl".into(),
                "must not submit".into(),
            ];
            let result = wait_for(&send(
                "ancestry".into(),
                &argv,
                None,
                Duration::from_secs(2),
            ));
            cleanup(agent);
            assert!(
                result.unwrap_err().contains("no longer runs in pane"),
                "{kind}"
            );
            assert!(!std::path::Path::new(&format!("{}.input", tmux.log.display())).exists());
        }
    }

    #[test]
    fn the_script_refuses_a_pane_that_changed_under_the_address() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_child(None);
        let tmux = FakeTmux::new(dir.path());
        let report = format!("%7 {} 1 omp", agent.id());
        let output = run_delivery(
            &tmux,
            &report,
            &[
                "work:0.1",
                &std::process::id().to_string(),
                &agent.id().to_string(),
                "omp",
                "/tmp/none.jsonl",
                "hello",
            ],
        );
        cleanup(agent);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("now belongs to pid"), "{stderr}");
        assert!(!tmux.log().contains("paste-buffer"));
    }

    #[test]
    fn the_script_refuses_a_shell_prompt_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_child(None);
        let pane_pid = std::process::id().to_string();
        let tmux = FakeTmux::new(dir.path());
        let output = run_delivery(
            &tmux,
            &format!("%7 {pane_pid} 1 bash"),
            &[
                "work:0.1",
                &pane_pid,
                &agent.id().to_string(),
                "omp",
                "/tmp/none.jsonl",
                "rm -rf ~",
            ],
        );
        cleanup(agent);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("now runs"), "{stderr}");
        assert!(!tmux.log().contains("send-keys"));
    }

    #[test]
    fn the_script_refuses_an_agent_that_left_the_pane_or_let_go_of_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let pane_pid = std::process::id().to_string();
        let tmux = FakeTmux::new(dir.path());
        // pid 1 is alive but is not inside this pane.
        let outside = run_delivery(
            &tmux,
            &format!("%7 {pane_pid} 1 omp"),
            &["work:0.1", &pane_pid, "1", "omp", "/tmp/none.jsonl", "x"],
        );
        assert!(String::from_utf8_lossy(&outside.stderr).contains("no longer runs in pane"));
        // A live descendant that holds nothing open.
        let unbound = agent_child(None);
        let no_fd = run_delivery(
            &tmux,
            &format!("%7 {pane_pid} 1 omp"),
            &[
                "work:0.1",
                &pane_pid,
                &unbound.id().to_string(),
                "omp",
                "/tmp/none.jsonl",
                "x",
            ],
        );
        cleanup(unbound);
        assert!(String::from_utf8_lossy(&no_fd.stderr).contains("no longer holds"));
    }
}
