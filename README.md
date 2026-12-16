# [llm-sessions](https://wykwit.pl/projects/llm-sessions)

> Workspace-first explorer for local LLM coding-agent sessions.

Reads every coding agent's history and answers one question: **what happened in _this project_?**

```
$ llm-sessions workspaces
 102  ~/code/web-store         claude omp opencode
  43  ~/code/pricing-service   codex omp opencode
 101  ~/code/llm-usage-monitor codex opencode
```

Run with no arguments to browse workspaces → sessions → transcripts, all
agents merged into one list.

## Screenshots

**Terminal UI** (`llm-sessions`)

![Workspace view: workspaces, sessions with a live subagent tree, transcript](assets/screenshots/overview.png)

**Web dashboard** (`llm-sessions serve --dashboard`)

![Web dashboard: live sessions by status, fleet stats, activity heatmap](assets/screenshots/dashboard.png)

<details>
<summary>More screenshots</summary>

| Timeline view `6`, insert mode `i` | Full-text search `s` |
|---|---|
| ![Timeline of every agent's sessions with an insert-mode prompt](assets/screenshots/timeline-insert.png) | ![Sessions narrowed to body matches for "pricing"](assets/screenshots/search.png) |
| **Fullscreen reader `Ctrl-W o`** | **Help `?`** |
| ![Fullscreen transcript reader](assets/screenshots/reader.png) | ![Help overlay listing every key](assets/screenshots/help.png) |

</details>

## Install

```sh
cargo install llm-sessions   # or `cargo install --path .` from a checkout
```

Requires Rust 1.96+. Linux only (liveness reads `/proc`). Features `serve`
and `http` are on by default; `--no-default-features` builds an SSH-only
CLI/TUI.

## Sources

| Agent | Store |
|---|---|
| OMP | `~/.omp/agent/sessions/<bucket>/*.jsonl` |
| Claude Code | `~/.claude/projects/<dir>/*.jsonl` |
| Codex | `~/.codex/sessions/**/rollout-*.jsonl` + `state_5.sqlite` |
| OpenCode (v1, v2) | `~/.local/share/opencode/opencode.db` |
| Copilot CLI | `~/.copilot/session-store.db` + `session-state/` |
| Kilo | `~/.local/share/kilo/kilo.db` |
| Goose | `~/.local/share/goose/sessions/*.jsonl` + `projects.json` |
| Cursor CLI | `~/.cursor/projects/*/agent-transcripts/**/*.jsonl` |
| Gemini CLI | `~/.gemini/tmp/<hash>/chats/*.json` |
| Antigravity CLI (`agy`) | `~/.gemini/antigravity-cli/` and T3's isolated `antigravity-acp` stores |
| Hermes | `~/.hermes/state.db` |
| OpenClaw | `~/.openclaw/agents/*/sessions/*.jsonl` + `sessions.json` |

Missing agents are skipped; a failing source shows a status-bar warning.
Warnings you have already seen can be silenced (see [Warnings](#warnings)).
Not supported: Cursor GUI, Antigravity GUI, Devin.

`source:agy` reads the CLI 1.5 SQLite summary index and opens individual
`conversations/<uuid>.db` files on demand. The first local workspace URI
identifies the project. Text, tool calls and generic text results are supported;
other step types show metadata only. Missing bodies and legacy `.pb` files
cannot be opened. Gemini CLI history is separate.

Set `LLMS_T3=1` to include configured Antigravity profiles in scans, for example
`LLMS_T3=1 llm-sessions list -q source:agy`. Disabled instances are skipped.
This also includes those profiles in `serve` and `index` when set for those commands.
Profiles use `uuid@sha256` IDs, including parent links, and the T3 instance
ID labels each row. ACP sessions
are browse-only: `agy --conversation` cannot select ACP's application directory.
Shell-only SSH peers can list the native index; install `llm-sessions` on the
peer to read transcripts or discover T3 profiles. Remote agy writes are refused.

## Commands

```sh
llm-sessions                     # interactive explorer
llm-sessions list                # newest 50 sessions (--json, -q '<query>', --template, -0)
llm-sessions workspaces          # project totals, live first
llm-sessions show <id>           # transcript; --thinking --tools, --format md -o out.md
llm-sessions index               # build/update the optional text index
llm-sessions search <words>      # full-text search; list's filters (--source, -q, …)
llm-sessions digest --since 24h  # recent activity by project
llm-sessions top                 # one row per running agent
llm-sessions usage --by workspace --since 7d   # also: model, agent, day
llm-sessions archive <id>        # --undo restores
llm-sessions serve --token <t>   # HTTP/WebSocket API; --allow-insert also takes messages
llm-sessions keys                # scoped API keys: create|revoke|remove (api-keys.json)
llm-sessions hosts               # remote hosts, pinned origins, transports (--json)
llm-sessions sources             # this machine's stores and scan costs (--json)
llm-sessions sources --t3        # T3 Code provider instances (--json)
llm-sessions doctor              # diagnostics (--json)
llm-sessions warnings            # silenced warnings; silence|unsilence <text>
llm-sessions completions bash
llm-sessions man
```

`sources --t3` lists configured T3 Code instances and their enabled state
from `$T3CODE_HOME/userdata/settings.json` (default `~/.t3/userdata/settings.json`).
It reports existing Antigravity ACP directories separately for each profile.
Discovery does not run providers, import conversations or change the normal scan.

`--read-only` blocks every write: archiving, indexing, host edits, origin init,
bookmarks, sending messages, tmux focus.

## Keys

| Key | Action |
|---|---|
| `j` `k` `↓` `↑`, `PgDn` `PgUp`, `g` `G` | move, page, top/bottom |
| `Enter` / `Esc` | open / back; `Enter` on a delegating tool call opens the subagent |
| `→` `l` / `←` `h`, `Tab` | focus pane right / left |
| `]` `[` / `1`…`6` | cycle / jump to views: workspace, agent, branch, fleet, host, timeline |
| `/` `s` `x` `Ctrl-R` | filter / search / clear / rescan |
| `f` | follow the session live |
| `J` | jump tmux focus to the selected live session |
| `z a` `z c` `z o` / `z M` `z R` | fold one session's subagents / all |
| `a` `e` | toggle archived / only live |
| `Space` `v` `V` / `d` `u` | select one / visible / group; archive / restore |
| `t` `o` `c` | unfold thinking / tool output / changed files |
| `y y` `y A` `y r` `y i` `y p` | copy reply / transcript / resume command / id / file path |
| `Ctrl-W o` `F11` | fullscreen reader |
| `r` | quit, printing the resume command (paste it; don't use `$(…)`) |
| `i` | insert: send one message to the selected session |
| `m` `'` `` ` `` | set / jump to bookmarks |
| `?` `F1` | help |
| `q` / `Q` `Ctrl-C` | back / quit |

Copying needs `wl-copy`, `xclip`, `xsel`, `pbcopy`, or `clip.exe`.

`i` sends one message without leaving the TUI. The selected session binds its
harness family; that harness selects a working transport for its own instance
on every write (30 min overall timeout). One writer per conversation:

- **OMP**: idle sessions use `omp --print --resume`. Running sessions receive
  a literal paste followed by Enter in their owning tmux pane; no attach or
  focus change. The session must be matched exactly, not merely inferred from
  the working directory, and its process must be the pane's foreground job
  itself, not a process running inside it. Shell/tool foregrounds and panes
  without bracketed paste support are refused.
- **OpenClaw**: a configured instance delivers over gateway WebSocket, HTTP
  agent turns, or explicitly enabled co-located CLI. Without one,
  `openclaw agent --session-id <id>` hands the turn to the running Gateway,
  which owns every session, so idle and live sessions both take messages.
  A subagent (a `sessions.json` entry under a `:subagent:` key) is refused.
  SSH discovery reads that index beside the transcripts; over SSH, every
  transcript beside an index that cannot be read is refused too.
- **Hermes**: configured API instances prefer Runs admission, then synchronous
  chat only when Runs is unsupported and session continuity is advertised.
  Without an API binding, the existing idle-only CLI path remains; attached
  native sessions are refused (use `J`).
- **OpenCode**: sends via the live client's loopback server, else `opencode run --session <id>`.
- **Antigravity CLI**: local, idle native conversations only. Resume uses
  `agy --conversation`; insertion adds `--disable-slash-commands` and a single
  `--print` argument. An open conversation database identifies a live session;
  cwd alone cannot distinguish profiles. Any detected agy process blocks
  headless insertion because a session can remain in memory without an open file.

SSH sessions work too, including SSH-only multi-hop routes. No remote
`llm-sessions` binary is required for sending. Discovery retains the exact OMP
process and tmux pane; sending rechecks their ownership directly over SSH,
then pastes and submits. Idle sessions invoke the agent's own CLI remotely.
The target's pinned origin is checked before delivery. SSH uses existing
noninteractive authentication; it will not prompt for a password. Federation
HTTP routes remain read-only; a separately configured agent gateway can deliver
to that remote session. Subagents and `--read-only` are refused.

Before a remote idle send, both the workspace and recorded working directory
are checked for a competing agent, and the session file and every transcript
under its subagent directory for a process holding one open, compared by
physical path; a path that cannot be resolved is refused. Rows with neither a
session file nor a directory to check are refused. A parent's live badge
inherited from a subagent does not authorize pane delivery to the parent.
Refusal reasons appear on the TUI status line.

For tmux delivery, leave OMP at its normal input prompt with an empty composer:
insertion cannot detect dialogs and does not erase an existing draft. Delivery
reports submission, not completion of the model's response.

Configure exact `(origin_id, source, session_id)` bindings in
`$XDG_CONFIG_HOME/llm-sessions/harnesses.json`. Credentials stay in named
environment variables, not session metadata. See
[remote insert protocols and configuration](docs/REMOTE_INSERT.md) for payloads,
availability probes, pairing, session-context limitations, and fallback rules.
Authentication/policy refusals and uncertain submissions never trigger another
transport or harness.

## Liveness

| | Meaning |
|---|---|
| `●` | exact: a process holds the session file open |
| `○` | inferred: matching agent with cwd inside the workspace |
| `·` | written recently, nothing attached |
| ` ` | stale |

## Query language

One grammar across `/`, `s`, `list -q`, and the API:

```
source:omp  agent:codex  ws:dstm  branch:feat/x  model:glm  host:nx-1
id:01a0  after:7d  before:today  cost:>1
live:yes  archived:only  body:naming  bare words = free text
```

`body:` needs `llm-sessions index`. Unknown keys, unreadable or empty values,
and unterminated quotes become free text; the API reports each one in
`warnings`. `today` and `yesterday` start at UTC midnight (the API's `tz=`
moves that).

Parser property tests cover warning emission, empty and malformed queries,
unknown fields, duplicate filters, and Unicode values. Run them with
`cargo test --lib catalog::query::tests`; generated cases use a fixed seed
for reproducible failures.

## Remote hosts

Configure in `$XDG_CONFIG_HOME/llm-sessions/hosts.json`, or via
`llm-sessions hosts add|remove|refresh`:

```json
{ "hosts": [
  { "name": "nx-1", "ssh": "nx-1.example.net", "sources": ["hermes"] },
  { "name": "worker", "url": "https://worker.example.net", "token_env": "WORKER_TOKEN" }
] }
```

- Remote sessions appear beside local ones (`--host`, `host:`, view `5`).
- SSH uses `BatchMode=yes`; passphrase-protected keys fail fast.
- HTTP peers (`url` + `token_env`) support listing and transcripts, not
  resume, agent delivery, or `top`. Insert requires a separate agent-gateway
  binding as above. Set `SSL_CERT_FILE` for a private CA.
- Peers running `llm-sessions` also expose their own hosts (up to 8 hops).
  Older or missing binaries fall back to a shell script that lists local stores.

**Identity.** Each machine has a UUID at
`$XDG_STATE_HOME/llm-sessions/origin-id`, created on first run
(`llm-sessions origin --init` to do it explicitly). Sessions reached by several
routes are merged by `(origin, source, id)`. Peers are pinned by UUID:
`hosts add` enrolls unpinned hosts automatically. Updates preserve existing
pins: an identity mismatch rejects the update without changing `hosts.json`.
`hosts refresh` probes only the saved destination. To accept a different
destination with a different identity, explicitly remove and re-add the host.
A failed probe still saves the host settings, retaining any existing pin;
otherwise the host remains unpinned. The output distinguishes these states
and preserves the specific failure's repair instructions. Run
`llm-sessions hosts refresh <name>` (or `--all`) to enroll or deliberately
re-pin later. Keep the origin-id file across
upgrades; give cloned machines a new one. A peer whose own `llm-sessions`
predates identity never created its marker: `llm-sessions hosts refresh --init
<name>` creates it on the peer over ssh — no upgrade needed — then enrolls it
(`--force` replaces any existing marker, rekeying the peer). HTTP peers manage
their own marker.
Initialization publishes complete markers atomically and preserves a concurrent
initializer's valid identity. Surrounding whitespace is accepted; extra
non-whitespace content makes a marker malformed, which `--init` reports and
leaves alone. `--init --repair` replaces only a malformed marker: it never
overwrites a valid identity, even one a concurrent initializer publishes
mid-run. Repairs and `--force` serialize on `origin-id.lock` beside the
marker; one killed outright leaves that lock behind, and the next repair names
it for removal. Should another writer fill the marker while a repair holds a
valid identity aside, that identity is kept as `origin-id.init.*.conflict` and
the repair fails rather than report a mismatched identity.

Use `show <id> --origin <uuid> --source <agent>` if IDs collide.

## Warnings

Silence a warning you have seen and chose to ignore by pasting it, with or
without the `llm-sessions: ` prefix:

```sh
llm-sessions warnings silence 'ar-2: federation protocol unavailable: cannot query local-only processes'
llm-sessions warnings            # list entries (--json)
llm-sessions warnings unsilence 'ar-2: federation protocol unavailable: cannot query local-only processes'
```

Entries live in `$XDG_CONFIG_HOME/llm-sessions/warnings.json` and can be
edited by hand:

```json
{ "silenced": ["ar-2: federation protocol unavailable"] }
```

- An entry hides every warning that **contains** it, so a shorter entry
  covers more (`ar-2: ` silences everything about `ar-2`).
- Applies to stderr warnings, the TUI status bar and help list (picked up on
  the next rescan), and `serve`'s log. Lines explaining a command's own
  result (an empty `body:` search, `hosts add` rewriting a broken
  `hosts.json`) always print.
- `doctor`, `federation` output, and the API's `warnings`/`failures` still
  report everything.

## Serve

```sh
# Shared root token:
LLMS_TOKEN=$(openssl rand -hex 32) llm-sessions serve --bind 0.0.0.0:8787
curl -H "Authorization: Bearer $LLMS_TOKEN" 'http://host:8787/v1/sessions?q=live:yes'

# Or scoped read-only API keys (plaintext printed once; only SHA-256 hash stored):
llm-sessions keys create grok-digest --scope sessions:metadata,sessions:read,stats:read --expires 30d
llm-sessions serve
llm-sessions keys revoke <id>    # takes effect immediately without restarting serve
```

| Route (`GET` unless noted) | Scope | Returns |
|---|---|---|
| `/v1/healthz` | none | version and host; `insert` says whether messages are accepted |
| `/v1/whoami` | any auth | authenticated caller `auth`, `id`, `name`, `scopes`, and `expiresAt` |
| `/v1/hosts` | `sessions:metadata` | the labels `host:` can name: `local` (with its hostname, `local: true`), then peers (`local: false`, even one named `local`) |
| `/v1/sessions?q=<query>&limit=N&tz=+02:00` | `sessions:metadata` (`body:` also needs `sessions:read`) | `list --json` rows plus `status`, running first then newest (`title` is `null` and excluded from bare-word search unless `sessions:read` is also held); `warnings` for filters that cannot match as written; `tz` is the UTC offset calendar words use (default UTC; send `+` as `%2B`) |
| `/v1/sessions/<id>` | `sessions:metadata` | one row (`title` is `null` without `sessions:read`) |
| `/v1/sessions/<id>/transcript` | `sessions:read` | `show <id> --json` plus `redacted` (`false`; reserved for a future redaction pass) |
| `/v1/stats?since=&tz=` | `stats:read` | aggregate session counts, liveness, and usage (`totals`, `byAgent`, `byDay`; `byWorkspace` is included when the key also holds `sessions:metadata`) |
| `/v1/stream` | `sessions:metadata` | WebSocket snapshots on change, ping every 20 s |
| `/v1/federation/*` | server `--token` | peer discovery for other `llm-sessions` instances |
| `POST /v1/sessions/<id>/messages` | server `--token` | `--allow-insert` only: `{"message": "…"}` sends one message as `i` does; `202` with a delivery record |
| `/v1/deliveries`, `/v1/deliveries/<id>` | server `--token` | `--allow-insert` only: every sent message, newest first, with `state` `pending`, `delivered` or `failed` |

`/v1/stats` filters sessions by last update (`since`, inclusive). `byDay`
assigns **all** reported usage for each session to its last update date
(UTC unless `tz` sets a fixed offset, e.g. `tz=%2B02:00`). A session that
started before `since` can contribute its entire history. This is **not
daily spend**. The response describes this as `attribution.since` and
`attribution.byDay` = `sessionUpdated`, `attribution.usage` = `wholeSession`.

In totals and each breakdown, `priced` counts sessions reporting usage,
including zero; `usageUnavailable` counts those without it. `usage` sums
only reported values. If `priced` is zero, the zero totals are not a
measurement. Stats use snapshot metadata only, never transcripts.

- Read-only by default: no writes, no resume.
- `--allow-insert` adds the one write above; it needs `--token` and is
  refused under `--read-only`. The message goes to a local session's own
  agent CLI, or is typed into its exact-owner OMP tmux pane — never a
  configured gateway harness or SSH. The TUI's rules (one writer per
  conversation, subagents refused) are proven at request time against
  `/proc` and a fresh listing of the store, by physical path and wherever
  that listing finds the transcript now (a bucket renamed since the scan
  included). Nothing is resumed, and the answer is `409`, when:
  - a process holds the session's transcript — opened since the last scan,
    or held beside the conversation that process is listed with (it is
    never typed to either);
  - a process holds a transcript of one of its subagents — one spawned
    since the scan, one `--source`/`-q` hides, or any file beneath its
    subagent directory that no listing shows yet (a header still being
    written, a subagent's own subagent);
  - `/proc` or the store cannot show who holds it.
- A delivery turns `delivered` only after the server has published a scan
  begun after the agent exited, so the transcript read next contains the
  agent's answer; until then it stays `pending`. A second message to a
  session whose delivery is still pending gets `409`.
- Token (≥16 chars) or an active scoped API key required. `--no-auth` works on loopback only.
  Under `--no-auth`, `/v1/stream` accepts only same-origin browser connections,
  regardless of `--cors-origin`. Clients without an `Origin` header still work.
- Scoped keys (`llm-sessions keys`) are read-only by construction: they are
  checked per-request (`401` missing/invalid/revoked/expired, `403` wrong scope)
  and never reach `--allow-insert` or `/v1/federation/*`. HTTP revocation takes
  effect immediately; open `/v1/stream` connections re-verify the authenticated
  key digest and required scopes on each snapshot push and periodic 20 s ping.
- Every matched authenticated API route (including `401` denials on those
  routes) is appended as JSONL to `$XDG_STATE_HOME/llm-sessions/api-audit.jsonl`
  (public `/v1/healthz`, `/`, CORS preflights, and unmatched 404s are excluded;
  paths are truncated to 256 bytes, logs rotate at 10 MiB, and writes are
  best-effort under overload with dropped counts logged to stderr; override with
  `--audit-log <path>`; skipped under `--read-only`).
- No TLS: put a reverse proxy in front when off loopback (binding a non-loopback address prints a startup warning).
- `--cors-origin <url>` allows a browser page on another origin.
- `--source` / `-q` restrict what is published.
- `--federate` also publishes sessions from configured remote hosts.

`status` is `running`, `idle`, `waiting`, `failed`, or `done`, guessed from
liveness and the transcript tail.

## Design notes

- **No index for browsing.** A full scan takes ~80 ms; the TUI rescans every 2 s.
- **Workspaces roll up** to their repository; worktrees map to the main one.
- **Subagents and forks are trees** nested under their parent.
- **Agent stores are read-only.** Only archiving writes, natively where the
  agent supports it, otherwise to an overlay db. Credential files are never opened.
- **Unknown records survive** as folded raw JSON; a session always opens.

## Storage

| Path | What |
|---|---|
| `$XDG_STATE_HOME/llm-sessions/overlay.db` | archive state for agents without it |
| `$XDG_CACHE_HOME/llm-sessions/index.db` | search index; safe to delete (~690 MB per 5 GB of text) |
| `$XDG_STATE_HOME/llm-sessions/origin-id` | machine UUID; keep it |
| `$XDG_CONFIG_HOME/llm-sessions/api-keys.json` | hashed scoped API keys (`0600`) |
| `$XDG_STATE_HOME/llm-sessions/api-audit.jsonl` | local HTTP API audit log (`0600`) |

## Development

Source lives in `src/{catalog,source,storage,runtime,output,tui,cli,serve}`.
CI runs fmt, pedantic clippy, rustdoc, tests, and `cargo audit`.

## License

MIT
