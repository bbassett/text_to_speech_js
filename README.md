A small Rust web app (Axum) that reads text, or the article at a URL, out loud. Speech comes from a
self-hosted [Kokoro](https://github.com/remsky/Kokoro-FastAPI) container and streams to the browser
as it is generated. Users sign in with Clerk.

- `src/main.rs`: the whole server: Clerk session check, `/api/tts-stream` (proxies Kokoro's
  streamed MP3), `/api/url-to-text` (fetch + readability), `/up` healthcheck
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

Pushes to `main` build an image to GHCR and deploy it to the server with
[Kamal](https://kamal-deploy.org) (`.github/workflows/deploy.yml`, `config/deploy.yml`). Kokoro runs
as a Kamal accessory next to the app; the workflow boots it on the first deploy. It needs about 2 GB
of RAM and generates roughly 2x faster than real time on 4 CPU cores, shared between all users.
The site is served at https://voicewhip.com behind Cloudflare.

The deploy job needs these in the GitHub repo's `production` environment:

- Secrets: `WG_CONFIG` (WireGuard config to reach the server), `SSH_PRIVATE_KEY`,
  `CERTIFICATE_PEM` and `PRIVATE_KEY_PEM` (Cloudflare Origin Certificate for voicewhip.com)
- Variables: `CLERK_PUBLISHABLE_KEY` (the production `pk_live_...` key)

## Roadmap

- payments
- usage stats
- publish to RSS
- data history
- data delete
