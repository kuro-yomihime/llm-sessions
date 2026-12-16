//! How a remote host is reached: the `ssh` invocation itself, the one-time
//! probe for a remote `llm-sessions` and `sqlite3`, and the `sh` scripts the
//! shell transport sends.

use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::error::{Error, Result};
use crate::federation::Capabilities;
use crate::model::normalize_origin;
use crate::source::remote::{Host, OriginInit, Transport};

/// Newest transcripts considered per source per host. A fleet machine holds
/// thousands; the interesting ones are the recent ones, and every extra path
/// costs a bounded `head` in the same round trip.
const REMOTE_FILES_PER_SOURCE: usize = 200;

/// Bytes read from each remote transcript, matching OMP's own head read: the
/// header record plus its optional title slot.
const REMOTE_HEAD_BYTES: usize = 8 * 1024;
/// Largest index [`index_script`] ships whole, the bound a remote body read
/// has too; a larger one is announced unread.
const REMOTE_INDEX_BYTES: u64 = 8 * 1024 * 1024;
/// Run over SSH on stdin, where a non-login shell may have a restricted PATH.
const PROBE_SCRIPT: &str = r#"echo "home:$HOME"
marker="${XDG_STATE_HOME:-$HOME/.local/state}/llm-sessions/origin-id"
if [ -r "$marker" ]; then
    IFS= read -r origin < "$marker"
    printf 'origin:%s\n' "$origin"
fi
if path=$(command -v llm-sessions); then
    printf 'llm-sessions:%s\n' "$path"
elif [ -x "$HOME/.local/bin/llm-sessions" ]; then
    printf 'llm-sessions:%s\n' "$HOME/.local/bin/llm-sessions"
elif [ -x "$HOME/.cargo/bin/llm-sessions" ]; then
    printf 'llm-sessions:%s\n' "$HOME/.cargo/bin/llm-sessions"
fi
command -v sqlite3 >/dev/null && echo sqlite3:yes
# A missing sqlite3 must not fail the probe.
exit 0
"#;

/// Run over SSH on stdin, where a non-login shell may have a restricted PATH.
/// Pure POSIX `sh`, so a peer needs no `llm-sessions` binary of any version:
/// keep a valid existing identity and generate one when the marker is
/// missing. A malformed marker is reported unless `mode` is `repair`, which
/// replaces it, or `force`, which replaces any marker, valid or not.
///
/// Only `force` ever clobbers. A concurrent initializer (the peer's own newer
/// binary, say) may win at any moment, even after this script's last read,
/// and whoever's file persisted is authoritative. Plain initializers only
/// ever fill a vacant name, so the one writer that can turn a malformed
/// marker valid behind a repair's back is another repair (or a force):
/// repair and force therefore serialize on a `mkdir` lock and repair
/// rereads the marker once it holds it, so a repair never displaces an
/// identity a concurrent repair has already published and reported. It
/// renames the marker aside and publishes its own identity with a
/// no-clobber `ln` only when what it moved is still malformed; a valid
/// identity found aside is linked back. A run that finds the name vacant
/// after it saw a marker there never fills it: the vacancy is a concurrent
/// repair's, so it waits it out, linking back any valid identity found
/// aside. A displaced valid identity is never deleted while the marker
/// holds a different one: should another writer fill the vacancy first,
/// the displaced identity is kept as `origin-id.init.*.conflict` and a
/// repair reports the conflict and fails instead of claiming success. The
/// exit trap restores and unlocks on a catchable signal; a run killed
/// outright is cleaned up by the next one, which links back any valid
/// identity left aside, drops the rest, and fills a vacancy left behind
/// after a few seconds — except that a repair lock left behind is never
/// broken by guesswork: the next repair names it for the operator to
/// remove.
const INIT_ORIGIN_SCRIPT: &str = r#"state="${XDG_STATE_HOME:-$HOME/.local/state}"
dir="$state/llm-sessions"
marker="$dir/origin-id"
read_origin() {
    # `found` tells a missing file from an empty one in the same read.
    if origin=$(cat "${1:-$marker}" 2>/dev/null); then found=yes; else found= origin=; fi
    # Trim surrounding whitespace only; embedded whitespace remains invalid.
    origin=${origin#"${origin%%[![:space:]]*}"}
    origin=${origin%"${origin##*[![:space:]]}"}
}
valid() {
    case "$1" in
        ????????-????-????-????-????????????) ;;
        *) return 1 ;;
    esac
    hex=$(printf '%s' "$1" | tr -d '-' | tr 'ABCDEF' 'abcdef')
    [ ${#hex} -eq 32 ] || return 1
    case "$hex" in *[!0-9a-f]*) return 1 ;; esac
}
lower() { printf '%s' "$1" | tr 'ABCDEF' 'abcdef'; }
# Drop an identity moved aside once the marker holds that same identity;
# keep a different valid one beside it rather than discard an identity
# someone may already have enrolled.
settle() {
    displaced=$(lower "$origin")
    read_origin
    if valid "$origin" && [ "$(lower "$origin")" = "$displaced" ]; then
        rm -f "$1"
        return 0
    fi
    kept="${1%.old}.conflict"
    mv "$1" "$kept" 2>/dev/null || kept=$1
    echo "origin init: $marker holds ${origin:-nothing}, but identity $displaced was displaced meanwhile; kept it in $kept. Verify which identity the peer is enrolled under before removing either." >&2
    return 1
}
# Link back any valid identity a repair moved aside (no-clobber, so racing
# its live owner doing the same is harmless) and drop it once the marker
# holds that identity; drop a malformed one. This also sweeps up after a
# repair killed outright.
sweep() {
    for stale in "$marker".init.*.old; do
        [ -f "$stale" ] || continue
        read_origin "$stale"
        if valid "$origin"; then
            ln "$stale" "$marker" 2>/dev/null || :
            read_origin
            valid "$origin" || continue
            read_origin "$stale"
            settle "$stale" || :
            continue
        fi
        rm -f "$stale"
    done
    read_origin
}
sweep
# A temporary file is dropped only once a day old: a live run owns it.
find "$dir" -name 'origin-id.init.??????' -type f -mtime +0 -exec rm -f {} + 2>/dev/null
# Whether the marker existed at the start: a vacancy found later belongs to a
# concurrent repair, not to us.
existed=$found
if valid "$origin" && [ "$mode" != force ]; then
    printf 'origin:%s\n' "$(printf '%s' "$origin" | tr 'ABCDEF' 'abcdef')"
    exit 0
fi
hex=$(head -c 16 /dev/urandom 2>/dev/null | od -An -tx1 | tr -d ' \n\t\r')
if [ ${#hex} -ne 32 ]; then
    echo "origin init: cannot read 16 bytes from /dev/urandom" >&2
    exit 1
fi
a=$(printf '%s' "$hex" | cut -c1-8)
b=$(printf '%s' "$hex" | cut -c9-12)
c=4$(printf '%s' "$hex" | cut -c14-16)
d=$(printf '%s' "$hex" | cut -c17-20)
e=$(printf '%s' "$hex" | cut -c21-32)
# Version 4 and RFC 4122 variant, without shell arithmetic on hex digits:
# the variant nibble keeps its low two bits, so 0,4,8,c all map to 8.
case $(printf '%s' "$d" | cut -c1) in
    0|4|8|c) d=8$(printf '%s' "$d" | cut -c2-4) ;;
    1|5|9|d) d=9$(printf '%s' "$d" | cut -c2-4) ;;
    2|6|a|e) d=a$(printf '%s' "$d" | cut -c2-4) ;;
    *) d=b$(printf '%s' "$d" | cut -c2-4) ;;
esac
uuid="$a-$b-$c-$d-$e"
mkdir -p "$dir" || { echo "origin init: cannot create $dir" >&2; exit 1; }
# Publish complete files only. Without force nothing is clobbered: a marker
# created after our initial read wins, and a malformed one is replaced only
# by repair.
tmp=$(mktemp "$marker.init.XXXXXX") || exit 1
aside="$tmp.old"
lock="$marker.lock"
locked=
restore() {
    # A valid identity is never discarded once moved aside: link it back,
    # and if another writer has filled the name meanwhile, keep it.
    [ -e "$aside" ] || return 0
    read_origin "$aside"
    if valid "$origin" && ! ln "$aside" "$marker" 2>/dev/null; then
        settle "$aside"
        return
    fi
    rm -f "$aside"
}
trap 'restore; rm -f "$tmp"; [ -z "$locked" ] || rmdir "$lock" 2>/dev/null' 0
trap 'exit 1' 1 2 13 15
# Only repair and force replace an existing marker; serialize them so no
# repair moves aside what another has just published.
if [ "$mode" != create ]; then
    # A repair holds the lock for milliseconds: poll in tenths of a second
    # (whole seconds where `sleep` takes no fraction), for about ten seconds.
    tries=0
    until mkdir "$lock" 2>/dev/null; do
        tries=$((tries + 1))
        if [ $tries -gt 100 ]; then
            echo "origin init: another repair holds $lock; remove it if no \`hosts refresh --init\` is running on this peer" >&2
            exit 1
        fi
        sleep 0.1 2>/dev/null || { sleep 1; tries=$((tries + 9)); }
    done
    locked=yes
