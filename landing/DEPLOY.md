# Deploying the landing page

`landing/site/` is the whole site: plain HTML, CSS, fonts, and images. No
build step. It is deployed as a Cloudflare Worker with static assets
(`landing/wrangler.jsonc`, no Worker script); any static host can also serve
it as the web root.

Release copy currently targets v0.5.0, matching `Cargo.toml`. Keep the
visible release and JSON-LD `softwareVersion` in `site/index.html` aligned
when updating it. Historical demo media is labeled separately below and
in the page's demo caption; it does not claim to show the current release.

## Domain: pending

The candidate is `llm-sessions.wykw.it` (the existing Cloudflare account,
same path as the calman deployment). A dedicated domain is still an option.
The absolute URL appears in these files; replace it if the domain changes:

- `site/index.html`: `<link rel="canonical">`, `og:url`, `og:image`,
  `twitter:image`, JSON-LD `url`
- `site/robots.txt`: `Sitemap:` line
- `site/sitemap.xml`: both `<loc>` entries
- `site/llms.txt`: the Homepage link
- `wrangler.jsonc`: the commented-out `routes` pattern

## Cloudflare Worker (static assets)

```sh
cd landing
npx wrangler login              # once per machine
npx wrangler deploy --dry-run   # validates config, uploads nothing
npx wrangler deploy
```

The first deploy creates the Worker `llm-sessions-landing` at
`https://llm-sessions-landing.<account>.workers.dev`. Re-run
`npx wrangler deploy` after any change in `site/`; only changed files are
uploaded.

Custom domain, once the hostname is approved:

1. In `wrangler.jsonc`, uncomment the `routes` block and set the hostname.
2. The zone must be active in the same Cloudflare account, with **no
   existing DNS record** for the subdomain. On the next deploy Cloudflare
   creates the DNS record and TLS certificate for the Custom Domain itself.
3. Optionally set `"workers_dev": false` to retire the workers.dev URL.

`site/_headers` uses Cloudflare's static-assets syntax: it serves `llms.txt`
as `text/markdown` and caches fonts for a year. Other hosts ignore it.

## Local preview

```sh
python3 -m http.server 8000 --directory landing/site
# or, with the Worker runtime: cd landing && npx wrangler dev
```

Paths are root-relative (`/styles.css`), so serve `landing/site` as the web
root, not a subdirectory.

## Regenerating assets

- `site/assets/demo.gif` is a recording of the real TUI (v0.3.0) on
  fictional demo data in a throwaway `$HOME`: tmux `capture-pane -e`
  frames rendered to PNG in the screenshots' palette, assembled with
  ffmpeg. `site/assets/og.png` (1200×630) is cut from one of its frames;
  `site/assets/demo-still.png` is its first frame, shown when the demo is
  paused or the reader prefers reduced motion. Regenerate both with the GIF.
- `site/assets/screenshots/` are copies of `assets/screenshots/` at the
  repository root. Refresh them when those change.
- `site/fonts/` holds JetBrains Mono 400 and 700, subset to Latin plus box
  drawing and the TUI's symbols (SIL OFL 1.1, `site/fonts/OFL.txt`).
- `site/assets/apps/` are copies of the
  [llm-sessions-app](https://gitlab.com/wykwit/llm-sessions-app) screenshots
  `docs/screenshots/main.png` (`voice.png`) and `provider-editor.png`
  (`provider.png`). The apps pane copy follows that repository's README.
