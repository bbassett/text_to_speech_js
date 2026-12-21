use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::Engine;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, jwk::JwkSet};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type BoxError = Box<dyn Error + Send + Sync>;

struct App {
    http: reqwest::Client,
    kokoro_url: String,
    index_html: String,
    sign_in_html: String,
    /// Clerk's signing keys, by key id
    keys: Vec<(Option<String>, DecodingKey)>,
    /// Where generated audio is kept; None when the B2 variables aren't set, which turns saving off
    b2: Option<B2>,
}

/// The signed-in user's Clerk id, put on the request by `require_auth`
#[derive(Clone)]
struct UserId(String);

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
        b2: match (std::env::var("B2_KEY_ID"), std::env::var("B2_APP_KEY")) {
            (Ok(key_id), Ok(app_key)) => Some(B2 { key_id, app_key, session: Default::default() }),
            _ => {
                println!("B2_KEY_ID or B2_APP_KEY not set: generated audio won't be saved");
                None
            }
        },
    });

    let protected = Router::new()
        .route("/", get(|State(app): Shared| async move { Html(app.index_html.clone()) }))
        .route("/api/tts-stream", post(tts))
        .route("/api/url-to-text", post(url_to_text))
        .route("/api/audio", get(list_audio))
        .route("/api/audio/{id}", get(play_audio).delete(delete_audio))
        .route("/api/audio/{id}/text", get(audio_text))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_auth));

    let sign_in = get(|State(app): Shared| async move { Html(app.sign_in_html.clone()) });
    let router = Router::new()
        .route("/sign-in", sign_in.clone())
        .route("/sign-up", sign_in)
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

/// Verifies the short-lived session JWT that clerk-js keeps fresh in the `__session` cookie,
/// and returns the user id it was issued to.
fn signed_in(app: &App, req: &Request) -> Option<String> {
    let token = cookie(req, "__session")?;
    let head = jsonwebtoken::decode_header(token).ok()?;
    let (_, key) = app.keys.iter().find(|(kid, _)| *kid == head.kid)?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.validate_nbf = true;
    validation.validate_aud = false; // Clerk session tokens carry no `aud`
    let claims = jsonwebtoken::decode::<Value>(token, key, &validation).ok()?.claims;
    // The id becomes part of B2 file names, so only accept the characters Clerk ids use
    let sub = claims["sub"].as_str()?;
    sub.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_').then(|| sub.to_owned())
}

async fn require_auth(State(app): Shared, mut req: Request, next: Next) -> Response {
    if let Some(user) = signed_in(&app, &req) {
        req.extensions_mut().insert(UserId(user));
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
    /// Friendly name saved with the audio, such as the article or chapter title
    title: Option<String>,
}

/// Proxies Kokoro's streamed MP3 straight to the browser; Kokoro does its own sentence chunking.
/// Once the whole clip has been sent it is saved to B2, before the response ends, so the page's
/// saved list is up to date as soon as playback finishes downloading.
async fn tts(State(app): Shared, Extension(UserId(user)): Extension<UserId>, Json(req): Json<TtsRequest>) -> Response {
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
    let res = match res {
        Ok(res) => res,
        Err(e) => {
            eprintln!("kokoro error: {e}");
            return error(StatusCode::BAD_GATEWAY, "Failed to generate speech");
        }
    };
    let title = match req.title.as_deref().unwrap_or("").trim() {
        "" => req.text.split_whitespace().take(12).collect::<Vec<_>>().join(" "),
        t => t.to_owned(),
    };
    let title: String = title.chars().take(200).collect(); // B2 allows 7,000 bytes of headers in all
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut stream = res.bytes_stream();
        let mut audio = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => return drop(tx.send(Err(std::io::Error::other(e))).await),
            };
            audio.extend_from_slice(&chunk);
            if tx.send(Ok(chunk)).await.is_err() {
                return; // the browser went away, so don't keep a half-finished clip
            }
        }
        if let Some(b2) = &app.b2 {
            let base = format!("audio/{user}/{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis());
            let info = [("title", title.as_str()), ("voice", req.voice.as_str())];
            // The text goes next to the clip so the page can show what a saved clip says
            let uploads = [("mp3", "audio/mpeg", audio, &info[..]), ("txt", "text/plain; charset=utf-8", req.text.into_bytes(), &[][..])];
            for (ext, content_type, data, info) in uploads {
                if let Err(e) = b2.upload(&app.http, &format!("{base}.{ext}"), content_type, data, info).await {
                    eprintln!("b2 upload {base}.{ext}: {e}");
                }
            }
        }
    });
    let body = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    ([(header::CONTENT_TYPE, "audio/mpeg"), (header::CACHE_CONTROL, "no-cache")], Body::from_stream(body)).into_response()
}

/// Backblaze B2, through its native API: unlike its S3 API, file listings include each file's metadata.
struct B2 {
    key_id: String,
    app_key: String,
    session: tokio::sync::Mutex<Option<B2Session>>,
}

#[derive(Clone)]
struct B2Session {
    api_url: String,
    download_url: String,
    token: String,
    bucket_id: String,
    bucket_name: String,
    expires: Instant,
}

