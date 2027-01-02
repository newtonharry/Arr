//! The web app: a phone-first page served by Arr itself, with its own sign-in.
//!
//! People sign in with Google (when `[mcp.oauth]` is configured; see `oauth.rs`) or with a
//! one-time link made by `arr app-link`. A session is an opaque cookie whose SHA-256 is kept
//! in `web.sqlite` (private, in the state directory). The page talks to `/app/api/...` only:
//! `/app/api/v1/*` is an allow-listed, in-process proxy to the API router that adds the API
//! bearer token, so the token never reaches a browser. Posters come from `/app/art/{media_id}`
//! (see `art.rs`), so the browser never contacts TMDB or TVmaze.
//!
//! The page is written in Preact, with no JSX and no build step: `webapp/app.js` is plain ES
//! modules built from `h(...)` calls, and Preact itself is vendored under `webapp/vendor/` and
//! served from `/app/vendor/`, so the binary stays self-contained and the content security
//! policy stays `default-src 'self'`.

use crate::api::AppState;
use crate::art::Art;
use crate::config::{OAuthConfig, RuntimeConfig};
use crate::fsutil;
use crate::ids::MediaId;
use crate::push::{self, Push};
use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::{Form, Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt;

pub const SESSION_COOKIE: &str = "arr_session";
const SESSION_TTL: i64 = 30 * 86_400;
/// How long a link from `arr app-link` works.
pub const LINK_TTL: i64 = 15 * 60;
const MAX_PROXY_BODY: usize = 64 * 1024;
const MAX_PROXY_REPLY: usize = 16 * 1024 * 1024;

const CSP: &str = "default-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn random_b64(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("system randomness unavailable");
    B64.encode(b)
}

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// `web.sqlite`, private, with its tables (sessions, links, and the ideas people hid).
pub(crate) fn open_db(state_dir: &Path) -> Result<rusqlite::Connection> {
    let path = state_dir.join("web.sqlite");
    if path.exists() {
        fsutil::check_private_file(&path)?;
    } else {
        fsutil::write_new_private_file(&path, b"")?;
    }
    let db = rusqlite::Connection::open(&path).context("open web.sqlite")?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "cache_size", -256)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS sessions (
            hash TEXT PRIMARY KEY, kind TEXT NOT NULL, email TEXT,
            created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS links (
            hash TEXT PRIMARY KEY, expires_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS hidden_ideas (
            media_id TEXT PRIMARY KEY, at INTEGER);
         CREATE TABLE IF NOT EXISTS requested_by (
            media_id TEXT PRIMARY KEY, name TEXT NOT NULL, at INTEGER NOT NULL);",
    )?;
    Ok(db)
}

