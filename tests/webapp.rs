//! The web app: pages and headers, sign-in links and sessions, the allow-listed proxy, the
//! feed, ideas and quick-add endpoints, and Google sign-in for the app. The common helpers
//! serve `api::router`; these tests serve `api::app` (the app's own routes) over the same
//! state.
#![recursion_limit = "256"]

mod common;

use arr::{api, fsutil};
use axum::extract::{Form, State};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use common::*;
use reqwest::Method;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

// ------------------------------------------------------------------ harness

struct Site {
    base: String,
    http: reqwest::Client,
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn serve(state: Arc<api::AppState>) -> Site {
    let (app, _stop) = api::app(state).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Site {
        base,
        http: client(),
    }
}

impl Site {
    fn plain(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http.request(method, format!("{}{path}", self.base))
    }

    /// A request the app makes: the marker header and the session cookie.
    fn app(&self, method: Method, path: &str, cookie: Option<&str>) -> reqwest::RequestBuilder {
        let rb = self.plain(method, path).header("x-arr-app", "1");
        match cookie {
            Some(c) => rb.header("cookie", c),
            None => rb,
        }
    }

    async fn json(&self, rb: reqwest::RequestBuilder) -> (u16, Value) {
        let r = rb.send().await.unwrap();
        let status = r.status().as_u16();
        let text = r.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// Signs in with a fresh `arr app-link` link; returns the cookie to send back.
    async fn sign_in(&self, e: &Exec) -> String {
        let token = link_token(e);
        let r = self.consume(&token).await;
        assert_eq!(r.status(), 303);
        session_cookie(&r)
    }

    async fn consume(&self, token: &str) -> reqwest::Response {
        self.plain(Method::POST, "/app/link")
            .form(&[("t", token)])
            .send()
            .await
            .unwrap()
    }
}

fn link_token(e: &Exec) -> String {
    let link = arr::webapp::app_link(&e.state.cfg).unwrap();
    let (path, token) = link.split_once("/app/link?t=").unwrap();
    assert!(path.starts_with("http://localhost:"), "{path}");
    token.to_string()
}

/// `arr_session=<value>` from a reply's `Set-Cookie`.
fn session_cookie(r: &reqwest::Response) -> String {
    r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn exec() -> Exec {
    start_exec(ExecOptions {
        tmdb: true,
        ..Default::default()
    })
    .await
}

fn first_grab(v: &Value) -> String {
    v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap_or_else(|| panic!("{v}"))
        .to_string()
}

// ------------------------------------------------------------------ pages and sessions

#[tokio::test]
async fn pages_and_assets_carry_the_security_headers() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let csp = "default-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";
    for (path, kind, cache) in [
        ("/", "text/html", "no-cache"),
        ("/app/app.js", "text/javascript", "no-cache"),
        ("/app/app.css", "text/css", "no-cache"),
        ("/app/mascot.svg", "image/svg+xml", "no-cache"),
        ("/app/tmdb.svg", "image/svg+xml", "no-cache"),
        ("/app/qrcodegen.js", "text/javascript", "no-cache"),
        (
            "/app/manifest.webmanifest",
            "application/manifest+json",
            "no-cache",
        ),
        (
            "/app/icons/apple-touch-icon.png",
            "image/png",
            "public, max-age=31536000, immutable",
        ),
        (
            "/app/icons/icon-192.png",
            "image/png",
            "public, max-age=31536000, immutable",
        ),
        (
            "/app/icons/icon-512.png",
            "image/png",
            "public, max-age=31536000, immutable",
        ),
        (
            "/app/icons/icon-maskable-512.png",
            "image/png",
            "public, max-age=31536000, immutable",
        ),
        (
            "/app/fonts/nunito-latin.woff2",
            "font/woff2",
            "public, max-age=31536000, immutable",
        ),
        (
            "/app/fonts/nunito-latin-ext.woff2",
            "font/woff2",
            "public, max-age=31536000, immutable",
        ),
    ] {
        let r = site.plain(Method::GET, path).send().await.unwrap();
        assert_eq!(r.status(), 200, "{path}");
        let h = r.headers();
        assert!(
            h["content-type"].to_str().unwrap().starts_with(kind),
            "{path}"
        );
        assert_eq!(h["cache-control"], cache, "{path}");
        assert_eq!(h["content-security-policy"], csp, "{path}");
        assert_eq!(h["x-frame-options"], "DENY", "{path}");
        assert_eq!(h["x-content-type-options"], "nosniff", "{path}");
        assert_eq!(h["referrer-policy"], "same-origin", "{path}");
        assert!(!r.bytes().await.unwrap().is_empty(), "{path}");
    }
    // The page needs no inline script or style.
    let html = site
        .plain(Method::GET, "/")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("/app/app.js") && html.contains("/app/app.css"));
    assert!(!html.contains("<style") && !html.contains("onclick"));
    // Settings is a tab, and Sign out lives in its "You" section, not in the footer.
    let js = site
        .plain(Method::GET, "/app/app.js")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(js.contains("['/settings', 'Settings', 'settings']"));
    assert!(js.contains("function You()") && js.contains("id: 'signout'"));
    assert!(!js.contains("settings-link"));
    // It can be put on a home screen: a manifest, a touch icon and a theme colour.
    for want in [
        "rel=\"manifest\" href=\"/app/manifest.webmanifest\"",
        "rel=\"apple-touch-icon\" href=\"/app/icons/apple-touch-icon.png\"",
        "name=\"theme-color\"",
    ] {
        assert!(html.contains(want), "index.html lacks {want}");
    }
    // The QR code script is only fetched when Settings shows it.
    assert!(!html.contains("qrcodegen.js") && js.contains("el.src = '/app/qrcodegen.js'"));
    let manifest: Value = site
        .plain(Method::GET, "/app/manifest.webmanifest")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for (key, want) in [
        ("name", "Arr"),
        ("short_name", "Arr"),
        ("start_url", "/"),
        ("scope", "/"),
        ("display", "standalone"),
        ("background_color", "#fff8ef"),
        ("theme_color", "#1c8576"),
    ] {
        assert_eq!(manifest[key], want, "{key}");
    }
    // Every icon the manifest names is served, as the PNG of the size it says.
    let icons = manifest["icons"].as_array().unwrap();
    assert!(icons.iter().any(|i| i["purpose"] == "maskable"));
    for i in icons {
        let bytes = site
            .plain(Method::GET, i["src"].as_str().unwrap())
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let side: u32 = i["sizes"]
            .as_str()
            .unwrap()
            .split('x')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{i}");
        let dim = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        assert_eq!((dim(16), dim(20)), (side, side), "{i}");
    }
    // Browsers that ask for /favicon.ico are sent to the mascot; the page names it too.
    let r = site
        .plain(Method::GET, "/favicon.ico")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 307);
    assert_eq!(r.headers()["location"], "/app/mascot.svg");
    assert_eq!(r.headers()["content-security-policy"], csp);
    assert!(html.contains("rel=\"icon\" href=\"/app/mascot.svg\" type=\"image/svg+xml\""));
    let link = site.plain(Method::GET, "/app/link").send().await.unwrap();
    assert!(
        link.text()
            .await
            .unwrap()
            .contains("rel=\"icon\" href=\"/app/mascot.svg\""),
        "the sign-in page has the icon too"
    );
    // The API keeps answering where it always did.
    let (s, v) = site.json(site.plain(Method::GET, "/api/v1/health")).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    let (s, v) = site.json(site.plain(Method::GET, "/api/v1/nope")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")));
}

#[tokio::test]
async fn vendored_preact_is_served_as_committed() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    for (path, kind, committed) in [
        (
            "/app/vendor/preact.mjs",
            "text/javascript",
            &include_bytes!("../src/webapp/vendor/preact.mjs")[..],
        ),
        (
            "/app/vendor/hooks.mjs",
            "text/javascript",
            &include_bytes!("../src/webapp/vendor/hooks.mjs")[..],
        ),
        (
            "/app/vendor/LICENSE-preact",
            "text/plain",
            &include_bytes!("../src/webapp/vendor/LICENSE-preact")[..],
        ),
    ] {
        let r = site.plain(Method::GET, path).send().await.unwrap();
        assert_eq!(r.status(), 200, "{path}");
        assert!(
            r.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with(kind),
            "{path}"
        );
        assert_eq!(r.headers()["cache-control"], "no-cache", "{path}");
        assert_eq!(&r.bytes().await.unwrap()[..], committed, "{path}");
    }
    // The hooks build imports Preact by the served path, not the bare name the CSP cannot map.
    let hooks = include_str!("../src/webapp/vendor/hooks.mjs");
    assert!(hooks.contains("from\"/app/vendor/preact.mjs\""));
    assert!(!hooks.contains("from\"preact\""));
}