impl B2 {
    /// B2 auth tokens last 24 hours; this keeps one and renews it before then.
    async fn session(&self, http: &reqwest::Client) -> Result<B2Session, BoxError> {
        let mut session = self.session.lock().await;
        if let Some(s) = session.as_ref().filter(|s| s.expires > Instant::now()) {
            return Ok(s.clone());
        }
        let auth: Value = http
            .get("https://api.backblazeb2.com/b2api/v2/b2_authorize_account")
            .basic_auth(&self.key_id, Some(&self.app_key))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let str = |v: &Value| v.as_str().map(str::to_owned).ok_or("unexpected B2 auth response");
        let s = B2Session {
            api_url: str(&auth["apiUrl"])?,
            download_url: str(&auth["downloadUrl"])?,
            token: str(&auth["authorizationToken"])?,
            bucket_id: str(&auth["allowed"]["bucketId"]).map_err(|_| "the B2 key must be restricted to one bucket")?,
            bucket_name: str(&auth["allowed"]["bucketName"])?,
            expires: Instant::now() + Duration::from_secs(23 * 3600),
        };
        *session = Some(s.clone());
        Ok(s)
    }

    async fn call(&self, http: &reqwest::Client, s: &B2Session, endpoint: &str, body: Value) -> Result<Value, BoxError> {
        let res = http
            .post(format!("{}/b2api/v2/{endpoint}", s.api_url))
            .header(header::AUTHORIZATION, &s.token)
            .json(&body)
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(format!("{endpoint}: {} {}", res.status(), res.text().await.unwrap_or_default()).into());
        }
        Ok(res.json().await?)
    }

    async fn upload(&self, http: &reqwest::Client, name: &str, content_type: &str, data: Vec<u8>, info: &[(&str, &str)]) -> Result<(), BoxError> {
        let s = self.session(http).await?;
        let up = self.call(http, &s, "b2_get_upload_url", json!({ "bucketId": s.bucket_id })).await?;
        let mut req = http
            .post(up["uploadUrl"].as_str().ok_or("no upload URL")?)
            .header(header::AUTHORIZATION, up["authorizationToken"].as_str().ok_or("no upload token")?)
            .header("X-Bz-File-Name", name)
            .header(header::CONTENT_TYPE, content_type)
            .header("X-Bz-Content-Sha1", "do_not_verify"); // TLS already protects the bytes in transit
        for (k, v) in info {
            req = req.header(format!("X-Bz-Info-{k}"), percent_encode(v));
        }
        req.body(data).send().await?.error_for_status()?;
        Ok(())
    }

    /// Files whose names start with `prefix`, with their metadata, oldest first.
    // ponytail: one page of 1,000 files; follow nextFileName if a user ever saves more
    async fn list(&self, http: &reqwest::Client, prefix: &str) -> Result<Vec<Value>, BoxError> {
        let s = self.session(http).await?;
        let body = json!({ "bucketId": s.bucket_id, "prefix": prefix, "maxFileCount": 1000 });
        let res = self.call(http, &s, "b2_list_file_names", body).await?;
        Ok(res["files"].as_array().cloned().unwrap_or_default())
    }
}

/// B2 metadata values are UTF-8, percent-encoded.
fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn b2(app: &App) -> Result<&B2, Response> {
    app.b2.as_ref().ok_or_else(|| error(StatusCode::NOT_FOUND, "Saved audio is turned off"))
}

/// A clip's file name without its extension: `.mp3` is the audio, `.txt` the text it was made from.
/// Clip ids are the millisecond timestamps in their file names; anything else could escape the user's folder.
fn audio_name(user: &str, id: &str) -> Result<String, Response> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(error(StatusCode::NOT_FOUND, "No such audio"));
    }
    Ok(format!("audio/{user}/{id}"))
}

fn b2_failed(e: BoxError) -> Response {
    eprintln!("b2 error: {e}");
    error(StatusCode::BAD_GATEWAY, "Saved audio is unavailable right now")
}

async fn list_audio(State(app): Shared, Extension(UserId(user)): Extension<UserId>) -> Response {
    let Some(b2) = &app.b2 else { return Json(json!([])).into_response() };
    let prefix = format!("audio/{user}/");
    let files = match b2.list(&app.http, &prefix).await {
        Ok(f) => f,
        Err(e) => return b2_failed(e),
    };
    let clips: Vec<Value> = files
        .iter()
        .rev() // names are timestamps, so this is newest first
        .filter_map(|f| {
            let id = f["fileName"].as_str()?.strip_prefix(&prefix)?.strip_suffix(".mp3")?;
            Some(json!({
                "id": id,
                "title": f["fileInfo"]["title"],
                "voice": f["fileInfo"]["voice"],
                "size": f["contentLength"],
                "created": f["uploadTimestamp"],
            }))
        })
        .collect();
    Json(clips).into_response()
}