/// The shows hidden from Ideas ("Not interested"), for everyone using this Arr.
pub fn hidden_ideas(state_dir: &Path) -> Result<std::collections::HashSet<String>> {
    let db = open_db(state_dir)?;
    let mut q = db.prepare("SELECT media_id FROM hidden_ideas")?;
    let ids = q.query_map([], |r| r.get::<_, String>(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// Hides a show from Ideas (again is fine). Nothing else changes: no file, no download.
pub fn hide_idea(state_dir: &Path, media_id: &str) -> Result<()> {
    open_db(state_dir)?.execute(
        "INSERT OR REPLACE INTO hidden_ideas (media_id, at) VALUES (?1, ?2)",
        rusqlite::params![media_id, now()],
    )?;
    Ok(())
}

/// Shows a hidden show in Ideas again.
pub fn unhide_idea(state_dir: &Path, media_id: &str) -> Result<()> {
    open_db(state_dir)?.execute("DELETE FROM hidden_ideas WHERE media_id = ?1", [media_id])?;
    Ok(())
}

/// Whether a live session still gives access: one from Google only while Google sign-in exists
/// and the address is still allowed (`allowed_emails` is empty without it).
pub(crate) fn session_allowed(kind: &str, email: Option<&str>, allowed_emails: &[String]) -> bool {
    kind != "google" || email.is_some_and(|e| allowed_emails.contains(&e.to_ascii_lowercase()))
}

/// Web sessions and one-time sign-in links (`<state_dir>/web.sqlite`).
pub struct Sessions {
    db: Mutex<rusqlite::Connection>,
}

impl Sessions {
    pub fn open(state_dir: &Path) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            db: Mutex::new(open_db(state_dir)?),
        }))
    }

    /// Runs `f` on a blocking thread. web.sqlite is shared with notifications and
    /// `arr app-link`, so a call can wait on its lock; that must not hold up the runtime.
    pub async fn off<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> Option<T> {
        let s = self.clone();
        tokio::task::spawn_blocking(move || f(&s)).await.ok()
    }

    /// A new one-time link token, valid for `LINK_TTL`.
    pub fn create_link(&self) -> Result<String> {
        let token = random_b64(32);
        let t = now();
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.execute("DELETE FROM links WHERE expires_at <= ?1", [t])?;
        db.execute(
            "INSERT INTO links (hash, expires_at) VALUES (?1, ?2)",
            rusqlite::params![sha256_hex(&token), t + LINK_TTL],
        )?;
        Ok(token)
    }

    /// Uses up a link token: true exactly once, while it is live.
    fn consume_link(&self, token: &str) -> bool {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.execute(
            "DELETE FROM links WHERE hash = ?1 AND expires_at > ?2",
            rusqlite::params![sha256_hex(token), now()],
        )
        .is_ok_and(|n| n == 1)
    }

    /// Starts a session (`kind` is `google` or `link`); returns the cookie value.
    pub fn create_session(&self, kind: &str, email: Option<&str>) -> Option<String> {
        let id = random_b64(32);
        let t = now();
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.execute("DELETE FROM sessions WHERE expires_at <= ?1", [t])
            .ok()?;
        db.execute(
            "INSERT INTO sessions (hash, kind, email, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![sha256_hex(&id), kind, email, t, t + SESSION_TTL],
        )
        .ok()?;
        Some(id)
    }

    /// `(kind, email)` of a live session.
    fn lookup(&self, id: &str) -> Option<(String, Option<String>)> {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.query_row(
            "SELECT kind, email FROM sessions WHERE hash = ?1 AND expires_at > ?2",
            rusqlite::params![sha256_hex(id), now()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    }

    /// Remembers who first added a title (a movie or a show). Later adds keep the first name.
    fn record_requester(&self, media_id: &str, name: &str) {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = db.execute(
            "INSERT OR IGNORE INTO requested_by (media_id, name, at) VALUES (?1, ?2, ?3)",
            rusqlite::params![media_id, name, now()],
        );
    }

    fn requester(&self, media_id: &str) -> Option<String> {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.query_row(
            "SELECT name FROM requested_by WHERE media_id = ?1",
            [media_id],
            |r| r.get(0),
        )
        .ok()
    }

    fn delete(&self, id: &str) -> Result<()> {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.execute("DELETE FROM sessions WHERE hash = ?1", [sha256_hex(id)])?;
        Ok(())
    }
}

/// The `Set-Cookie` value of a session.
pub fn session_cookie(id: &str, secure: bool) -> String {
    format!(
        "{SESSION_COOKIE}={id}; Path=/; Max-Age={SESSION_TTL}; HttpOnly; SameSite=Lax{}",
        if secure { "; Secure" } else { "" }
    )
}

/// A new one-time sign-in link for `arr app-link`.
pub fn app_link(cfg: &RuntimeConfig) -> Result<String> {
    let token = Sessions::open(&cfg.state_dir)?.create_link()?;
    let base = match cfg.mcp.as_ref().and_then(|m| m.oauth.as_ref()) {
        Some(o) => o.public_url.clone(),
        None => {
            let ip = cfg.listen.ip();
            let host = if ip.is_loopback() || ip.is_unspecified() {
                "localhost".to_string()
            } else {
                match ip {
                    std::net::IpAddr::V6(v6) => format!("[{v6}]"),
                    std::net::IpAddr::V4(v4) => v4.to_string(),
                }
            };
            format!("http://{host}:{}", cfg.listen.port())
        }
    };
    Ok(format!("{base}/app/link?t={token}"))
}

struct Web {
    state: Arc<AppState>,
    art: Art,
    sessions: Arc<Sessions>,
    api: Router,
    token: String,
    oauth: Option<OAuthConfig>,
    push: Arc<Push>,
}

type Wa = State<Arc<Web>>;

/// The web app's routes. Has no fallback of its own (the API router's serves unknown paths).
pub fn router(state: &Arc<AppState>, api: Router) -> Result<Router> {
    let oauth = state.cfg.mcp.as_ref().and_then(|m| m.oauth.clone());
    let allowed = oauth.as_ref().map(|o| o.allowed_emails.clone());
    let push = Arc::new(Push::open(
        &state.cfg.state_dir,
        allowed.unwrap_or_default(),
    )?);
    let web = Arc::new(Web {
        state: state.clone(),
        art: Art::new(&state.cfg.state_dir)?,
        sessions: Sessions::open(&state.cfg.state_dir)?,
        api,
        token: state.cfg.api_token.expose().to_string(),
        oauth,
        push: push.clone(),
    });
    // The notification pass; there is nothing to run it on outside a runtime.
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::spawn(push::run(push, web.api.clone(), web.token.clone()));
    }
    Ok(
        Router::new()
            .route(
                "/",
                get(|h: HeaderMap| async move {
                    asset(&h, None, "text/html; charset=utf-8", index_html())
                }),
            )
            .route(
                "/app/app.js",
                get(|h: HeaderMap, Query(q): Query<AssetQuery>| async move {
                    asset(&h, q.v.as_deref(), "text/javascript; charset=utf-8", APP_JS)
                }),
            )
            .route(
                "/app/vendor/preact.mjs",
                get(|h: HeaderMap| async move {
                    asset(&h, None, "text/javascript; charset=utf-8", PREACT_JS)
                }),
            )
            .route(
                "/app/vendor/hooks.mjs",
                get(|h: HeaderMap| async move {
                    asset(&h, None, "text/javascript; charset=utf-8", PREACT_HOOKS_JS)
                }),
            )
            .route(
                "/app/vendor/LICENSE-preact",
                get(|h: HeaderMap| async move {
                    asset(&h, None, "text/plain; charset=utf-8", PREACT_LICENSE)
                }),
            )
            .route(
                "/app/app.css",
                get(|h: HeaderMap, Query(q): Query<AssetQuery>| async move {
                    asset(&h, q.v.as_deref(), "text/css; charset=utf-8", APP_CSS)
                }),
            )
            .route(
                "/app/mascot.svg",
                get(|h: HeaderMap| async move { asset(&h, None, "image/svg+xml", MASCOT) }),
            )
            // Browsers ask for /favicon.ico whatever the page says: send them to the mascot.
            .route("/favicon.ico", get(favicon))
            .route(
                "/app/tmdb.svg",
                get(|h: HeaderMap| async move { asset(&h, None, "image/svg+xml", TMDB_LOGO) }),
            )
            .route(
                "/app/qrcodegen.js",
                get(|h: HeaderMap| async move {
                    asset(&h, None, "text/javascript; charset=utf-8", QRCODEGEN_JS)
                }),
            )
            .route(
                "/app/sw.js",
                get(|h: HeaderMap| async move {
                    asset(&h, None, "text/javascript; charset=utf-8", SERVICE_WORKER)
                }),
            )
            .route(
                "/app/manifest.webmanifest",
                get(|h: HeaderMap| async move {
                    asset(&h, None, "application/manifest+json", MANIFEST)
                }),
            )
            .route(
                "/app/fonts/nunito-latin.woff2",
                get(|h: HeaderMap| async move { font(&h, "font/woff2", FONT_LATIN) }),
            )
            .route(
                "/app/fonts/nunito-latin-ext.woff2",
                get(|h: HeaderMap| async move { font(&h, "font/woff2", FONT_LATIN_EXT) }),
            )
            .route(
                "/app/icons/apple-touch-icon.png",
                get(|h: HeaderMap| async move { font(&h, "image/png", ICON_APPLE) }),
            )
            .route(
                "/app/icons/icon-192.png",
                get(|h: HeaderMap| async move { font(&h, "image/png", ICON_192) }),
            )
            .route(
                "/app/icons/icon-512.png",
                get(|h: HeaderMap| async move { font(&h, "image/png", ICON_512) }),
            )
            .route(
                "/app/icons/icon-maskable-512.png",
                get(|h: HeaderMap| async move { font(&h, "image/png", ICON_MASKABLE) }),
            )
            .route("/app/link", get(link_page).post(link_consume))
            .route("/app/art/{media_id}", get(art))
            .route("/app/api/me", get(me))
            .route("/app/api/signout", post(signout))
            .route("/app/api/v1/notifications/key", get(notifications_key))
            .route(
                "/app/api/v1/notifications/subscribe",
                post(notifications_subscribe).delete(notifications_unsubscribe),
            )
            .route("/app/api/v1/{*rest}", any(proxy))
            // Nothing here takes a larger body than the proxy forwards (a form, a subscription).
            .layer(axum::extract::DefaultBodyLimit::max(MAX_PROXY_BODY))
            .with_state(web),
    )
}