#[tokio::test]
async fn app_requests_need_the_marker_and_the_same_origin() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    // Without a session: 401 with the sign-in choices (no Google here).
    let (s, v) = site.json(site.app(Method::GET, "/app/api/me", None)).await;
    assert_eq!(s, 401, "{v}");
    assert_eq!(v["signin"]["google"], false);
    assert!(v["error"]["message"].is_string());
    // The marker header is required on every /app/api request, GET included.
    let (s, v) = site.json(site.plain(Method::GET, "/app/api/me")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("forbidden")));
    let cookie = site.sign_in(&e).await;
    let (s, _) = site
        .json(
            site.plain(Method::GET, "/app/api/v1/feed")
                .header("cookie", &cookie),
        )
        .await;
    assert_eq!(s, 403);
    // A foreign Origin is refused, even with a good session; the app's own origin is fine.
    let (s, _) = site
        .json(
            site.app(Method::GET, "/app/api/me", Some(&cookie))
                .header("origin", "https://evil.example"),
        )
        .await;
    assert_eq!(s, 403);
    let (s, _) = site
        .json(
            site.app(Method::POST, "/app/api/v1/quick-add", Some(&cookie))
                .header("origin", "https://evil.example")
                .json(&json!({ "media_id": "movie:tmdb:603" })),
        )
        .await;
    assert_eq!(s, 403);
    let (s, v) = site
        .json(
            site.app(Method::GET, "/app/api/me", Some(&cookie))
                .header("origin", site.base.clone()),
        )
        .await;
    assert_eq!((s, &v["email"]), (200, &Value::Null), "{v}");
    // Google sign-in does not exist without [mcp.oauth].
    let (s, _) = site.json(site.plain(Method::GET, "/app/signin")).await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn a_link_signs_in_once_and_expires() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let token = link_token(&e);
    // The page never consumes the link (link previews fetch it): it only offers a button.
    for _ in 0..2 {
        let r = site
            .plain(Method::GET, &format!("/app/link?t={token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let html = r.text().await.unwrap();
        assert!(
            html.contains("method=\"post\"") && html.contains(&token),
            "{html}"
        );
    }
    // A foreign origin cannot use it, and that does not burn it.
    let r = site
        .plain(Method::POST, "/app/link")
        .header("origin", "https://evil.example")
        .form(&[("t", token.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = site.consume(&token).await;
    assert_eq!(r.status(), 303);
    assert_eq!(r.headers()["location"], "/");
    let set = r.headers()["set-cookie"].to_str().unwrap().to_string();
    for part in [
        "arr_session=",
        "Path=/",
        "Max-Age=2592000",
        "HttpOnly",
        "SameSite=Lax",
    ] {
        assert!(set.contains(part), "{set}");
    }
    assert!(!set.contains("Secure"), "plain http: {set}");
    let cookie = set.split(';').next().unwrap().to_string();
    // Only the hash of the session is stored.
    let db = rusqlite::Connection::open(e.dir.join("web.sqlite")).unwrap();
    let stored: Vec<String> = db
        .prepare("SELECT hash FROM sessions")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(stored.len(), 1);
    assert!(!cookie.contains(&stored[0]) && !stored[0].contains(&cookie[12..]));
    // Signed in: me, then the feed through the proxy.
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/me", Some(&cookie)))
        .await;
    assert_eq!((s, &v["email"]), (200, &Value::Null), "{v}");
    // No remote access: the app is told there is no public address.
    assert!(v["public_url"].is_null(), "{v}");
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/feed", Some(&cookie)))
        .await;
    assert_eq!(s, 200, "{v}");
    assert!(v["needs_you"].is_array() && v["coming_up"].is_array());
    // Single use.
    let r = site.consume(&token).await;
    assert_eq!(r.status(), 410);
    assert!(r.headers().get("set-cookie").is_none());
    // Expiry (15 minutes): an old link no longer works.
    let old = link_token(&e);
    db.execute("UPDATE links SET expires_at = 1", []).unwrap();
    assert_eq!(site.consume(&old).await.status(), 410);
    assert_eq!(
        site.consume("not-a-real-token").await.status(),
        410,
        "unknown tokens are refused"
    );
    // Sign out: the cookie is cleared and the session is gone.
    let r = site
        .app(Method::POST, "/app/api/signout", Some(&cookie))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert!(
        r.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    let (s, _) = site
        .json(site.app(Method::GET, "/app/api/me", Some(&cookie)))
        .await;
    assert_eq!(s, 401);
    let (s, _) = site
        .json(site.app(Method::GET, "/app/api/v1/feed", Some(&cookie)))
        .await;
    assert_eq!(s, 401);
}

#[tokio::test]
async fn the_app_refuses_an_oversized_body() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let big = format!(r#"{{"endpoint":"{}"}}"#, "x".repeat(100 * 1024));
    let r = site
        .app(
            Method::POST,
            "/app/api/v1/notifications/subscribe",
            Some(&cookie),
        )
        .header("content-type", "application/json")
        .body(big)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    let r = site
        .plain(Method::POST, "/app/link")
        .form(&[("t", "x".repeat(100 * 1024))])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
}

#[tokio::test]
async fn the_proxy_only_passes_the_allow_listed_routes() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let none = site
        .json(site.app(Method::GET, "/app/api/v1/feed", None))
        .await;
    assert_eq!(none.0, 401);
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    for (method, path) in [
        (Method::POST, "/app/api/v1/library"),
        (Method::GET, "/app/api/v1/settings"),
        (Method::GET, "/app/api/v1/health"),
        (Method::GET, "/app/api/v1/queue"),
        (Method::GET, "/app/api/v1/openapi.json"),
        (Method::DELETE, "/app/api/v1/library/movie:tmdb:603"),
        (Method::POST, "/app/api/v1/queue/grb_x/cancel"),
        (Method::GET, "/app/api/v1/quick-add"),
        (Method::POST, "/app/api/v1/feed"),
        (Method::GET, "/app/api/v1/library/movies/extra"),
    ] {
        let (s, v) = site.json(site.app(method.clone(), path, c)).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (404, Some("not_found")),
            "{method} {path}"
        );
    }
    // The query string reaches the API, which still validates it.
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/discover?kind=series&q=fargo", c))
        .await;
    assert_eq!(s, 200, "{v}");
    assert!(
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["title"] == "Fargo")
    );
    let (s, _) = site
        .json(site.app(Method::GET, "/app/api/v1/discover?kind=series", c))
        .await;
    assert_eq!(s, 400);
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/library/movies?limit=2", c))
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    // The API token is never needed (or accepted) from the browser side.
    let (s, _) = site
        .json(
            site.app(Method::GET, "/app/api/v1/feed", None)
                .bearer_auth(TOKEN),
        )
        .await;
    assert_eq!(s, 401);
}

#[tokio::test]
async fn the_app_has_the_delete_controls_and_reaches_the_bin_routes() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let js = site
        .plain(Method::GET, "/app/app.js")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    // Movie, show, season and episode each have a delete control; the question and the bin render.
    for want in [
        "'Delete files…'",
        "'Delete this season’s files…'",
        "deleteLink('del:' + e.media_id, 'Delete…'",
        "function ConfirmDelete()",
        "'data-fk': 'del-cancel'",
        "'data-fk': 'del-go'",
        "Get a new copy afterwards",
        "'/v1/delete/preview'",
        "function BinSection()",
        "'Delete now'",
        "restoreEntry(res.id)",
        "A download is still being shared",
    ] {
        assert!(js.contains(want), "app.js lacks {want}");
    }
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    let (s, v) = site
        .json(
            site.app(Method::POST, "/app/api/v1/delete/preview", c)
                .json(&json!({ "media_id": "movie:tmdb:604" })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let token = v["token"].as_str().unwrap().to_string();
    let (s, v) = site
        .json(
            site.app(Method::POST, "/app/api/v1/delete", c)
                .json(&json!({ "media_id": "movie:tmdb:604", "token": token })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let id = v["delete_id"].as_str().unwrap().to_string();
    let (s, v) = site.json(site.app(Method::GET, "/app/api/v1/bin", c)).await;
    assert_eq!((s, v["entries"][0]["delete_id"].clone()), (200, json!(id)));
    let (s, v) = site
        .json(site.app(Method::POST, &format!("/app/api/v1/bin/{id}/restore"), c))
        .await;
    assert_eq!((s, v["restored"].clone()), (200, json!(1)), "{v}");
    let (s, v) = site
        .json(site.app(Method::DELETE, &format!("/app/api/v1/bin/{id}"), c))
        .await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")));
    // Nothing else about the bin or deleting is open to the app.
    for (method, path) in [
        (Method::GET, "/app/api/v1/delete"),
        (Method::POST, "/app/api/v1/bin"),
        (Method::GET, "/app/api/v1/bin/x/restore"),
        (Method::DELETE, "/app/api/v1/bin"),
    ] {
        let (s, v) = site.json(site.app(method.clone(), path, c)).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (404, Some("not_found")),
            "{method} {path}"
        );
    }
}

// ------------------------------------------------------------------ sport

#[tokio::test]
async fn the_app_has_its_sport_screens_and_promises_nothing_it_does_not_do() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let js = site
        .plain(Method::GET, "/app/app.js")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    // The league page opens like a title's, search, Home and the Library list sport, and a follow
    // changes at once and goes back when it fails.
    for want in [
        "|league)\\/(.+)$/",
        "function leagueBody()",
        "function SportHits(",
        "function SportFollowing()",
        "function EventRow(",
        "sportReq('/search?q='",
        "'/follow' : '/unfollow'",
        "n('sport')",
        "['sport', 'Sport']",
        "'Unfollow'",
        "Updating the schedule…",
        "Showing what Arr had.",
        "Nothing is scheduled right now. It may be the off season.",
        "Sport isn't switched on for this Arr.",
        "Search for a league above",
        "S.feed.sport_enabled",
        // A fresh read brings the retained snapshots to its answer before it drops a tap's override,
        // and a Library read that a follow or unfollow overtook is not used.
        "function patchSnapshots(",
        "patchSnapshots(k, v);",
        "if (gen !== SF.gen)",
        "FOL.get(folKey(f)) !== false",
        // Every sport request has a deadline, a change that runs out of time is a failure that is
        // read back, and the list keeps the server's rows (a pending unfollow is hidden at render).
        // The Library's answer is the whole followed set: what it leaves out is reconciled to "not followed".
        "function settleAbsent(followed)",
        "settleAbsent(new Set(SF.rows.map(folKey)))",
        "const SPORT_MS = {",
        "if (r && r.timedOut) loadFollowing();",
        "SF.rows = r.data.following || []; SF.state = 'ok';",
        "canHover()",
        // A list that holds only the prelims says so.
        "labelled = groups.length > 1 || groups[0] !== 'whole'",
    ] {
        assert!(js.contains(want), "app.js lacks {want}");
    }
    // What a person reads about sport says nothing of results or scores. (It says what Arr is
    // getting when a person picks a copy, by hand; comments are left out, they say why.)
    let start = js.find("// ---------- sport:").unwrap();
    let end = js.find("// ---------- home ----------").unwrap();
    let comments = regex::Regex::new(r"//[^\n]*").unwrap();
    let copy = comments.replace_all(&js[start..end], "").to_lowercase();
    for word in ["score", "result", "winner", "won ", "watch", "record"] {
        assert!(!copy.contains(word), "sport copy mentions {word}");
    }
    // Sport is not in the search box's words, so nothing about it shows when it is off.
    assert!(js.contains("placeholder: 'Find a movie or show'"));
}

#[tokio::test]
async fn the_app_follows_a_league_and_reads_its_schedule_through_the_proxy() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    let get = |path: &'static str| site.json(site.app(Method::GET, path, c));
    let post =
        |path: &'static str, body: Value| site.json(site.app(Method::POST, path, c).json(&body));
    let (s, v) = get("/app/api/v1/sport/search?q=premier").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["leagues"][0]["slug"], "premier-league");
    assert_eq!(v["leagues"][0]["followed"], false);
    // Following answers at once with what the app needs for its note; soccer reads home v away.
    let (s, v) = post(
        "/app/api/v1/sport/follow",
        json!({ "league": "premier-league" }),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["follow"]["league"]["slug"], "premier-league");
    assert_eq!(v["schedule_read"], true, "{v}");
    assert!(v["upcoming"].as_u64().unwrap() > 0, "{v}");
    assert_eq!(v["next_event"]["name"], "Manchester City v Fulham", "{v}");
    let (s, v) = get("/app/api/v1/sport/league/premier-league").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["league"]["followed"], true);
    assert_eq!(v["schedule"]["updating"], false);
    assert!(
        v["upcoming"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == "Manchester City v Fulham" && x["state"] == "scheduled"),
        "{v}"
    );
    assert!(
        v["teams"].as_array().unwrap().len() > 8,
        "a long list to filter"
    );
    // Home's Coming up and the Library list.
    let (_, v) = get("/app/api/v1/feed").await;
    assert_eq!(v["sport_enabled"], true, "{v}");
    assert!(!v["sport"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(v["sport"][0]["league"]["slug"], "premier-league");
    let (_, v) = get("/app/api/v1/sport/following").await;
    assert_eq!(v["following"][0]["league"]["name"], "Premier League");
    assert_eq!(
        v["following"][0]["next_event"]["name"],
        "Manchester City v Fulham"
    );
    // A team can be followed too, then both stop.
    let (s, v) = post(
        "/app/api/v1/sport/follow",
        json!({ "league": "premier-league", "team_id": "382" }),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    let (_, v) = post(
        "/app/api/v1/sport/unfollow",
        json!({ "league": "premier-league", "team_id": "382" }),
    )
    .await;
    assert_eq!(v["removed"], true);
    let (_, v) = post(
        "/app/api/v1/sport/unfollow",
        json!({ "league": "premier-league" }),
    )
    .await;
    assert_eq!(v["removed"], true);
    let (_, v) = get("/app/api/v1/sport/following").await;
    assert_eq!(v["following"], json!([]));
    // An unknown league is a plain 404, which the page words as "doesn't know that league".
    let (s, v) = get("/app/api/v1/sport/league/no-such-league").await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")));
}

#[test]
fn the_harness_refuses_a_config_that_would_reach_the_real_sport_source() {
    let mock: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
    let load = |extra: &str| {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        write_managed_config(&state, mock, false, extra);
        std::panic::catch_unwind(|| load_local(&state.join("config.toml"))).is_ok()
    };
    // The writers say `[sports] enabled = false` unless asked; a config that turns sport on
    // without a loopback base_url (so it means the real source) fails the harness at once.
    assert!(load(""), "off by default");
    assert!(
        load("[sports]\nbase_url = \"http://127.0.0.1:1/espn\"\n"),
        "the fake is fine"
    );
    assert!(
        !load("[sports]\nenabled = true\n"),
        "the real source is refused"
    );
}

#[tokio::test]
async fn search_keeps_the_people_in_one_place_at_the_top() {
    // Source assertions only: the sequences themselves (staggered answers, typing on, the same
    // query again) are driven by the browser rig, not here.
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let js = site
        .plain(Method::GET, "/app/app.js")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for want in [
        "function carryPeople(p, q)",
        "people && people.person ? h('div', { class: 'people-sec' }",
        "if (pdone && pend && entry) entry.people = pend;",
        "const terminal = () => both() && !rowsReady();",
        "if (!terminal() && (!both() || !pdone)) await Promise.race([settled,",
        "'data-flip': fl",
    ] {
        assert!(js.contains(want), "app.js lacks {want}");
    }
    // The names row is drawn once, at the top, and no longer after the sport section.
    assert_eq!(
        js.matches("h(PeopleRow, { names: people.names })").count(),
        1
    );
}

#[tokio::test]
async fn with_sport_off_the_app_gets_the_answer_it_hides_sport_on() {
    let e = start_exec(ExecOptions {
        tmdb: true,
        sports: false,
        ..Default::default()
    })
    .await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    for path in [
        "/app/api/v1/sport/search?q=premier",
        "/app/api/v1/sport/following",
        "/app/api/v1/sport/league/nba",
    ] {
        let (s, v) = site.json(site.app(Method::GET, path, c)).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (503, Some("provider_not_configured")),
            "{path}"
        );
    }
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/feed", c))
        .await;
    assert_eq!((s, v["sport"].clone()), (200, json!([])), "{v}");
    assert_eq!(
        v["sport_enabled"], false,
        "the app hides sport from the first draw: {v}"
    );
}

// ------------------------------------------------------------------ feed

fn matrix_files() -> Vec<(String, Vec<u8>)> {
    vec![("The.Matrix.1999.1080p.WEB-DL.x264-UM.mkv".into(), mkv(3))]
}

#[tokio::test]
async fn the_feed_tells_what_is_happening_in_plain_words() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let feed = || async {
        let (s, v) = site
            .json(site.app(Method::GET, "/app/api/v1/feed", Some(&cookie)))
            .await;
        assert_eq!(s, 200, "{v}");
        v
    };
    let empty = feed().await;
    assert_eq!(empty["movies_enabled"], true);
    for k in ["needs_you", "on_its_way", "arrived", "looking", "coming_up"] {
        assert_eq!(empty[k], json!([]), "{k}");
    }
    assert!(OffsetDateTime::parse(empty["generated_at"].as_str().unwrap(), &Rfc3339).is_ok());

    // A download in progress.
    let (hash, r) = e.publish(
        "The.Matrix.1999.1080p.WEB-DL.x264-UM",
        "The.Matrix.1999.1080p.WEB-DL.x264-UM",
        matrix_files(),
        8.0,
        false,
    );
    e.search_results("The Matrix 1999", vec![r]);
    let (s, v, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "movie:tmdb:603", "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    let matrix = first_grab(&v);
    let v = feed().await;
    let item = &v["on_its_way"][0];
    assert_eq!(item["grab_id"], matrix.as_str(), "{v}");
    assert_eq!(
        (
            item["title"].clone(),
            item["year"].clone(),
            item["detail"].clone()
        ),
        (json!("The Matrix"), json!(1999), Value::Null)
    );
    assert_eq!(item["media_id"], "movie:tmdb:603");
    assert_eq!(item["stage"], "found", "not submitted yet");
    assert_eq!(item["paused"], false);
    e.tick().await;
    e.set_state(&hash, "downloading", 0.5);
    e.tick().await;
    let v = feed().await;
    assert_eq!(v["on_its_way"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["on_its_way"][0]["stage"], "downloading");
    assert_eq!(v["on_its_way"][0]["progress"], 0.5, "{v}");
    assert!(!v.to_string().contains("1080p"), "no release names: {v}");
    assert_eq!(
        v["on_its_way"][0]["eta_seconds"],
        Value::Null,
        "no rate yet: {v}"
    );

    // Time left comes from the download rate: the bytes still to come over the speed.
    let size: usize = matrix_files().iter().map(|f| f.1.len()).sum();
    // A moving download makes progress between polls (one that does not is stalled).
    let left = |p: f64| ((1.0 - p) * size as f64) as i64;
    e.set_state(&hash, "downloading", 0.51);
    e.set_speed(&hash, left(0.51) / 600);
    e.tick().await;
    let v = feed().await;
    let eta = v["on_its_way"][0]["eta_seconds"].as_u64();
    let eta = eta.unwrap_or_else(|| panic!("no time left: {v}"));
    assert!((590..=640).contains(&eta), "about ten minutes left: {v}");
    // A faster reading moves the estimate part of the way, not all of it.
    e.set_state(&hash, "downloading", 0.52);
    e.set_speed(&hash, left(0.52) / 300);
    e.tick().await;
    let v = feed().await;
    let eta = v["on_its_way"][0]["eta_seconds"].as_u64().unwrap();
    assert!(
        (400..=500).contains(&eta),
        "smoothed, not jumping to 300: {v}"
    );
    // Paused or stalled, nothing is promised.
    e.set_state(&hash, "pausedDL", 0.53);
    e.tick().await;
    let v = feed().await;
    assert_eq!(v["on_its_way"][0]["eta_seconds"], Value::Null, "{v}");
    assert_eq!(v["on_its_way"][0]["paused"], true, "{v}");
    e.set_speed(&hash, 0);
    e.set_state(&hash, "downloading", 0.54);
    e.tick().await;
    let v = feed().await;
    assert_eq!(v["on_its_way"][0]["eta_seconds"], Value::Null, "{v}");

    // A download that failed needs the person.
    let title = "Slow.Horses.S01E02.1080p.WEB-DL.x264-ERR";
    let (bad_hash, r) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(1))],
        1.5,
        false,
    );
    e.search_results("Slow Horses S01E02", vec![r]);
    let (s, v, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "episode:tvdb:372264:1:2", "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    let failed = first_grab(&v);
    e.tick().await;
    e.set_state(&bad_hash, "error", 0.2);
    let t0 = OffsetDateTime::now_utc();
    e.tick_at(t0).await;
    e.tick_at(t0 + std::time::Duration::from_secs(31 * 60))
        .await;
    assert_eq!(e.grab_row(&failed).state, "failed");
    let v = feed().await;
    let need = &v["needs_you"][0];
    assert_eq!(need["problem"], "The download didn't work", "{v}");
    assert_eq!(need["grab_id"], failed.as_str());
    assert_eq!(
        (need["kind"].clone(), need["failure"].clone()),
        (json!("download_failed"), json!("client_error")),
        "the kind and the reason travel with the plain sentence: {v}"
    );
    assert_eq!(need["title"], "Slow Horses");
    assert!(need["detail"].as_str().unwrap().starts_with("S1 E2"), "{v}");
    assert!(need["key"].as_str().unwrap().contains(&failed));
    assert!(need["at"].is_string());

    // It arrived.
    e.complete(&hash);
    e.tick().await;
    assert_eq!(e.grab_row(&matrix).state, "imported");
    let v = feed().await;
    assert_eq!(v["on_its_way"], json!([]), "{v}");
    let a = &v["arrived"][0];
    assert_eq!(
        (a["title"].clone(), a["media_id"].clone()),
        (json!("The Matrix"), json!("movie:tmdb:603")),
        "{v}"
    );
    assert!(a["at"].is_string());

    // A day later it has left Arrived: the home shows what's new, Plex holds the rest.
    let id = matrix.clone();
    e.state
        .store
        .blocking(move |c| {
            c.execute(
                "UPDATE grabs SET imported_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-25 hours') WHERE id = ?1",
                [&id],
            )?;
            Ok(())
        })
        .unwrap();
    let v = feed().await;
    assert_eq!(v["arrived"], json!([]), "{v}");

    // A request nobody could fill yet, and an episode coming up.
    let (s, q) = site
        .json(
            site.app(Method::POST, "/app/api/v1/quick-add", Some(&cookie))
                .json(&json!({ "media_id": "movie:tmdb:900001" })),
        )
        .await;
    assert_eq!((s, q["outcome"].as_str()), (200, Some("looking")), "{q}");
    let soon = (OffsetDateTime::now_utc() + std::time::Duration::from_secs(3 * 86_400))
        .format(&Rfc3339)
        .unwrap();
    e.mock.lock().unwrap().tvmaze_extra.insert(
        "9005".into(),
        vec![json!({ "season": 2, "number": 3, "name": "Next Up", "type": "regular", "airstamp": soon, "runtime": 1 })],
    );
    let (s, q) = site
        .json(
            site.app(Method::POST, "/app/api/v1/quick-add", Some(&cookie))
                .json(&json!({ "media_id": "series:tvdb:999005" })),
        )
        .await;
    assert_eq!(s, 200, "{q}");
    let v = feed().await;
    let looking: Vec<&str> = v["looking"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["title"].as_str().unwrap())
        .collect();
    assert!(looking.contains(&"Leviticus"), "{v}");
    let l = v["looking"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["title"] == "Leviticus")
        .unwrap();
    assert_eq!(l["until"], Value::Null);
    assert!(l["next_try_at"].is_string());
    let c = &v["coming_up"][0];
    assert_eq!(
        (
            c["title"].clone(),
            c["detail"].clone(),
            c["media_id"].clone()
        ),
        (
            json!("Parity Partial"),
            json!("S2 E3 \u{b7} Next Up"),
            json!("episode:tvdb:999005:2:3")
        ),
        "{v}"
    );

    // Retry goes through the proxy for a download.
    let (s, v) = site
        .json(site.app(
            Method::POST,
            &format!("/app/api/v1/queue/{failed}/retry"),
            Some(&cookie),
        ))
        .await;
    assert_eq!(s, 200, "{v}");

    // Another copy of the same episode: while it downloads it is on its way and the failure
    // no longer needs anyone; once it is in the library, neither does the failure.
    let title = "Slow.Horses.S01E02.1080p.WEB-DL.x264-OK";
    let (ok_hash, r) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(2))],
        1.5,
        false,
    );
    e.search_results("Slow Horses S01E02", vec![r]);
    let (s, v, text) = e
        .json(e.post("/api/v1/plans").json(
            &json!({ "media_id": "episode:tvdb:372264:1:2", "execute": true, "replan": true }),
        ))
        .await;
    assert_eq!(s, 201, "{text}");
    let again = first_grab(&v);
    e.tick().await;
    let v = feed().await;
    assert_eq!(v["needs_you"], json!([]), "{v}");
    assert!(
        v["on_its_way"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["grab_id"] == again.as_str()),
        "{v}"
    );
    e.complete(&ok_hash);
    e.tick().await;
    assert_eq!(e.grab_row(&again).state, "imported");
    assert_eq!(e.grab_row(&failed).state, "failed");
    let v = feed().await;
    assert_eq!(v["needs_you"], json!([]), "{v}");
    let (_, a, _) = e.json(e.get("/api/v1/attention")).await;
    assert!(
        !a.to_string().contains(&failed),
        "the API's attention list drops it too: {a}"
    );
    let (_, st, _) = e
        .json(e.get("/api/v1/status/episode:tvdb:372264:1:2"))
        .await;
    assert_eq!(st["attention"], json!([]), "and the title's status: {st}");
    assert!(
        st["downloads"].to_string().contains(&failed),
        "the failure stays in its download history: {st}"
    );
}

