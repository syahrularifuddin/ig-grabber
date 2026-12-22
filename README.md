# IG Grabber

[![CI & Deploy](https://github.com/syahrularifuddin/ig-grabber/actions/workflows/deploy.yml/badge.svg)](https://github.com/syahrularifuddin/ig-grabber/actions/workflows/deploy.yml)
[![Rust](https://img.shields.io/badge/Rust-1.98%2B-DEA584?logo=rust&logoColor=black)](https://www.rust-lang.org)
[![Node.js](https://img.shields.io/badge/Node.js-18.18%2B-339933?logo=nodedotjs&logoColor=white)](https://nodejs.org)
[![Next.js](https://img.shields.io/badge/Next.js-TypeScript-000000?logo=nextdotjs&logoColor=white)](https://nextjs.org)
[![Docker](https://img.shields.io/badge/Docker-GHCR-2496ED?logo=docker&logoColor=white)](https://ghcr.io/syahrularifuddin/ig-grabber)

A full-stack web app to download publicly available Instagram media:

- **Reels & videos**
- **Photos** (including every item of a carousel)
- **Reel thumbnails**
- **Profile pictures** (HD when available)
- **Stories** (no login needed — resolved through the SaveClip engine below)
- **Story highlights** — the album tray for any public profile, and every album by ID with
  all its items (no login needed — both come from Instagram's logged-out pages)
- **Not following back** — accounts a user follows that don't follow them back (requires a
  session; the target must be public or followed by the session account). Instagram
  reshuffles these lists on every page, so each list is walked several times and merged;
  a ~400-follower account takes about 2 minutes. To protect the session account, one
  lookup runs at a time, each stops after 5 minutes, and the next must wait 3 minutes.
  The lookup is off until you set `LOOKUP_TOKEN` (any long random string) in the
  backend's `.env`; enter the same value in the tab's token field
- **Unfollowers** — two ways, both with **no session at all**:
  - *Watch* — the backend checks each watched username's public follower count every 6
    hours through Instagram's logged-out profile page and records every drop (when it
    was detected and what the count went from/to). Adding/stopping watches is gated by
    the same `LOOKUP_TOKEN`
  - *Named comparison* — upload Instagram's own "Download your information" export
    (the zip, JSON format) and the app compares it against previous uploads: the
    usernames that vanished are your unfollowers, plus new followers, who doesn't
    follow back, and who you unfollowed — with names, straight from the export
    Unfollowers are not knowable anonymously — Instagram serves no follower lists
    without a session — so names only come from the export comparison

```
ig/
├── backend/    Rust (axum + wreq) API server
└── frontend/   Next.js (TypeScript) web UI
```

## How it works

Instagram fingerprints HTTP clients (TLS/HTTP2), so plain scrapers get challenge pages. The
backend uses [`wreq`](https://crates.io/crates/wreq) — an HTTP client that reproduces a real
browser's TLS/HTTP2 fingerprint — and tries multiple extraction strategies per request
(private JSON API → GraphQL → embed page → og: meta tags). Media is proxied through the
backend (`/download`) so the browser downloads files without CORS problems.

**Primary engine: [SaveClip](https://saveclip.app/en8/) (formerly SaveInsta).** Posts and
stories are resolved by SaveClip's infrastructure, so no Instagram session of ours is
needed and no request from this server reaches Instagram for them. The backend mints the
per-page-load `k_token`/`k_exp` pair from their tool page, fetches a short-lived clearance
token from their `userverify` endpoint, POSTs the link to their search API, and decodes the
real CDN URLs out of the JWT-wrapped download links — all paced to stay clear of their
per-IP limits. Highlight trays and albums skip SaveClip: the logged-out Instagram profile
page embeds the tray (`lox_highlights_connection`) and the highlight page embeds the full
reel, so both work anonymously (SaveClip stays as an album fallback). The built-in `wreq`
extractors remain as a further fallback. Caveats of the SaveClip engine: no captions or
author metadata on posts; Instagram caps the logged-out tray at the ten albums it shows
logged-out (a session pages further); and SaveClip may change or withdraw the tool at any
time — if it goes away, set `IG_SESSIONID` to restore the built-in path.

## Quickstart

**Backend** (Rust 1.98+ via [rustup](https://rustup.rs); macOS builds BoringSSL, needs cmake):

```bash
cd backend
cp .env.example .env   # optional: set PORT / IG_SESSIONID once
cargo run              # listens on http://localhost:8080
```

**Frontend** (Node 18.18+):

```bash
cd frontend
npm install
npm run dev          # http://localhost:3000 (proxies /api and /download to :8080)
```

Then open http://localhost:3000, paste a reel/photo/profile/story URL or username, and hit
**Fetch**. Pasting any supported URL auto-routes to the right tab. The header shows your
session status (`/api/session`).

## Configuration

| Variable       | Where     | Purpose                                                        |
| -------------- | --------- | -------------------------------------------------------------- |
| `PORT`         | backend   | Port the API listens on (default `8080`)                       |
| `IG_SESSIONID` | backend   | Instagram `sessionid` cookie — optional; a fallback extractor, private accounts, the non-followers lookup, and paging past ten highlight albums |
| `LOOKUP_TOKEN` | backend   | Shared secret for "Not Following Back" and the Unfollowers watchlist + export uploads; unset = features off |
| `UNFOLLOWERS_FILE` | backend | Where the unfollower watchlist is stored (default `unfollowers.json`) |
| `EXPORTS_FILE` | backend    | Where the export-comparison snapshots are stored (default `unfollowers-exports.json`) |
| `BACKEND_URL`  | frontend  | Where the Next.js proxy forwards API calls (default `:8080`)   |

The backend reads a local `backend/.env` file (see `.env.example`) — set variables once and
`cargo run` just works. Real environment variables take precedence.

### Optional: a session as fallback (use a burner account)

With the SaveClip engine active, no Instagram session is needed for posts, stories, or
highlights. Set one only if you want the built-in extractors to keep working when
SaveClip is down, to page past the first ten highlight albums on public profiles, or for
**private accounts** (which require the configured session to follow them). If you do,
use a **throwaway account — never your personal one**: automated traffic can get an
account suspended, and a burner contains that blast radius.

1. Create a disposable Instagram account and log in with it in your browser. Skip the
   profile setup, and never use it for likes, follows or comments.
2. DevTools (F12) → Application → Cookies → `https://www.instagram.com` → copy the
   `sessionid` value.
3. Click the session chip in the UI and paste it (validated + saved live) — or put it in
   `backend/.env`:
   ```
   IG_SESSIONID=your_burner_value_here
   ```
4. The chip should turn green — "session active". If it goes red, the account/cookie is
   dead; make another burner, don't retry the old one in a loop.

The backend spaces out authenticated calls (~1.2s apart) and never follows, likes or
posts — but treat the burner as disposable either way. The cookie is a session token, not
credentials: it stays in your local `.env` and is sent only to Instagram.
A `sessionid` can also be supplied per-request via the `x-session-id` header, and private
accounts require the configured session to follow them.

### Session expiry & renewal (only relevant with a session configured)

The cookie eventually expires (typically weeks to months; immediately on password change or
"log out of all sessions"), and Instagram sometimes silently *rolls* the value. The app
handles both:

- **Auto-renewal**: when Instagram rolls the cookie on any authenticated response, the
  backend adopts the new value and rewrites `.env` — nothing to do.
- **In-app renewal**: if the chip turns red ("session expired"), click it, paste a fresh
  `sessionid` from your logged-in browser, and it's validated, swapped in live, and
  persisted — no restart, no terminal.

## Deployment

Push to `main` (PR merge or direct push) deploys. GitHub Actions runs the CI checks
first, builds the backend and frontend images, pushes them to GHCR (tagged `latest` +
git SHA), then SSHes to the VPS and runs `docker compose pull && up -d`. Failing checks
block the deploy; back-to-back merges queue instead of racing.

The app has **no public ports** of its own. It joins the shared `edge` Docker network of
the VPS that already serves [halosyahrul.com](https://halosyahrul.com), whose Caddy
terminates TLS and routes **https://ig.halosyahrul.com**:

- `/api/*` and `/download` → `ig-api:8080`
- everything else → `ig-web:3000`

One-time VPS setup (the halosyahrul.com stack must already be running there):

```bash
sudo mkdir -p /opt/ig && sudo chown "$USER" /opt/ig
cp deploy/.env.example /opt/ig/.env
sudo chown 65534:65534 /opt/ig/.env   # backend (uid 65534) rewrites it on session renewal
sudo mkdir -p /opt/ig/unfollowers     # unfollower watch history lives here
sudo chown 65534:65534 /opt/ig/unfollowers
# deploy-only SSH key: put its public half in ~/.ssh/authorized_keys
```

Add repo **secrets** (`Settings → Secrets → Actions`): `VPS_HOST`, `VPS_USER`,
`VPS_SSH_KEY`. Optional: `VPS_PORT` (default 22), `VPS_TARGET_PATH` (default `/opt/ig`).

Add the DNS record `ig.halosyahrul.com A <VPS_IP>` (Caddy gets the Let's Encrypt cert
automatically), and the `ig.{$DOMAIN}` block to halosyahrul.com's `deploy/Caddyfile`
(that repo owns the edge) — that block is what points the subdomain at
`ig-api`/`ig-web`. Then `git push` ships.

Rollback: `docker images | grep ig-grabber` to find the previous SHA tag, then
`docker tag <old> ghcr.io/syahrularifuddin/ig-grabber/backend:latest && docker compose up -d ig-api`.

## API

| Endpoint                          | Description                                    |
| --------------------------------- | ---------------------------------------------- |
| `GET /api/profile/{username}`     | Profile info + profile picture URLs            |
| `GET /api/post/{shortcode}`       | Post/reel media items (photo, video, carousel) |
| `GET /api/stories/{username}`     | Active stories (`auth_configured` flag)        |
| `GET /api/highlights/{username}`  | Highlight albums (`auth_configured` flag)      |
| `GET /api/highlights/id/{id}`     | Media items of one highlight album             |
| `GET /api/session`                | Whether the session cookie is configured+valid |
| `POST /api/session`               | Renew the cookie live (`{"sessionid": "…"}`)   |
| `GET /api/unfollowers`            | Watched usernames + their follower-drop history |
| `POST /api/unfollowers`           | Start watching (`{"username": "…"}`, token-gated) |
| `DELETE /api/unfollowers/{username}` | Stop watching (token-gated)                 |
| `GET /api/unfollowers/export`     | Export snapshots + named diff of the last two |
| `POST /api/unfollowers/export?filename=…` | Upload an IG data-export zip/json; `filename` is required (used only for error messages) (token-gated) |
| `GET /download?url=…&filename=…`  | Streams a CDN URL as a file attachment         |
| `GET /health`                     | Liveness check                                 |

All `/download` requests are restricted to Instagram CDN hosts (`*.cdninstagram.com`,
`*.fbcdn.net`) as an SSRF guard.

## Notes & limitations

- **Personal use only.** Downloading content you don't own may violate Instagram's Terms of
  Service and creators' copyright — get permission before reusing anything.
- Extraction depends on Instagram's unauthenticated endpoints; they change without notice and
  some networks/IPs get rate-limited. The UI surfaces those errors verbatim.
- Posts and stories resolve through the SaveClip engine, which paces calls to stay clear
  of its per-IP limits and retries its anti-bot challenge once. It offers no captions or
  author metadata, and it can be withdrawn at any time. Highlight trays and albums come
  from Instagram's logged-out pages instead; the tray is capped at the ten albums
  Instagram shows logged-out. `IG_SESSIONID` restores the built-in extractors and pages
  the full tray.
- Highlight downloads are covered by the same personal-use/copyright caveat.

## License

MIT. See [LICENSE](LICENSE).
