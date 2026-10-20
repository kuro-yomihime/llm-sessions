# How coding agents store their session history

Yesterday's debugging session used Claude Code. Today's implementation used Codex, with another task running in OMP. Now you need the command that exposed the bug. Git records the resulting changes, not the conversation, failed commands, tool output, or discarded approach. Those live in three unrelated private stores.

Reading them is not simply a matter of finding the right JSON file. A database may index a transcript stored elsewhere. One tool execution may occupy one block, two messages, or a trajectory event. A parent relationship may represent delegation—or continuation after compression.

The following is a tour of the **11 sources implemented by llm-sessions**, grounded in its [adapter registry][registry] and linked implementations at revision `5ebec06`. These are supported storage layouts, not promises about every release of each agent. Several adapters cover multiple generations. Paths below use default locations; OpenCode, Kilo, and Goose respect `XDG_DATA_HOME` locally.

## 1. OMP: JSONL with sibling subagent artifacts

OMP's adapter reads `~/.omp/agent/sessions/<bucket>/<timestamp>_<uuid>.jsonl`. The bucket name is a lossy encoding of a directory; the `session` record's `cwd` supplies the recorded path. An optional fixed-width title slot can precede that header, so assuming the first physical line is the header fails.

Synthetic, abbreviated OMP records:

```jsonl
{"type":"session","id":"demo","cwd":"/work/parser","timestamp":"2026-10-01T10:00:00Z"}
{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"src/lib.rs"}}]}}
{"type":"message","message":{"role":"toolResult","toolName":"read","isError":false,"content":"fn main() {}"}}
```

A sibling directory named after the transcript stem holds child JSONL files. Children can exist before the parent's transcript reaches disk. The adapter creates an explicitly synthetic pending-parent view in that case; it does not recover the missing conversation. Compaction summaries become system turns, while routine state changes are skipped. Thinking and tool results remain distinct from prose. [Implementation][omp]

## 2. Claude Code: JSONL whose useful metadata moves

Claude Code uses `~/.claude/projects/<flattened-directory>/*.jsonl`. Listing reads a bounded head for `sessionId`, `cwd`, timestamps, and `gitBranch`, then scans a bounded tail for later `ai-title` records. A title is therefore not necessarily startup metadata. File modification time determines the list's update time; a detached `HEAD` is not presented as a branch name.

Conversation records wrap `message.content`. Blocks include `thinking`, `tool_use`, and `tool_result`; a user envelope containing only tool results is normalized to a tool turn rather than shown as a human request. The last finite `cost-state.totalCostUSD` is attached once, not summed as repeated charges.

Missing `cwd` can trigger a lossy directory-name fallback. Also, this adapter scans immediate project JSONL files, not nested subagent stores: support for Claude history should not be mistaken for complete hierarchy reconstruction. [Implementation][claude]

## 3. Codex: SQLite discovery, rollout bodies

Codex combines `~/.codex/state_5.sqlite` with `~/.codex/sessions/**/rollout-*.jsonl`. The `threads` table supplies metadata and `rollout_path`; the body still comes from the rollout. Recursive file discovery covers unindexed and older flat layouts, deduplicating indexed session IDs. A header can contain extensive instructions, so its first-line reader allows up to 1 MiB rather than assuming a tiny header.

Synthetic, abbreviated rollout records:

```jsonl
{"type":"session_meta","payload":{"id":"demo","cwd":"/work/parser"}}
{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":\"pwd\"}"}}
```

The parser accepts modern `response_item` envelopes and older naked items. It skips mirrored dialogue in `event_msg`, avoiding duplicate conversation text, but extracts final token totals from those events. Reasoning summaries are readable; encrypted reasoning without a summary becomes a label, not decrypted text. A database row without a rollout path can be listed but is not openable by this file-only reader. [Implementation][codex]

## 4. OpenCode: two schemas in one SQLite file

OpenCode's `~/.local/share/opencode/opencode.db` can contain v1 `session`, `message`, and `part` tables alongside v2 `session_v2` and `session_message` tables. V1 joins messages to separately stored JSON parts; v2 reads typed records in per-session `seq` order, with assistant content inline.

The migration trap is duplicate IDs across generations. Listing selects the newer `time_updated`, preferring v2 on ties. Opening also checks that a competing v2 row actually has message records before abandoning v1. A metadata migration alone must not turn a populated history into an empty transcript.

Tool parts contain both invocation input and completion state, so one part can yield a call and result. `parent_id` supplies hierarchy; native `time_archived` supplies archive state. V2 snapshots also produce changed-file information. The same database filename does not imply the same schema. [Shared reader][opencode] · [V2 decoder][opencode-v2]

## 5. GitHub Copilot CLI: turns plus trajectory events

Copilot CLI's adapter lists `sessions` from `~/.copilot/session-store.db`. If a row lacks `cwd`, it consults `~/.copilot/session-state/<id>/workspace.yaml`. Opening reads `turns` and `forge_trajectory_events`, rather than treating the session row as a transcript blob.