// ------------------------------------------------------------------ ideas

fn scheduled(id: u32, name: &str, tvdb: Option<u32>, weight: u32, summary: &str) -> Value {
    json!({
        "id": id * 10, "name": "An episode", "season": 1, "number": 1,
        "_embedded": { "show": {
            "id": id, "name": name, "type": "Scripted", "premiered": "2022-04-01", "weight": weight,
            "externals": { "thetvdb": tvdb, "imdb": null },
            "network": null, "webChannel": { "name": "Apple TV+" },
            "summary": summary,
        } }
    })
}

#[tokio::test]
async fn ideas_come_from_the_web_schedule_and_are_cached() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let long = format!("<p>{}</p>", "word ".repeat(100));
    {
        let mut m = e.mock.lock().unwrap();
        m.schedule = vec![
            scheduled(11, "Low Weight", Some(5001), 10, "<p>Plain.</p>"),
            scheduled(
                372,
                "Slow Horses",
                Some(372264),
                90,
                "<p>Spies &amp; <b>liars</b>.</p>",
            ),
            scheduled(13, "No Tvdb Show", None, 99, &long),
            scheduled(11, "Low Weight", Some(5001), 10, "<p>Plain.</p>"),
            scheduled(14, "Odd Rating", None, 5, "<p>Plain.</p>"),
            scheduled(15, "Odder Rating", None, 4, "<p>Plain.</p>"),
            scheduled(16, "Too High", None, 3, "<p>Plain.</p>"),
        ];
        // TVmaze's viewer rating: rounded to one decimal; none, zero, out of range or a
        // rating in an unexpected shape is no rating, and never costs the day's other shows.
        m.schedule[1]["_embedded"]["show"]["rating"] = json!({ "average": 8.26 });
        m.schedule[2]["_embedded"]["show"]["rating"] = json!({ "average": null });
        m.schedule[0]["_embedded"]["show"]["rating"] = json!({ "average": 0 });
        m.schedule[4]["_embedded"]["show"]["rating"] = json!("unknown");
        m.schedule[5]["_embedded"]["show"]["rating"] = json!({ "average": "unknown" });
        m.schedule[6]["_embedded"]["show"]["rating"] = json!({ "average": 11 });
    }
    let ideas = || async {
        let (s, v) = site
            .json(site.app(Method::GET, "/app/api/v1/ideas", Some(&cookie)))
            .await;
        assert_eq!(s, 200, "{v}");
        v
    };
    let v = ideas().await;
    assert_eq!(v["status"], "ok", "{v}");
    let items = v["items"].as_array().unwrap();
    let titles: Vec<&str> = items.iter().map(|i| i["title"].as_str().unwrap()).collect();
    assert_eq!(
        titles,
        [
            "No Tvdb Show",
            "Slow Horses",
            "Low Weight",
            "Odd Rating",
            "Odder Rating",
            "Too High"
        ],
        "deduped, by weight"
    );
    assert_eq!(items[0]["media_id"], "series:tvmaze:13");
    assert_eq!(items[1]["media_id"], "series:tvdb:372264");
    assert_eq!(items[1]["in_library"], true);
    assert_eq!(items[2]["in_library"], false);
    assert_eq!(items[1]["network"], "Apple TV+");
    assert_eq!(items[1]["year"], 2022);
    assert_eq!(items[1]["summary"], "Spies & liars.");
    assert_eq!(items[1]["rating"], 8.3);
    assert!(items[0]["rating"].is_null(), "{v}");
    for i in [2, 3, 4, 5] {
        assert!(items[i]["rating"].is_null(), "{v}");
    }
    let summary = items[0]["summary"].as_str().unwrap();
    assert!(
        summary.chars().count() <= 200 && !summary.contains('<'),
        "{summary}"
    );
    // Today and the six days before it.
    let dates = e.mock.lock().unwrap().schedule_dates.clone();
    let mut unique = dates.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 7, "{dates:?}");
    let today = OffsetDateTime::now_utc().date().to_string();
    assert!(dates.contains(&today), "{dates:?} {today}");
    // Cached for six hours: no further calls.
    let before = dates.len();
    e.mock.lock().unwrap().schedule.clear();
    assert_eq!(ideas().await["items"].as_array().unwrap().len(), 6);
    assert_eq!(e.mock.lock().unwrap().schedule_dates.len(), before);
}

#[tokio::test]
async fn plex_scores_reach_ideas_pages_and_search_and_never_break_them() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    {
        let mut m = e.mock.lock().unwrap();
        m.schedule = vec![
            scheduled(11, "Low Weight", Some(5001), 10, "<p>Plain.</p>"),
            scheduled(372, "Slow Horses", Some(372264), 90, "<p>Spies.</p>"),
            scheduled(13, "No Tvdb Show", None, 99, "<p>Plain.</p>"),
            scheduled(14, "Imdb Only Show", None, 98, "<p>Plain.</p>"),
        ];
        m.schedule[3]["_embedded"]["show"]["externals"]["imdb"] = json!("tt9200001");
        m.schedule[1]["_embedded"]["show"]["rating"] = json!({ "average": 8.26 });
    }
    let get = |path: String| {
        let (site, cookie) = (&site, &cookie);
        async move {
            let (s, v) = site.json(site.app(Method::GET, &path, Some(cookie))).await;
            assert_eq!(s, 200, "{v}");
            v
        }
    };
    // Ideas: scores from Plex's show match with the TVmaze rating still there; a show with no
    // TVDB id has none.
    let v = get("/app/api/v1/ideas".into()).await;
    let by = |t: &str| {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["title"] == t)
            .unwrap_or_else(|| panic!("{t} in {v}"))
            .clone()
    };
    assert_eq!(
        by("Slow Horses")["scores"],
        json!({ "imdb": 8.1, "critics": 96, "audience": 87, "verdict": "likely_good" })
    );
    assert_eq!(by("Slow Horses")["rating"], 8.3);
    // Only the Rotten Tomatoes pair: no imdb key, and a verdict.
    assert_eq!(
        by("Low Weight")["scores"],
        json!({ "critics": 31, "audience": 40, "verdict": "probably_skip" })
    );
    assert!(by("No Tvdb Show")["scores"].is_null(), "{v}");
    // No TVDB id but an IMDb id: matched by that instead.
    assert_eq!(
        by("Imdb Only Show")["scores"],
        json!({ "imdb": 6.4, "verdict": null })
    );
    // Show page, by TVDB id.
    let v = get("/app/api/v1/show/series:tvdb:372264".into()).await;
    assert_eq!(v["scores"]["verdict"], "likely_good", "{v}");
    assert_eq!(v["scores"]["imdb"], 8.1);
    // Movie page: from Plex's answer; a movie with a junk Rating, or none, has null.
    let v = get(format!("/app/api/v1/movie/movie:tmdb:{PLEX_RELEASED}")).await;
    assert_eq!(
        v["scores"],
        json!({ "imdb": 7.8, "critics": 96, "audience": 87, "verdict": "likely_good" }),
        "{v}"
    );
    for id in [PLEX_FOREIGN, PLEX_UNRELEASED] {
        let v = get(format!("/app/api/v1/movie/movie:tmdb:{id}")).await;
        assert!(v["scores"].is_null(), "{id}: {v}");
        assert!(v["title"].is_string());
    }
    // Movie and show search results.
    let v = get("/app/api/v1/discover?kind=movie&q=plex%20released".into()).await;
    let hit = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["external_ids"]["tmdb"] == PLEX_RELEASED)
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(hit["scores"]["critics"], 96, "{v}");
    assert_eq!(hit["scores"]["verdict"], "likely_good");
    let v = get("/app/api/v1/discover?kind=series&q=slow%20horses".into()).await;
    let hit = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["external_ids"]["tvdb"] == 372264)
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(hit["scores"]["audience"], 87, "{v}");
    // Plex failing leaves the scores out and everything else as it was.
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    {
        let mut m = e.mock.lock().unwrap();
        m.plex_meta_fail = true;
        m.schedule = vec![scheduled(
            372,
            "Slow Horses",
            Some(372264),
            90,
            "<p>Spies.</p>",
        )];
    }
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/ideas", Some(&cookie)))
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"][0]["title"], "Slow Horses");
    assert!(v["items"][0]["scores"].is_null(), "{v}");
}