const INDEX: &str = include_str!("webapp/index.html");
/// The app is Preact components written with `h` (no JSX, no build step); Preact itself is
/// vendored, unmodified but for one import path (see `webapp/vendor/README.md`), so the
/// binary stays self-contained and the CSP stays `default-src 'self'`.
const APP_JS: &str = include_str!("webapp/app.js");
const PREACT_JS: &str = include_str!("webapp/vendor/preact.mjs");
const PREACT_HOOKS_JS: &str = include_str!("webapp/vendor/hooks.mjs");
const PREACT_LICENSE: &str = include_str!("webapp/vendor/LICENSE-preact");
const APP_CSS: &str = include_str!("webapp/app.css");
const MASCOT: &str = include_str!("webapp/mascot.svg");
const TMDB_LOGO: &str = include_str!("webapp/tmdb.svg");
/// Nayuki's QR Code generator (MIT), unmodified; the header of the file says where from.
pub(crate) const QRCODEGEN_JS: &str = include_str!("webapp/qrcodegen.js");
/// Shows notifications and opens the app when one is tapped; it caches and intercepts nothing.
const SERVICE_WORKER: &str = include_str!("webapp/sw.js");
const MANIFEST: &str = include_str!("webapp/manifest.webmanifest");
// The icons are webapp/mascot.svg on the cream background (#fff8ef), rendered once with
// headless Chrome at 180, 192 and 512 pixels; the maskable one has extra padding so a
// phone's round or squircle mask never cuts the mascot.
const ICON_APPLE: &[u8] = include_bytes!("webapp/icons/apple-touch-icon.png");
const ICON_192: &[u8] = include_bytes!("webapp/icons/icon-192.png");
const ICON_512: &[u8] = include_bytes!("webapp/icons/icon-512.png");
const ICON_MASKABLE: &[u8] = include_bytes!("webapp/icons/icon-maskable-512.png");
const FONT_LATIN: &[u8] = include_bytes!("webapp/fonts/nunito-latin.woff2");
const FONT_LATIN_EXT: &[u8] = include_bytes!("webapp/fonts/nunito-latin-ext.woff2");

async fn favicon() -> Response {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = StatusCode::TEMPORARY_REDIRECT;
    r.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_static("/app/mascot.svg"),
    );
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    secure_headers(&mut r);
    r
}

fn secure_headers(r: &mut Response) {
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // Not no-referrer: browsers then send `Origin: null` on same-page form posts, which the
    // same-origin check refuses. Other sites still get no referrer.
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
}

#[derive(Deserialize)]
struct AssetQuery {
    v: Option<String>,
}

/// `index.html` with content hashes on `app.js` and `app.css` so repeat visits skip
/// revalidating them while any upgrade busts the cache as soon as `/` is revalidated.
fn index_html() -> &'static str {
    static HTML: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HTML.get_or_init(|| {
        INDEX
            .replace(
                "href=\"/app/app.css\"",
                &format!(
                    "href=\"/app/app.css?v={}\"",
                    asset_version(APP_CSS.as_bytes())
                ),
            )
            .replace(
                "src=\"/app/app.js\"",
                &format!("src=\"/app/app.js?v={}\"", asset_version(APP_JS.as_bytes())),
            )
    })
}

