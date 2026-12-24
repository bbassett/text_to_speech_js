A small Rust web app (Axum) that reads text, or the article at a URL, out loud. Speech comes from a
self-hosted [Kokoro](https://github.com/remsky/Kokoro-FastAPI) container and streams to the browser
as it is generated. Users sign in with Clerk.

- `src/main.rs`: the whole server: Clerk session check, `/api/tts-stream` (proxies Kokoro's
  streamed MP3), `/api/url-to-text` (fetch + readability)
- `src/limits.rs`: each user's daily audio limit, and the backoffice API that changes it
- `src/index.html`: the page, plain HTML and JS
- `src/sign-in.html`: Clerk's sign-in and sign-up components
- `src/admin.html`: the backoffice page

## Getting started

The app needs only a Clerk publishable key: use the development instance's `pk_test_...` from
the Clerk dashboard (API keys). It isn't secret; it is sent to every browser. The server checks
Clerk session tokens against Clerk's public keys, fetched at boot. There are no TTS credentials at all.

```bash
docker run -d --name kokoro -p 8880:8880 ghcr.io/remsky/kokoro-fastapi-cpu:v0.5.0
CLERK_PUBLISHABLE_KEY=pk_test_... cargo run
cargo test
```

Open [http://localhost:3000](http://localhost:3000).

## Daily limits and the backoffice

Each user can generate 30 minutes of audio a day, counted from the MP3 itself. Days start at midnight
UTC. A text that looks too long for what's left is refused, and a clip that reaches the limit anyway
stops there. Each user can generate one clip at a time.

`/admin` lists users and changes their limits. It needs two variables:

- `CLERK_SECRET_KEY`: `sk_...` from the Clerk dashboard. **This one is secret.** Limits and usage are
  kept in each user's private metadata in Clerk.
- `ADMIN_EMAIL`: whoever is signed in with this address, verified, can open `/admin`. Everyone else
  gets a 404.

Without them the app still runs and everyone gets 30 minutes, but the backoffice is off and restarting
the server forgets the day's usage. In production they go in `voicewhip.env` on the server.

## Deploying

The app runs on the VPS in the Caddy + Docker Compose stack from the `hosted/vps` Ansible repo:
the `voicewhip` and `kokoro` services in `stack/compose.yml`, and the `voicewhip.com` block in
`stack/Caddyfile`. Caddy terminates HTTPS and gets the certificate itself. The site sits behind
Cloudflare (SSL mode Full (strict)).

Pushes to `main` build the image to `ghcr.io/bbassett/text_to_speech_js:latest`, then the deploy
job joins the WireGuard VPN and runs `docker compose pull voicewhip && docker compose up -d voicewhip`
on the server (`.github/workflows/deploy.yml`). The GHCR package must be public so the server can
pull it without logging in.

Kokoro needs about 2 GB of RAM and generates roughly 2x faster than real time on 4 CPU cores,
shared between all users.

`/api/url-to-text` only fetches from public internet addresses. Private, loopback, link-local and
similar ones are refused, including when a name resolves to one or a page redirects to one.

The deploy job needs these secrets in the GitHub repo's `production` environment:
`WG_CONFIG` (WireGuard config for the `github-ci` peer in the playbook) and `SSH_PRIVATE_KEY`.

## Roadmap

- payments
- usage stats
- publish to RSS
- data history
- data delete
