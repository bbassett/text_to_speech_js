//! How much audio each user can generate a day, and the backoffice page that changes it.
//!
//! Limits and usage are kept in each user's Clerk private metadata, which only the server can read,
//! so there's no database: `{ "daily_minutes": 120, "audio_used": { "day": 20811, "seconds": 93.5 } }`.

use crate::{App, BoxError, Shared, UserId, error, valid_user_id};
use axum::{
    Extension, Json,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const DEFAULT_DAILY_MINUTES: u64 = 30;
const MAX_DAILY_MINUTES: u64 = 24 * 60;
/// Kokoro's reading speed at 1x, also used by the page's progress bar
const WORDS_PER_MINUTE: f64 = 200.0;
/// How long a new clip waits for the same user's previous one to stop. The page cancels the old clip
/// and asks for the new one at the same moment, so without a wait the new one would often be refused.
const TURN_WAIT: Duration = Duration::from_secs(5);
const DAY_SECONDS: u64 = 24 * 3600;

pub struct Limits {
    /// None when CLERK_SECRET_KEY isn't set: everyone gets the default limit, and a restart forgets usage
    pub clerk: Option<Clerk>,
    /// Whose account can open the backoffice; None turns it off
    pub admin_email: Option<String>,
    /// Up to date even while a clip is being generated, unlike the copy in Clerk
    // ponytail: only right while there's a single server
    users: Mutex<HashMap<String, UserState>>,
}

struct UserState {
    /// Held while a clip is being generated, so each user has one at a time
    turn: Arc<Semaphore>,
    used: Usage,
}

/// Seconds of audio generated on a day, counted in UTC days since 1970
#[derive(Clone, Copy, Default)]
struct Usage {
    day: u64,
    seconds: f64,
}

impl Usage {
    fn on(self, day: u64) -> f64 {
        if self.day == day { self.seconds } else { 0.0 }
    }
}

struct Account {
    limit: f64,
    used: f64,
    is_admin: bool,
}

fn today() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() / DAY_SECONDS
}

impl Limits {
    pub fn new(clerk: Option<Clerk>, admin_email: Option<String>) -> Self {
        Self { clerk, admin_email, users: Default::default() }
    }

    fn with_user<T>(&self, user: &str, f: impl FnOnce(&mut UserState) -> T) -> T {
        let mut users = self.users.lock().unwrap();
        f(users
            .entry(user.to_owned())
            .or_insert_with(|| UserState { turn: Arc::new(Semaphore::new(1)), used: Usage::default() }))
    }

    /// Adds newly generated audio and returns the user's total for today.
    fn add(&self, user: &str, seconds: f64) -> f64 {
        let day = today();
        self.with_user(user, |u| {
            u.used = Usage { day, seconds: u.used.on(day) + seconds };
            u.used.seconds
        })
    }

    /// Today's usage: what this server counted or, after a restart, what was last saved to Clerk.
    fn used(&self, user: &str, saved: Usage) -> f64 {
        let day = today();
        self.with_user(user, |u| {
            u.used = Usage { day, seconds: u.used.on(day).max(saved.on(day)) };
            u.used.seconds
        })
    }

    async fn account(&self, http: &reqwest::Client, user: &str) -> Result<Account, BoxError> {
        let profile = match &self.clerk {
            Some(clerk) => clerk.user(http, user).await?,
            None => Value::Null,
        };
        Ok(Account {
            limit: daily_minutes(&profile) as f64 * 60.0,
            used: self.used(user, saved_usage(&profile)),
            is_admin: self.is_admin(&profile),
        })
    }

    /// Only a verified address counts: anyone can add someone else's address without verifying it.
    fn is_admin(&self, profile: &Value) -> bool {
        let Some(admin) = &self.admin_email else { return false };
        profile["email_addresses"].as_array().is_some_and(|emails| {
            emails.iter().any(|e| {
                e["verification"]["status"] == "verified"
                    && e["email_address"].as_str().is_some_and(|e| e.eq_ignore_ascii_case(admin))
            })
        })
    }

