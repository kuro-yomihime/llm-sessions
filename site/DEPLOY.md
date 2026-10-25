# Deploying the landing page

The page is plain static files in `public/`, served by a Cloudflare Worker with
static assets (no Worker script, no build step). Config: `wrangler.jsonc`.

## Preview locally

```sh
cd site
npx wrangler dev          # http://localhost:8787
```

Any static server works too: `python -m http.server -d public`.

## Deploy

```sh
cd site
npx wrangler login        # once per machine
npx wrangler deploy --dry-run   # validates config, uploads nothing
npx wrangler deploy
```

The first deploy creates the Worker `llm-sessions-landing` and serves it at
`https://llm-sessions-landing.<account>.workers.dev`. Re-run `npx wrangler
deploy` after any change in `public/`; only changed files are uploaded.

## Custom domain (the one DNS step)

1. In `wrangler.jsonc`, uncomment the `routes` block and set the hostname
   (default `llm-sessions.wykw.it`).
2. DNS: the `wykw.it` zone must be active in the same Cloudflare account, and
   there must be **no existing DNS record** for the subdomain (delete any
   `llmsessions` A/AAAA/CNAME record first). On the next `npx wrangler deploy`,
   Cloudflare creates the DNS record and TLS certificate for the Custom Domain
   itself; nothing else to add by hand.
3. Optionally set `"workers_dev": false` to retire the workers.dev URL.

If the hostname changes, also update the absolute URLs in
`public/index.html` (`canonical`, `og:url`, `og:image`, `twitter:image`).
