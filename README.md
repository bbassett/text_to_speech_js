A small Rust web app (Axum) that reads text, or the article at a URL, out loud. Speech comes from a
self-hosted [Kokoro](https://github.com/remsky/Kokoro-FastAPI) container and streams to the browser
as it is generated. Users sign in with Clerk.

- `src/main.rs`: the whole server: Clerk session check, `/api/tts-stream` (proxies Kokoro's
  streamed MP3), `/api/url-to-text` (fetch + readability), `/up` healthcheck
- `src/index.html`: the page, plain HTML and JS
- `src/sign-in.html`: Clerk's sign-in and sign-up components

## Secrets

App secrets live in [Infisical](https://infisical.com) (Cloud US), project `voicewhip`, in `dev`
(local) and `prod` (deploys) environments:

```
NEXT_PUBLIC_CLERK_PUBLISHABLE_KEY   # Clerk dashboard -> API keys (old name kept; not actually secret)
CERTIFICATE_PEM                     # prod only: Cloudflare Origin Certificate for voicewhip.com
PRIVATE_KEY_PEM                     # prod only
```

The server verifies Clerk session tokens against Clerk's public keys, which it fetches at boot,
so it needs no Clerk secret key. There are no TTS credentials at all.

One-time local setup:

```bash
brew install infisical/get-cli/infisical
infisical login
```

## Getting started

```bash
docker run -d --name kokoro -p 8880:8880 ghcr.io/remsky/kokoro-fastapi-cpu:v0.5.0
infisical run --env=dev -- sh -c 'CLERK_PUBLISHABLE_KEY=$NEXT_PUBLIC_CLERK_PUBLISHABLE_KEY cargo run'
cargo test
```

Open [http://localhost:3000](http://localhost:3000).

## Deploying

Pushes to `main` build an image to GHCR and deploy it to the server with
[Kamal](https://kamal-deploy.org) (`.github/workflows/deploy.yml`, `config/deploy.yml`). Kokoro runs
as a Kamal accessory next to the app; the workflow boots it on the first deploy. It needs about 2 GB
of RAM and generates roughly 2x faster than real time on 4 CPU cores, shared between all users.
The site is served at https://voicewhip.com behind Cloudflare.

The workflow needs these on the GitHub repo:

- Secrets: `WG_CONFIG` (WireGuard config to reach the server), `SSH_PRIVATE_KEY`
- Variables: `INFISICAL_IDENTITY_ID`, `INFISICAL_PROJECT_SLUG`
- A `production` environment

## Roadmap

- payments
- usage stats
- publish to RSS
- data history
- data delete
