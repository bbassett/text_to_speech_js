use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::Engine;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, jwk::JwkSet};
use serde::Deserialize;
use serde_json::json;
use std::{error::Error, sync::Arc, time::Duration};

type BoxError = Box<dyn Error + Send + Sync>;

struct App {
    http: reqwest::Client,
    kokoro_url: String,
    index_html: String,
    sign_in_html: String,
    /// Clerk's signing keys, by key id
    keys: Vec<(Option<String>, DecodingKey)>,
}

type Shared = State<Arc<App>>;

const MAX_TEXT_BYTES: usize = 1 << 20;
const MAX_PAGE_BYTES: usize = 5 << 20;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let pk = std::env::var("CLERK_PUBLISHABLE_KEY")?;
    let fapi = frontend_api(&pk).ok_or("CLERK_PUBLISHABLE_KEY is not a Clerk publishable key")?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()?;

    // ponytail: keys are fetched once at boot; restart the app if Clerk ever rotates them
    let jwks: JwkSet = http
        .get(format!("https://{fapi}/.well-known/jwks.json"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let keys = jwks
        .keys
        .iter()
        .map(|k| Ok((k.common.key_id.clone(), DecodingKey::from_jwk(k)?)))
        .collect::<Result<_, jsonwebtoken::errors::Error>>()?;

    let app = Arc::new(App {
        http,
        kokoro_url: std::env::var("KOKORO_URL").unwrap_or("http://localhost:8880".into()),
        index_html: include_str!("index.html").replace("{{PK}}", &pk),
        sign_in_html: include_str!("sign-in.html").replace("{{PK}}", &pk),
        keys,
    });

    let protected = Router::new()
        .route("/", get(|State(app): Shared| async move { Html(app.index_html.clone()) }))
        .route("/api/tts-stream", post(tts))
        .route("/api/url-to-text", post(url_to_text))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_auth));

    let sign_in = get(|State(app): Shared| async move { Html(app.sign_in_html.clone()) });
    let router = Router::new()
        .route("/sign-in", sign_in.clone())
        .route("/sign-up", sign_in)
        .route("/up", get(|| async { "OK" })) // Kamal healthcheck
        .merge(protected)
        .with_state(app);

    let port = std::env::var("PORT").unwrap_or("3000".into());
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    println!("listening on :{port}");
    axum::serve(listener, router).await?;
    Ok(())
}

/// The Clerk Frontend API host is base64-encoded inside the publishable key, with a trailing `$`.
fn frontend_api(pk: &str) -> Option<String> {
    let encoded = pk.strip_prefix("pk_test_").or(pk.strip_prefix("pk_live_"))?;
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let decoded = String::from_utf8(engine.decode(encoded).ok()?).ok()?;
    decoded.strip_suffix('$').map(str::to_owned)
}

fn cookie<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

/// Verifies the short-lived session JWT that clerk-js keeps fresh in the `__session` cookie.
fn signed_in(app: &App, req: &Request) -> bool {
    let Some(token) = cookie(req, "__session") else { return false };
    let Ok(head) = jsonwebtoken::decode_header(token) else { return false };
    let Some((_, key)) = app.keys.iter().find(|(kid, _)| *kid == head.kid) else { return false };
    let mut validation = Validation::new(Algorithm::RS256);
    validation.validate_nbf = true;
    validation.validate_aud = false; // Clerk session tokens carry no `aud`
    jsonwebtoken::decode::<serde_json::Value>(token, key, &validation).is_ok()
}

async fn require_auth(State(app): Shared, req: Request, next: Next) -> Response {
    if signed_in(&app, &req) {
        next.run(req).await
    } else if req.uri().path().starts_with("/api/") {
        error(StatusCode::UNAUTHORIZED, "Unauthorized")
    } else {
        // The sign-in page refreshes an expired token and sends the user straight back
        Redirect::to("/sign-in").into_response()
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[derive(Deserialize)]
struct TtsRequest {
    text: String,
    voice: String,
}

/// Proxies Kokoro's streamed MP3 straight to the browser; Kokoro does its own sentence chunking.
async fn tts(State(app): Shared, Json(req): Json<TtsRequest>) -> Response {
    if req.text.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "Text is required");
    }
    if req.text.len() > MAX_TEXT_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Text is too long (1 MB max)");
    }
    let res = app
        .http
        .post(format!("{}/v1/audio/speech", app.kokoro_url))
        .json(&json!({
            "model": "kokoro",
            "input": req.text,
            "voice": req.voice,
            "response_format": "mp3",
            "stream": true,
        }))
        .send()
        .await
        .and_then(|r| r.error_for_status());
    match res {
        Ok(res) => (
            [(header::CONTENT_TYPE, "audio/mpeg"), (header::CACHE_CONTROL, "no-cache")],
            Body::from_stream(res.bytes_stream()),
        )
            .into_response(),
        Err(e) => {
            eprintln!("kokoro error: {e}");
            error(StatusCode::BAD_GATEWAY, "Failed to generate speech")
        }
    }
}