#[tokio::test]
async fn ideas_can_be_hidden_for_everyone_and_unhidden() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    {
        let mut m = e.mock.lock().unwrap();
        m.schedule = vec![
            scheduled(
                372,
                "Slow Horses",
                Some(372264),
                90,
                "<p>In the library.</p>",
            ),
            scheduled(21, "Fresh Show", Some(5021), 80, "<p>New.</p>"),
            scheduled(22, "Other Show", None, 70, "<p>New.</p>"),
        ];
        m.schedule[1]["_embedded"]["show"]["genres"] = json!(["Comedy", " Drama ", "Comedy"]);
    }
    let get = |cookie: &str| site.json(site.app(Method::GET, "/app/api/v1/ideas", Some(cookie)));
    let ids = |v: &Value| -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["media_id"].as_str().unwrap().to_string())
            .collect()
    };
    let (s, v) = get(&cookie).await;
    assert_eq!(s, 200, "{v}");
    // Owned shows say so (the page hides them by default); genres are cleaned.
    assert_eq!(v["items"][0]["owned"], true, "{v}");
    assert_eq!(v["items"][1]["owned"], false, "{v}");
    assert_eq!(v["items"][1]["genres"], json!(["Comedy", "Drama"]), "{v}");
    assert_eq!(v["items"][2]["genres"], json!([]), "{v}");
    assert_eq!(ids(&v).len(), 3);
    // Not interested: gone from the list; a non-series or junk id is refused.
    let hide = |id: &str| {
        site.json(
            site.app(Method::POST, "/app/api/v1/ideas/hide", Some(&cookie))
                .json(&json!({ "media_id": id })),
        )
    };
    let (s, v) = hide("series:tvdb:5021").await;
    assert_eq!((s, v["hidden"].clone()), (200, json!(true)), "{v}");
    assert_eq!(hide("series:tvdb:5021").await.0, 200, "twice is fine");
    assert_eq!(hide("movie:tmdb:603").await.0, 400);
    assert_eq!(hide("nonsense").await.0, 400);
    let (_, v) = get(&cookie).await;
    assert_eq!(
        ids(&v),
        ["series:tvdb:372264", "series:tvmaze:22"],
        "only the hidden show is gone"
    );
    // It is kept for everyone: another session, and the bearer API, see the same list.
    let other = site.sign_in(&e).await;
    let (_, v) = get(&other).await;
    assert_eq!(ids(&v).len(), 2);
    let (s, v, _) = e.json(e.get("/api/v1/ideas")).await;
    assert_eq!((s, ids(&v).len()), (200, 2));
    let (s, v, _) = e
        .json(
            e.post("/api/v1/ideas/hide")
                .json(&json!({ "media_id": "series:tvmaze:22" })),
        )
        .await;
    assert_eq!((s, v["media_id"].clone()), (200, json!("series:tvmaze:22")));
    let (_, v) = get(&cookie).await;
    assert_eq!(ids(&v), ["series:tvdb:372264"]);
    // Undo.
    for id in ["series:tvdb:5021", "series:tvmaze:22"] {
        let (s, v) = site
            .json(site.app(
                Method::DELETE,
                &format!("/app/api/v1/ideas/hide/{id}"),
                Some(&cookie),
            ))
            .await;
        assert_eq!((s, v["hidden"].clone()), (200, json!(false)), "{v}");
    }
    let (_, v) = get(&cookie).await;
    assert_eq!(ids(&v).len(), 3);
    // The app can reach these two routes and nothing broader.
    for (method, path) in [
        (Method::GET, "/app/api/v1/ideas/hide"),
        (Method::DELETE, "/app/api/v1/ideas/hide"),
        (Method::DELETE, "/app/api/v1/ideas"),
        (Method::PUT, "/app/api/v1/ideas/hide/series:tvdb:1"),
    ] {
        let (s, v) = site
            .json(site.app(method.clone(), path, Some(&cookie)))
            .await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (404, Some("not_found")),
            "{method} {path}"
        );
    }
    // Without the session they are refused like the other app routes.
    let r = site
        .plain(Method::POST, "/app/api/v1/ideas/hide")
        .header("x-arr-app", "1")
        .json(&json!({ "media_id": "series:tvdb:1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn search_results_say_what_arr_already_has() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let find = |kind: &'static str, q: &'static str| {
        let (site, cookie) = (&site, &cookie);
        async move {
            let path = format!("/app/api/v1/discover?kind={kind}&q={q}");
            let (s, v) = site.json(site.app(Method::GET, &path, Some(cookie))).await;
            assert_eq!(s, 200, "{v}");
            v["results"].as_array().unwrap().clone()
        }
    };
    // A show with episodes in Plex, and a show Arr does not have.
    let rows = find("series", "slow").await;
    assert_eq!(rows[0]["library_state"], "in_plex", "{rows:?}");
    let rows = find("series", "coming soon").await;
    assert!(rows[0]["library_state"].is_null(), "{rows:?}");
    // A movie in Plex, and a movie Arr does not have.
    let rows = find("movie", "matrix").await;
    assert!(
        rows.iter().any(|r| r["library_state"] == "in_plex"),
        "{rows:?}"
    );
    let rows = find("movie", "plex").await;
    assert!(
        rows.iter().all(|r| r["library_state"].is_null()),
        "{rows:?}"
    );
}

#[tokio::test]
async fn ideas_say_when_they_are_unavailable_or_off() {
    let e = exec().await;
    e.mock.lock().unwrap().schedule_fail = true;
    let (s, v, _) = e.json(e.get("/api/v1/ideas")).await;
    assert_eq!(
        (s, v["status"].as_str(), v["items"].clone()),
        (200, Some("unavailable"), json!([]))
    );
    let off = start_exec(ExecOptions {
        tvmaze: false,
        ..Default::default()
    })
    .await;
    let (s, v, _) = off.json(off.get("/api/v1/ideas")).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("disabled")), "{v}");
}

// ------------------------------------------------------------------ quick add

#[tokio::test]
async fn quick_add_gets_a_movie_or_a_show() {
    let e = exec().await;
    e.mock.lock().unwrap().tmdb_movies.insert(
        "900002".into(),
        tmdb_movie_with(900002, "Later Movie", 2099, "2099-03-04"),
    );
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let add = |id: &'static str| {
        let (site, cookie) = (&site, cookie.clone());
        async move {
            site.json(
                site.app(Method::POST, "/app/api/v1/quick-add", Some(&cookie))
                    .json(&json!({ "media_id": id })),
            )
            .await
        }
    };
    // A movie with a release to get: on its way.
    let (_, r) = e.publish(
        "The.Matrix.1999.1080p.WEB-DL.x264-UM",
        "The.Matrix.1999.1080p.WEB-DL.x264-UM",
        matrix_files(),
        8.0,
        false,
    );
    e.search_results("The Matrix 1999", vec![r]);
    let (s, v) = add("movie:tmdb:603").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (
            v["title"].clone(),
            v["detail"].clone(),
            v["outcome"].clone(),
            v["until"].clone()
        ),
        (
            json!("The Matrix"),
            Value::Null,
            json!("on_its_way"),
            Value::Null
        ),
        "{v}"
    );
    assert!(v["message"].as_str().unwrap().len() > 10);
    // Again: already being downloaded.
    let (_, v) = add("movie:tmdb:603").await;
    assert_eq!(v["outcome"], "on_its_way", "{v}");
    // No release anywhere: Arr keeps looking.
    let (s, v) = add("movie:tmdb:900001").await;
    assert_eq!(
        (s, v["outcome"].as_str(), v["title"].as_str()),
        (200, Some("looking"), Some("Leviticus")),
        "{v}"
    );
    // Not out yet: waiting, with the date.
    let (s, v) = add("movie:tmdb:900002").await;
    assert_eq!(
        (s, v["outcome"].as_str(), v["until"].as_str()),
        (200, Some("waiting"), Some("2099-03-04")),
        "{v}"
    );
    assert!(v["message"].as_str().unwrap().contains("4 Mar"), "{v}");
    // Already in Plex.
    let (s, v) = add("movie:tmdb:604").await;
    assert_eq!((s, v["outcome"].as_str()), (200, Some("in_plex")), "{v}");

    // A show: follow new episodes and get the latest season that has aired.
    let (s, v) = add("series:tvdb:999005").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (
            v["title"].clone(),
            v["detail"].clone(),
            v["outcome"].clone()
        ),
        (json!("Parity Partial"), json!("Season 2"), json!("looking")),
        "{v}"
    );
    let (_, lib, _) = e.json(e.get("/api/v1/library/series?q=parity")).await;
    let seasons = lib["items"][0]["seasons"].as_array().unwrap();
    let monitored = |n: u64| {
        seasons.iter().find(|s| s["number"] == n).unwrap()["monitored_episodes"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(
        monitored(1),
        1,
        "only the unaired episode of season 1: {lib}"
    );
    assert_eq!(monitored(2), 2, "the whole latest season: {lib}");
    // A show with nothing aired yet is only followed.
    let (s, v) = add("series:tvdb:999006").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (
            v["outcome"].clone(),
            v["detail"].clone(),
            v["title"].clone()
        ),
        (json!("following"), Value::Null, json!("Coming Soon Show")),
        "{v}"
    );
    // Bad requests keep the API's error envelope.
    for body in [json!({ "media_id": "nope" }), json!({})] {
        let (s, v) = site
            .json(
                site.app(Method::POST, "/app/api/v1/quick-add", Some(&cookie))
                    .json(&body),
            )
            .await;
        assert!(matches!(s, 400 | 422), "{body}: {s} {v}");
        assert!(v["error"]["code"].is_string());
    }
}

#[tokio::test]
async fn quick_add_finds_movies_through_plex_alone() {
    let e = start_exec(ExecOptions::default()).await;
    let (s, v, text) = e
        .json(
            e.post("/api/v1/quick-add")
                .json(&json!({ "media_id": "movie:tmdb:910001" })),
        )
        .await;
    assert_eq!(s, 200, "{text}");
    assert_eq!(v["title"], "Plex Released Movie", "{v}");
    assert_ne!(v["outcome"], "movies_off");
    let (_, f, _) = e.json(e.get("/api/v1/feed")).await;
    assert_eq!(f["movies_enabled"], true);
    assert_eq!(f["tmdb_backup"], false);
}

// ------------------------------------------------------------------ Google sign-in for the app

const GOOGLE_ID: &str = "web-google-client.apps.googleusercontent.com";
const OWNER: &str = "owner@example.com";

struct Google {
    claims: Value,
    /// The PKCE verifier of the last code sent in.
    verifier: Option<String>,
}

async fn start_google() -> (std::net::SocketAddr, Arc<Mutex<Google>>) {
    let state = Arc::new(Mutex::new(Google {
        claims: json!({
            "iss": "https://accounts.google.com", "aud": GOOGLE_ID, "sub": "1234567890",
            "email": OWNER, "email_verified": true,
        }),
        verifier: None,
    }));
    let app =
        axum::Router::new()
            .route(
                "/google/token",
                post(
                    |State(g): State<Arc<Mutex<Google>>>,
                     Form(f): Form<HashMap<String, String>>| async move {
                        let mut claims = {
                            let mut g = g.lock().unwrap();
                            g.verifier = f.get("code_verifier").cloned();
                            g.claims.clone()
                        };
                        claims["exp"] = json!(OffsetDateTime::now_utc().unix_timestamp() + 3600);
                        let tok = format!(
                            "{}.{}.unsigned",
                            B64.encode(br#"{"alg":"RS256"}"#),
                            B64.encode(claims.to_string())
                        );
                        axum::Json(json!({ "id_token": tok }))
                    },
                ),
            )
            .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, state)
}

struct GoogleEnv {
    dir: tempfile::TempDir,
    mock: Arc<Mutex<Google>>,
    google: SocketAddrHolder,
    port: u16,
    base: String,
    server: Option<tokio::task::JoinHandle<()>>,
    http: reqwest::Client,
}

type SocketAddrHolder = std::net::SocketAddr;

impl GoogleEnv {
    async fn new(emails: &[&str]) -> (GoogleEnv, Arc<Mutex<Google>>) {
        let (google, state) = start_google().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        fsutil::ensure_private_dir(&dir.path().join("secrets")).unwrap();
        for (n, v) in [
            ("api_token", "api-token-web-0123456789abcdef"),
            ("mcp_token", "mcp-token-web-0123456789abcdef"),
            ("google_secret", "google-secret-web-0123456789"),
        ] {
            fsutil::write_new_private_file(&dir.path().join("secrets").join(n), v.as_bytes())
                .unwrap();
        }
        let mut env = GoogleEnv {
            dir,
            mock: state.clone(),
            google,
            port,
            base: format!("http://127.0.0.1:{port}"),
            server: None,
            http: client(),
        };
        env.start(emails, listener);
        (env, state)
    }