fi
if ! printf '%s\n' "$uuid" > "$tmp"; then
    echo "origin init: cannot write $tmp" >&2
    exit 1
fi
if [ "$mode" = force ]; then
    mv -f "$tmp" "$marker" || exit 1
    read_origin
else
    # Fill a vacant name only when the marker was missing from the start or
    # this run vacated it itself by moving a malformed marker aside; never
    # while a concurrent repair holds it vacant, maybe to put back an
    # identity it displaced.
    own=
    read_origin
    if [ -z "$found" ]; then
        [ -n "$existed" ] || own=yes
    elif [ "$mode" = repair ] && ! valid "$origin" && mv "$marker" "$aside" 2>/dev/null; then
        read_origin "$aside"
        valid "$origin" || own=yes
        restore || exit 1
    fi
    sweep
    if [ -n "$own" ] && [ -z "$found" ]; then
        ln "$tmp" "$marker" 2>/dev/null || :
        read_origin
    fi
    # Wait out a vacancy another repair holds. Should its owner have been
    # killed outright, fill it ourselves after a few seconds.
    tries=0
    while [ -z "$found" ]; do
        tries=$((tries + 1))
        if [ $tries -gt 5 ]; then
            ln "$tmp" "$marker" 2>/dev/null || :
            read_origin
            break
        fi
        sleep 1
        sweep
    done
fi
if ! valid "$origin"; then
    echo "origin init: $marker does not hold a UUID; rerun with \`hosts refresh --init --repair\` to replace it" >&2
    exit 1
fi
printf 'origin:%s\n' "$(printf '%s' "$origin" | tr 'ABCDEF' 'abcdef')"
exit 0
"#;

/// What probing a host learned, once per process.
#[derive(Clone, Debug)]
pub(super) struct Probe {
    pub(super) home: PathBuf,
    /// sshd's default PATH may omit user-writable directories, including
    /// `~/.local/bin` and `~/.cargo/bin`.
    pub(super) llm_sessions: Option<String>,
    pub(super) sqlite3: bool,
    pub(super) origin_id: String,
    /// The federation protocol version the peer's binary speaks: `0` when
    /// it answers no capabilities handshake, `1` for the legacy SSH-only
    /// contract, and [`crate::federation::PROTOCOL_VERSION`] when it can
    /// take this observer's mixed ssh/http routes.
    pub(super) federation: u32,
}