/// A text asset. Unversioned requests get `no-cache` with an ETag (304 when unchanged); requests
/// carrying the matching `?v=<hash>` from `index.html` are cached for a year as immutable.
fn asset(
    req: &HeaderMap,
    version: Option<&str>,
    content_type: &'static str,
    body: &'static str,
) -> Response {
    let (tag, hash) = asset_tag(body.as_bytes());
    let cache = if version == Some(hash.as_str()) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let mut r = if crate::api::if_none_match(req, &tag) {
        crate::api::not_modified(tag)
    } else {
        let mut r = ([(header::CONTENT_TYPE, content_type)], body).into_response();
        r.headers_mut().insert(header::ETAG, tag);
        r
    };
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    secure_headers(&mut r);
    r
}

/// Short hex hash of an embedded asset, used as its `?v=` cache-buster.
fn asset_version(body: &'static [u8]) -> String {
    asset_tag(body).1
}

/// The weak ETag and short version hash of an embedded asset, computed once and kept.
fn asset_tag(body: &'static [u8]) -> (HeaderValue, String) {
    static TAGS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<usize, (HeaderValue, String)>>,
    > = std::sync::OnceLock::new();
    let mut tags = TAGS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    tags.entry(body.as_ptr() as usize)
        .or_insert_with(|| {
            let digest = Sha256::digest(body);
            let full = hex::encode(&digest[..12]);
            let short = full[..12].to_string();
            let tag = HeaderValue::from_str(&format!("W/\"{full}\""))
                .expect("hex is a valid header value");
            (tag, short)
        })
        .clone()
}

/// A file that never changes (a font or an icon), cached for a year with an ETag.
fn font(req: &HeaderMap, content_type: &'static str, body: &'static [u8]) -> Response {
    let (tag, _) = asset_tag(body);
    let mut r = if crate::api::if_none_match(req, &tag) {
        crate::api::not_modified(tag)
    } else {
        let mut r = ([(header::CONTENT_TYPE, content_type)], body).into_response();
        r.headers_mut().insert(header::ETAG, tag);
        r
    };
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    secure_headers(&mut r);
    r
}

/// A small HTML page (the link pages), styled by the app's stylesheet.
fn page(status: StatusCode, body: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>Arr</title><link rel=\"icon\" href=\"/app/mascot.svg\" type=\"image/svg+xml\"><link rel=\"stylesheet\" href=\"/app/app.css\"></head><body><main class=\"link-page\"><img src=\"/app/mascot.svg\" alt=\"\" width=\"64\" height=\"64\">{body}</main></body></html>"
    );
    let mut r = (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    secure_headers(&mut r);
    r
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response {
    let mut r = (
        status,
        Json(json!({ "error": { "code": code, "message": message } })),
    )
        .into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn host(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::HOST).and_then(|v| v.to_str().ok())
}

/// `scheme://authority` of the public URL, and its authority.
fn public_parts(cfg: &OAuthConfig) -> (&str, &str) {
    let url = cfg.public_url.as_str();
    match url.split_once("://") {
        Some((scheme, rest)) => (scheme, rest.split('/').next().unwrap_or(rest)),
        None => ("http", url),
    }
}

impl Web {
    /// Whether the request's Host is the public URL's host.
    fn on_public_host(&self, headers: &HeaderMap) -> Option<&str> {
        let cfg = self.oauth.as_ref()?;
        let (scheme, authority) = public_parts(cfg);
        host(headers)
            .is_some_and(|h| h.eq_ignore_ascii_case(authority))
            .then_some(scheme)
    }

    fn secure(&self, headers: &HeaderMap) -> bool {
        self.on_public_host(headers) == Some("https")
    }

    /// A present `Origin` must be this request's own origin.
    fn same_origin(&self, headers: &HeaderMap) -> bool {
        let Some(origin) = headers.get(header::ORIGIN) else {
            return true;
        };
        let (Some(origin), Some(h)) = (origin.to_str().ok(), host(headers)) else {
            return false;
        };
        let scheme = self.on_public_host(headers).unwrap_or("http");
        origin.eq_ignore_ascii_case(&format!("{scheme}://{h}"))
    }

    /// The `/app/api` checks every request passes before anything else.
    fn check_app(&self, headers: &HeaderMap) -> Option<Response> {
        if headers.get("x-arr-app").and_then(|v| v.to_str().ok()) != Some("1") {
            return Some(json_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "missing X-Arr-App header",
            ));
        }
        if !self.same_origin(headers) {
            return Some(json_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "origin not allowed",
            ));
        }
        None
    }

    /// The live session of a request: `(cookie value, email)`.
    async fn session(&self, headers: &HeaderMap) -> Option<(String, Option<String>)> {
        let id = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .find_map(|c| {
                c.trim()
                    .strip_prefix(SESSION_COOKIE)?
                    .strip_prefix('=')
                    .map(str::to_string)
            })?;
        let key = id.clone();
        let (kind, email) = self.sessions.off(move |s| s.lookup(&key)).await??;
        let allowed = self.oauth.as_ref().map_or(&[][..], |o| &o.allowed_emails);
        session_allowed(&kind, email.as_deref(), allowed).then_some((id, email))
    }

    fn unauthorized(&self) -> Response {
        let mut r = (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": { "code": "unauthorized", "message": "sign in to use Arr" },
                "signin": { "google": self.oauth.is_some() },
            })),
        )
            .into_response();
        r.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        r
    }
}