    fn start(&mut self, emails: &[&str], listener: tokio::net::TcpListener) {
        let g = self.google;
        let text = format!(
            "[server]\napi_token_file = \"secrets/api_token\"\n\
             [tvmaze]\nenabled = false\n[sports]\nenabled = false\n\
             [mcp]\nenabled = true\ntoken_file = \"secrets/mcp_token\"\nallowed_hosts = [\"127.0.0.1\"]\n\
             [mcp.oauth]\npublic_url = '{}'\ngoogle_client_id = '{GOOGLE_ID}'\n\
             google_client_secret_file = \"secrets/google_secret\"\nallowed_emails = {}\n\
             trusted_client_metadata = [\"http://{g}/oauth/\"]\n\
             google_authorization_endpoint = \"http://{g}/google/auth\"\n\
             google_token_endpoint = \"http://{g}/google/token\"\n",
            self.base,
            serde_json::to_string(emails).unwrap()
        );
        fsutil::atomic_replace_private(&self.dir.path().join("config.toml"), text.as_bytes())
            .unwrap();
        let cfg = load_local(&self.dir.path().join("config.toml"));
        let state = Arc::new(api::AppState::new(cfg).unwrap());
        let (app, _stop) = api::app(state).unwrap();
        self.server = Some(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
    }

    async fn restart(&mut self, emails: &[&str]) {
        let h = self.server.take().unwrap();
        h.abort();
        let _ = h.await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", self.port))
            .await
            .unwrap();
        self.http = client();
        self.start(emails, listener);
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// `/app/signin`, Google's answer, `/auth/callback`: the callback's reply.
    async fn sign_in(&self) -> reqwest::Response {
        let r = self.http.get(self.url("/app/signin")).send().await.unwrap();
        assert_eq!(r.status(), 302);
        let browser = r.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let google = reqwest::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
        let q: HashMap<_, _> = google.query_pairs().into_owned().collect();
        assert_eq!(google.path(), "/google/auth");
        assert_eq!(q["client_id"], GOOGLE_ID);
        assert_eq!(q["redirect_uri"], self.url("/auth/callback"));
        assert_eq!(q["code_challenge_method"], "S256");
        assert!(q["state"].len() >= 32 && q["code_challenge"].len() >= 32);
        let r = self
            .http
            .get(self.url(&format!(
                "/auth/callback?code=google-code&state={}",
                q["state"]
            )))
            .header("cookie", browser)
            .send()
            .await
            .unwrap();
        // Google refuses a code whose verifier is not the one the sign-in began with.
        let verifier = self.mock.lock().unwrap().verifier.take().unwrap();
        let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, q["code_challenge"]);
        r
    }

    async fn me(&self, cookie: &str) -> (u16, Value) {
        let r = self
            .http
            .get(self.url("/app/api/me"))
            .header("x-arr-app", "1")
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn google_sign_in_gives_the_app_a_session_for_an_allowed_account() {
    let (mut env, google) = GoogleEnv::new(&[OWNER]).await;
    // Before signing in: unauthorised, and the app is told Google is available.
    let r = env
        .http
        .get(env.url("/app/api/me"))
        .header("x-arr-app", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(r.json::<Value>().await.unwrap()["signin"]["google"], true);
    // The page and assets are served here too.
    assert_eq!(
        env.http.get(env.url("/")).send().await.unwrap().status(),
        200
    );

    let r = env.sign_in().await;
    assert_eq!(r.status(), 303);
    assert_eq!(r.headers()["location"], "/");
    let set = r.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(
        set.starts_with("arr_session=") && set.contains("HttpOnly") && set.contains("SameSite=Lax"),
        "{set}"
    );
    let cookie = set.split(';').next().unwrap().to_string();
    let (s, v) = env.me(&cookie).await;
    assert_eq!((s, v["email"].as_str()), (200, Some(OWNER)), "{v}");
    // With remote access, the app is told the public address (for "Use Arr on your phone").
    assert_eq!(
        v["public_url"].as_str(),
        Some(env.base.trim_end_matches('/')),
        "{v}"
    );
    // The proxy reaches the API with its token (the catalog is simply not imported here).
    let r = env
        .http
        .get(env.url("/app/api/v1/ideas"))
        .header("x-arr-app", "1")
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["status"], "disabled");

    // The session survives a restart, but only while the address is still allowed.
    env.restart(&[OWNER]).await;
    assert_eq!(env.me(&cookie).await.0, 200);
    env.restart(&["someone.else@example.com"]).await;
    assert_eq!(env.me(&cookie).await.0, 401);

    // An account that is not allowed gets no session.
    env.restart(&[OWNER]).await;
    google.lock().unwrap().claims["email"] = json!("stranger@example.com");
    let r = env.sign_in().await;
    assert_eq!(r.status(), 403);
    assert!(r.headers().get("set-cookie").is_none());
    // An unverified address is refused too.
    google.lock().unwrap().claims = json!({
        "iss": "https://accounts.google.com", "aud": GOOGLE_ID, "sub": "1",
        "email": OWNER, "email_verified": false,
    });
    assert_eq!(env.sign_in().await.status(), 403);
}

#[tokio::test]
async fn the_google_callback_only_completes_in_the_browser_that_started_it() {
    let (env, _google) = GoogleEnv::new(&[OWNER]).await;
    let r = env.http.get(env.url("/app/signin")).send().await.unwrap();
    let google = reqwest::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    let state = google
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let r = env
        .http
        .get(env.url(&format!("/auth/callback?code=c&state={state}")))
        .header("cookie", "arr_signin=another-browser")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(r.headers().get("set-cookie").is_none());
    // The MCP sign-in is untouched: /authorize still insists on a valid request.
    let r = env.http.get(env.url("/authorize")).send().await.unwrap();
    assert_eq!(r.status(), 400);
    // Only the configured host may start a sign-in.
    let r = env
        .http
        .get(env.url("/app/signin"))
        .header("host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn sign_ins_nobody_finishes_do_not_block_the_next_one() {
    let (env, _google) = GoogleEnv::new(&[OWNER]).await;
    for _ in 0..1001 {
        let r = env.http.get(env.url("/app/signin")).send().await.unwrap();
        assert_eq!(r.status(), 302);
    }
    assert_eq!(env.sign_in().await.status(), 303);
}

#[tokio::test]
async fn a_web_sign_in_works_once_and_only_with_its_own_state() {
    let (env, _google) = GoogleEnv::new(&[OWNER]).await;
    let start = || async {
        let r = env.http.get(env.url("/app/signin")).send().await.unwrap();
        let cookie = r.headers()["set-cookie"].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap().to_string();
        let google = reqwest::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
        let (_, state) = google.query_pairs().find(|(k, _)| k == "state").unwrap();
        (cookie, state.into_owned())
    };
    let finish = |cookie: Option<String>, state: String| {
        let mut url = reqwest::Url::parse(&env.url("/auth/callback")).unwrap();
        url.query_pairs_mut()
            .extend_pairs([("code", "google-code"), ("state", state.as_str())]);
        let mut rb = env.http.get(url);
        if let Some(c) = cookie {
            rb = rb.header("cookie", c);
        }
        async move { rb.send().await.unwrap().status().as_u16() }
    };
    let (cookie, state) = start().await;
    let (other_cookie, other_state) = start().await;
    assert_ne!(state, other_state);
    // No cookie, another sign-in's cookie, and a state that was changed or made up.
    assert_eq!(finish(None, state.clone()).await, 400);
    assert_eq!(finish(Some(other_cookie), state.clone()).await, 400);
    let later = state.replacen(|c: char| c.is_ascii_digit(), "9", 1);
    for forged in [
        format!("{state}A"),
        later,
        "web.".into(),
        "web.9999999999.".into(),
        "nonsense".into(),
    ] {
        if forged != state {
            assert_eq!(
                finish(Some(cookie.clone()), forged.clone()).await,
                400,
                "{forged}"
            );
        }
    }
    // The right pair signs in, once.
    assert_eq!(finish(Some(cookie.clone()), state.clone()).await, 303);
    assert_eq!(finish(Some(cookie), state).await, 400);
}

// ------------------------------------------------------------------ posters

impl Site {
    async fn art(&self, id: &str, cookie: Option<&str>) -> reqwest::Response {
        let rb = self.plain(Method::GET, &format!("/app/art/{}", id.replace(':', "%3A")));
        match cookie {
            Some(c) => rb.header("cookie", c),
            None => rb,
        }
        .send()
        .await
        .unwrap()
    }
}

fn image_fetches(e: &Exec) -> Vec<String> {
    e.mock.lock().unwrap().image_log.clone()
}

#[tokio::test]
async fn posters_are_fetched_once_and_served_from_the_cache() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    // A session is required, and only real media ids are accepted.
    assert_eq!(site.art("movie:tmdb:900001", None).await.status(), 401);
    let cookie = site.sign_in(&e).await;
    assert_eq!(
        site.art("movie:imdb:tt1", Some(&cookie)).await.status(),
        400
    );
    assert_eq!(site.art("nonsense", Some(&cookie)).await.status(), 400);
    assert!(image_fetches(&e).is_empty());

    // A movie poster comes from the TMDB image host, then from disk, and supports 304 ETag.
    let mut poster_tag = String::new();
    for _ in 0..2 {
        let r = site.art("movie:tmdb:900001", Some(&cookie)).await;
        assert_eq!(r.status(), 200);
        let h = r.headers();
        assert_eq!(h["content-type"], "image/jpeg");
        assert_eq!(h["cache-control"], "private, max-age=2592000");
        assert_eq!(h["x-content-type-options"], "nosniff");
        poster_tag = h["etag"].to_str().unwrap().to_string();
        assert_eq!(&r.bytes().await.unwrap()[..3], &[0xff, 0xd8, 0xff]);
    }
    let not_mod = site
        .plain(Method::GET, "/app/art/movie%3Atmdb%3A900001")
        .header("cookie", &cookie)
        .header("if-none-match", &poster_tag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_mod.status(), 304);
    assert_eq!(not_mod.headers()["etag"].to_str().unwrap(), poster_tag);
    assert_eq!(
        not_mod.headers()["cache-control"],
        "private, max-age=2592000"
    );
    assert!(not_mod.bytes().await.unwrap().is_empty());
    assert_eq!(image_fetches(&e), ["/t/p/w342/leviticus.jpg"]);

    // A show's poster, and its seasons and episodes, share one fetch (TVDB id 372264 is
    // TVmaze 9001; the show is also reachable by its TVmaze id).
    for id in [
        "series:tvmaze:9001",
        "series:tvdb:372264",
        "series:tvmaze:9001",
        "season:tvdb:372264:1",
        "episode:tvmaze:9001:1:2",
    ] {
        let r = site.art(id, Some(&cookie)).await;
        assert_eq!(r.status(), 200, "{id}");
        assert_eq!(r.headers()["content-type"], "image/jpeg");
    }
    let fetches = image_fetches(&e);
    assert_eq!(fetches.len(), 2, "{fetches:?}");
    assert_eq!(fetches[1], "/uploads/9001.jpg");
    assert!(e.state.cfg.state_dir.join("art/show-9001").exists());
    // A TVDB id the catalog doesn't know is looked up at TVmaze.
    assert_eq!(
        site.art("series:tvdb:999001", Some(&cookie)).await.status(),
        200
    );
    assert_eq!(image_fetches(&e).len(), 3);
}

#[tokio::test]
async fn a_missing_poster_is_a_quiet_404_and_is_remembered() {
    let e = exec().await;
    e.mock.lock().unwrap().tmdb_movies.insert(
        "900002".into(),
        tmdb_movie_with(900002, "No Poster", 2025, "2025-08-15"),
    );
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    for _ in 0..2 {
        let r = site.art("movie:tmdb:900002", Some(&cookie)).await;
        assert_eq!(r.status(), 404);
        assert!(r.bytes().await.unwrap().is_empty());
    }
    assert!(e.state.cfg.state_dir.join("art/movie-900002.none").exists());
    // A show TVmaze doesn't know, and one TVmaze has no picture for, are the same.
    assert_eq!(
        site.art("series:tvmaze:4242", Some(&cookie)).await.status(),
        404
    );
    e.mock
        .lock()
        .unwrap()
        .tvmaze_images
        .insert(9002, json!(null));
    assert_eq!(
        site.art("series:tvmaze:9002", Some(&cookie)).await.status(),
        404
    );
    assert!(e.state.cfg.state_dir.join("art/show-9002.none").exists());
    assert!(image_fetches(&e).is_empty());
}

#[tokio::test]
async fn posters_come_only_from_the_configured_image_hosts() {
    let e = exec().await;
    let port = e.mock_addr.port();
    // Same machine, different host name: not the configured image host.
    e.mock.lock().unwrap().tvmaze_images.insert(
        9002,
        json!({ "medium": format!("http://localhost:{port}/uploads/9002.jpg") }),
    );
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    assert_eq!(
        site.art("series:tvmaze:9002", Some(&cookie)).await.status(),
        404
    );
    // The configured host, with another address hidden in its path: joining that path must
    // not move the fetch to the other host.
    let mock = e.mock_addr;
    e.mock.lock().unwrap().tvmaze_images.insert(
        9003,
        json!({ "medium": format!("http://{mock}/http://localhost:{port}/uploads/9003.jpg") }),
    );
    assert_eq!(
        site.art("series:tvmaze:9003", Some(&cookie)).await.status(),
        404
    );
    assert!(image_fetches(&e).is_empty());
}

#[tokio::test]
async fn movie_posters_need_plex_or_tmdb_to_know_the_movie() {
    let e = start_exec(ExecOptions::default()).await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    assert_eq!(
        site.art("movie:tmdb:900001", Some(&cookie)).await.status(),
        404
    );
    assert!(image_fetches(&e).is_empty());
}

#[tokio::test]
async fn movie_posters_come_from_plex_on_its_image_host_only() {
    // No TMDB key at all.
    let e = start_exec(ExecOptions::default()).await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let r = site.art("movie:tmdb:910001", Some(&cookie)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(&r.bytes().await.unwrap()[..3], &[0xff, 0xd8, 0xff]);
    assert_eq!(image_fetches(&e), ["/uploads/rel0001.jpg"]);
    // A poster address on another host is never fetched.
    assert_eq!(
        site.art("movie:tmdb:910003", Some(&cookie)).await.status(),
        404
    );
    assert_eq!(image_fetches(&e).len(), 1);
}

#[tokio::test]
async fn a_movie_plex_has_no_poster_for_falls_back_to_tmdb() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    // Plex doesn't know this one; TMDB's poster is used.
    assert_eq!(
        site.art("movie:tmdb:900001", Some(&cookie)).await.status(),
        200
    );
    assert_eq!(image_fetches(&e), ["/t/p/w342/leviticus.jpg"]);
}

// ------------------------------------------------------------------ notifications

/// What a mock push service received.
#[derive(Clone, Debug)]
struct Pushed {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// A push service on loopback: `/ok/..` accepts, `/gone/..` answers 410.
async fn push_service() -> (String, Arc<Mutex<Vec<Pushed>>>) {
    let log = Arc::new(Mutex::new(vec![]));
    let app = axum::Router::new()
        .route(
            "/{kind}/{id}",
            post(
                |State(log): State<Arc<Mutex<Vec<Pushed>>>>,
                 axum::extract::Path((kind, id)): axum::extract::Path<(String, String)>,
                 headers: axum::http::HeaderMap,
                 body: axum::body::Bytes| async move {
                    log.lock().unwrap().push(Pushed {
                        path: format!("/{kind}/{id}"),
                        headers: headers
                            .iter()
                            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                            .collect(),
                        body: body.to_vec(),
                    });
                    if kind == "gone" {
                        axum::http::StatusCode::GONE
                    } else {
                        axum::http::StatusCode::CREATED
                    }
                },
            ),
        )
        .with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, log)
}

/// A browser's subscription keys: a P-256 public key and a 16-byte secret.
fn browser_keys() -> (String, String) {
    use ring::{agreement, rand};
    let k =
        agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rand::SystemRandom::new())
            .unwrap();
    (
        B64.encode(k.compute_public_key().unwrap().as_ref()),
        B64.encode([9u8; 16]),
    )
}

fn subscription(endpoint: &str) -> Value {
    let (p256dh, auth) = browser_keys();
    json!({ "endpoint": endpoint, "keys": { "p256dh": p256dh, "auth": auth } })
}

#[tokio::test]
async fn notification_routes_need_a_sign_in_and_check_their_input() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let good = subscription("https://fcm.googleapis.com/fcm/send/abc");

    // Signed out: every route refuses.
    for (m, p) in [
        (Method::GET, "/app/api/v1/notifications/key"),
        (Method::POST, "/app/api/v1/notifications/subscribe"),
        (Method::DELETE, "/app/api/v1/notifications/subscribe"),
    ] {
        let (s, _) = site.json(site.app(m.clone(), p, None).json(&good)).await;
        assert_eq!(s, 401, "{m} {p}");
    }
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());