Each turn contributes user and assistant text. Trajectory events are grouped by `turn_index` and appended to the corresponding assistant turn; unmatched events survive separately. An event becomes a call named by its `event_type`, preserving command and event fields. Output or an exit code produces a result, with nonzero exit codes marking failure.

This reconstruction is not a global tool-call-ID graph, nor does every event necessarily represent a shell command. The adapter extracts no parent hierarchy, dedicated thinking blocks, or native archive state. Those are reader boundaries, not assertions about everything Copilot might persist. [Implementation][copilot]

## 6. Kilo: SQLite, or a scattered legacy JSON tree

Kilo uses `~/.local/share/kilo/kilo.db` when that file exists. Otherwise the adapter reads `kilo/storage/session/<project>/<session>.json`, then messages under `storage/message/<session-id>/` and parts under `storage/part/<message-id>/`.

The SQLite reader shares OpenCode's schema machinery, including accommodation for missing optional accounting columns. The legacy tree instead needs file joins and timestamp sorting. Session metadata carries `directory`, `parentID`, and creation/update/archive times; tool parts carry input and terminal status, and `reasoning` parts become thinking.

Two pitfalls matter for recovery. An existing database suppresses legacy discovery even if the database is empty or unreadable. Legacy JSON reads are capped at 64 KiB per file, so oversized records can lose decodable content. Archive timestamps are readable in legacy metadata, but native archive writes are supported only for the database path. [Implementation][kilo]

## 7. Goose: JSONL with an incomplete project side index

Goose's adapter reads `~/.local/share/goose/sessions/*.jsonl`. Header fields include `working_dir`, `description`, and token counts. When `working_dir` is absent, `projects.json` can map a project's `last_session_id` to its path. That is not a complete session-to-project catalog: older sessions need not be represented.

Timestamp types differ even within this format. The header's `created` is parsed as a string containing Unix seconds; message `created` values are numeric. File mtime supplies the update time.

Content supports `toolCall`, including a wrapped `value` shape, and both direct `toolResult` and older nested `toolResponse` forms. Results become separate tool turns, with recorded error status preserved. There is no dedicated thinking decoder or parent extraction here. Treating every content block as text would erase the execution structure this adapter does understand. [Implementation][goose]

## 8. Cursor CLI: transcripts, not GUI or ACP metadata

Cursor CLI transcripts live below `~/.cursor/projects/*/agent-transcripts/`, in flat or nested JSONL files. Records use a top-level `role` and nested `message.content[]`. The adapter handles text, thinking, tool-use, and tool-result blocks in recorded order. Nested directories do not themselves establish parent-child relationships.

Workspace identity preferably comes from `repo.json.folder`, a local `file://` URI. Percent decoding must preserve literal `+`; form-style decoding would corrupt valid paths. A present but invalid metadata file does not authorize guessing from the project directory name.

**ACP is not a twelfth store here.** Agent Client Protocol describes client-agent integration, not a universal persistence schema. This reader excludes Cursor's `acp-sessions/*/meta.json` because it has workspace metadata but no conversation body. It also excludes Cursor GUI's opaque database bodies. These exclusions do not mean GUI or ACP conversations cannot be stored elsewhere. [Implementation and exclusions][cursor]

## 9. Gemini CLI: one JSON document per chat

Gemini CLI uses `~/.gemini/tmp/<project-hash>/chats/*.json`. Unlike JSONL sources, each file is a session object containing a `messages` array. Listing extracts metadata from a bounded prefix before that array; opening parses the complete document. `startTime` supplies creation time, while valid `lastUpdated` takes precedence over filesystem mtime.

Message types `gemini` and `model` become assistant turns. `thoughts[].description` becomes thinking. Each `toolCalls[]` entry contributes a call from `name` and `args`; a recorded result creates a separate tool turn. Only status `error` marks that result as failed.

The project hash is not decoded into a workspace path by this adapter. It also does not extract model, usage, or parent relationships. Adjacent aggregate `logs.json` files are excluded from ordinary session discovery: a log containing several session IDs is not interchangeable with one chat document. [Implementation][gemini]

## 10. Hermes: the stored history exceeds the active conversation

Hermes's `~/.hermes/state.db` reader targets the inspected schema documented as version 22. Sessions carry `cwd`, branch, model, parent identity, archive state, and accounting. Timestamps use fractional Unix seconds.

Opening selects messages with `active = 1 AND compacted = 0`, ordered by ID. Pre-compaction messages may still exist in SQLite without appearing in the current conversation. Exporting every row would therefore answer a different question from showing the active transcript.

The parser prefers `reasoning_content`, falling back to `reasoning`. It accepts nested function-call and flat tool-call shapes, but the source explicitly marks those shapes unverified against the inspected store, which contained no tool rows. Session-level usage totals are attached once to the last assistant turn. Finally, a parent relationship can represent compression continuation, not necessarily a delegated worker. [Implementation][hermes]