/// A poster. Same-origin `<img>` requests carry the cookie but not the app header, so this
/// checks the session only. No poster is a plain 404: the app keeps its title tile.
async fn art(State(w): Wa, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    if w.session(&headers).await.is_none() {
        return w.unauthorized();
    }
    let Ok(id) = id.parse::<MediaId>() else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_request", "not a media id");
    };
    let mut r = match w.art.poster(&w.state, &id).await {
        Some((bytes, kind)) => {
            let tag = crate::api::weak_etag(&bytes);
            let mut r = if crate::api::if_none_match(&headers, &tag) {
                crate::api::not_modified(tag)
            } else {
                let mut r = ([(header::CONTENT_TYPE, kind)], bytes).into_response();
                r.headers_mut().insert(header::ETAG, tag);
                r
            };
            r.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=2592000"),
            );
            r
        }
        None => {
            let mut r = StatusCode::NOT_FOUND.into_response();
            r.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            );
            r
        }
    };
    r.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    r
}

async fn me(State(w): Wa, headers: HeaderMap) -> Response {
    if let Some(r) = w.check_app(&headers) {
        return r;
    }
    let Some((_, email)) = w.session(&headers).await else {
        return w.unauthorized();
    };
    // Where Arr is reachable from other devices, for "Use Arr on your phone".
    let public_url = w.oauth.as_ref().map(|o| o.public_url.as_str());
    let mut r = Json(json!({ "email": email, "public_url": public_url })).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

async fn signout(State(w): Wa, headers: HeaderMap) -> Response {
    if let Some(r) = w.check_app(&headers) {
        return r;
    }
    let Some((id, _)) = w.session(&headers).await else {
        return w.unauthorized();
    };
    if !matches!(w.sessions.off(move |s| s.delete(&id)).await, Some(Ok(()))) {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "could not sign you out",
        );
    }
    // This device's notifications end with its session. If this fails, the next pass does it.
    if let Err(e) = w.push.forget_signed_out().await {
        tracing::warn!(error = %e, "could not remove a signed-out device");
    }
    let mut r = StatusCode::NO_CONTENT.into_response();
    let secure = if w.secure(&headers) { "; Secure" } else { "" };
    if let Ok(v) = HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax{secure}"
    )) {
        r.headers_mut().insert(header::SET_COOKIE, v);
    }
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// The public key a browser needs to subscribe to this Arr's notifications.
async fn notifications_key(State(w): Wa, headers: HeaderMap) -> Response {
    if let Some(r) = w.check_app(&headers) {
        return r;
    }
    if w.session(&headers).await.is_none() {
        return w.unauthorized();
    }
    no_store(Json(json!({ "key": w.push.public_key() })).into_response())
}

#[derive(Deserialize)]
struct SubKeys {
    p256dh: String,
    auth: String,
}

/// A browser's `PushSubscription.toJSON()`.
#[derive(Deserialize)]
struct SubBody {
    endpoint: String,
    #[serde(default)]
    keys: Option<SubKeys>,
}

async fn notifications_subscribe(State(w): Wa, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = w.check_app(&headers) {
        return r;
    }
    let Some((session, _)) = w.session(&headers).await else {
        return w.unauthorized();
    };
    let bad = |m: &str| json_error(StatusCode::BAD_REQUEST, "invalid_request", m);
    let Ok(b) = serde_json::from_slice::<SubBody>(&body) else {
        return bad("send the subscription as {endpoint, keys: {p256dh, auth}}");
    };
    let Some(keys) = b.keys else {
        return bad("the subscription has no keys");
    };
    if let Err(m) = push::validate_endpoint(&b.endpoint) {
        return bad(m);
    }
    if let Err(m) = push::check_keys(&keys.p256dh, &keys.auth) {
        return bad(m);
    }
    let sub = push::Sub {
        endpoint: b.endpoint,
        p256dh: keys.p256dh,
        auth: keys.auth,
    };
    match w.push.subscribe(sub, Some(sha256_hex(&session))).await {
        Ok(true) => no_store(StatusCode::NO_CONTENT.into_response()),
        Ok(false) => json_error(
            StatusCode::CONFLICT,
            "too_many_devices",
            "too many devices get notifications already",
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "could not save the subscription",
        ),
    }
}

#[derive(Deserialize)]
struct UnsubBody {
    endpoint: String,
}

async fn notifications_unsubscribe(State(w): Wa, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = w.check_app(&headers) {
        return r;
    }
    if w.session(&headers).await.is_none() {
        return w.unauthorized();
    }
    let Ok(b) = serde_json::from_slice::<UnsubBody>(&body) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "send {endpoint}",
        );
    };
    match w.push.unsubscribe(b.endpoint).await {
        Ok(()) => no_store(StatusCode::NO_CONTENT.into_response()),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "could not remove the subscription",
        ),
    }
}

#[derive(Deserialize)]
struct LinkQuery {
    t: Option<String>,
}