    // The key is a base64url P-256 point, the same every time, and kept in the secrets folder.
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/notifications/key", c))
        .await;
    assert_eq!(s, 200, "{v}");
    let key = v["key"].as_str().unwrap();
    assert_eq!(B64.decode(key).unwrap().len(), 65);
    let (_, again) = site
        .json(site.app(Method::GET, "/app/api/v1/notifications/key", c))
        .await;
    assert_eq!(again["key"], key);
    fsutil::check_private_file(&e.state.cfg.state_dir.join("secrets/vapid_key")).unwrap();

    // Needs the app marker like every app route.
    let r = site
        .plain(Method::GET, "/app/api/v1/notifications/key")
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // Bad input is a 400.
    let (p256dh, auth) = browser_keys();
    let keys = json!({ "p256dh": p256dh, "auth": auth });
    let ep = |e: &str| json!({ "endpoint": e, "keys": keys });
    for (what, body) in [
        ("not json", json!("x")),
        (
            "no keys",
            json!({ "endpoint": "https://fcm.googleapis.com/x" }),
        ),
        ("http", ep("http://fcm.googleapis.com/x")),
        // (Loopback is refused too; the unit tests cover it, since another test here
        // switches the test-only loopback allowance on for the whole binary.)
        ("private", ep("https://192.168.1.10/x")),
        ("link-local", ep("https://169.254.169.254/x")),
        (
            "bad key",
            json!({ "endpoint": "https://fcm.googleapis.com/x", "keys": { "p256dh": "AAAA", "auth": auth } }),
        ),
        (
            "bad auth",
            json!({ "endpoint": "https://fcm.googleapis.com/x", "keys": { "p256dh": p256dh, "auth": "AAAA" } }),
        ),
    ] {
        let (s, v) = site
            .json(
                site.app(Method::POST, "/app/api/v1/notifications/subscribe", c)
                    .json(&body),
            )
            .await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (400, Some("invalid_request")),
            "{what}: {v}"
        );
    }

    // A good one is stored (once, however often it is sent), and removed again.
    let count = || -> i64 {
        rusqlite::Connection::open(e.state.cfg.state_dir.join("web.sqlite"))
            .unwrap()
            .query_row("SELECT COUNT(*) FROM push_subs", [], |r| r.get(0))
            .unwrap()
    };
    for _ in 0..2 {
        let (s, _) = site
            .json(
                site.app(Method::POST, "/app/api/v1/notifications/subscribe", c)
                    .json(&good),
            )
            .await;
        assert_eq!(s, 204);
    }
    assert_eq!(count(), 1);
    let (s, _) = site
        .json(
            site.app(Method::DELETE, "/app/api/v1/notifications/subscribe", c)
                .json(&json!({ "endpoint": good["endpoint"] })),
        )
        .await;
    assert_eq!(s, 204);
    assert_eq!(count(), 0);

    // Signing out forgets this device at once, and no other.
    let other = site.sign_in(&e).await;
    for (who, endpoint) in [(&cookie, "one"), (&other, "two")] {
        let (s, _) = site
            .json(
                site.app(
                    Method::POST,
                    "/app/api/v1/notifications/subscribe",
                    Some(who),
                )
                .json(&subscription(&format!(
                    "https://fcm.googleapis.com/fcm/send/{endpoint}"
                ))),
            )
            .await;
        assert_eq!(s, 204);
    }
    assert_eq!(count(), 2);
    let (s, _) = site
        .json(site.app(Method::POST, "/app/api/signout", c))
        .await;
    assert_eq!(s, 204);
    assert_eq!(count(), 1);
    let left: String = rusqlite::Connection::open(e.state.cfg.state_dir.join("web.sqlite"))
        .unwrap()
        .query_row("SELECT endpoint FROM push_subs", [], |r| r.get(0))
        .unwrap();
    assert!(left.ends_with("/two"), "{left}");
}

/// The body of a top-level function of app.js. There is no JavaScript runtime in the tests, so
/// what a function does, and in which order, is checked in its text.
async fn js_function(site: &Site, name: &str) -> String {
    let r = site.plain(Method::GET, "/app/app.js").send().await.unwrap();
    let js = r.text().await.unwrap();
    let (_, rest) = js
        .split_once(&format!("function {name}("))
        .unwrap_or_else(|| panic!("app.js has no {name}"));
    rest.split("\n}\n").next().unwrap().to_string()
}

#[tokio::test]
async fn the_sign_in_screen_is_never_behind_an_open_title() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let body = js_function(&site, "showSignin").await;
    let at = |what: &str| {
        body.find(what)
            .unwrap_or_else(|| panic!("no {what} in {body}"))
    };
    // The sheet and its questions go first: closing it also sets the page's title.
    assert!(at("closeSheet();") < at("document.title ="));
    assert!(at("closeSheet();") < at("setView("));
    let close = js_function(&site, "closeSheet").await;
    for want in ["P.shown = false", "P.confirm = false", "P.del = null"] {
        assert!(close.contains(want), "{want}");
    }
}

#[tokio::test]
async fn the_app_keeps_its_subscription_in_step_with_the_sign_in() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    // Every start hands Arr the subscription the browser has, for the sign-in in use...
    assert!(js_function(&site, "start").await.contains("keepPush();"));
    let keep = js_function(&site, "keepPush").await;
    assert!(keep.contains("pushSub()"), "{keep}");
    assert!(keep.contains("'/v1/notifications/subscribe'"), "{keep}");
    // ...and never makes one: that is the person's choice.
    for name in ["keepPush", "pushSub"] {
        let body = js_function(&site, name).await;
        assert!(!body.contains(".subscribe("), "{body}");
        assert!(!body.contains("requestPermission"), "{body}");
    }
    // Signing out ends it in the browser too; if that fails, the next person does not get it.
    assert!(js_function(&site, "signOut").await.contains("dropPush()"));
    let drop = js_function(&site, "dropPush").await;
    let (mark, end) = (
        drop.find("setItem(PUSH_LEFT_KEY").unwrap(),
        drop.find("await").unwrap(),
    );
    assert!(mark < end, "before anything that can fail or hang: {drop}");
    assert!(drop.contains(".unsubscribe("), "{drop}");
    assert!(
        js_function(&site, "pushSub")
            .await
            .contains("getItem(PUSH_LEFT_KEY)")
    );
    assert!(
        js_function(&site, "turnOn")
            .await
            .contains("removeItem(PUSH_LEFT_KEY)")
    );
}

#[tokio::test]
async fn a_sign_out_that_failed_says_so() {
    let (env, _google) = GoogleEnv::new(&[OWNER]).await;
    let set = env.sign_in().await.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .to_string();
    let cookie = set.split(';').next().unwrap();
    let db = rusqlite::Connection::open(env.dir.path().join("web.sqlite")).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    let sign_out = || {
        env.http
            .post(env.url("/app/api/signout"))
            .header("x-arr-app", "1")
            .header("cookie", cookie)
            .send()
    };
    db.execute_batch(
        "CREATE TRIGGER stuck BEFORE DELETE ON sessions BEGIN SELECT RAISE(ABORT, 'stuck'); END",
    )
    .unwrap();
    let r = sign_out().await.unwrap();
    assert_eq!(r.status(), 500);
    assert!(r.headers().get("set-cookie").is_none());
    assert_eq!(env.me(cookie).await.0, 200, "still signed in");
    db.execute_batch("DROP TRIGGER stuck").unwrap();
    assert_eq!(sign_out().await.unwrap().status(), 204);
    assert_eq!(env.me(cookie).await.0, 401);
}

#[tokio::test]
async fn the_service_worker_is_served_to_the_app_scope() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let r = site.plain(Method::GET, "/app/sw.js").send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(
        r.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    let text = r.text().await.unwrap();
    assert!(text.contains("showNotification") && text.contains("notificationclick"));
    assert!(
        !text.contains("addEventListener('fetch'"),
        "no fetch handler"
    );
}