## 11. OpenClaw: legacy JSONL and a database active branch

OpenClaw's legacy layout is `~/.openclaw/agents/<agent>/sessions/<id>.jsonl`, indexed by `sessions.json`; an older flat `~/.openclaw/sessions/` is also read. Synthetic message example:

```jsonl
{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Check the parser boundary."},{"type":"text","text":"The final record is incomplete."}]}}
```

The adapter also supports `agents/<agent>/agent/openclaw-agent.sqlite`, using `session_nodes`, `session_windows`, and `transcript_events`. A session key can roll to a new session ID on reset. Opening prefers `session_transcript_active_events` order, falling back to all events in sequence when that active path is empty. Both generations use the same message decoder.

Database IDs win over duplicate JSONL copies. Legacy discovery ignores telemetry and renamed retired copies. Database parent keys resolve through the parent's current session ID; `:subagent:` in a session key identifies child sessions. Workspace metadata and token totals must not be blindly copied from a key's current window to its older windows. [Implementation][openclaw]

## Comparison: where the reconstruction work lives

| Source | Primary storage | Main reconstruction hazard |
|---|---|---|
| OMP | JSONL + sibling child files | Parent transcript may not yet exist |
| Claude Code | JSONL | Titles and costs arrive later |
| Codex | SQLite index + rollout files | Mirrored events can duplicate dialogue |
| OpenCode | SQLite, v1 and v2 | Same ID in competing generations |
| Copilot CLI | SQLite turns + events | Events need turn association |
| Kilo | SQLite or legacy JSON tree | Database existence chooses the store |
| Goose | JSONL + project metadata | Project index covers only last sessions |
| Cursor CLI | JSONL + repository metadata | GUI/ACP metadata is not a readable body |
| Gemini CLI | Whole-session JSON | Hash directory supplies no decoded cwd |
| Hermes | SQLite | Stored messages include inactive history |
| OpenClaw | JSONL or per-agent SQLite | Session keys, windows, and active branches differ |

## Why a normalizer matters

The shared [source interface][source] separates cheap listing from opening one full transcript. The [domain model][model] then represents roles and typed blocks: prose, thinking, calls, results, files, images, patches, and unknown raw JSON. Unknown records can remain visible instead of making a format change silently erase evidence. This is a reading model, not a lossless converter or a promise that one agent can resume another's history.

Time and identity need explicit handling. Adapters distinguish RFC3339, epoch seconds, milliseconds, and sometimes inferred epoch units. Human display uses a captured local offset. Flattened directory names are not reversible: `/tmp/a-b` and `/tmp/a/b` can collide. Recorded paths are stronger evidence than decoded guesses. [Time helpers][time] · [Workspace handling][workspace]

“Live” is also evidence, not a stored boolean. Linux `/proc` can establish an exact match when a process holds a session file open—measured for OMP. Holding a shared SQLite database cannot identify one conversation. Otherwise the liveness layer infers a match from agent, workspace, and recency; recent writes alone form a weaker category. [Liveness implementation][live]

Reading live databases adds another tradeoff: the read-only SQLite helper retries with `immutable=1` if normal access fails. That ignores the WAL and may omit uncheckpointed changes. [SQLite access][sqlite]

A common [query grammar][query] makes the normalized metadata useful: `ws:parser after:7d source:codex` filters one source; omit `source:` to span tools. `body:` requires the text index. Normalization does not imply sanitization: the OpenClaw and Cursor adapters deliberately avoid credential/cache files, but that does not establish that transcript content is safe to publish.

## Keep the evidence, expose the differences

The useful abstraction is not “all agents write chat logs.” It is a stable way to ask about conversations while retaining uncertainty about paths, missing bodies, active branches, and process ownership.

To inspect locally, install with `cargo install llm-sessions`, then run `llm-sessions --read-only workspaces` or `llm-sessions --read-only list`. The [source repository](https://gitlab.com/wykwit/llm-sessions) and [crate](https://crates.io/crates/llm-sessions) document the current commands. Check the adapter before treating a private store as a durable interchange format.

[registry]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/model.rs#L48-60
[omp]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/omp.rs
[claude]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/claude.rs
[codex]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/codex.rs
[opencode]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/opencode_schema.rs
[opencode-v2]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/opencode_v2.rs
[copilot]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/copilot.rs
[kilo]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/kilo.rs
[goose]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/goose.rs
[cursor]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/cursor.rs
[gemini]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/gemini.rs
[hermes]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/hermes.rs
[openclaw]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/openclaw.rs
[source]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/mod.rs#L28-48
[model]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/model.rs#L492-627
[time]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/source/mod.rs#L259-289
[workspace]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/catalog/workspace.rs#L1-38
[live]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/runtime/live.rs#L179-277
[sqlite]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/storage/sqlite.rs#L14-31
[query]: https://gitlab.com/wykwit/llm-sessions/-/blob/5ebec06/src/catalog/query.rs#L95-183