fn token_shaped(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 128
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// The sign-in page of a link. It never uses the token: link previews fetch GETs.
async fn link_page(axum::extract::Query(q): axum::extract::Query<LinkQuery>) -> Response {
    match q.t.filter(|t| token_shaped(t)) {
        Some(t) => page(
            StatusCode::OK,
            &format!(
                "<h1>Sign in to Arr</h1><form method=\"post\" action=\"/app/link\"><input type=\"hidden\" name=\"t\" value=\"{t}\"><button type=\"submit\">Sign in</button></form>"
            ),
        ),
        None => page(
            StatusCode::BAD_REQUEST,
            "<h1>This link isn't valid</h1><p>Ask the person who runs Arr for a new sign-in link.</p>",
        ),
    }
}

#[derive(Deserialize)]
struct LinkForm {
    t: Option<String>,
}

async fn link_consume(State(w): Wa, headers: HeaderMap, Form(f): Form<LinkForm>) -> Response {
    if !w.same_origin(&headers) {
        return page(
            StatusCode::FORBIDDEN,
            "<h1>Not allowed</h1><p>Open the sign-in link again.</p>",
        );
    }
    let session = match f.t.filter(|t| token_shaped(t)) {
        Some(t) => w
            .sessions
            .off(move |s| {
                s.consume_link(&t)
                    .then(|| s.create_session("link", None))
                    .flatten()
            })
            .await
            .flatten(),
        None => None,
    };
    let Some(id) = session else {
        return page(
            StatusCode::GONE,
            "<h1>This link has expired</h1><p>Sign-in links work once and only for 15 minutes. Ask the person who runs Arr for a new one.</p>",
        );
    };
    let mut r = StatusCode::SEE_OTHER.into_response();
    r.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static("/"));
    if let Ok(v) = HeaderValue::from_str(&session_cookie(&id, w.secure(&headers))) {
        r.headers_mut().insert(header::SET_COOKIE, v);
    }
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// Whether the app may call this API route.
fn allowed(method: &Method, path: &str) -> bool {
    let rest = path.strip_prefix("/api/v1/").unwrap_or("");
    let parts: Vec<&str> = rest.split('/').collect();
    match *method {
        Method::GET => matches!(
            parts.as_slice(),
            ["feed"]
                | ["update"]
                | ["settings", "app"]
                | ["system", "health"]
                | ["storage"]
                | ["ideas"]
                | ["discover"]
                | ["people"]
                | ["people", _]
                | ["library", "movies" | "series"]
                | ["sport", "search" | "leagues" | "following" | "events"]
                | ["sport", "league", _]
                | ["sport", "event", _, "copies"]
                | ["show", _]
                | ["show", _, "season", _]
                | ["movie", _]
                | ["copies", _]
                | ["bin"]
        ),
        Method::POST => match parts.as_slice() {
            ["quick-add" | "follow" | "stop" | "quality" | "remove"] => true,
            ["sport", "follow" | "unfollow"] => true,
            ["sport", "event", id, "get"] => !id.is_empty(),
            ["delete"] | ["delete", "preview"] => true,
            ["bin", id, "restore"] => !id.is_empty(),
            // Update now, and a changed setting: signed-in household members only, like the rest.
            ["update"] | ["settings", "app"] => true,
            ["ideas", "hide"] => true,
            ["copies", id, "get"] => !id.is_empty(),
            ["queue", id, "retry"] => !id.is_empty(),
            _ => false,
        },
        Method::DELETE => matches!(
            parts.as_slice(),
            ["ideas", "hide", id] | ["bin", id] if !id.is_empty()
        ),
        _ => false,
    }
}

/// A name to show for a signed-in person: the part of their address before the `@`, with
/// words split on `.`, `_` and `-` and capitalised ("harry.newton" is "Harry Newton"). A
/// sign-in link carries no identity, so it has no name.
fn display_name(email: Option<&str>) -> Option<String> {
    let local = email?.split('@').next()?;
    let name: Vec<String> = local
        .split(['.', '_', '-', '+'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map_or(String::new(), |f| {
                f.to_uppercase()
                    .chain(c.flat_map(char::to_lowercase))
                    .collect()
            })
        })
        .collect();
    let name: String = name.join(" ").chars().take(60).collect();
    (!name.is_empty()).then_some(name)
}

/// The id a requester is kept under: a movie, or the show for a season or episode.
fn title_key(id: &str) -> Option<String> {
    Some(match id.parse::<MediaId>().ok()? {
        m @ MediaId::Movie { .. } => m.to_string(),
        MediaId::Series(k) | MediaId::Season(k, _) | MediaId::Episode(k, _, _) => {
            MediaId::Series(k).to_string()
        }
        // (a sport event has no requester)
        MediaId::Event(_) => return None,
    })
}

/// Which of `annotate`'s cases a request is: (an add, a list read, a single read).
fn annotated_kinds(method: &Method, path: &str) -> (bool, bool, bool) {
    let rest = path.strip_prefix("/api/v1/").unwrap_or("");
    let parts: Vec<&str> = rest.split('/').collect();
    let adds = *method == Method::POST
        && matches!(
            parts.as_slice(),
            ["quick-add"] | ["follow"] | ["copies", _, "get"]
        );
    let reads_list =
        *method == Method::GET && matches!(parts.as_slice(), ["library", "movies" | "series"]);
    let reads_one =
        *method == Method::GET && matches!(parts.as_slice(), ["movie", _] | ["show", _]);
    (adds, reads_list, reads_one)
}

/// Who added what, on the way through the proxy. A successful add made by a signed-in person
/// is remembered by the server (the name never comes from the page), and the title reads
/// carry `requested_by`: the first person who added the title, or null.
fn annotate(
    sessions: &Sessions,
    method: &Method,
    path: &str,
    email: Option<&str>,
    status: StatusCode,
    raw: axum::body::Bytes,
) -> axum::body::Bytes {
    if !status.is_success() {
        return raw;
    }
    let (adds, reads_list, reads_one) = annotated_kinds(method, path);
    if !(adds || reads_list || reads_one) {
        return raw;
    }
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return raw;
    };
    if adds {
        // Turning following off is not an add, and neither is asking for a movie while movies
        // are off or for what is in Plex already (a show is followed from now on all the same).
        let made = match v["outcome"].as_str() {
            Some("movies_off") => false,
            Some("in_plex") => v["media_id"]
                .as_str()
                .is_some_and(|id| matches!(id.parse(), Ok(MediaId::Series(_)))),
            _ => v["following"] != serde_json::Value::Bool(false),
        };
        if made
            && let (Some(name), Some(key)) = (
                display_name(email),
                v["media_id"].as_str().and_then(title_key),
            )
        {
            sessions.record_requester(&key, &name);
        }
        return raw;
    }
    let lookup = |id: Option<&str>| {
        id.and_then(title_key)
            .and_then(|k| sessions.requester(&k))
            .map_or(serde_json::Value::Null, serde_json::Value::String)
    };
    if reads_one {
        let who = lookup(v["media_id"].as_str());
        v["requested_by"] = who;
    } else if let Some(items) = v["items"].as_array_mut() {
        for item in items {
            let who = lookup(item["id"].as_str());
            item["requested_by"] = who;
        }
    }
    serde_json::to_vec(&v).map_or(raw, Into::into)
}