/// Sends the browser to a download link for the clip that works for an hour.
async fn play_audio(State(app): Shared, Extension(UserId(user)): Extension<UserId>, Path(id): Path<String>) -> Response {
    let (b2, name) = match (b2(&app), audio_name(&user, &id)) {
        (Ok(b2), Ok(name)) => (b2, name),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let link = async {
        let s = b2.session(&app.http).await?;
        let name = format!("{name}.mp3");
        let body = json!({ "bucketId": s.bucket_id, "fileNamePrefix": name, "validDurationInSeconds": 3600 });
        let auth = b2.call(&app.http, &s, "b2_get_download_authorization", body).await?;
        let token = auth["authorizationToken"].as_str().ok_or("no download token")?;
        Ok::<_, BoxError>(format!("{}/file/{}/{name}?Authorization={token}", s.download_url, s.bucket_name))
    };
    match link.await {
        Ok(url) => Redirect::temporary(&url).into_response(),
        Err(e) => b2_failed(e),
    }
}

async fn delete_audio(State(app): Shared, Extension(UserId(user)): Extension<UserId>, Path(id): Path<String>) -> Response {
    let (b2, name) = match (b2(&app), audio_name(&user, &id)) {
        (Ok(b2), Ok(name)) => (b2, name),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let deleted = async {
        let files = b2.list(&app.http, &format!("{name}.")).await?; // the clip and its text
        let s = b2.session(&app.http).await?;
        for file in &files {
            b2.call(&app.http, &s, "b2_delete_file_version", json!({ "fileName": file["fileName"], "fileId": file["fileId"] })).await?;
        }
        Ok::<_, BoxError>(!files.is_empty())
    };
    match deleted.await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "No such audio"),
        Err(e) => b2_failed(e),
    }
}

/// The text a clip was made from. Clips saved before texts were kept have none: 404.
async fn audio_text(State(app): Shared, Extension(UserId(user)): Extension<UserId>, Path(id): Path<String>) -> Response {
    let (b2, name) = match (b2(&app), audio_name(&user, &id)) {
        (Ok(b2), Ok(name)) => (b2, name),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let text = async {
        let s = b2.session(&app.http).await?;
        let res = app
            .http
            .get(format!("{}/file/{}/{name}.txt", s.download_url, s.bucket_name))
            .header(header::AUTHORIZATION, &s.token)
            .send()
            .await?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok::<_, BoxError>(Some(res.error_for_status()?.text().await?))
    };
    match text.await {
        Ok(Some(text)) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "No text was saved for this clip"),
        Err(e) => b2_failed(e),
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
    // Formatted puts line breaks between blocks; the default (raw textContent) runs
    // neighbouring elements together, like "RaphaelsonDec 11, 2026Table of Contents"
    let config = dom_smoothie::Config { text_mode: dom_smoothie::TextMode::Formatted, ..Default::default() };
    let article = dom_smoothie::Readability::new(html, Some(url), Some(config)).ok()?.parse().ok()?;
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
            b2: None,
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let token = |key: &EncodingKey, kid: &str, exp: u64| {
            let mut head = Header::new(Algorithm::RS256);
            head.kid = Some(kid.into());
            encode(&head, &json!({ "sub": "user_1", "exp": exp, "nbf": now - 10 }), key).unwrap()
        };
        let request = |cookie: String| Request::builder().header(header::COOKIE, cookie).body(Body::empty()).unwrap();

        let valid = token(&ours, "kid1", now + 60);
        assert_eq!(signed_in(&app, &request(format!("theme=dark; __session={valid}"))).as_deref(), Some("user_1"));
        assert!(signed_in(&app, &request(format!("__session={}", token(&ours, "kid1", now - 600)))).is_none(), "expired");
        assert!(signed_in(&app, &request(format!("__session={}", token(&other, "kid1", now + 60)))).is_none(), "wrong key");
        assert!(signed_in(&app, &request(format!("__session={}", token(&ours, "kid2", now + 60)))).is_none(), "unknown kid");
        assert!(signed_in(&app, &request(format!("__session_other={valid}"))).is_none(), "wrong cookie");
        assert!(signed_in(&app, &request(String::new())).is_none(), "no cookie");
    }

    #[test]
    fn encodes_metadata_and_guards_clip_ids() {
        assert_eq!(percent_encode("Dune — Ch. 3"), "Dune%20%E2%80%94%20Ch.%203");
        assert_eq!(audio_name("user_1", "1734").ok().as_deref(), Some("audio/user_1/1734"));
        assert!(audio_name("user_1", "../user_2/1734").is_err());
        assert!(audio_name("user_1", "").is_err());
    }

    #[test]
    fn extracts_article_text() {
        let para = "The quick brown fox jumps over the lazy dog, again and again, for testing. ".repeat(10);
        let html = format!(
            "<html><head><title>Fox News Today</title></head><body><nav>Home | About</nav>\
             <article><h1>Fox News Today</h1><div><div>Jane Doe</div><time>Dec 11, 2026</time></div>\
             <p>{para}</p><p>{para}</p></article></body></html>"
        );
        let (title, text) = extract(&html, "https://example.com/fox").unwrap();
        assert_eq!(title, "Fox News Today");
        assert!(text.contains("quick brown fox"));
        assert!(!text.contains("Home | About"));
        assert!(!text.contains("DoeDec"), "neighbouring blocks must not run together");
    }
}