#[derive(Deserialize)]
struct UrlRequest {
    url: String,
}

async fn url_to_text(State(app): Shared, Json(req): Json<UrlRequest>) -> Response {
    let url = match reqwest::Url::parse(req.url.trim()) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u,
        _ => return error(StatusCode::BAD_REQUEST, "Invalid URL format"),
    };
    // ponytail: signed-in users can make the server fetch any host, internal ones included;
    // resolve and reject private IPs here if sign-ups ever open to strangers
    let html = match fetch_page(&app.http, url.clone()).await {
        Ok(html) => html,
        Err(e) => {
            eprintln!("fetch {url}: {e}");
            return error(StatusCode::BAD_GATEWAY, "Failed to fetch that URL. Check it is valid and reachable.");
        }
    };
    match extract(&html, url.as_str()) {
        Some((title, text)) => Json(json!({ "title": title, "text": text })).into_response(),
        None => error(StatusCode::UNPROCESSABLE_ENTITY, "Could not extract readable content from the URL"),
    }
}

async fn fetch_page(http: &reqwest::Client, url: reqwest::Url) -> Result<String, BoxError> {
    let mut res = http
        .get(url)
        .header(header::USER_AGENT, USER_AGENT)
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_PAGE_BYTES {
            return Err("page is larger than 5 MB".into());
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn extract(html: &str, url: &str) -> Option<(String, String)> {
    let article = dom_smoothie::Readability::new(html, Some(url), None).ok()?.parse().ok()?;
    let text = article.text_content.trim().to_owned();
    (!text.is_empty()).then_some((article.title, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_frontend_api_from_publishable_key() {
        // "clerk.example.com$" base64-encoded without padding, as Clerk issues them
        assert_eq!(frontend_api("pk_test_Y2xlcmsuZXhhbXBsZS5jb20k").as_deref(), Some("clerk.example.com"));
        assert_eq!(frontend_api("pk_live_Y2xlcmsuZXhhbXBsZS5jb20k").as_deref(), Some("clerk.example.com"));
        assert_eq!(frontend_api("not_a_clerk_key"), None);
    }

    #[test]
    fn checks_session_token() {
        use jsonwebtoken::{EncodingKey, Header, encode};
        // Throwaway keys made for this test only; Clerk's real keys come from its JWKS at boot
        let ours = EncodingKey::from_rsa_pem(include_bytes!("../tests/keys/a.key")).unwrap();
        let other = EncodingKey::from_rsa_pem(include_bytes!("../tests/keys/b.key")).unwrap();
        let app = App {
            http: reqwest::Client::new(),
            kokoro_url: String::new(),
            index_html: String::new(),
            sign_in_html: String::new(),
            keys: vec![(
                Some("kid1".into()),
                DecodingKey::from_rsa_pem(include_bytes!("../tests/keys/a.pub")).unwrap(),
            )],
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let token = |key: &EncodingKey, kid: &str, exp: u64| {
            let mut head = Header::new(Algorithm::RS256);
            head.kid = Some(kid.into());
            encode(&head, &json!({ "sub": "user_1", "exp": exp, "nbf": now - 10 }), key).unwrap()
        };
        let request = |cookie: String| Request::builder().header(header::COOKIE, cookie).body(Body::empty()).unwrap();

        let valid = token(&ours, "kid1", now + 60);
        assert!(signed_in(&app, &request(format!("theme=dark; __session={valid}"))));
        assert!(!signed_in(&app, &request(format!("__session={}", token(&ours, "kid1", now - 600)))), "expired");
        assert!(!signed_in(&app, &request(format!("__session={}", token(&other, "kid1", now + 60)))), "wrong key");
        assert!(!signed_in(&app, &request(format!("__session={}", token(&ours, "kid2", now + 60)))), "unknown kid");
        assert!(!signed_in(&app, &request(format!("__session_other={valid}"))), "wrong cookie");
        assert!(!signed_in(&app, &request(String::new())), "no cookie");
    }

    #[test]
    fn extracts_article_text() {
        let para = "The quick brown fox jumps over the lazy dog, again and again, for testing. ".repeat(10);
        let html = format!(
            "<html><head><title>Fox News Today</title></head><body><nav>Home | About</nav>\
             <article><h1>Fox News Today</h1><p>{para}</p><p>{para}</p></article></body></html>"
        );
        let (title, text) = extract(&html, "https://example.com/fox").unwrap();
        assert_eq!(title, "Fox News Today");
        assert!(text.contains("quick brown fox"));
        assert!(!text.contains("Home | About"));
    }
}