#[tokio::test]
async fn a_new_arrival_is_pushed_once_to_each_device_and_a_gone_device_is_forgotten() {
    arr::push::allow_loopback_for_tests();
    arr::push::set_tick_for_tests(150);
    let e = exec().await;
    let (push, log) = push_service().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    // The first pass has recorded what exists (nothing) by now.
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    for path in ["ok/one", "gone/two"] {
        let (s, v) = site
            .json(
                site.app(Method::POST, "/app/api/v1/notifications/subscribe", c)
                    .json(&subscription(&format!("{push}/{path}"))),
            )
            .await;
        assert_eq!(s, 204, "{v}");
    }

    // A movie arrives.
    let (hash, r) = e.publish(
        "The.Matrix.1999.1080p.WEB-DL.x264-UM",
        "The.Matrix.1999.1080p.WEB-DL.x264-UM",
        matrix_files(),
        8.0,
        false,
    );
    e.search_results("The Matrix 1999", vec![r]);
    let (s, _, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "movie:tmdb:603", "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    e.tick().await;
    e.complete(&hash);
    e.tick().await;

    let mut seen = vec![];
    for _ in 0..60 {
        seen = log.lock().unwrap().clone();
        if seen.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // Let a few more passes run: nothing may be sent twice.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let all = log.lock().unwrap().clone();
    assert_eq!(all.len(), seen.len(), "sent again: {all:?}");
    assert_eq!(all.len(), 2, "one push per device: {all:?}");
    let one = all.iter().find(|p| p.path == "/ok/one").unwrap();
    assert_eq!(one.headers["ttl"], "86400");
    assert_eq!(one.headers["content-encoding"], "aes128gcm");
    assert_eq!(one.headers["content-type"], "application/octet-stream");
    let auth = &one.headers["authorization"];
    let key = site
        .json(site.app(Method::GET, "/app/api/v1/notifications/key", c))
        .await
        .1["key"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(auth.starts_with("vapid t="), "{auth}");
    assert!(auth.ends_with(&format!(",k={key}")), "{auth}");
    let jwt = auth
        .strip_prefix("vapid t=")
        .unwrap()
        .split(',')
        .next()
        .unwrap();
    let claims: Value =
        serde_json::from_slice(&B64.decode(jwt.split('.').nth(1).unwrap()).unwrap()).unwrap();
    assert_eq!(
        claims["aud"],
        push.as_str(),
        "the audience is the push service's origin"
    );
    // The encrypted record: header (salt, record size 4096, 65-byte sender key), then ciphertext.
    let b = &one.body;
    assert_eq!(&b[16..20], &4096u32.to_be_bytes());
    assert_eq!(b[20], 65);
    assert_eq!(b[21], 4, "uncompressed P-256 point");
    assert!(b.len() > 86 + 16, "{}", b.len());
    assert!(
        !String::from_utf8_lossy(b).contains("Matrix"),
        "the message is encrypted"
    );

    // The 410 device was dropped; the other stays.
    let db = rusqlite::Connection::open(e.state.cfg.state_dir.join("web.sqlite")).unwrap();
    let left: Vec<String> = db
        .prepare("SELECT endpoint FROM push_subs")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(left, vec![format!("{push}/ok/one")]);
    let sent: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM push_sent WHERE item LIKE 'arrived:movie:tmdb:603:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sent, 1);
}

/// The pass reads only a part of the feed: what it takes note of is all the home shows as
/// arrived or needing the person, with a device to tell or without one.
#[tokio::test]
async fn a_pass_sees_the_same_news_as_the_home_with_no_device_too() {
    arr::push::set_tick_for_tests(150);
    let e = exec().await;
    let now = arr::import::rfc3339(OffsetDateTime::now_utc());
    e.state
        .store
        .blocking(move |c| {
            for state in ["imported", "failed"] {
                c.execute(
                    "INSERT INTO grabs (id, media_id, target, release_ref, info_hash, title, category, save_path, remove_completed, remove_failed, origin, payload_kind, payload, state, active, next_attempt_at, created_at, updated_at, imported_at)
                     VALUES (?1, 'movie:tmdb:603', 'movie:tmdb:603', ?1, ?1, 'A release', 'um-movies', '/d', 0, 0, 'automatic', 'magnet', x'00', ?1, 0, ?2, ?2, ?2, ?2)",
                    [state, &now],
                )?;
            }
            Ok(())
        })
        .unwrap();
    let (s, feed, text) = e.json(e.get("/api/v1/feed")).await;
    assert_eq!(s, 200, "{text}");
    let shown = arr::push::items_from_feed(&feed).into_iter().map(|i| i.key);
    let shown: std::collections::BTreeSet<String> = shown.chain(["__init".into()]).collect();
    assert_eq!(shown.len(), 3, "one arrived, one needs you: {shown:?}");

    let _site = serve(e.state.clone()).await;
    let db = rusqlite::Connection::open(e.state.cfg.state_dir.join("web.sqlite")).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    let noted = || -> std::collections::BTreeSet<String> {
        let mut st = db.prepare("SELECT item FROM push_sent").unwrap();
        let all = st.query_map([], |r| r.get(0)).unwrap();
        all.map(Result::unwrap).collect()
    };
    for _ in 0..100 {
        if noted().len() >= shown.len() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(noted(), shown);
}

// ------------------------------------------------------------------ update, settings and health

const NEW_ROUTES: [(&str, &str); 5] = [
    ("GET", "/app/api/v1/update"),
    ("POST", "/app/api/v1/update"),
    ("GET", "/app/api/v1/settings/app"),
    ("POST", "/app/api/v1/settings/app"),
    ("GET", "/app/api/v1/system/health"),
];

fn assert_nothing_private(e: &Exec, body: &str) {
    for secret in [
        TOKEN,
        TMDB_V3_KEY,
        PLEX_TOKEN,
        e.dir.to_str().unwrap(),
        "secrets/",
    ] {
        assert!(!body.contains(secret), "{secret} in {body}");
    }
}

#[tokio::test]
async fn update_settings_and_health_need_a_sign_in_and_the_app_header() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    for (method, path) in NEW_ROUTES {
        let m = Method::from_bytes(method.as_bytes()).unwrap();
        let (s, v) = site.json(site.app(m.clone(), path, None)).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (401, Some("unauthorized")),
            "{method} {path}"
        );
        // The bearer token is not a sign-in on the app's side.
        let (s, _) = site
            .json(site.app(m.clone(), path, None).bearer_auth(TOKEN))
            .await;
        assert_eq!(s, 401, "{method} {path}");
        // Without the marker header, or from another origin, nothing gets as far as a sign-in.
        let (s, _) = site.json(site.plain(m.clone(), path)).await;
        assert_eq!(s, 403, "{method} {path}");
        let (s, _) = site
            .json(
                site.app(m, path, None)
                    .header("origin", "https://evil.example"),
            )
            .await;
        assert_eq!(s, 403, "{method} {path}");
    }
    // Other methods are not routes.
    let cookie = site.sign_in(&e).await;
    for path in ["/app/api/v1/update", "/app/api/v1/settings/app"] {
        let (s, _) = site
            .json(site.app(Method::DELETE, path, Some(&cookie)))
            .await;
        assert_eq!(s, 404, "{path}");
    }
}

#[tokio::test]
async fn app_settings_show_no_secret_and_a_change_applies_or_is_rejected() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/settings/app", c))
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["downloading"], true);
    assert_eq!(v["tmdb_key_set"], true);
    assert_eq!(v["error_reports"], false);
    assert_eq!(v["embedded"], true);
    assert_nothing_private(&e, &v.to_string());

    let config_path = e.dir.join("config.toml");
    let before = std::fs::read_to_string(&config_path).unwrap();
    let post = |name: &str, value: &str| {
        site.app(Method::POST, "/app/api/v1/settings/app", c)
            .json(&json!({ "name": name, "value": value }))
    };
    // Settings that are not the app's to change, and names that do not exist.
    for name in [
        "plex-token",
        "plex-url",
        "api-token",
        "mcp-token",
        "nope",
        "",
    ] {
        let (s, v) = site.json(post(name, "x")).await;
        assert_eq!(s, 400, "{name}: {v}");
    }
    let (s, _) = site
        .json(
            site.app(Method::POST, "/app/api/v1/settings/app", c)
                .json(&json!({ "name": "downloading", "value": "off", "extra": 1 })),
        )
        .await;
    assert_eq!(s, 422);
    if !arr::lifecycle::supervised() {
        // Not run by a service manager: nothing would start Arr again, so nothing is changed.
        let (s, v) = site.json(post("downloading", "off")).await;
        assert_eq!(s, 409, "{v}");
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);
        arr::lifecycle::mark_supervised();
    }
    // Bad values are refused by `arr set`'s own checks, and the config is untouched.
    for (name, value) in [
        ("downloading", "maybe"),
        ("torrent-port", "0"),
        ("torrent-port", "99999"),
        ("upload-limit-kib", "-5"),
        ("tmdb-key", "not a key with spaces"),
    ] {
        let (s, v) = site.json(post(name, value)).await;
        assert_eq!(s, 400, "{name} {value}: {v}");
        assert_nothing_private(&e, &v.to_string());
        assert!(!v.to_string().contains("not a key with spaces"), "{v}");
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            before,
            "{name}"
        );
    }
    // A port that something else holds, or that is Arr's own, would stop Arr starting again.
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = held.local_addr().unwrap().port().to_string();
    let (s, v) = site.json(post("torrent-port", &busy)).await;
    assert_eq!(s, 400, "{v}");
    assert!(v.to_string().contains("already in use"), "{v}");
    if e.state.cfg.listen.port() != 0 {
        let (s, v) = site
            .json(post("torrent-port", &e.state.cfg.listen.port().to_string()))
            .await;
        assert_eq!(s, 400, "{v}");
        assert!(v.to_string().contains("Arr itself uses"), "{v}");
    }
    drop(held);
    // A TMDB token may be long: the limit is the key check's own (1024), not a blanket 200.
    let (s, v) = site.json(post("tmdb-key", &"k".repeat(1100))).await;
    assert_eq!(s, 400, "{v}");
    assert!(v.to_string().contains("look like a TMDB key"), "{v}");
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);
    assert!(!e.state.restart.requested());
    // A value already in place changes nothing and restarts nothing.
    let (s, v) = site.json(post("downloading", "on")).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (&v["changed"], &v["restarting"]),
        (&json!(false), &json!(false))
    );
    assert!(!e.state.restart.requested());
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);

    // A real change is written like `arr set` writes it, then Arr asks to restart.
    let (s, v) = site.json(post("torrent-port", "6881")).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (&v["changed"], &v["restarting"]),
        (&json!(true), &json!(true))
    );
    let after = std::fs::read_to_string(&config_path).unwrap();
    assert!(after.contains("listen = \"127.0.0.1:6881\""), "{after}");
    let (s, v) = site.json(post("error-reports", "on")).await;
    assert_eq!(s, 200, "{v}");
    assert!(
        std::fs::read_to_string(&config_path)
            .unwrap()
            .contains("enabled = true")
    );
    let (s, v) = site.json(post("upload-limit-kib", "")).await;
    assert_eq!(s, 200, "{v}");
    assert_nothing_private(&e, &v.to_string());
    let mut waited = 0;
    while !e.state.restart.requested() && waited < 50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        waited += 1;
    }
    assert!(e.state.restart.requested(), "Arr asked to restart");
    // Once Arr is restarting, a further change is refused rather than cut off part way.
    let before = std::fs::read_to_string(&config_path).unwrap();
    let (s, v) = site.json(post("downloading", "off")).await;
    assert_eq!(s, 400, "{v}");
    assert!(v.to_string().contains("restarting"), "{v}");
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);
    // The running config is the one it started with until the service manager starts it again.
    let (_, v) = site
        .json(site.app(Method::GET, "/app/api/v1/settings/app", c))
        .await;
    assert_eq!(v["error_reports"], false);
}

#[tokio::test]
async fn update_now_only_triggers_the_installed_updater() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/update", c))
        .await;
    assert_eq!(s, 200, "{v}");
    let current = env!("CARGO_PKG_VERSION");
    assert_eq!(v["current"], current);
    // No automatic updates here: nothing is checked on GitHub, and nothing can be started.
    assert_eq!(
        (
            &v["latest"],
            &v["available"],
            &v["can_update"],
            &v["auto_updates"]
        ),
        (&Value::Null, &json!(false), &json!(false), &json!(false)),
        "{v}"
    );
    assert_eq!(v["status"]["state"], "idle");
    let (s, v) = site
        .json(site.app(Method::POST, "/app/api/v1/update", c))
        .await;
    assert_eq!(s, 409, "{v}");
    assert!(!e.dir.join("update-requested").exists());
    if !cfg!(target_os = "linux") {
        return; // the watcher check is per platform; see the installer tests
    }

    // A new release, a new-style updater and the service manager's watcher.
    let release = axum::Router::new().route(
        "/latest",
        axum::routing::get(|| async {
            r#"{"tag_name":"v99.1.0","html_url":"https://evil.example/"}"#
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, release).await.unwrap() });
    let tools = tempfile::tempdir().unwrap();
    let (bin, svc) = (tools.path().join("bin"), tools.path().join("svc"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&svc).unwrap();
    std::fs::write(bin.join("arr-update"), "#!/bin/sh\n# arr-update-trigger\n").unwrap();
    std::fs::write(svc.join("arr-update.path"), "[Path]\n").unwrap();
    e.state.updates.set_paths(&bin, vec![svc]);
    e.state
        .updates
        .set_api_url(&format!("http://{addr}/latest"));
    let (_, v) = site
        .json(site.app(Method::GET, "/app/api/v1/update", c))
        .await;
    assert_eq!(
        (&v["latest"], &v["available"], &v["can_update"]),
        (&json!("99.1.0"), &json!(true), &json!(true)),
        "{v}"
    );
    // The link is built by Arr, never taken from GitHub's answer.
    assert_eq!(
        v["release_url"],
        "https://github.com/newtonharry/Arr/releases/tag/v99.1.0"
    );
    // Whatever the page sends, only the trigger is written.
    let (s, v) = site
        .json(
            site.app(Method::POST, "/app/api/v1/update", c)
                .json(&json!({ "version": "v0.0.1", "url": "http://evil.example/arr" })),
        )
        .await;
    assert_eq!(s, 202, "{v}");
    assert_eq!(v["status"]["state"], "requested");
    let trigger = e.dir.join("update-requested");
    assert!(trigger.is_file());
    let text = std::fs::read_to_string(&trigger).unwrap();
    assert!(!text.contains("evil") && !text.contains("0.0.1"), "{text}");
    // A second tap while one is pending does nothing more.
    let (s, _) = site
        .json(site.app(Method::POST, "/app/api/v1/update", c))
        .await;
    assert_eq!(s, 409);
    // The updater deletes the trigger and says how it went.
    std::fs::remove_file(&trigger).unwrap();
    let now = OffsetDateTime::now_utc().format(&Rfc3339).unwrap();
    std::fs::write(
        e.dir.join("update-status.json"),
        format!(r#"{{"state":"failed","from":"{current}","to":"99.1.0","at":"{now}"}}"#),
    )
    .unwrap();
    let (_, v) = site
        .json(site.app(Method::GET, "/app/api/v1/update", c))
        .await;
    assert_eq!(v["status"]["state"], "failed", "{v}");
    assert_eq!(v["status"]["to"], "99.1.0");
}

#[tokio::test]
async fn health_is_plain_words_with_recent_problems_scrubbed() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    arr::logbuf::record(
        OffsetDateTime::now_utc().unix_timestamp(),
        &tracing::Level::WARN,
        "arr::worker",
        "couldn't import /srv/media/Secret Film (2020)/a.mkv for harry@example.com via http://10.1.2.3:32400/x?X-Plex-Token=abcdef0123456789",
    );
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/system/health", c))
        .await;
    assert_eq!(s, 200, "{v}");
    let items = v["items"].as_array().unwrap();
    let ids: Vec<&str> = items.iter().filter_map(|i| i["id"].as_str()).collect();
    for want in [
        "plex",
        "folders",
        "downloads",
        "search",
        "updates",
        "remote",
    ] {
        assert!(ids.contains(&want), "{want} in {ids:?}");
    }
    for i in items {
        assert!(
            ["ok", "warn", "bad"].contains(&i["level"].as_str().unwrap()),
            "{i}"
        );
        assert!(!i["text"].as_str().unwrap().is_empty());
    }
    assert_nothing_private(&e, &v.to_string());
    let problems = v["problems"].as_array().unwrap();
    let ours = problems
        .iter()
        .find(|p| p["component"] == "worker")
        .unwrap_or_else(|| panic!("{problems:?}"));
    assert_eq!(ours["level"], "warning");
    let msg = ours["message"].as_str().unwrap();
    for leak in [
        "Secret Film",
        "/srv",
        "harry@",
        "10.1.2.3",
        "abcdef0123456789",
    ] {
        assert!(!msg.contains(leak), "{leak} in {msg}");
    }
    assert!(OffsetDateTime::parse(ours["at"].as_str().unwrap(), &Rfc3339).is_ok());
}

#[tokio::test]
async fn the_app_finds_people_through_its_proxy_and_has_a_person_page() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    let c = Some(cookie.as_str());
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/people?q=dana", c))
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["people"][0]["person_id"], "plex:dir0001", "{v}");
    let (s, v) = site
        .json(site.app(Method::GET, "/app/api/v1/people/plex:dir0001", c))
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["groups"][0]["job"], "Director", "{v}");
    // Reading only: nothing else under /people is the app's to call.
    let (s, _) = site
        .json(site.app(Method::POST, "/app/api/v1/people/plex:dir0001", c))
        .await;
    assert_eq!(s, 404);
    let (s, _) = site
        .json(site.app(Method::GET, "/app/api/v1/people/plex:dir0001/credits", c))
        .await;
    assert_eq!(s, 404);

    // The app has the person block in search, a People row, and the #/person/<id> page.
    let js = site
        .plain(Method::GET, "/app/app.js")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for want in [
        "/v1/people?q=",
        "function PersonBlock(",
        "function PeopleRow(",
        "function PersonPage(",
        "/^\\/person\\/(.+)$/",
        "case 'person'",
    ] {
        assert!(js.contains(want), "app.js lacks {want}");
    }
}

// ------------------------------------------------------------------ caching and compression

#[tokio::test]
async fn an_asset_has_an_etag_and_a_matching_request_gets_a_304() {
    let e = start_exec(ExecOptions::default()).await;
    let site = serve(e.state.clone()).await;
    let r = site.plain(Method::GET, "/app/app.js").send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["cache-control"], "no-cache");
    let tag = r.headers()["etag"].to_str().unwrap().to_string();
    assert!(tag.starts_with("W/\"") && tag.ends_with('"'), "{tag}");
    let strong = tag.strip_prefix("W/").unwrap().to_string();
    assert!(!r.text().await.unwrap().is_empty());

    for sent in [tag.clone(), strong.clone(), format!("\"other\", {tag}")] {
        let r = site
            .plain(Method::GET, "/app/app.js")
            .header("if-none-match", sent.as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 304, "{sent}");
        assert_eq!(r.headers()["etag"].to_str().unwrap(), tag);
        assert_eq!(r.headers()["cache-control"], "no-cache");
        assert!(r.text().await.unwrap().is_empty());
    }
    let r = site
        .plain(Method::GET, "/app/app.js")
        .header("if-none-match", "\"stale\"")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "a different tag gets the full file");
}

