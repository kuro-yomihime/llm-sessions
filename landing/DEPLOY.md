# Deploying the landing page

`landing/site/` is the whole site: plain HTML, CSS, fonts, and images. No
build step. Any static host can serve it as the web root.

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

## Cloudflare Pages (about 2 minutes once the account side is chosen)

Dashboard: Workers & Pages → Create → Pages → connect the Git repository,
then:

- Production branch: the branch that carries `landing/`
- Build command: none
- Build output directory: `landing/site`

Or upload directly with Wrangler:

```sh
npx wrangler pages deploy landing/site --project-name llm-sessions
```

Then add the custom domain under the project's Custom domains tab. On a
zone already in the account, Cloudflare creates the DNS record itself.

`site/_headers` is Cloudflare Pages syntax: it serves `llms.txt` as
`text/markdown` and caches fonts for a year. Other hosts ignore it.

## Local preview

```sh
python3 -m http.server 8000 --directory landing/site
```

Paths are root-relative (`/styles.css`), so serve `landing/site` as the web
root, not a subdirectory.

## Regenerating assets

- `site/assets/demo.gif` is a recording of the real TUI (v0.3.0) on
  fictional demo data in a throwaway `$HOME`: tmux `capture-pane -e`
  frames rendered to PNG in the screenshots' palette, assembled with
  ffmpeg. `site/assets/og.png` (1200×630) is cut from one of its frames.
- `site/assets/screenshots/` are copies of `assets/screenshots/` at the
  repository root. Refresh them when those change.
- `site/fonts/` holds JetBrains Mono 400 and 700, subset to Latin plus box
  drawing and the TUI's symbols (SIL OFL 1.1, `site/fonts/OFL.txt`).