    /// Checks that the user has enough of today's limit left for `text`, and waits for their turn.
    pub async fn start(app: &Arc<App>, user: &str, text: &str) -> Result<Meter, Response> {
        let turn = app.limits.with_user(user, |u| u.turn.clone());
        let Ok(Ok(turn)) = tokio::time::timeout(TURN_WAIT, turn.acquire_owned()).await else {
            return Err(error(
                StatusCode::TOO_MANY_REQUESTS,
                "You already have a clip being generated. Wait for it to finish, then try again.",
            ));
        };
        let account = app.limits.account(&app.http, user).await.map_err(clerk_failed)?;
        let left = account.limit - account.used;
        let expected = text.split_whitespace().count() as f64 / WORDS_PER_MINUTE * 60.0;
        if left <= 0.0 {
            let message = format!("You've used today's limit of {}. Try again tomorrow.", minutes(account.limit));
            return Err(error(StatusCode::TOO_MANY_REQUESTS, &message));
        }
        if expected > left {
            let message = format!(
                "This is about {} of audio, and you have {} left today. Try a shorter text.",
                minutes(expected.max(left + 60.0)), // never the same number twice, which would read as a mistake
                minutes(left)
            );
            return Err(error(StatusCode::TOO_MANY_REQUESTS, &message));
        }
        Ok(Meter { app: app.clone(), user: user.to_owned(), limit: account.limit, mp3: Default::default(), _turn: turn })
    }
}

/// Whole minutes, rounded down so that nobody is promised more than they have.
fn minutes(seconds: f64) -> String {
    match (seconds / 60.0) as u64 {
        0 => "less than a minute".into(),
        1 => "1 minute".into(),
        n => format!("{n} minutes"),
    }
}

fn daily_minutes(profile: &Value) -> u64 {
    profile["private_metadata"]["daily_minutes"].as_u64().unwrap_or(DEFAULT_DAILY_MINUTES)
}

fn saved_usage(profile: &Value) -> Usage {
    let used = &profile["private_metadata"]["audio_used"];
    Usage { day: used["day"].as_u64().unwrap_or(0), seconds: used["seconds"].as_f64().unwrap_or(0.0) }
}

fn clerk_failed(e: BoxError) -> Response {
    eprintln!("clerk error: {e}");
    error(StatusCode::BAD_GATEWAY, "Couldn't check your account right now. Try again in a moment.")
}

/// Counts one clip's audio against its user's limit while it is generated, and holds their turn.
pub struct Meter {
    app: Arc<App>,
    user: String,
    limit: f64,
    mp3: Mp3Clock,
    _turn: OwnedSemaphorePermit,
}

impl Meter {
    /// Counts a chunk of the clip. False means the limit is reached and the clip has to stop here:
    /// the length check before it started is only an estimate, and numbers, say, take far longer to read.
    pub fn count(&mut self, chunk: &[u8]) -> bool {
        self.app.limits.add(&self.user, self.mp3.advance(chunk)) < self.limit
    }

    /// Saves the user's usage, whether or not the clip was finished, and gives back their turn.
    pub async fn finish(self) {
        let Some(clerk) = &self.app.limits.clerk else { return };
        let day = today();
        let seconds = self.app.limits.with_user(&self.user, |u| u.used.on(day));
        let used = json!({ "audio_used": { "day": day, "seconds": seconds } });
        if let Err(e) = clerk.update_metadata(&self.app.http, &self.user, used).await {
            eprintln!("saving usage of {}: {e}", self.user); // still counted in memory
        }
    }
}

/// Adds up the length of streamed MP3 from its frame headers, which can be split across chunks.
#[derive(Default)]
struct Mp3Clock {
    /// The last four bytes seen, where the next frame's header is looked for
    head: u32,
    /// Bytes left in the current frame
    skip: usize,
}

impl Mp3Clock {
    /// Returns the seconds of audio that start in `chunk`.
    fn advance(&mut self, chunk: &[u8]) -> f64 {
        let mut seconds = 0.0;
        for &byte in chunk {
            if self.skip > 0 {
                self.skip -= 1;
                continue;
            }
            self.head = self.head << 8 | byte as u32;
            if let Some((length, duration)) = mp3_frame(self.head) {
                seconds += duration;
                self.skip = length - 4;
                self.head = 0;
            }
        }
        seconds
    }
}