#[tokio::test]
async fn text_assets_and_json_are_gzipped_on_request_and_images_are_not() {
    let e = start_exec(ExecOptions::default()).await;
    let site = serve(e.state.clone()).await;
    // The harness client would decode for us; this one shows what is on the wire.
    let raw = reqwest::Client::builder().no_gzip().build().unwrap();
    for path in ["/app/app.js", "/api/v1/openapi.json"] {
        let get = |gzip: bool| {
            let rb = raw.get(format!("{}{path}", site.base));
            if gzip {
                rb.header("accept-encoding", "gzip")
            } else {
                rb
            }
        };
        let plain = get(false).send().await.unwrap();
        assert!(plain.headers().get("content-encoding").is_none(), "{path}");
        let plain = plain.bytes().await.unwrap();
        let zipped = get(true).send().await.unwrap();
        assert_eq!(zipped.headers()["content-encoding"], "gzip", "{path}");
        let zipped = zipped.bytes().await.unwrap();
        assert_eq!(&zipped[..2], &[0x1f, 0x8b], "{path}: gzip magic");
        assert!(zipped.len() < plain.len() / 2, "{path}");
    }
    for skip in [
        "/app/icons/icon-192.png",
        "/app/fonts/nunito-latin.woff2",
        "/api/v1/health",
        "/nonexistent-probe",
    ] {
        let r = raw
            .get(format!("{}{skip}", site.base))
            .header("accept-encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert!(
            r.headers().get("content-encoding").is_none(),
            "{skip} should not be gzipped"
        );
    }
}

#[tokio::test]
async fn versioned_static_assets_are_cached_as_immutable() {
    let e = start_exec(ExecOptions::default()).await;
    let site = serve(e.state.clone()).await;
    let html = site
        .plain(Method::GET, "/")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for prefix in ["/app/app.js?v=", "/app/app.css?v="] {
        let start = html
            .find(prefix)
            .unwrap_or_else(|| panic!("missing {prefix}"));
        let rest = &html[start..];
        let end = rest.find('"').unwrap();
        let versioned = &rest[..end];
        let r = site.plain(Method::GET, versioned).send().await.unwrap();
        assert_eq!(r.status(), 200, "{versioned}");
        assert_eq!(
            r.headers()["cache-control"],
            "public, max-age=31536000, immutable",
            "{versioned}"
        );
        let tag = r.headers()["etag"].to_str().unwrap().to_string();
        let r304 = site
            .plain(Method::GET, versioned)
            .header("if-none-match", &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(r304.status(), 304, "{versioned}");
        assert!(r304.bytes().await.unwrap().is_empty());

        // A wrong version parameter falls back to `no-cache` instead of pinning stale bytes.
        let wrong = format!("{prefix}stale");
        let rw = site.plain(Method::GET, &wrong).send().await.unwrap();
        assert_eq!(rw.status(), 200, "{wrong}");
        assert_eq!(rw.headers()["cache-control"], "no-cache", "{wrong}");
    }
    // Fonts also support conditional 304 revalidation.
    let f = site
        .plain(Method::GET, "/app/fonts/nunito-latin.woff2")
        .send()
        .await
        .unwrap();
    let ftag = f.headers()["etag"].to_str().unwrap().to_string();
    let f304 = site
        .plain(Method::GET, "/app/fonts/nunito-latin.woff2")
        .header("if-none-match", &ftag)
        .send()
        .await
        .unwrap();
    assert_eq!(f304.status(), 304);
    assert!(f304.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn feed_ideas_update_library_and_openapi_return_304_on_matching_etag() {
    let e = exec().await;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;

    // OpenAPI schema supports conditional 304.
    let r = site
        .plain(Method::GET, "/api/v1/openapi.json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let otag = r.headers()["etag"].to_str().unwrap().to_string();
    let r304 = site
        .plain(Method::GET, "/api/v1/openapi.json")
        .header("if-none-match", &otag)
        .send()
        .await
        .unwrap();
    assert_eq!(r304.status(), 304);
    assert!(r304.bytes().await.unwrap().is_empty());

    // Proxied web app endpoints return ETag and answer 304 with empty body when unchanged.
    for path in [
        "/app/api/v1/feed",
        "/app/api/v1/ideas",
        "/app/api/v1/update",
        "/app/api/v1/library/movies?limit=50&offset=0",
        "/app/api/v1/library/series?limit=50&offset=0",
    ] {
        let r = site
            .app(Method::GET, path, Some(&cookie))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        assert_eq!(r.headers()["cache-control"], "no-store", "{path}");
        let tag = r.headers()["etag"].to_str().unwrap().to_string();
        assert!(tag.starts_with("W/\""), "{path}: {tag}");
        assert!(!r.bytes().await.unwrap().is_empty(), "{path}");

        let r304 = site
            .app(Method::GET, path, Some(&cookie))
            .header("if-none-match", &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(r304.status(), 304, "{path}");
        assert_eq!(r304.headers()["etag"].to_str().unwrap(), tag, "{path}");
        assert_eq!(r304.headers()["cache-control"], "no-store", "{path}");
        assert!(r304.bytes().await.unwrap().is_empty(), "{path}");
    }

    // Feed ETag ignores `generated_at` (stays 304 across ticks) and changes when state changes.
    let f1 = site
        .app(Method::GET, "/app/api/v1/feed", Some(&cookie))
        .send()
        .await
        .unwrap();
    let ftag = f1.headers()["etag"].to_str().unwrap().to_string();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let f_still = site
        .app(Method::GET, "/app/api/v1/feed", Some(&cookie))
        .header("if-none-match", &ftag)
        .send()
        .await
        .unwrap();
    assert_eq!(
        f_still.status(),
        304,
        "generated_at must not bust feed ETag"
    );

    // Adding a title changes the feed and invalidates the old ETag.
    let (s, _) = site
        .json(
            site.app(Method::POST, "/app/api/v1/quick-add", Some(&cookie))
                .json(&json!({ "media_id": "movie:tmdb:900001" })),
        )
        .await;
    assert_eq!(s, 200);
    let f2 = site
        .app(Method::GET, "/app/api/v1/feed", Some(&cookie))
        .header("if-none-match", &ftag)
        .send()
        .await
        .unwrap();
    assert_eq!(f2.status(), 200, "state change must return 200");
    assert_ne!(f2.headers()["etag"].to_str().unwrap(), ftag);

    // Title pages answer 304 too. A requester recorded later leaves the API's own reply as it
    // was, so the lists and pages that carry `requested_by` must hash the annotated reply.
    let lib = "/app/api/v1/library/movies?limit=50&offset=0";
    let movie = "/app/api/v1/movie/movie:tmdb:900001";
    let show = "/app/api/v1/show/series:tvdb:372264";
    let mut tags = Vec::new();
    for path in [lib, movie, show] {
        let r = site
            .app(Method::GET, path, Some(&cookie))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        let tag = r.headers()["etag"].to_str().unwrap().to_string();
        let r304 = site
            .app(Method::GET, path, Some(&cookie))
            .header("if-none-match", &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(r304.status(), 304, "{path}");
        assert!(r304.bytes().await.unwrap().is_empty(), "{path}");
        tags.push(tag);
    }
    rusqlite::Connection::open(e.state.cfg.state_dir.join("web.sqlite"))
        .unwrap()
        .execute(
            "INSERT INTO requested_by (media_id, name, at) VALUES ('movie:tmdb:900001', 'Ann', 0)",
            [],
        )
        .unwrap();
    for (path, tag) in [lib, movie].into_iter().zip(&tags) {
        let r = site
            .app(Method::GET, path, Some(&cookie))
            .header("if-none-match", tag)
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            200,
            "{path}: the requester must change the ETag"
        );
        assert_ne!(r.headers()["etag"].to_str().unwrap(), tag, "{path}");
        let v: Value = r.json().await.unwrap();
        assert!(
            v.to_string().contains(r#""requested_by":"Ann""#),
            "{path}: {v}"
        );
    }
}

#[tokio::test]
async fn plex_movie_posters_are_resized_through_local_plex_transcoder() {
    let e = start_exec(ExecOptions::default()).await;
    e.mock.lock().unwrap().plex_transcode = true;
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;

    let r = site.art("movie:tmdb:910001", Some(&cookie)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "image/jpeg");
    let body = r.bytes().await.unwrap();
    assert_eq!(&body[..3], &[0xff, 0xd8, 0xff]);
    // Served via local Plex transcoder (342x513), never fetching the full-res image directly.
    assert!(
        image_fetches(&e).is_empty(),
        "should not hit direct full-res image"
    );
    let log = e.mock.lock().unwrap().plex_transcode_log.clone();
    assert_eq!(log.len(), 1);
    assert!(log[0].1, "X-Plex-Token must be sent to local Plex");
    assert!(log[0].0.contains("width=342") && log[0].0.contains("height=513"));
    assert!(log[0].0.contains("uploads%2Frel0001.jpg"));

    // An oversized (> 128 KiB) pre-cached movie poster on disk is replaced once with the compact copy.
    let mut big = vec![0xff, 0xd8, 0xff, 0xe0];
    big.resize(140 * 1024, 0x42);
    fsutil::atomic_replace_private(&e.state.cfg.state_dir.join("art/movie-910001"), &big).unwrap();
    let r2 = site.art("movie:tmdb:910001", Some(&cookie)).await;
    assert_eq!(r2.status(), 200);
    let shrunk = r2.bytes().await.unwrap();
    assert!(shrunk.len() < 1024, "oversized cached poster should shrink");
    let on_disk = std::fs::read(e.state.cfg.state_dir.join("art/movie-910001")).unwrap();
    assert_eq!(on_disk.len(), shrunk.len());
}

#[tokio::test]
async fn remote_mcp_json_responses_are_gzipped() {
    let (env, _g) = GoogleEnv::new(&["user@example.com"]).await;
    let raw = reqwest::Client::builder().no_gzip().build().unwrap();
    let req_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {}
    });
    let call = |gzip: bool| {
        let mut rb = raw
            .post(env.url("/mcp"))
            .bearer_auth("mcp-token-web-0123456789abcdef")
            .header("accept", "application/json, text/event-stream")
            .json(&req_body);
        if gzip {
            rb = rb.header("accept-encoding", "gzip");
        }
        rb
    };
    let plain = call(false).send().await.unwrap();
    assert_eq!(plain.status(), 200);
    assert!(plain.headers().get("content-encoding").is_none());
    let plain_bytes = plain.bytes().await.unwrap();

    let zipped = call(true).send().await.unwrap();
    assert_eq!(zipped.status(), 200);
    assert_eq!(zipped.headers()["content-encoding"], "gzip");
    let zipped_bytes = zipped.bytes().await.unwrap();
    assert_eq!(&zipped_bytes[..2], &[0x1f, 0x8b], "gzip magic");
    assert!(
        zipped_bytes.len() < plain_bytes.len() / 2,
        "expected >50% compression: plain={}, gz={}",
        plain_bytes.len(),
        zipped_bytes.len()
    );
}

/// A server for the headless-browser rig (`cargo test -- --ignored rig_server`): a UFC card two
/// days ago with three copies, one of them with a caution, in a followed league; the app's
/// address and a session cookie are written to `$RIG_OUT`, and it serves until `$RIG_STOP`
/// exists. Not a test of anything.
#[tokio::test]
#[ignore]
async fn rig_server() {
    let out = std::env::var("RIG_OUT").expect("RIG_OUT");
    let stop = std::env::var("RIG_STOP").expect("RIG_STOP");
    let e = start_exec(ExecOptions {
        tmdb: true,
        ..Default::default()
    })
    .await;
    let start = (OffsetDateTime::now_utc() - time::Duration::days(2))
        .replace_minute(0)
        .unwrap()
        .replace_second(0)
        .unwrap()
        .replace_nanosecond(0)
        .unwrap();
    let at = start.format(&Rfc3339).unwrap();
    e.state
        .store
        .with(move |c| {
            c.execute(
                "INSERT INTO sport_events (id, league, season, starts_at_utc, ends_at_utc, name, short_name, home_id, home_name, away_id, away_name, round, venue, state, first_seen_utc, updated_utc)
                 VALUES ('event:ufc:600061499', 'ufc', NULL, ?1, NULL, 'UFC 499: Alpha vs. Bravo', NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'played', ?1, ?1)",
                [at],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (s, _, _) = e
        .json(
            e.post("/api/v1/sport/follow")
                .json(&json!({ "league": "ufc" })),
        )
        .await;
    assert!(s == 200 || s == 201);
    let when = (start + time::Duration::hours(30))
        .format(&Rfc3339)
        .unwrap();
    let mut releases = vec![];
    for (title, seeders) in [
        (
            "UFC.499.Alpha.vs.Bravo.Main.Card.1080p.WEB-DL.H264-DARKSPORT",
            60,
        ),
        ("UFC.499.Alpha.vs.Bravo.Main.Card.720p.WEB-DL.H264", 20),
        ("UFC.499.Prelims.1080p.WEB-DL.H264-DARKSPORT", 30),
    ] {
        let (_, mut r) = e.publish(
            title,
            title,
            vec![(format!("{title}.mkv"), mkv(3))],
            1.5,
            false,
        );
        r["publishDate"] = json!(when);
        r["seeders"] = json!(seeders);
        releases.push(r);
    }
    e.search_results("UFC 499", releases);
    e.search_results("UFC alpha bravo", vec![]);
    let site = serve(e.state.clone()).await;
    let cookie = site.sign_in(&e).await;
    std::fs::write(
        &out,
        json!({ "base": site.base, "cookie": cookie }).to_string(),
    )
    .unwrap();
    for _ in 0..1200 {
        if std::path::Path::new(&stop).exists() {
            return;
        }
        e.tick().await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}