async fn proxy(State(w): Wa, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    if let Some(r) = w.check_app(&parts.headers) {
        return r;
    }
    let Some((_, email)) = w.session(&parts.headers).await else {
        return w.unauthorized();
    };
    let path = parts
        .uri
        .path()
        .strip_prefix("/app")
        .unwrap_or(parts.uri.path())
        .to_string();
    if !allowed(&parts.method, &path) {
        return json_error(StatusCode::NOT_FOUND, "not_found", "no such route");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_PROXY_BODY).await else {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "request body too large",
        );
    };
    let parts_path = path.clone();
    let uri = match parts.uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    let mut auth = match HeaderValue::from_str(&format!("Bearer {}", w.token)) {
        Ok(v) => v,
        Err(_) => return json_error(StatusCode::BAD_GATEWAY, "bad_gateway", "API unavailable"),
    };
    auth.set_sensitive(true);
    let (adds, reads_list, reads_one) = annotated_kinds(&parts.method, &parts_path);
    let mut rb = Request::builder()
        .method(parts.method.clone())
        .uri(uri)
        .header(header::AUTHORIZATION, auth);
    if let Some(ct) = parts.headers.get(header::CONTENT_TYPE) {
        rb = rb.header(header::CONTENT_TYPE, ct);
    }
    // Forward conditional checks only when the proxy passes the reply straight through; annotated
    // reads add `requested_by`, so their ETag is computed after annotation below.
    if !(reads_list || reads_one)
        && let Some(inm) = parts.headers.get(header::IF_NONE_MATCH)
    {
        rb = rb.header(header::IF_NONE_MATCH, inm);
    }
    let Ok(inner) = rb.body(Body::from(bytes)) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_request", "bad request");
    };
    let Ok(resp) = w.api.clone().oneshot(inner).await;
    let (rp, rbody) = resp.into_parts();
    let mut annotated_tag = None;
    let body = if adds || reads_list || reads_one {
        let Ok(raw) = axum::body::to_bytes(rbody, MAX_PROXY_REPLY).await else {
            return json_error(StatusCode::BAD_GATEWAY, "bad_gateway", "reply too large");
        };
        let (method, status) = (parts.method.clone(), rp.status);
        let Some(raw) = w
            .sessions
            .off(move |s| annotate(s, &method, &parts_path, email.as_deref(), status, raw))
            .await
        else {
            return json_error(StatusCode::BAD_GATEWAY, "bad_gateway", "API unavailable");
        };
        if (reads_list || reads_one) && rp.status.is_success() {
            let tag = crate::api::weak_etag(&raw);
            if crate::api::if_none_match(&parts.headers, &tag) {
                let mut out = crate::api::not_modified(tag);
                out.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                return out;
            }
            annotated_tag = Some(tag);
        }
        Body::from(raw)
    } else {
        // Passed through as it comes, not held whole in memory.
        if axum::body::HttpBody::size_hint(&rbody).lower() > MAX_PROXY_REPLY as u64 {
            return json_error(StatusCode::BAD_GATEWAY, "bad_gateway", "reply too large");
        }
        rbody
    };
    let mut out = Response::new(body);
    *out.status_mut() = rp.status;
    for name in [header::CONTENT_TYPE, header::RETRY_AFTER, header::ETAG] {
        if let Some(v) = rp.headers.get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    if let Some(tag) = annotated_tag {
        out.headers_mut().insert(header::ETAG, tag);
    }
    out.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;

    fn call(
        s: &Sessions,
        method: Method,
        path: &str,
        email: Option<&str>,
        body: serde_json::Value,
    ) -> serde_json::Value {
        let out = annotate(
            s,
            &method,
            path,
            email,
            StatusCode::OK,
            Bytes::from(body.to_string()),
        );
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn names_come_from_the_address() {
        assert_eq!(
            display_name(Some("harry.newton@example.com")).as_deref(),
            Some("Harry Newton")
        );
        assert_eq!(display_name(Some("SAM_o@x.org")).as_deref(), Some("Sam O"));
        assert_eq!(display_name(Some("@x.org")), None);
        assert_eq!(display_name(None), None);
    }

    #[test]
    fn the_first_person_to_add_a_title_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let s = Sessions::open(dir.path()).unwrap();
        let add = json!({ "media_id": "movie:tmdb:603", "title": "The Matrix" });
        // A sign-in link has no name: nothing is recorded.
        call(&s, Method::POST, "/api/v1/quick-add", None, add.clone());
        assert_eq!(s.requester("movie:tmdb:603"), None);
        call(
            &s,
            Method::POST,
            "/api/v1/quick-add",
            Some("ann@x.org"),
            add.clone(),
        );
        call(
            &s,
            Method::POST,
            "/api/v1/quick-add",
            Some("bob@x.org"),
            add,
        );
        assert_eq!(s.requester("movie:tmdb:603").as_deref(), Some("Ann"));
        // An episode or season add counts for its show; turning following off does not.
        call(
            &s,
            Method::POST,
            "/api/v1/copies/season:tvdb:5:2/get",
            Some("bob@x.org"),
            json!({ "media_id": "season:tvdb:5:2" }),
        );
        assert_eq!(s.requester("series:tvdb:5").as_deref(), Some("Bob"));
        call(
            &s,
            Method::POST,
            "/api/v1/follow",
            Some("ann@x.org"),
            json!({ "media_id": "series:tvdb:6", "following": false }),
        );
        assert_eq!(s.requester("series:tvdb:6"), None);
        // Reads carry the name, or null.
        let v = call(
            &s,
            Method::GET,
            "/api/v1/library/movies",
            None,
            json!({ "items": [{ "id": "movie:tmdb:603" }, { "id": "movie:tmdb:1" }] }),
        );
        assert_eq!(v["items"][0]["requested_by"], "Ann");
        assert!(v["items"][1]["requested_by"].is_null());
        let v = call(
            &s,
            Method::GET,
            "/api/v1/show/series:tvdb:5",
            None,
            json!({ "media_id": "series:tvdb:5" }),
        );
        assert_eq!(v["requested_by"], "Bob");
        // Nor does a request that was not made: movies are off, or it is in Plex already.
        for (id, outcome) in [
            ("movie:tmdb:11", "movies_off"),
            ("movie:tmdb:12", "in_plex"),
            ("season:tvdb:7:1", "in_plex"),
            ("episode:tvdb:8:1:2", "in_plex"),
        ] {
            call(
                &s,
                Method::POST,
                "/api/v1/quick-add",
                Some("cy@x.org"),
                json!({ "media_id": id, "outcome": outcome }),
            );
            assert_eq!(s.requester(&title_key(id).unwrap()), None, "{id} {outcome}");
        }
        // A show whose latest season is in Plex is still followed from now on: that is an add.
        call(
            &s,
            Method::POST,
            "/api/v1/quick-add",
            Some("cy@x.org"),
            json!({ "media_id": "series:tvdb:9", "outcome": "in_plex" }),
        );
        assert_eq!(s.requester("series:tvdb:9").as_deref(), Some("Cy"));
        // A failed add records nothing.
        let out = annotate(
            &s,
            &Method::POST,
            "/api/v1/quick-add",
            Some("cy@x.org"),
            StatusCode::CONFLICT,
            Bytes::from(json!({ "media_id": "movie:tmdb:9" }).to_string()),
        );
        assert!(!out.is_empty());
        assert_eq!(s.requester("movie:tmdb:9"), None);
    }

    #[test]
    fn the_app_may_read_sport_and_follow_but_not_reach_anything_else_new() {
        let get = |p: &str| allowed(&Method::GET, p);
        let post = |p: &str| allowed(&Method::POST, p);
        for p in [
            "/api/v1/sport/search",
            "/api/v1/sport/leagues",
            "/api/v1/sport/following",
            "/api/v1/sport/events",
            "/api/v1/sport/league/nba",
        ] {
            assert!(get(p), "{p}");
            assert!(!post(p) || p.ends_with("follow"), "{p}");
        }
        assert!(post("/api/v1/sport/follow") && post("/api/v1/sport/unfollow"));
        assert!(!get("/api/v1/sport/follow") && !get("/api/v1/sport"));
        assert!(!get("/api/v1/sport/league/nba/extra"));
        assert!(!allowed(&Method::DELETE, "/api/v1/sport/league/nba"));
    }

    #[test]
    fn the_app_may_read_the_copies_of_an_event_and_pick_one() {
        let get = |p: &str| allowed(&Method::GET, p);
        assert!(get("/api/v1/sport/event/event:ufc:600061400/copies"));
        assert!(get("/api/v1/sport/event/event:ufc:600061400:main/copies"));
        // Only a read: no write verb, no deeper path, no event without its copies.
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(
                !allowed(&method, "/api/v1/sport/event/event:ufc:600061400/copies"),
                "{method}"
            );
        }
        assert!(!get("/api/v1/sport/event/event:ufc:600061400"));
        assert!(!get("/api/v1/sport/event/event:ufc:600061400/copies/get"));
        // ...and may pick one (a POST of its own), nothing else about an event.
        assert!(allowed(
            &Method::POST,
            "/api/v1/sport/event/event:ufc:600061400/get"
        ));
        assert!(!allowed(
            &Method::POST,
            "/api/v1/sport/event/event:ufc:600061400/copies"
        ));
        assert!(!allowed(
            &Method::POST,
            "/api/v1/sport/event/event:ufc:600061400/get/now"
        ));
    }
}