/// SSH concatenates its command arguments for the remote login shell.
/// Quote every word once, then pass the entire command as one argument.
pub(super) fn shell_command<'a>(argv: impl IntoIterator<Item = &'a str>) -> String {
    argv.into_iter()
        .map(crate::runtime::resume::shell_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn home_environment(home: &std::path::Path) -> [String; 5] {
    [
        format!("HOME={}", home.display()),
        format!("XDG_CONFIG_HOME={}", home.join(".config").display()),
        format!("XDG_STATE_HOME={}", home.join(".local/state").display()),
        format!("XDG_CACHE_HOME={}", home.join(".cache").display()),
        format!("XDG_DATA_HOME={}", home.join(".local/share").display()),
    ]
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct Scripted {
    pub(super) replies:
        std::sync::Mutex<std::collections::VecDeque<std::result::Result<String, String>>>,
    pub(super) calls: std::sync::Mutex<Vec<Vec<String>>>,
    pub(super) scripts: std::sync::Mutex<Vec<String>>,
    /// Run each stdin script with this machine's `/bin/sh`, as the host
    /// would, instead of popping a canned reply: the generated script is
    /// then what the test exercises.
    pub(super) execute: bool,
}

impl Host {
    fn probe_script(&self) -> std::borrow::Cow<'static, str> {
        if let Some(home) = self.configured_home() {
            let environment = home_environment(home);
            let assignments = shell_command(environment.iter().map(String::as_str));
            std::borrow::Cow::Owned(format!("export {assignments}\n{PROBE_SCRIPT}"))
        } else {
            std::borrow::Cow::Borrowed(PROBE_SCRIPT)
        }
    }

    /// The live-owner inventory script, exported into a configured home's
    /// namespace exactly as the probe script is. The script itself reads
    /// only absolute `/proc` paths and the user's own tmux socket, so the
    /// environment matters only for symmetry with the listing channel.
    pub(super) fn owner_inventory_script(&self) -> String {
        match self.configured_home() {
            Some(home) => {
                let environment = home_environment(home);
                let assignments = shell_command(environment.iter().map(String::as_str));
                format!("export {assignments}\n{OWNER_INVENTORY_SCRIPT}")
            }
            None => OWNER_INVENTORY_SCRIPT.to_owned(),
        }
    }

    /// The origin-init script, with its `mode` bound and a configured home's
    /// namespace exported ahead of it, exactly as the probe script does.
    fn init_script(&self, init: OriginInit) -> String {
        let mode = match init {
            OriginInit::Create => "create",
            OriginInit::Repair => "repair",
            OriginInit::Force => "force",
        };
        let script = format!("mode={mode}\n{INIT_ORIGIN_SCRIPT}");
        match self.configured_home() {
            Some(home) => {
                let environment = home_environment(home);
                let assignments = shell_command(environment.iter().map(String::as_str));
                format!("export {assignments}\n{script}")
            }
            None => script,
        }
    }

    /// Create or replace the peer's origin-id marker over the connection and
    /// return the identity that resulted. The reply is parsed like the
    /// probe's, so a login profile's noise cannot masquerade as an origin.
    pub(super) fn ssh_init_origin(&self, init: OriginInit) -> Result<String> {
        let raw = self.ssh_script(&self.init_script(init))?;
        raw.lines()
            .map(str::trim)
            .find_map(|line| {
                let origin = line.strip_prefix("origin:")?;
                crate::federation::valid_origin(origin).then(|| normalize_origin(origin))
            })
            .ok_or_else(|| self.fail("unreadable origin init output: no origin line"))
    }

    /// A configured home selects an account/session namespace consistently for
    /// marker probing, its config, and every guarded binary invocation.
    pub(super) fn ssh_binary(&self, home: &std::path::Path, args: &[&str]) -> Result<String> {
        if self.configured_home().is_some() {
            let environment = home_environment(home);
            let mut command = Vec::with_capacity(args.len() + environment.len() + 1);
            command.push("env");
            command.extend(environment.iter().map(String::as_str));
            command.extend_from_slice(args);
            self.ssh(&command)
        } else {
            self.ssh(args)
        }
    }

    pub(super) fn probed(&self) -> Result<&Probe> {
        let probe = self.probe_once().map_err(|message| self.fail(message))?;
        self.check_origin(&probe.origin_id)?;
        Ok(probe)
    }

    pub(super) fn probe_once(&self) -> std::result::Result<&Probe, String> {
        self.probe
            .get_or_init(|| {
                // The probe travels on stdin like the listing script: ssh
                // hands argv to the remote login shell for re-parsing, and
                // this script's quoting would not survive that round trip.
                let raw = self.ssh_script(&self.probe_script()).map_err(Error::bare)?;
                let mut reported = None;
                let mut llm_sessions = None;
                let mut sqlite3 = false;
                let mut origin_id = None;
                for line in raw.lines() {
                    let line = line.trim();
                    if let Some(path) = line.strip_prefix("llm-sessions:")
                        && !path.is_empty()
                    {
                        llm_sessions = Some(path.to_owned());
                    } else if line == "sqlite3:yes" {
                        sqlite3 = true;
                    } else if let Some(home) = line.strip_prefix("home:")
                        && !home.is_empty()
                    {
                        reported = Some(PathBuf::from(home));
                    } else if let Some(origin) = line.strip_prefix("origin:")
                        && crate::federation::valid_origin(origin)
                    {
                        origin_id = Some(normalize_origin(origin));
                    }
                }
                let home = self
                    .configured_home()
                    .map(std::path::Path::to_path_buf)
                    .or(reported)
                    .ok_or_else(|| "host reported no home directory".to_string())?;
                let origin_id = origin_id.ok_or_else(|| {
                    format!(
                        "canonical origin identity unavailable: missing or malformed origin-id marker under $XDG_STATE_HOME (default ~/.local/state)/llm-sessions; run `llm-sessions hosts refresh --init {}` to generate one on the peer (add --repair to replace a malformed one)",
                        self.name()
                    )
                })?;
                let federation = if let Some(binary) = llm_sessions.as_deref() {
                    match self.ssh_binary(&home, &[binary, "federation", "capabilities"]) {
                        Ok(raw) => {
                            if let Ok(capability) = serde_json::from_str::<Capabilities>(&raw) {
                                if capability.origin_id != origin_id {
                                    return Err("federation capability origin does not match origin marker".to_string());
                                }
                                capability.version
                            } else {
                                0
                            }
                        }
                        Err(_) => 0,
                    }
                } else {
                    0
                };
                Ok(Probe {
                    home,
                    llm_sessions,
                    sqlite3,
                    origin_id,
                    federation,
                })
            })
            .as_ref()
            .map_err(String::clone)
    }

    /// Run a command on the host. Never prompts: a host that needs a
    /// passphrase or an unknown key fails fast and is reported.
    pub(super) fn ssh(&self, argv: &[&str]) -> Result<String> {
        self.run(argv, None)
    }

    /// Run a generated `sh` script, passed on stdin so quoting survives.
    pub(super) fn ssh_script(&self, script: &str) -> Result<String> {
        self.run(&["sh", "-s"], Some(script))
    }

    fn run(&self, argv: &[&str], stdin: Option<&str>) -> Result<String> {
        #[cfg(test)]
        if let Some(scripted) = &self.scripted {
            scripted
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(argv.iter().map(|part| (*part).to_owned()).collect());
            if let Some(script) = stdin {
                scripted
                    .scripts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(script.to_owned());
                if scripted.execute {
                    let output = Command::new("/bin/sh")
                        .args(["-c", script])
                        .env("PATH", "/usr/bin:/bin")
                        .output()
                        .map_err(|e| self.fail(e.to_string()))?;
                    return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
                }
            }
            return scripted
                .replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .expect("unexpected remote command")
                .map_err(|message| self.fail(message));
        }
        let Transport::Ssh { ssh, .. } = &self.config.transport else {
            return Err(self.fail("an HTTP peer is not an ssh destination"));
        };
        let mut command = Command::new("ssh");
        command.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=2",
        ]);
        command.arg("--").arg(ssh);
        command.arg(shell_command(argv.iter().copied()));
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command
            .spawn()
            .map_err(|e| self.fail(format!("cannot run ssh: {e}")))?;
        // A command that dies before reading its script — an unreachable
        // host, a refused connection — closes the pipe, so feeding it fails
        // with a broken pipe. That is not the diagnosis: the command's own
        // status and stderr are, and they are collected below regardless,
        // so a feeding error never replaces what the command actually said.
        if let Some(script) = stdin {
            let mut pipe = child.stdin.take().expect("piped stdin");
            let _ = pipe
                .write_all(script.as_bytes())
                .and_then(|()| pipe.flush());
        }
        let output = child
            .wait_with_output()
            .map_err(|e| self.fail(format!("ssh failed: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first = stderr.lines().find(|line| !line.trim().is_empty());
            let message: String = first
                .unwrap_or("ssh exited non-zero")
                .chars()
                .take(200)
                .collect();
            return Err(self.fail(message));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// The directory a glob is rooted at: everything up to its first wildcard.
fn literal_prefix(glob: &str) -> &str {
    let cut = glob.find(['*', '?', '[']).unwrap_or(glob.len());
    match glob[..cut].rfind('/') {
        Some(slash) => &glob[..slash],
        None => "",
    }
}

/// `find` the newest transcripts of one source, then emit a bounded head of
/// each. One pipeline, so a host with thousands of files still costs one
/// round trip and at most [`REMOTE_FILES_PER_SOURCE`] head reads.
///
/// Each root is resolved to its physical path before `find` walks it, so a
/// home reached through a symlink lists the paths `/proc/<pid>/fd` reports:
/// the owner inventory and the delivery guard join on exactly those. A
/// root that cannot be resolved lists nothing, like one that is missing.
///
/// The physical root is data, not a pattern: its `*`, `?`, `[` and `\` are
/// escaped before it prefixes `find -path`, so a home named `[alice]` lists
/// its own files rather than those of a one-letter directory. Each record
/// also carries the file's logical path — the glob's literal prefix plus the
/// part `find` matched below the root — because the physical path may no
/// longer name the layout (`~/.omp` linked to `store-omp`), and a row's
/// kind is judged by the layout.
pub(super) fn files_script(home: &str, agent: &str, globs: &[&str]) -> String {
    let finds = finds(home, globs, "-type f", |logical| {
        format!("F\\t{agent}\\t%p\\t%T@\\t%s\\t{logical}%P\\n")
    });
    format!(
        "{{ {finds}}} | sort -t\"$(printf '\\t')\" -k4 -rn | head -n {REMOTE_FILES_PER_SOURCE} | \
         while IFS=\"$(printf '\\t')\" read -r tag src path stamp size logical; do \
         printf '%s\\t%s\\t%s\\t%s\\t%s\\t%s\\n' \"$tag\" \"$src\" \"$path\" \"$stamp\" \"$size\" \"$logical\"; \
         printf 'H\\t%s\\t' \"$path\"; \
         head -c {REMOTE_HEAD_BYTES} \"$path\" | base64 | tr -d '\\n'; printf '\\n'; done\n"
    )
}

/// Emit each index file `globs` match whole, as `X\t<agent>\t<path>\t<base64>`,
/// from the same physical roots [`files_script`] walks, so an index joins
/// the transcripts beside it by directory. An index reached through a
/// symlink is read through it, as `OpenClaw::list`'s `fs::read` does: the
/// walk matches the link itself, so it is never silently left out. One over
/// [`REMOTE_INDEX_BYTES`], or one that is not a readable regular file once
/// followed — a dangling link, a link to a directory, an unreadable file —
/// is announced with an empty body rather than shipped: the parser then
/// knows an index exists that it could not read, which is not the same as
/// an index that classifies nothing.
pub(super) fn index_script(home: &str, agent: &str, globs: &[&str]) -> String {
    let finds = finds(home, globs, "\\( -type f -o -type l \\)", |_| {
        format!("{agent}\\t%p\\n")
    });
    format!(
        "{{ {finds}}} | while IFS=\"$(printf '\\t')\" read -r src path; do \
         printf 'X\\t%s\\t%s\\t' \"$src\" \"$path\"; \
         if [ -f \"$path\" ] && size=$(wc -c 2>/dev/null < \"$path\" | tr -d ' ') \
         && [ \"$size\" -le {REMOTE_INDEX_BYTES} ] 2>/dev/null; then \
         base64 2>/dev/null < \"$path\" | tr -d '\\n'; fi; \
         printf '\\n'; done\n"
    )
}

/// One `find` per glob below its physical root, keeping the entries the
/// `kinds` test admits, each printed with the `-printf` format `record`
/// makes of the glob's logical prefix.
fn finds(home: &str, globs: &[&str], kinds: &str, record: impl Fn(&str) -> String) -> String {
    let mut finds = String::new();
    for glob in globs {
        let prefix = literal_prefix(glob);
        let root = format!("{home}/{prefix}");
        let below = if prefix.is_empty() {
            format!("/{glob}")
        } else {
            glob[prefix.len()..].to_owned()
        };
        let logical = if prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", printf_literal(prefix))
        };
        // Writing into a `String` cannot fail.
        let _ = write!(
            finds,
            "if root=$(CDPATH= cd -P -- {} 2>/dev/null && pwd -P); then \
             pattern=$(printf '%s\\n' \"${{root%/}}\" | sed {}); \
             find \"$root\" -path \"$pattern\"{} {kinds} -printf {} 2>/dev/null; fi; ",
            crate::runtime::resume::shell_quote(root.trim_end_matches('/')),
            crate::runtime::resume::shell_quote(FIND_PATTERN_ESCAPE),
            crate::runtime::resume::shell_quote(&below),
            crate::runtime::resume::shell_quote(&record(&logical)),
        );
    }
    finds
}

/// `sed` script that backslash-escapes `find -path`'s pattern
/// metacharacters, turning a physical path into a pattern matching only it.
const FIND_PATTERN_ESCAPE: &str = r"s/[][*?\\]/\\&/g";

/// `text` as literal output of `find -printf`, whose `%` and `\` are escapes.
fn printf_literal(text: &str) -> String {
    text.replace('\\', "\\\\").replace('%', "%%")
}

/// One read-only listing of a remote store, base64'd so a newline in a
/// title cannot break the record framing. `queries` run in order until one
/// succeeds. Buffer each attempt separately: even if a query emits some rows
/// and then fails, its partial JSON must not contaminate the next result.
///
/// A host without the database emits nothing: no data is not a problem.
pub(super) fn sql_script(home: &str, agent: &str, db: &str, queries: &[&str]) -> String {
    let db = crate::runtime::resume::shell_quote(&format!("{home}/{db}"));
    let attempts = queries
        .iter()
        .map(|query| {
            format!(
                "payload=$({SQLITE3} {db} {} 2>/dev/null)",
                crate::runtime::resume::shell_quote(query)
            )
        })
        .collect::<Vec<_>>()
        .join(" || ");
    format!(
        "if [ -e {db} ]; then payload=''; if ! {{ {attempts}; }}; then payload=''; fi; printf 'S\\t{agent}\\t'; printf '%s' \"$payload\" | base64 | tr -d '\\n'; printf '\\n'; fi\n"
    )
}

/// `sqlite3` read-only, as JSON, waiting out a writer's lock briefly rather
/// than failing a scan on a live WAL database.
const SQLITE3: &str = "sqlite3 -readonly -json -cmd '.timeout 2000'";

/// For a source whose store needs `sqlite3` the host lacks: say so only when
/// the store exists. A host the agent never ran on stays silent.
pub(super) fn missing_sqlite3_script(home: &str, agent: &str, db: &str) -> String {
    let db = crate::runtime::resume::shell_quote(&format!("{home}/{db}"));
    format!("if [ -e {db} ]; then printf 'M\\t{agent}\\n'; fi\n")
}

/// One bounded inventory of the host's own live owners, run over SSH on
/// stdin like every other script: `P\t<pid>\t<pane-pid>\t<path>` per open
/// OMP transcript fd, `T\t<session>\t<window>\t<pane>\t<pid>\t<command>\t<path>`
/// per tmux pane. Pure POSIX `sh` plus `tmux`/`awk`/`tr`/`readlink`, so a
/// peer needs no `llm-sessions` binary of any version — which is the point:
/// a shell-only host and an old-binary host are enriched the same way.
///
/// Every failure is silence, never an error: no tmux server, an unreadable
/// `/proc` (not the login user's processes), a busybox without a utility —
/// each degrades to "no owner recorded" without costing the listing.
/// `agent_of`'s exclusions are mirrored so `omp __omp_worker…` helpers and
/// `omp daemon` brokers, which own no session, claim none here either.
/// A pane claim rides the same ancestry walk `pane_for` uses — bounded at
/// 32 hops, each stat line split after the last `)` because a comm may
/// contain one — so a raced or malformed read claims no pane instead of
/// spinning.
const OWNER_INVENTORY_SCRIPT: &str = r#"panes=$(tmux list-panes -a -F '#{session_name}	#{window_index}	#{pane_index}	#{pane_pid}	#{pane_current_command}	#{pane_current_path}' 2>/dev/null) || panes=''
if [ -n "$panes" ]; then printf '%s\n' "$panes" | awk -F'\t' 'NF >= 6 { printf "T\t%s\t%s\t%s\t%s\t%s\t%s", $1, $2, $3, $4, $5, $6; for (i = 7; i <= NF; i++) printf "\t%s", $i; printf "\n" }'; fi
panepids=" $(tmux list-panes -a -F '#{pane_pid}' 2>/dev/null | tr '\n' ' ')"
nl='
'
for d in $(grep -l -a -- omp /proc/[0-9]*/cmdline 2>/dev/null); do
  [ -r "$d" ] || continue
  pid=${d#/proc/}
  pid=${pid%/cmdline}
  # One argument per line, never word-split: an executable path may hold
  # spaces, and an argument merely containing ` daemon ` is no broker.
  args=$(tr '\0' '\n' < "$d" 2>/dev/null) || continue
  [ -n "$args" ] || continue
  case "$nl$args$nl" in *"${nl}__omp_worker"*|*"${nl}daemon${nl}"*) continue ;; esac
  argv0=${args%%"$nl"*}
  argv0=${argv0##*/}
  [ "$argv0" = "omp" ] || continue
  p=$pid
  panepid=0
  hops=0
  while [ "$hops" -lt 32 ]; do
    hops=$((hops + 1))
    case "$panepids" in *" $p "*) panepid=$p; break ;; esac
    line=$(cat "/proc/$p/stat" 2>/dev/null) || break
    rest=${line##*) }
    ppid=${rest#* }
    ppid=${ppid%% *}
    case "$ppid" in ''|*[!0-9]*) break ;; esac
    [ "$ppid" -gt 1 ] || break
    [ "$ppid" -ne "$p" ] || break
    p=$ppid
  done
  for fd in /proc/$pid/fd/*; do
    [ -L "$fd" ] || continue
    target=$(readlink "$fd" 2>/dev/null) || continue
    case "$target" in */.omp/agent/sessions/*) printf 'P\t%s\t%s\t%s\n' "$pid" "$panepid" "$target" ;; esac
  done
done
exit 0"#;

/// Read one session's rows on the host: each named SELECT becomes one
/// `R\t<name>\t<base64 json>` record, so only that session crosses the
/// wire, never the database. A missing database emits nothing.
pub(super) fn open_sql_script(db: &str, queries: &[(&str, String)]) -> String {
    let db = crate::runtime::resume::shell_quote(db);
    let mut script = format!("if [ -e {db} ]; then\n");
    for (name, query) in queries {
        // Writing into a `String` cannot fail.
        let _ = writeln!(
            script,
            "payload=$({SQLITE3} {db} {} 2>/dev/null) || payload=''; printf 'R\\t{name}\\t'; printf '%s' \"$payload\" | base64 | tr -d '\\n'; printf '\\n'",
            crate::runtime::resume::shell_quote(query)
        );
    }
    script.push_str("fi\n");
    script
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn owner_inventory_resolves_a_process_name_containing_a_parenthesis() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join(".omp/agent/sessions/project/session.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(&session, "{}").unwrap();
        let program = dir.path().join("omp) S 9999");
        std::fs::copy("/bin/sleep", &program).unwrap();
        let mut agent = Command::new("/bin/bash")
            .args(["-c", "exec -a omp \"$1\" 60", "agent"])
            .arg(&program)
            .stdin(std::fs::File::open(&session).unwrap())
            .spawn()
            .unwrap();
        let tmux = dir.path().join("tmux");
        std::fs::write(
            &tmux,
            r#"#!/bin/sh
for arg; do :; done
if [ "$arg" = '#{pane_pid}' ]; then
    printf '%s\n' "$TEST_PANE_PID"
else
    printf 'work\t0\t0\t%s\tomp\t/project\n' "$TEST_PANE_PID"
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::fs::read(format!("/proc/{}/comm", agent.id())).unwrap_or_default()
            != b"omp) S 9999\n"
        {
            if std::time::Instant::now() >= deadline {
                let _ = agent.kill();
                let _ = agent.wait();
                panic!("agent did not exec");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let output = Command::new("/bin/sh")
            .args(["-c", OWNER_INVENTORY_SCRIPT])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .env("TEST_PANE_PID", std::process::id().to_string())
            .output()
            .unwrap();
        let pid = agent.id();
        let _ = agent.kill();
        let _ = agent.wait();
        assert!(output.status.success());
        let expected = format!("P\t{pid}\t{}\t{}", std::process::id(), session.display());
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .any(|line| line == expected),
            "the exact open transcript must resolve to its ancestor pane"
        );
    }

    /// A home reached through a symlink lists transcripts by their physical
    /// path, the one `/proc/<pid>/fd` and so the owner inventory report: an
    /// open transcript joins its owner instead of looking idle.
    #[test]
    fn a_symlinked_home_lists_physical_paths_that_join_their_owner() {
        let dir = tempfile::tempdir().unwrap();
        let physical = std::fs::canonicalize(dir.path()).unwrap().join("physical");
        let session = physical.join(".omp/agent/sessions/project/session.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(
            &session,
            "{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/w\"}\n",
        )
        .unwrap();
        let home = dir.path().join("home");
        std::os::unix::fs::symlink(&physical, &home).unwrap();
        let mut agent = Command::new("/bin/bash")
            .args(["-c", "exec -a omp sleep 60"])
            .stdin(std::fs::File::open(&session).unwrap())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !std::fs::read(format!("/proc/{}/cmdline", agent.id()))
            .unwrap_or_default()
            .starts_with(b"omp\0")
        {
            if std::time::Instant::now() >= deadline {
                let _ = agent.kill();
                let _ = agent.wait();
                panic!("agent did not exec");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let script = format!("{}{OWNER_INVENTORY_SCRIPT}", omp_files_script(&home));
        let raw = sh(&script);
        let pid = agent.id();
        let _ = agent.kill();
        let _ = agent.wait();
        let mut rows =
            super::super::parse::parse_shell_listing(&raw, "h", &std::collections::HashMap::new());
        for row in &mut rows {
            row.origin_id = Some("b".into());
        }
        let inventory = super::super::parse::parse_owner_inventory(&raw);
        super::super::parse::apply_owners(&mut rows, &inventory, "b");
        assert_eq!(rows.len(), 1, "{raw}");
        assert_eq!(
            rows[0].locator,
            crate::model::Locator::File { path: session }
        );
        assert_eq!(
            rows[0].liveness,
            crate::model::Liveness::Live { pid },
            "{raw}"
        );
    }

    /// The production OMP listing script for `home`, globs and all, as
    /// shell discovery builds it.
    fn omp_files_script(home: &std::path::Path) -> String {
        use crate::source::Source;
        let layout = crate::source::omp::Omp::new(home).remote_layout();
        files_script(home.to_str().unwrap(), "omp", layout.files)
    }

    /// Run `script` with this machine's `/bin/sh`, as a shell-only host
    /// would, and return what it printed.
    fn sh(script: &str) -> String {
        let output = Command::new("/bin/sh")
            .args(["-c", script])
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Run the production OMP listing script against `home` and parse its
    /// records.
    fn shell_listed_omp(home: &std::path::Path) -> Vec<crate::model::SessionSummary> {
        let raw = sh(&omp_files_script(home));
        super::super::parse::parse_shell_listing(&raw, "h", &std::collections::HashMap::new())
    }

    /// A parent session and one subagent transcript in its artifact
    /// directory, under `sessions`.
    fn omp_parent_and_child(sessions: &std::path::Path) -> (PathBuf, PathBuf) {
        let stem = format!("2026-01-01T00-00-00-000Z_{OMP_PARENT}");
        let parent = sessions.join(format!("w/{stem}.jsonl"));
        let child = sessions.join(format!("w/{stem}/1-Scout.jsonl"));
        std::fs::create_dir_all(child.parent().unwrap()).unwrap();
        std::fs::write(&parent, "{\"type\":\"session\",\"id\":\"parent\"}\n").unwrap();
        std::fs::write(&child, "{\"type\":\"session\",\"id\":\"child\"}\n").unwrap();
        (parent, child)
    }

    const OMP_PARENT: &str = "01a0a4b2-d30e-77da-923c-c1ec4cbdeb61";

    /// `~/.omp` linked to a store directory of another name lists physical
    /// paths that no longer contain `/.omp/agent/sessions/`; the child is
    /// still a subagent of its parent, so it never takes a message itself.
    #[test]
    fn a_relocated_omp_store_keeps_its_children_nested() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let store = base.join("store-omp");
        let (parent, child) = omp_parent_and_child(&store.join("agent/sessions"));
        let home = base.join("home");
        std::fs::create_dir(&home).unwrap();
        std::os::unix::fs::symlink(&store, home.join(".omp")).unwrap();

        let rows = shell_listed_omp(&home);
        let find = |id: &str| {
            rows.iter()
                .find(|row| row.id == id)
                .unwrap_or_else(|| panic!("{id} is listed in {rows:?}"))
        };
        let listed_parent = find("parent");
        assert!(!listed_parent.subagent);
        assert_eq!(
            listed_parent.locator,
            crate::model::Locator::File { path: parent }
        );
        let listed_child = find("child");
        assert!(listed_child.subagent);
        assert_eq!(listed_child.parent.as_deref(), Some(OMP_PARENT));
        assert_eq!(
            listed_child.locator,
            crate::model::Locator::File { path: child }
        );
    }

    /// A home alias resolving to a directory whose name holds `find` pattern
    /// characters (`[alice]` alone would match a one-letter directory, not
    /// itself) lists that directory's own store, not an empty catalog.
    #[test]
    fn a_home_whose_physical_path_holds_glob_characters_is_listed_literally() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let physical = base.join("[alice]*?\\");
        let (parent, child) = omp_parent_and_child(&physical.join(".omp/agent/sessions"));
        let home = base.join("home");
        std::os::unix::fs::symlink(&physical, &home).unwrap();

        let mut listed: Vec<_> = shell_listed_omp(&home)
            .into_iter()
            .map(|row| (row.locator, row.subagent))
            .collect();
        listed.sort_by_key(|(_, subagent)| *subagent);
        assert_eq!(
            listed,
            [
                (crate::model::Locator::File { path: parent }, false),
                (crate::model::Locator::File { path: child }, true),
            ]
        );
    }

    /// argv crosses `/proc` NUL-delimited: an executable whose directory
    /// holds spaces is still `omp`, an argument merely containing ` daemon `
    /// is no broker, and a real `daemon` argument still excludes a helper.
    #[test]
    fn owner_inventory_keeps_argv_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join(".omp/agent/sessions/project/session.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(&session, "{}").unwrap();
        let tools = dir.path().join("agent tools");
        std::fs::create_dir(&tools).unwrap();
        let program = tools.join("omp");
        std::fs::copy("/bin/bash", &program).unwrap();
        let hold = dir.path().join("hold");
        assert!(
            Command::new("mkfifo")
                .arg(&hold)
                .status()
                .unwrap()
                .success()
        );
        // Block in bash's builtin `read` on an open read-write FIFO so no
        // grandchild `sleep` survives `kill` or holds test stdio open.
        let wait_cmd = format!("exec 3<>{hold:?}; read -r _ <&3");
        let spawn = |extra: &str| {
            Command::new(&program)
                .args(["-c", &wait_cmd, "omp", extra])
                .stdin(std::fs::File::open(&session).unwrap())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut agent = spawn("my daemon notes");
        let mut broker = spawn("daemon");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        for pid in [agent.id(), broker.id()] {
            while !std::fs::read(format!("/proc/{pid}/cmdline"))
                .unwrap_or_default()
                .starts_with(program.as_os_str().as_encoded_bytes())
            {
                assert!(std::time::Instant::now() < deadline, "agent did not start");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let output = Command::new("/bin/sh")
            .args(["-c", OWNER_INVENTORY_SCRIPT])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output()
            .unwrap();
        let (agent_pid, broker_pid) = (agent.id(), broker.id());
        for child in [&mut agent, &mut broker] {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let held_by = |pid: u32| {
            stdout.lines().any(|line| {
                line.starts_with(&format!("P\t{pid}\t"))
                    && line.ends_with(&format!("\t{}", session.display()))
            })
        };
        assert!(held_by(agent_pid), "{stdout}");
        assert!(!held_by(broker_pid), "{stdout}");
    }

    #[test]
    fn configured_home_probe_reads_its_marker_not_the_login_account_marker() {
        let login = tempfile::tempdir().unwrap();
        let configured = login.path().join("another namespace with ' spaces");
        let login_origin = crate::federation::ensure_origin(login.path()).unwrap();
        let configured_origin = crate::federation::ensure_origin(&configured).unwrap();
        let host = Host::new(crate::source::remote::HostConfig {
            name: "namespace".into(),
            origin_id: Some(configured_origin.clone()),
            transport: crate::source::remote::Transport::Ssh {
                ssh: "namespace".into(),
                home: Some(configured.clone()),
            },
            sources: Vec::new(),
            mode: crate::source::remote::Mode::Auto,
        });
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(host.probe_script().as_ref())
            .env("HOME", login.path())
            .env("PATH", login.path())
            .env("XDG_CONFIG_HOME", "/wrong/config")
            .env("XDG_STATE_HOME", "/wrong/state")
            .env("XDG_CACHE_HOME", "/wrong/cache")
            .env("XDG_DATA_HOME", "/wrong/data")
            .output()
            .unwrap();
        assert!(output.status.success());
        let raw = String::from_utf8(output.stdout).unwrap();
        assert!(raw.contains(&format!("origin:{configured_origin}")));
        assert!(!raw.contains(&format!("origin:{login_origin}")));
        assert!(
            raw.lines()
                .any(|line| line == format!("home:{}", configured.display()))
        );
    }

    #[test]
    fn shell_command_preserves_json_paths_and_hostile_ids() {
        let words = [
            "/home/o'neil/bin/llm-sessions",
            "federation",
            "show",
            "--id",
            "spaces ' $(false); echo wrong",
            "--route",
            r#"[{"origin_id":"id","name":"a b","ssh":"u@a"}]"#,
            "",
        ];
        let line = shell_command(words);
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("set -- {line}; printf '%s\\0' \"$@\""))
            .output()
            .unwrap();
        assert!(output.status.success());
        let actual: Vec<_> = output
            .stdout
            .split(|byte| *byte == 0)
            .take(words.len())
            .map(|word| std::str::from_utf8(word).unwrap())
            .collect();
        assert_eq!(actual, words);
    }

    #[test]
    fn shell_probe_reads_the_same_provisioned_marker_without_a_binary() {
        let dir = tempfile::tempdir().unwrap();
        let origin = crate::federation::ensure_origin(dir.path()).unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(PROBE_SCRIPT)
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        let raw = String::from_utf8(output.stdout).unwrap();
        assert!(raw.lines().any(|line| line == format!("origin:{origin}")));
        assert!(!raw.contains("llm-sessions:"));
        assert_eq!(crate::federation::read_origin(dir.path()).unwrap(), origin);
    }

    fn ssh_host(name: &str, home: Option<PathBuf>) -> Host {
        Host::new(crate::source::remote::HostConfig {
            name: name.into(),
            origin_id: None,
            transport: Transport::Ssh {
                ssh: name.into(),
                home,
            },
            sources: Vec::new(),
            mode: crate::source::remote::Mode::Auto,
        })
    }

    fn init_output(host: &Host, init: OriginInit, home: &std::path::Path) -> std::process::Output {
        Command::new("/bin/sh")
            .arg("-c")
            .arg(host.init_script(init))
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env_remove("XDG_STATE_HOME")
            .output()
            .unwrap()
    }

    fn run_init(host: &Host, init: OriginInit, home: &std::path::Path) -> String {
        let output = init_output(host, init, home);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let raw = String::from_utf8(output.stdout).unwrap();
        raw.lines()
            .find_map(|line| line.strip_prefix("origin:"))
            .unwrap_or_else(|| panic!("no origin line in {raw}"))
            .to_owned()
    }

    /// Run the init script behind `shims`, shell functions that shadow the
    /// commands it publishes with to stage a concurrent writer or a kill.
    fn shimmed_init(
        host: &Host,
        init: OriginInit,
        home: &std::path::Path,
        shims: &str,
    ) -> std::process::Output {
        Command::new("/bin/sh")
            .args(["-c", &format!("{shims}\n{}", host.init_script(init))])
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env_remove("XDG_STATE_HOME")
            .output()
            .unwrap()
    }

    /// Everything in the marker's directory except the marker itself.
    fn leftovers(dir: &std::path::Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "origin-id")
            .collect()
    }

    #[test]
    fn init_preserves_an_identity_created_after_its_initial_read() {
        let peer = tempfile::tempdir().unwrap();
        let host = ssh_host("worker", None);
        let winner = "00000000-0000-4000-8000-0000000000aa";
        // Pause at directory creation by publishing the competing winner there.
        let script = format!(
            "mkdir() {{ command mkdir \"$@\" || return; if [ \"$1\" = -p ]; then printf '%s\\n' '{winner}' > \"$2/origin-id\"; fi; }}\n{}",
            host.init_script(OriginInit::Create)
        );
        let output = Command::new("/bin/sh")
            .args(["-c", &script])
            .env("HOME", peer.path())
            .env_remove("XDG_STATE_HOME")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(crate::federation::read_origin(peer.path()).unwrap(), winner);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("origin:{winner}")
        );
    }

    /// The race the review reproduced: a competing initializer publishes its
    /// identity after this script's last read, just before it publishes its
    /// own. Without `force`, publication is no-clobber, so the winner stands
    /// whether the marker started missing or (for a repair) malformed — and a
    /// repair that moved the winner aside links it back. A plain init never
    /// publishes over a malformed marker at all, so it has no such race.
    #[test]
    fn init_preserves_an_identity_published_after_its_final_read() {
        let winner = "00000000-0000-4000-8000-0000000000aa";
        for init in [OriginInit::Create, OriginInit::Repair] {
            for initial in [None, Some("not a uuid\n")] {
                if matches!(init, OriginInit::Create) && initial.is_some() {
                    continue;
                }
                let peer = tempfile::tempdir().unwrap();
                let host = ssh_host("worker", None);
                let dir = peer.path().join(".local/state/llm-sessions");
                if let Some(initial) = initial {
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("origin-id"), initial).unwrap();
                }
                // Whichever publisher runs, the winner lands immediately before it.
                let publish_first =
                    format!("printf '%s\\n' '{winner}' > \"$dir/origin-id\"; command \"$@\"");
                let output = shimmed_init(
                    &host,
                    init,
                    peer.path(),
                    &format!(
                        "ln() {{ set -- ln \"$@\"; {publish_first}; }}\nmv() {{ set -- mv \"$@\"; {publish_first}; }}"
                    ),
                );
                assert!(output.status.success(), "{init:?} {initial:?}: {output:?}");
                assert_eq!(
                    std::fs::read_to_string(dir.join("origin-id")).unwrap(),
                    format!("{winner}\n"),
                    "{init:?} {initial:?}"
                );
                assert_eq!(
                    String::from_utf8(output.stdout).unwrap().trim(),
                    format!("origin:{winner}")
                );
                assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
            }
        }
    }

    /// The window lock-free repair has to close: a concurrent initializer
    /// publishes a valid identity after repair read the marker as malformed,
    /// and repair then moves that identity aside. It must put it back and
    /// never publish its own over it.
    #[test]
    fn repair_links_back_a_winner_it_moved_aside() {
        let winner = "00000000-0000-4000-8000-0000000000aa";
        let peer = tempfile::tempdir().unwrap();
        let host = ssh_host("worker", None);
        let dir = peer.path().join(".local/state/llm-sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("origin-id"), "not a uuid\n").unwrap();
        // The winner replaces the malformed marker just before repair's move.
        let shims = format!(
            "mv() {{ rm -f \"$dir/origin-id\"; printf '%s\\n' '{winner}' > \"$dir/winner\"; command ln \"$dir/winner\" \"$dir/origin-id\"; rm -f \"$dir/winner\"; command mv \"$@\"; }}"
        );
        let output = shimmed_init(&host, OriginInit::Repair, peer.path(), &shims);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(crate::federation::read_origin(peer.path()).unwrap(), winner);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("origin:{winner}")
        );
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
    }

    fn reported_origin(output: &[u8]) -> String {
        String::from_utf8_lossy(output)
            .lines()
            .find_map(|line| line.strip_prefix("origin:"))
            .unwrap_or_default()
            .to_owned()
    }

    /// The schedule the review reproduced: repair A has judged the marker
    /// malformed when repair B replaces it and reports its identity; A's
    /// move then follows, and a create-initializer fills the vacancy A
    /// leaves. B's reported identity must not be lost behind everyone's
    /// back: every run reports what persisted.
    #[test]
    fn a_stale_repair_never_displaces_an_identity_a_concurrent_repair_reported() {
        let filler = "00000000-0000-4000-8000-0000000000cc";
        let peer = tempfile::tempdir().unwrap();
        let host = ssh_host("worker", None);
        let dir = peer.path().join(".local/state/llm-sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("origin-id"), "not a uuid\n").unwrap();
        let out = peer.path().join("out");
        std::fs::create_dir(&out).unwrap();
        // Right before A's move, B runs to completion if it can; right
        // before A's first publication, a create-initializer that saw the
        // name vacant fills it.
        let shims = r#"moved= filled=
mv() {
    if [ -z "$moved" ]; then
        moved=yes
        ( sh -c "$B_SCRIPT" > "$OUT/b" 2>&1; echo $? > "$OUT/b.status" ) &
        i=0
        while [ ! -e "$OUT/b.status" ] && [ $i -lt 6 ]; do sleep 0.05; i=$((i + 1)); done
    fi
    command mv "$@"
}
ln() {
    if [ -z "$filled" ]; then
        filled=yes
        printf '%s\n' "$FILLER" > "$OUT/filler"
        command ln "$OUT/filler" "$marker" 2>/dev/null
    fi
    command ln "$@"
}"#;
        let a = Command::new("/bin/sh")
            .args([
                "-c",
                &format!("{shims}\n{}", host.init_script(OriginInit::Repair)),
            ])
            .env("HOME", peer.path())
            .env("PATH", "/usr/bin:/bin")
            .env("OUT", &out)
            .env("FILLER", filler)
            .env("B_SCRIPT", host.init_script(OriginInit::Repair))
            .env_remove("XDG_STATE_HOME")
            .output()
            .unwrap();
        // A's output pipe stays open until B's subshell is done.
        let b_status = std::fs::read_to_string(out.join("b.status")).unwrap();
        let b = std::fs::read(out.join("b")).unwrap();
        let persisted = crate::federation::read_origin(peer.path()).unwrap();
        assert!(a.status.success(), "{a:?}");
        assert_eq!(b_status.trim(), "0", "{}", String::from_utf8_lossy(&b));
        assert_eq!(reported_origin(&a.stdout), persisted, "{a:?}");
        assert_eq!(
            reported_origin(&b),
            persisted,
            "B reported an identity that did not persist: {}",
            String::from_utf8_lossy(&b)
        );
        assert_eq!(persisted, filler);
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
    }

    /// Should a writer outside the protocol fill the name while a repair
    /// holds a valid identity aside, that identity is kept, not deleted,
    /// and the repair fails naming the conflict instead of claiming success.
    #[test]
    fn a_repair_keeps_a_displaced_identity_it_cannot_link_back() {
        let displaced = "00000000-0000-4000-8000-0000000000aa";
        let filler = "00000000-0000-4000-8000-0000000000cc";
        let peer = tempfile::tempdir().unwrap();
        let host = ssh_host("worker", None);
        let dir = peer.path().join(".local/state/llm-sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("origin-id"), "not a uuid\n").unwrap();
        let shims = format!(
            "moved= filled=\nmv() {{ if [ -z \"$moved\" ]; then moved=yes; printf '%s\\n' '{displaced}' > \"$marker\"; fi; command mv \"$@\"; }}\nln() {{ if [ -z \"$filled\" ]; then filled=yes; printf '%s\\n' '{filler}' > \"$marker\"; fi; command ln \"$@\"; }}"
        );
        let output = shimmed_init(&host, OriginInit::Repair, peer.path(), &shims);
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(displaced), "{stderr}");
        assert!(stderr.contains(".conflict"), "{stderr}");
        assert!(reported_origin(&output.stdout).is_empty(), "{output:?}");
        assert_eq!(crate::federation::read_origin(peer.path()).unwrap(), filler);
        let kept = leftovers(&dir);
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].to_string_lossy().ends_with(".conflict"), "{kept:?}");
        assert_eq!(
            std::fs::read_to_string(dir.join(&kept[0])).unwrap(),
            format!("{displaced}\n")
        );
    }

    /// An orphaned identity left aside by a run killed outright is linked
    /// back when the name is vacant, dropped when the marker holds that same
    /// identity, and kept when the marker holds a different one.
    #[test]
    fn sweep_keeps_an_orphaned_identity_that_differs_from_the_marker() {
        let marker_id = "00000000-0000-4000-8000-0000000000aa";
        let orphan = "00000000-0000-4000-8000-0000000000bb";
        let peer = tempfile::tempdir().unwrap();
        let host = ssh_host("worker", None);
        let dir = peer.path().join(".local/state/llm-sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("origin-id"), format!("{marker_id}\n")).unwrap();
        std::fs::write(dir.join("origin-id.init.AAAAAA.old"), format!("{orphan}\n")).unwrap();
        std::fs::write(
            dir.join("origin-id.init.BBBBBB.old"),
            format!("{marker_id}\n"),
        )
        .unwrap();
        let output = init_output(&host, OriginInit::Create, peer.path());
        assert!(output.status.success(), "{output:?}");
        assert_eq!(reported_origin(&output.stdout), marker_id);
        assert!(String::from_utf8_lossy(&output.stderr).contains(orphan));
        assert_eq!(
            leftovers(&dir),
            vec![std::ffi::OsString::from("origin-id.init.AAAAAA.conflict")]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("origin-id.init.AAAAAA.conflict")).unwrap(),
            format!("{orphan}\n")
        );
    }

    /// A repair lock left by a run killed outright is never broken by
    /// guesswork: the next repair waits, then fails naming it.
    #[test]
    fn a_leftover_repair_lock_is_reported_not_broken() {
        let peer = tempfile::tempdir().unwrap();
        let host = ssh_host("worker", None);
        let dir = peer.path().join(".local/state/llm-sessions");
        std::fs::create_dir_all(dir.join("origin-id.lock")).unwrap();
        std::fs::write(dir.join("origin-id"), "not a uuid\n").unwrap();
        let output = shimmed_init(&host, OriginInit::Repair, peer.path(), "sleep() { :; }");
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("origin-id.lock"),
            "{output:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("origin-id")).unwrap(),
            "not a uuid\n"
        );
        assert!(dir.join("origin-id.lock").is_dir());
    }

    /// A repair killed right after moving the marker aside leaves nothing
    /// behind: a malformed marker is simply gone (the next init creates
    /// one), and a valid identity it displaced is linked back.
    #[test]
    fn a_killed_repair_leaves_no_stale_state() {
        let winner = "00000000-0000-4000-8000-0000000000aa";
        for publish in [None, Some(winner)] {
            let peer = tempfile::tempdir().unwrap();
            let host = ssh_host("worker", None);
            let dir = peer.path().join(".local/state/llm-sessions");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("origin-id"), "not a uuid\n").unwrap();
            let publish = publish.map_or_else(String::new, |winner| {
                format!("printf '%s\\n' '{winner}' > \"$dir/origin-id\"; ")
            });
            let shims = format!("mv() {{ {publish}command mv \"$@\"; kill -TERM $$; }}");
            let output = shimmed_init(&host, OriginInit::Repair, peer.path(), &shims);
            assert!(!output.status.success(), "{output:?}");
            assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
            if publish.is_empty() {
                assert!(!dir.join("origin-id").exists());
                let created = run_init(&host, OriginInit::Create, peer.path());
                assert!(crate::federation::valid_origin(&created));
            } else {
                assert_eq!(crate::federation::read_origin(peer.path()).unwrap(), winner);
            }
        }
    }

    /// A run killed outright (SIGKILL, power loss) runs no trap. The next
    /// run links back an identity it left aside instead of generating a new
    /// one, and drops its leftovers; a live run's fresh temporary file stays.
    #[test]
    fn init_recovers_from_a_run_killed_outright() {
        let winner = "00000000-0000-4000-8000-0000000000aa";
        let peer = tempfile::tempdir().unwrap();
        let host = ssh_host("worker", None);
        let dir = peer.path().join(".local/state/llm-sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("origin-id.init.AAAAAA.old"), format!("{winner}\n")).unwrap();
        std::fs::write(dir.join("origin-id.init.BBBBBB.old"), "not a uuid\n").unwrap();
        let killed = dir.join("origin-id.init.CCCCCC");
        std::fs::write(&killed, "00000000-0000-4000-8000-0000000000bb\n").unwrap();
        let days_ago = std::time::SystemTime::now() - std::time::Duration::from_hours(48);
        std::fs::File::options()
            .write(true)
            .open(&killed)
            .unwrap()
            .set_modified(days_ago)
            .unwrap();
        let live = dir.join("origin-id.init.DDDDDD");
        std::fs::write(&live, "").unwrap();

        assert_eq!(run_init(&host, OriginInit::Create, peer.path()), winner);
        assert_eq!(crate::federation::read_origin(peer.path()).unwrap(), winner);
        assert_eq!(leftovers(&dir), vec![live.file_name().unwrap().to_owned()]);
    }

    #[test]
    fn concurrent_initializers_agree_on_one_identity() {
        let host = ssh_host("worker", None);
        // Plain initializers race from a missing marker, repairs from a
        // malformed one.
        for (init, initial) in [
            (OriginInit::Create, None),
            (OriginInit::Repair, None),
            (OriginInit::Repair, Some("not a uuid\n")),
        ] {
            let script = format!(
                "sleep() {{ command sleep 0.02; }}\n{}",
                host.init_script(init)
            );
            for _ in 0..5 {
                let peer = tempfile::tempdir().unwrap();
                let dir = peer.path().join(".local/state/llm-sessions");
                if let Some(initial) = initial {
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("origin-id"), initial).unwrap();
                }
                let children: Vec<_> = (0..8)
                    .map(|_| {
                        Command::new("/bin/sh")
                            .args(["-c", &script])
                            .env("HOME", peer.path())
                            .env("PATH", "/usr/bin:/bin")
                            .env_remove("XDG_STATE_HOME")
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped())
                            .spawn()
                            .unwrap()
                    })
                    .collect();
                let reported: Vec<_> = children
                    .into_iter()
                    .map(|child| child.wait_with_output().unwrap())
                    .collect();
                let persisted = crate::federation::read_origin(peer.path()).unwrap();
                for output in reported {
                    assert!(output.status.success(), "{init:?}: {output:?}");
                    assert_eq!(
                        String::from_utf8(output.stdout).unwrap().trim(),
                        format!("origin:{persisted}"),
                        "{init:?}: every run reports the identity that persisted"
                    );
                }
                assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
            }
        }
    }

    #[test]
    fn init_generates_a_v4_marker_keeps_it_and_replaces_it_only_by_repair_or_force() {
        let peer = tempfile::tempdir().unwrap();
        let host = ssh_host("worker", None);
        let marker = peer.path().join(".local/state/llm-sessions/origin-id");

        let generated = run_init(&host, OriginInit::Create, peer.path());
        assert!(crate::federation::valid_origin(&generated));
        assert_eq!(generated.as_bytes()[14], b'4', "UUID version nibble");
        assert!(matches!(generated.as_bytes()[19], b'8'..=b'b'), "variant");
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), generated);
        let mode = std::fs::metadata(&marker).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);

        // A valid identity is stable: reruns report it, never roll it, and
        // repair leaves it alone too.
        for init in [OriginInit::Create, OriginInit::Repair] {
            assert_eq!(run_init(&host, init, peer.path()), generated);
            for padded in [format!(" {generated} \n"), format!("{generated}\r\n")] {
                std::fs::write(&marker, &padded).unwrap();
                assert_eq!(run_init(&host, init, peer.path()), generated);
                assert_eq!(std::fs::read_to_string(&marker).unwrap(), padded);
            }
        }
        let mut repaired = generated.clone();
        for malformed in [
            format!("{generated}\ntrailing garbage\n"),
            "not a uuid\n".to_owned(),
            String::new(),
        ] {
            // A malformed marker is reported, never replaced unprompted;
            // the error names the remedy.
            std::fs::write(&marker, &malformed).unwrap();
            let output = init_output(&host, OriginInit::Create, peer.path());
            assert!(!output.status.success(), "{malformed:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("--init --repair"),
                "{output:?}"
            );
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), malformed);

            // Repair replaces it with a fresh identity, then keeps that one.
            let fresh = run_init(&host, OriginInit::Repair, peer.path());
            assert!(crate::federation::valid_origin(&fresh));
            assert_ne!(fresh, repaired);
            assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), fresh);
            assert_eq!(run_init(&host, OriginInit::Repair, peer.path()), fresh);
            assert!(leftovers(marker.parent().unwrap()).is_empty());
            repaired = fresh;
        }

        // Force deliberately rekeys a valid identity and a malformed marker
        // alike; the new identity lands in the marker.
        let forced = run_init(&host, OriginInit::Force, peer.path());
        assert!(crate::federation::valid_origin(&forced));
        assert_ne!(forced, repaired);
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), forced);
        std::fs::write(&marker, "not a uuid\n").unwrap();
        let reforced = run_init(&host, OriginInit::Force, peer.path());
        assert!(crate::federation::valid_origin(&reforced));
        assert_ne!(reforced, forced);
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), reforced);
        // And force is not sticky: the rekeyed identity is kept from now on.
        assert_eq!(run_init(&host, OriginInit::Create, peer.path()), reforced);
    }

    #[test]
    fn init_writes_the_configured_home_namespace_not_the_login_one() {
        let login = tempfile::tempdir().unwrap();
        let configured = login.path().join("another namespace with ' spaces");
        let host = ssh_host("namespace", Some(configured.clone()));
        let origin = run_init(&host, OriginInit::Create, login.path());
        assert!(crate::federation::valid_origin(&origin));
        assert_eq!(
            std::fs::read_to_string(configured.join(".local/state/llm-sessions/origin-id"))
                .unwrap()
                .trim(),
            origin
        );
        assert!(
            !login
                .path()
                .join(".local/state/llm-sessions/origin-id")
                .exists()
        );
    }

    #[test]
    fn a_glob_is_rooted_at_its_literal_prefix() {
        assert_eq!(
            literal_prefix(".omp/agent/sessions/*/*.jsonl"),
            ".omp/agent/sessions"
        );
        assert_eq!(
            literal_prefix(".codex/sessions/rollout-*.jsonl"),
            ".codex/sessions"
        );
        assert_eq!(literal_prefix("*.jsonl"), "");
    }

    #[test]
    fn probe_finds_cargo_installed_binary_outside_ssh_path() {
        let dir = tempfile::tempdir().unwrap();
        let cargo_bin = dir.path().join(".cargo/bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let binary = cargo_bin.join("llm-sessions");
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(dir.path().join("empty-path")).unwrap();

        let mut child = Command::new("/bin/sh")
            .arg("-s")
            .env("HOME", dir.path())
            // An llm-sessions on this workstation's PATH (including /usr/bin
            // and /bin) would satisfy the first branch; the fixture is about
            // the cargo fallback, so no directory may resolve it.
            .env("PATH", dir.path().join("empty-path"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(PROBE_SCRIPT.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .any(|line| { line == format!("llm-sessions:{}", binary.display()) })
        );
    }

    #[test]
    fn probe_script_succeeds_without_sqlite3() {
        // A host without sqlite3 used to fail the whole probe: the script's
        // last command short-circuited to a non-zero exit, which ssh
        // propagates, and stderr is empty so the error read as
        // "ssh exited non-zero".
        let dir = tempfile::tempdir().unwrap(); // empty PATH: no sqlite3

        let mut child = Command::new("/bin/sh")
            .arg("-s")
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(PROBE_SCRIPT.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
    }

    #[test]
    fn failed_sql_attempt_does_not_mix_partial_json_with_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let fake_sqlite = dir.path().join("sqlite3");
        std::fs::write(
            &fake_sqlite,
            "#!/bin/sh\ncase \"$*\" in *first*) printf '[{partial'; exit 1;; esac\nprintf '[{\"id\":\"second\"}]'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sqlite, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.path().join("store.db"), "").unwrap();
        let home = dir.path().to_string_lossy().into_owned();
        let script = sql_script(&home, "opencode", "store.db", &["first", "second"]);
        let output = Command::new("sh")
            .arg("-c")
            .arg(script)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    dir.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .output()
            .unwrap();
        assert!(output.status.success());
        let line = String::from_utf8(output.stdout).unwrap();
        let encoded = line.trim_end().split('\t').nth(2).unwrap();
        assert_eq!(
            crate::source::remote::parse::decode_base64(encoded).unwrap(),
            br#"[{"id":"second"}]"#
        );

        let script = sql_script(&home, "opencode", "store.db", &["first"]);
        let output = Command::new("sh")
            .arg("-c")
            .arg(script)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    dir.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "S\topencode\t\n");
    }

    fn run_sh(script: &str, path: Option<&str>) -> String {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        if let Some(path) = path {
            command.env("PATH", path);
        }
        let output = command.output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn an_absent_store_is_silent() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy();
        let missing = missing_sqlite3_script(&home, "copilot", ".copilot/session-store.db");
        assert_eq!(run_sh(&missing, None), "");
        let listing = sql_script(&home, "copilot", ".copilot/session-store.db", &["SELECT 1"]);
        assert_eq!(run_sh(&listing, None), "");

        std::fs::create_dir_all(dir.path().join(".copilot")).unwrap();
        std::fs::write(dir.path().join(".copilot/session-store.db"), "").unwrap();
        assert_eq!(run_sh(&missing, None), "M\tcopilot\n");
    }

    #[test]
    fn open_sql_script_quotes_path_and_query() {
        let script = open_sql_script(
            "/home/o'neil/.copilot/session-store.db",
            &[("session", "SELECT 1 WHERE id = 'x'".into())],
        );
        assert!(
            script.contains("'/home/o'\\''neil/.copilot/session-store.db'"),
            "{script}"
        );
        assert!(script.contains("id = '\\''x'\\''"), "{script}");
        assert!(script.contains("-readonly -json"), "{script}");
        assert!(script.contains("printf 'R\\tsession\\t'"), "{script}");
    }

    #[test]
    fn open_sql_script_frames_each_query() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        std::fs::write(&db, "").unwrap();
        let fake_sqlite = dir.path().join("sqlite3");
        // The query is the last argument; echo it back so quoting is proven.
        std::fs::write(
            &fake_sqlite,
            "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in *fail*) exit 1;; esac\nprintf '[{\"q\":\"%s\"}]' \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sqlite, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = open_sql_script(
            &db.to_string_lossy(),
            &[
                ("session", "SELECT 'it''s'".into()),
                ("turns", "fail".into()),
            ],
        );
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap()
        );
        let raw = run_sh(&script, Some(&path));
        let rows = crate::source::remote::parse::parse_open_rows(&raw);
        assert_eq!(
            rows["session"],
            vec![serde_json::json!({"q": "SELECT 'it''s'"})]
        );
        assert!(rows["turns"].is_empty(), "a failed query is no rows");
    }
}
