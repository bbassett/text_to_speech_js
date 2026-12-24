A small Rust web app (Axum) that reads text, or the article at a URL, out loud. Speech comes from a
self-hosted [Kokoro](https://github.com/remsky/Kokoro-FastAPI) container and streams to the browser
as it is generated. Users sign in with Clerk.

- `src/main.rs`: the whole server: Clerk session check, `/api/tts-stream` (proxies Kokoro's
  streamed MP3), `/api/url-to-text` (fetch + readability)
- `src/index.html`: the page, plain HTML and JS
- `src/sign-in.html`: Clerk's sign-in and sign-up components

## Getting started

The app needs only a Clerk publishable key: use the development instance's `pk_test_...` from
the Clerk dashboard (API keys). It isn't secret; it is sent to every browser. The server checks
Clerk session tokens against Clerk's public keys, fetched at boot, so it needs no Clerk secret
key, and there are no TTS credentials at all.

```bash
docker run -d --name kokoro -p 8880:8880 ghcr.io/remsky/kokoro-fastapi-cpu:v0.5.0
CLERK_PUBLISHABLE_KEY=pk_test_... cargo run
cargo test
```

Open [http://localhost:3000](http://localhost:3000).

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