/// The length in bytes and seconds of the MP3 (MPEG layer III) frame with this header, if it is one.
fn mp3_frame(head: u32) -> Option<(usize, f64)> {
    const MPEG1_KBPS: [usize; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const MPEG2_KBPS: [usize; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let bits = |shift: u32, width: u32| (head >> shift & ((1 << width) - 1)) as usize;
    if bits(21, 11) != 0x7ff || bits(17, 2) != 0b01 {
        return None;
    }
    let (kbps, samples, divisor) = match bits(19, 2) {
        0b11 => (MPEG1_KBPS, 1152, 1),
        0b10 => (MPEG2_KBPS, 576, 2),
        0b00 => (MPEG2_KBPS, 576, 4), // MPEG 2.5
        _ => return None,
    };
    let rate = [44100, 48000, 32000].get(bits(10, 2))? / divisor;
    let kbps = *kbps.get(bits(12, 4)).filter(|&&k| k > 0)?;
    Some((samples / 8 * kbps * 1000 / rate + bits(9, 1), samples as f64 / rate as f64))
}

/// Clerk's Backend API, for reading and updating users
pub struct Clerk {
    pub url: String,
    pub secret_key: String,
}

impl Clerk {
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Value, BoxError> {
        let res = req.bearer_auth(&self.secret_key).timeout(Duration::from_secs(10)).send().await?;
        Ok(res.error_for_status()?.json().await?)
    }

    async fn user(&self, http: &reqwest::Client, user: &str) -> Result<Value, BoxError> {
        self.send(http.get(format!("{}/v1/users/{user}", self.url))).await
    }

    /// The newest 100 users, or those whose name, email address or id contains `search`.
    async fn users(&self, http: &reqwest::Client, search: &str) -> Result<Vec<Value>, BoxError> {
        let mut url = reqwest::Url::parse(&format!("{}/v1/users?limit=100&order_by=-created_at", self.url))?;
        if !search.is_empty() {
            url.query_pairs_mut().append_pair("query", search);
        }
        match self.send(http.get(url)).await? {
            Value::Array(users) => Ok(users),
            _ => Err("unexpected Clerk user list".into()),
        }
    }

    /// Merges `metadata` into the user's private metadata; null removes a key.
    async fn update_metadata(&self, http: &reqwest::Client, user: &str, metadata: Value) -> Result<(), BoxError> {
        let req = http.patch(format!("{}/v1/users/{user}/metadata", self.url));
        self.send(req.json(&json!({ "private_metadata": metadata }))).await.map(drop)
    }
}

/// The signed-in user's own limit, for the main page
pub async fn usage(State(app): Shared, Extension(UserId(user)): Extension<UserId>) -> Response {
    match app.limits.account(&app.http, &user).await {
        Ok(a) => Json(json!({
            "limit": a.limit,
            "used": a.used,
            "resets": (today() + 1) * DAY_SECONDS,
            "admin": a.is_admin,
        }))
        .into_response(),
        Err(e) => clerk_failed(e),
    }
}

/// Lets only the admin through. Everyone else gets a 404, as if the backoffice didn't exist.
pub async fn require_admin(State(app): Shared, Extension(UserId(user)): Extension<UserId>, req: Request, next: Next) -> Response {
    match app.limits.account(&app.http, &user).await {
        Ok(a) if a.is_admin => next.run(req).await,
        Ok(_) => error(StatusCode::NOT_FOUND, "Not found"),
        Err(e) => clerk_failed(e),
    }
}

#[derive(Deserialize)]
pub struct UserSearch {
    #[serde(default)]
    q: String,
}

pub async fn list_users(State(app): Shared, Query(search): Query<UserSearch>) -> Response {
    let Some(clerk) = &app.limits.clerk else { return error(StatusCode::NOT_FOUND, "Not found") };
    let users = match clerk.users(&app.http, search.q.trim()).await {
        Ok(users) => users,
        Err(e) => return clerk_failed(e),
    };
    let users: Vec<Value> = users
        .iter()
        .filter_map(|u| {
            let id = u["id"].as_str()?;
            let emails = u["email_addresses"].as_array();
            let email = emails.and_then(|e| e.iter().find(|e| e["id"] == u["primary_email_address_id"]).or(e.first()));
            let name = [&u["first_name"], &u["last_name"]].iter().filter_map(|n| n.as_str()).collect::<Vec<_>>().join(" ");
            Some(json!({
                "id": id,
                "name": name,
                "email": email.map(|e| &e["email_address"]),
                "minutes": daily_minutes(u),
                "custom": u["private_metadata"]["daily_minutes"].is_u64(),
                "used": app.limits.used(id, saved_usage(u)),
            }))
        })
        .collect();
    Json(json!({ "default": DEFAULT_DAILY_MINUTES, "users": users })).into_response()
}

#[derive(Deserialize)]
pub struct NewLimit {
    /// None goes back to the default
    minutes: Option<u64>,
}

pub async fn set_limit(State(app): Shared, Path(user): Path<String>, Json(new): Json<NewLimit>) -> Response {
    let Some(clerk) = app.limits.clerk.as_ref().filter(|_| valid_user_id(&user)) else {
        return error(StatusCode::NOT_FOUND, "Not found");
    };
    if new.minutes.is_some_and(|m| m > MAX_DAILY_MINUTES) {
        return error(StatusCode::BAD_REQUEST, "A day has only 1,440 minutes");
    }
    match clerk.update_metadata(&app.http, &user, json!({ "daily_minutes": new.minutes })).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            eprintln!("setting limit of {user}: {e}");
            error(StatusCode::BAD_GATEWAY, "Couldn't save the limit. Try again in a moment.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{router, tests::{serve, test_app}};
    use axum::{Router, body::{Body, Bytes}, routing::{get, patch, post}};
    use futures_util::StreamExt;
    use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, encode};
    use reqwest::Method;

    type Users = Arc<Mutex<HashMap<String, Value>>>;

    /// One 24 ms frame of 64 kbps, 24 kHz MP3
    fn frame() -> Vec<u8> {
        let mut frame = vec![0xff, 0xf3, 0x84, 0xc4];
        frame.resize(192, 0);
        frame
    }

    fn mp3(seconds: f64) -> Vec<u8> {
        frame().repeat((seconds / 0.024).round() as usize)
    }

    fn profile(email: &str, verified: bool, metadata: Value) -> Value {
        json!({
            "email_addresses": [{ "email_address": email, "verification": { "status": if verified { "verified" } else { "unverified" } } }],
            "private_metadata": metadata,
        })
    }

    async fn fake_clerk(users: Users) -> u16 {
        let (one, all) = (users.clone(), users.clone());
        serve(
            Router::new()
                .route("/v1/users", get(move || async move {
                    let users = all.lock().unwrap();
                    Json(users.iter().map(|(id, u)| { let mut u = u.clone(); u["id"] = json!(id); u }).collect::<Vec<_>>())
                }))
                .route("/v1/users/{id}", get(move |Path(id): Path<String>| async move {
                    one.lock().unwrap().get(&id).cloned().map(Json).ok_or(StatusCode::NOT_FOUND)
                }))
                .route("/v1/users/{id}/metadata", patch(move |Path(id): Path<String>, Json(body): Json<Value>| async move {
                    let mut users = users.lock().unwrap();
                    let user = users.get_mut(&id).ok_or(StatusCode::NOT_FOUND)?;
                    for (k, v) in body["private_metadata"].as_object().unwrap() {
                        user["private_metadata"][k] = v.clone();
                    }
                    Ok::<_, StatusCode>(Json(user.clone()))
                })),
        )
        .await
    }

    /// Reads "seconds N" as N seconds of audio, and "endless" as a second of audio and then nothing more
    async fn fake_kokoro() -> u16 {
        serve(Router::new().route("/v1/audio/speech", post(|Json(req): Json<Value>| async move {
            let input = req["input"].as_str().unwrap().to_owned();
            let chunks = |seconds: usize| futures_util::stream::iter((0..seconds).map(|_| Ok::<_, std::io::Error>(Bytes::from(mp3(1.008)))));
            match input.strip_prefix("seconds ") {
                Some(n) => Body::from_stream(chunks(n.parse().unwrap())),
                None => Body::from_stream(chunks(1).chain(futures_util::stream::pending())),
            }
        })))
        .await
    }

    struct Server {
        url: String,
        http: reqwest::Client,
    }

    impl Server {
        async fn start(clerk: Option<u16>) -> Self {
            let mut app = test_app(format!("http://127.0.0.1:{}", fake_kokoro().await));
            app.keys = vec![(None, DecodingKey::from_rsa_pem(include_bytes!("../tests/keys/a.pub")).unwrap())];
            app.admin_html = "backoffice".into();
            let clerk = clerk.map(|port| Clerk { url: format!("http://127.0.0.1:{port}"), secret_key: "sk_test".into() });
            app.limits = Limits::new(clerk, Some("Boss@example.com".into()));
            let http = app.http.clone();
            Self { url: format!("http://127.0.0.1:{}", serve(router(Arc::new(app))).await), http }
        }

        async fn call(&self, user: &str, method: Method, path: &str, body: Value) -> reqwest::Response {
            let key = EncodingKey::from_rsa_pem(include_bytes!("../tests/keys/a.key")).unwrap();
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
            let token = encode(&Header::new(Algorithm::RS256), &json!({ "sub": user, "exp": now + 60, "nbf": now - 10 }), &key).unwrap();
            let req = self.http.request(method, format!("{}{path}", self.url)).header("cookie", format!("__session={token}"));
            req.json(&body).send().await.unwrap()
        }

        async fn speak(&self, user: &str, text: &str) -> reqwest::Response {
            self.call(user, Method::POST, "/api/tts-stream", json!({ "text": text, "voice": "af_heart" })).await
        }

        async fn get(&self, user: &str, path: &str) -> reqwest::Response {
            self.call(user, Method::GET, path, Value::Null).await
        }

        async fn used(&self, user: &str) -> f64 {
            self.get(user, "/api/usage").await.json::<Value>().await.unwrap()["used"].as_f64().unwrap()
        }
    }

    #[test]
    fn measures_mp3() {
        // An ID3 tag first, as encoders write, then ten seconds; the same however it's cut up
        let audio = [b"ID3\x04\0\0\0\0\0\x05hello".to_vec(), mp3(9.984)].concat();
        for size in [1, 3, 191, 1000, audio.len()] {
            let mut clock = Mp3Clock::default();
            let seconds: f64 = audio.chunks(size).map(|c| clock.advance(c)).sum();
            assert!((seconds - 9.984).abs() < 0.001, "{seconds} in chunks of {size}");
        }
        // 128 kbps at 44.1 kHz, with and without padding
        assert_eq!(mp3_frame(0xfffb9000), Some((417, 1152.0 / 44100.0)));
        assert_eq!(mp3_frame(0xfffb9200), Some((418, 1152.0 / 44100.0)));
        assert_eq!(mp3_frame(0xfffbf000), None);
        assert_eq!(mp3_frame(0x49443304), None);
    }

    #[test]
    fn usage_starts_over_each_day() {
        let limits = Limits::new(None, None);
        assert_eq!(limits.used("user_1", Usage { day: today() - 1, seconds: 500.0 }), 0.0);
        assert_eq!(limits.used("user_1", Usage { day: today(), seconds: 60.0 }), 60.0, "restored after a restart");
        assert_eq!(limits.add("user_1", 5.0), 65.0);
        assert_eq!(limits.used("user_1", Usage { day: today(), seconds: 60.0 }), 65.0, "an older saved value doesn't win");
        limits.with_user("user_1", |u| u.used.day -= 1);
        assert_eq!(limits.add("user_1", 5.0), 5.0);
    }

    #[tokio::test]
    async fn enforces_the_daily_limit() {
        let users: Users = Default::default();
        users.lock().unwrap().extend([
            ("user_new".into(), profile("new@example.com", true, json!({}))),
            ("user_low".into(), profile("low@example.com", true, json!({ "daily_minutes": 1 }))),
            ("user_off".into(), profile("off@example.com", true, json!({ "daily_minutes": 0 }))),
        ]);
        let clerk = fake_clerk(users.clone()).await;
        let server = Server::start(Some(clerk)).await;

        // 30 minutes by default, at 200 words a minute
        let res = server.speak("user_new", &"word ".repeat(6100)).await;
        assert_eq!(res.status(), 429);
        let message = res.json::<Value>().await.unwrap()["error"].as_str().unwrap().to_owned();
        assert_eq!(message, "This is about 31 minutes of audio, and you have 30 minutes left today. Try a shorter text.");
        assert_eq!(server.speak("user_off", "seconds 1").await.status(), 429);

        let clip = server.speak("user_low", "seconds 30").await;
        assert_eq!(clip.bytes().await.unwrap().len(), mp3(1.008).len() * 30);
        assert!((server.used("user_low").await - 30.24).abs() < 0.01);
        assert_eq!(server.used("user_new").await, 0.0, "other users aren't charged");

        // Far longer than its two words suggest: cut off at the limit
        let clip = server.speak("user_low", "seconds 500").await;
        assert_eq!(clip.status(), 200);
        assert_eq!(clip.bytes().await.unwrap().len(), mp3(1.008).len() * 30);
        assert_eq!(server.speak("user_low", "seconds 1").await.status(), 429);

        let restarted = Server::start(Some(clerk)).await;
        assert_eq!(restarted.speak("user_low", "seconds 1").await.status(), 429, "a restart doesn't reset usage");

        users.lock().unwrap().get_mut("user_low").unwrap()["private_metadata"]["daily_minutes"] = json!(2);
        assert_eq!(server.speak("user_low", "seconds 1").await.status(), 200, "a raised limit works right away");

        assert_eq!(server.speak("user_gone", "seconds 1").await.status(), 502, "refused when the limit can't be checked");
        let no_clerk = Server::start(None).await;
        assert_eq!(no_clerk.speak("user_1", "seconds 1").await.status(), 200);
        assert_eq!(no_clerk.speak("user_1", &"word ".repeat(6100)).await.status(), 429);
    }

    #[tokio::test]
    async fn counts_cancelled_clips_and_allows_one_at_a_time() {
        let users: Users = Default::default();
        users.lock().unwrap().insert("user_1".into(), profile("a@example.com", true, json!({})));
        let server = Server::start(Some(fake_clerk(users.clone()).await)).await;

        let mut running = server.speak("user_1", "endless").await;
        running.chunk().await.unwrap().unwrap();
        assert_eq!(server.speak("user_1", "seconds 1").await.status(), 429, "a second clip at once");

        drop(running);
        let next = server.speak("user_1", "seconds 1").await;
        assert_eq!(next.status(), 200, "cancelling lets the next clip start");
        next.bytes().await.unwrap();
        assert!((server.used("user_1").await - 2.016).abs() < 0.01, "the cancelled clip counts too");
        let saved = users.lock().unwrap()["user_1"]["private_metadata"]["audio_used"]["seconds"].as_f64().unwrap();
        assert!((saved - 2.016).abs() < 0.01);
    }

    #[tokio::test]
    async fn only_the_admin_can_change_limits() {
        let users: Users = Default::default();
        users.lock().unwrap().extend([
            ("user_boss".into(), profile("boss@example.com", true, json!({}))),
            ("user_fake".into(), profile("boss@example.com", false, json!({}))),
            ("user_friend".into(), profile("friend@example.com", true, json!({}))),
        ]);
        let server = Server::start(Some(fake_clerk(users.clone()).await)).await;
        let set = |user: &'static str, target: &'static str, minutes: Value| {
            let (server, path) = (&server, format!("/api/admin/users/{target}/limit"));
            async move { server.call(user, Method::PUT, &path, json!({ "minutes": minutes })).await.status() }
        };

        for user in ["user_fake", "user_friend"] {
            assert_eq!(server.get(user, "/admin").await.status(), 404);
            assert_eq!(server.get(user, "/api/admin/users").await.status(), 404);
            assert_eq!(set(user, "user_friend", json!(600)).await, 404);
        }
        assert_eq!(server.http.get(format!("{}/api/admin/users", server.url)).send().await.unwrap().status(), 401);
        assert_eq!(users.lock().unwrap()["user_friend"]["private_metadata"], json!({}));

        assert_eq!(server.get("user_boss", "/admin").await.text().await.unwrap(), "backoffice");
        assert_eq!(set("user_boss", "user_friend", json!(120)).await, 204);
        let list: Value = server.get("user_boss", "/api/admin/users").await.json().await.unwrap();
        let friend = list["users"].as_array().unwrap().iter().find(|u| u["id"] == "user_friend").unwrap();
        assert_eq!((&friend["minutes"], &friend["custom"], &friend["email"]), (&json!(120), &json!(true), &json!("friend@example.com")));
        let usage: Value = server.get("user_friend", "/api/usage").await.json().await.unwrap();
        assert_eq!((&usage["limit"], &usage["admin"]), (&json!(7200.0), &json!(false)));

        assert_eq!(set("user_boss", "user_friend", Value::Null).await, 204);
        let usage: Value = server.get("user_friend", "/api/usage").await.json().await.unwrap();
        assert_eq!(usage["limit"], 1800.0, "back to the default");
        assert_eq!(set("user_boss", "user_friend", json!(1441)).await, 400);
        assert_eq!(set("user_boss", "..%2Fuser_friend", json!(5)).await, 404);
    }
}
