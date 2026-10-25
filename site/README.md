# site/ — llm-sessions landing page

Static page: `public/index.html` + `public/style.css`, no JS, no build step.
Deployment: `wrangler.jsonc`, see `DEPLOY.md`.

## Claims and where they come from

Every product claim on the page is taken from the repo's `README.md` (R) or
`CONTEXT.md` (C); the Apps section from the app repo's `README.md` (A,
https://gitlab.com/wykwit/llm-sessions-app). Section names below are the headings in those files.

| Page claim | Source |
|---|---|
| Reads agents' existing on-disk history; "what happened in this project?" | R intro |
| Claude Code, Codex, OpenCode "and eight more" = 11 agents; the exact list; Cursor GUI, Antigravity, Devin not supported; missing agents skipped | R *Sources* |
| Store paths shown in the pain section (Claude Code, Codex, OpenCode, Gemini CLI) | R *Sources* table, verbatim |
| All agents merged into one list; browse workspaces → sessions → transcripts | R intro |
| Grouped by repository; worktrees roll up to the main repo | R *Design notes*; C *Workspace* |
| Subagents and forks nest under their parent as trees | R *Design notes* |
| `llm-sessions workspaces` sample output | R intro, verbatim |
| Filter as you type (`/`), local full-text index (`index`, `search`), one query grammar over agent/branch/model/date/cost/live | R *Commands*, *Keys*, *Query language*; C *Index*, *Query* |
| Copy resume command (`y r`), quit printing it (`r`), copy reply (`y y`), send one message (`i`) | R *Keys* |
| Export as Markdown: `show <id> --format md -o out.md` | R *Commands* |
| Live markers ● exact / ○ inferred / · recent and their meanings | R *Liveness*; C *Fleet / liveness* |
| Live projects listed first (`workspaces`: "live first") | R *Commands* |
| Follow live (`f`), list running agents (`top`), jump tmux focus (`J`) | R *Commands*, *Keys* |
| Remote machines over SSH, or HTTP to another llm-sessions; sessions appear beside local ones | R *Remote hosts* |
| Token-protected web dashboard, live sessions by status (`serve --dashboard`) | R *Screenshots* caption, *Serve* (token required) |
| Agent stores read-only; only archive state is written, natively or in an overlay db; credential files never opened | R *Design notes*; C *Overlay* |
| `--read-only` blocks archiving, indexing, host edits, bookmarks, sending messages, tmux focus | R *Commands* (paragraph under the block) |
| HTTP API is GET routes plus one WebSocket; no writes, no resume | R *Serve*; C *Serve* |
| Unknown records shown as raw JSON; a session always opens | R *Design notes*; C *Transcript* |
| Vim-style keys, tmux integration, JSON output and templates | R *Keys*, *Commands* (`--json`, `--template`) |
| Install `cargo install llm-sessions`; Rust 1.96+; Linux only because liveness reads `/proc`; `--no-default-features` drops the HTTP server | R *Install* |
| MIT license | R *License*, `LICENSE` |
| Repo URL `gitlab.com/wykwit/llm-sessions` | `Cargo.toml` `repository` |
| Apps: voice client for llm-sessions; ask about the fleet out loud; model answers by calling the `serve` API as tools and speaks back | A intro |
| Android app plus Linux desktop CLI over the same JVM core; desktop: typed questions, mic, global push-to-talk | A intro; A *Features* (Desktop CLI) |
| Read-only: reports on agents, does not control them | A intro |
| Any OpenAI-compatible provider; the listed examples; Gemini key only needed when something runs on Gemini | A *Features* (Custom inference providers) |
| Barge-in, screen-off foreground service, follow sessions with spoken status changes | A *Features* (Hands-free use, Ten fleet tools) |
| Example questions (live sessions, what one is doing, cost) | A *Features* (fleet tools: live status, session details, usage); illustrative phrasing |
| `LLMS_TOKEN=… llm-sessions serve --bind 0.0.0.0:8787`; needs v0.4.0+; Android 8.0+ | A *Build and run*, *Requirements* |
| `app-voice.png`, `app-provider.png` | A `docs/screenshots/main.png`, `provider-editor.png`, copied |

Not claimed anywhere: user counts, benchmarks, pricing, other platforms, or
agents outside the *Sources* table. The scan time (~80 ms) from *Design notes*
is deliberately left off the page because it depends on the machine.

Narrative copy ("Last Tuesday an agent tracked down that rounding bug…") is an
illustrative scenario, matching the sample transcript in `search.png`.

## Assets

- `public/assets/overview.png`, `search.png`: copies of
  `assets/screenshots/`. `dashboard.webp`: `dashboard.png` re-encoded (smaller).
  `og.png`: `overview.png` cropped to 1200×630. All show sample data and are
  captioned as such.
- Fonts: IBM Plex Sans 400/600 and IBM Plex Mono 400, latin subset, from
  `@fontsource`, self-hosted; SIL Open Font License 1.1 in `public/assets/fonts/OFL.txt`.
- Absolute URLs (`canonical`, `og:*`, `twitter:image`) assume
  `https://llm-sessions.wykw.it/`; change them if the hostname changes.
