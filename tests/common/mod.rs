//! Shared test harness. Two stacks (see `Stack`):
//!
//! - Managed (the default): the real default layout, with managed setup, a native Torznab
//!   indexer on a loopback mock, the in-memory download client (`arr::client::fake`, behind
//!   the `test-client` feature) and the Plex/TVmaze/TMDB mocks.
//! - Legacy: the same managed setup and library, but with `[prowlarr]` search and the
//!   qBittorrent mock (`qb`) as the download client. Kept only for the suites that test those
//!   two integrations (links, execution, sandbox) until they go; new tests use the managed
//!   stack.
#![allow(dead_code)]

use arr::{api, config, fsutil};
use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub mod qb;

pub const FAKE_APIKEY: &str = "FAKE-TEST-APIKEY-0001";
pub const FAKE_PASSWORD: &str = "FAKE-TEST-PASSWORD-0001";
pub const FAKE_USER: &str = "FAKE-TEST-USER-0001";
pub const FAKE_COOKIE: &str = "FAKE-TEST-COOKIE-0001";
pub const FAKE_PASSKEY: &str = "FAKE-TEST-PASSKEY-0001";
pub const PROWLARR_KEY: &str = "FAKE-TEST-PROWLARR-KEY-0001";
pub const TOKEN: &str = "test-token-0123456789abcdef0123456789";
pub const TMDB_V3_KEY: &str = "FAKE-TEST-TMDB-V3-KEY-0001";
pub const TMDB_V4_TOKEN: &str = "eyJGAKE-TEST-TMDB-V4-TOKEN-0001";

/// A library file named with the canonical franchise prefix in front of a longer metadata
/// alias (synthetic stand-in for a real library case).
pub const FRANCHISE_FILE: &str =
    "Nebula.The.Legend.of.Arin.The.Last.Keeper.2026.1080p.WEBRip.AAC2.0.x264-GROUP.mp4";
pub const FRANCHISE_FOLDER: &str = "Nebula Arin - The Last Keeper (2026)";
pub const FRANCHISE_ALIASES: [&str; 4] = [
    "Arin: The Last Keeper",
    "The Legend of Arin: The Last Keeper",
    "Arin – Der letzte Hüter",
    "Арин: Последний хранитель",
];

// ------------------------------------------------------------------ mock upstreams

#[derive(Clone, Debug)]
pub enum Mode {
    Normal,
    Status(u16),
    Delay(Duration),
    Malformed,
    Huge,
    /// First page OK, later pages fail with this status.
    FailAfterFirstPage(u16),
}

pub struct MockState {
    pub mode: Mode,
    /// query -> release JSON objects
    pub releases: HashMap<String, Vec<Value>>,
    pub log: Vec<String>,
    pub header_keys: Vec<Option<String>>,
    /// Queries that fail with HTTP 500 regardless of mode.
    pub failing_queries: Vec<String>,
    /// Queries answered only after this delay.
    pub slow_queries: Vec<(String, Duration)>,
    /// Indexer queries that are logged, then answered only once notified.
    pub held_queries: Vec<(String, Arc<tokio::sync::Notify>)>,
    /// `.torrent` bodies served by `/prowlarr/{id}/download?link=<key>`.
    pub torrents: HashMap<String, Vec<u8>>,
    /// `Location` answered (HTTP 302) for `/prowlarr/{id}/download?link=<key>`, like
    /// Prowlarr's proxy for magnet-only indexers.
    pub redirects: HashMap<String, String>,
    pub downloads: Vec<String>,
    /// Torznab feed XML per indexer id (`/prowlarr/{id}/api`).
    pub feeds: HashMap<String, String>,
    /// When set, feeds answer with this HTTP status.
    pub feed_status: Option<u16>,
    pub feed_log: Vec<String>,
    /// Plex section refreshes received (section ids), with the token check result.
    pub plex: Vec<(String, bool)>,
    /// The library sections the fake Plex lists (`Directory` entries), and the ones created
    /// (the query string of each `POST library/sections`), and each refresh's query string.
    pub plex_sections: Vec<Value>,
    pub plex_created: Vec<String>,
    pub plex_scans: Vec<String>,
    pub plex_create_fail: bool,
    /// The fake Plex's machine identifier (`GET identity`).
    pub plex_machine: String,
    /// Folders the fake Plex can see: the path as Plex names it and the local folder it is.
    pub plex_visible: Vec<(String, PathBuf)>,
    /// Every `services/browse` request (the decoded path and the raw query).
    pub plex_browsed: Vec<(String, String)>,
    /// When set, every `services/browse` request is answered with this JSON.
    pub plex_browse_fixed: Option<Value>,
    /// Extra TVmaze episodes per show id (metadata that appears later).
    pub tvmaze_extra: HashMap<String, Vec<Value>>,
    /// TMDB movie details overriding the built-in ones, per id.
    pub tmdb_movies: HashMap<String, Value>,
    /// TMDB movie ids whose details answer HTTP 500.
    pub tmdb_failing: Vec<String>,
    /// When set, each TMDB details request notifies the first, then waits for the second.
    pub tmdb_held: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// Entries of TVmaze's `schedule/web`, answered for every date.
    pub schedule: Vec<Value>,
    /// The `date` of each `schedule/web` request.
    pub schedule_dates: Vec<String>,
    /// `schedule/web` answers HTTP 500.
    pub schedule_fail: bool,
    /// When set, each download fetch is recorded, then answered only once notified.
    pub download_gate: Option<Arc<tokio::sync::Notify>>,
    /// Poster requests received by the TMDB and TVmaze image hosts (paths).
    pub image_log: Vec<String>,
    /// When true, `/plex/photo/:/transcode` answers 200 with a compact JPEG.
    pub plex_transcode: bool,
    /// Each `/plex/photo/:/transcode` request: (query, token_ok).
    pub plex_transcode_log: Vec<(String, bool)>,
    /// TVmaze `image` values overriding the built-in ones, per show id.
    pub tvmaze_images: HashMap<u32, Value>,
    /// Plex's metadata service answers HTTP 500.
    pub plex_meta_fail: bool,
    /// Each Plex metadata request: its path and query, and whether Arr's headers were right.
    pub plex_meta_log: Vec<(String, bool)>,
    /// Plex keys that have offers now, on top of the built-in ones.
    pub plex_extra_offers: Vec<String>,
    /// Managed stack: TVmaze also lists Slow Horses season 2 (the legacy snapshot's numbering
    /// tests rely on season 1 only).
    pub slow_horses_s2: bool,
    /// Plex details of these keys answer only after the delay.
    pub plex_slow_keys: Vec<(String, Duration)>,
    /// TVmaze `shows/{id}` answers only after this delay.
    pub tvmaze_show_delay: Option<Duration>,
    /// The fake ESPN: recorded events per league path (`soccer/eng.1`), exactly as recorded
    /// (dates are moved to the present when they are served, see `espn_shift`). A test edits
    /// these to postpone, drop or add an event.
    pub espn_events: HashMap<String, Vec<Value>>,
    /// Recorded team lists per league path.
    pub espn_teams: HashMap<String, Value>,
    /// Each request received: path and query.
    pub espn_log: Vec<String>,
    /// Every answer is this HTTP status.
    pub espn_fail: Option<u16>,
    /// Every answer comes only after this delay.
    pub espn_delay: Option<Duration>,
    /// Dates are moved to the present when served (the default); false serves them as given.
    pub espn_shift: bool,
    /// Answers for these parts (`scoreboard`, `teams`) are HTTP 200 with `espn_garbage_body`.
    pub espn_garbage: Vec<String>,
    pub espn_garbage_body: String,
}

pub type Mock = Arc<Mutex<MockState>>;

pub fn release(title: &str, size_gib: f64, seeders: i64) -> Value {
    let hash = format!("{:040x}", fxhash(title));
    json!({
        "guid": format!("https://tracker.example/details/{hash}?passkey={FAKE_PASSKEY}"),
        "title": title,
        "size": (size_gib * 1024.0 * 1024.0 * 1024.0) as i64,
        "indexerId": 1,
        "indexer": "The Pirate Bay",
        "seeders": seeders,
        "leechers": 1,
        "protocol": "torrent",
        "publishDate": "2026-01-01T00:00:00Z",
        "infoHash": hash,
        "downloadUrl": format!("http://prowlarr:9696/1/download?apikey={PROWLARR_KEY}&link={FAKE_PASSKEY}"),
        "magnetUrl": format!("magnet:?xt=urn:btih:{hash}&tr=http%3A%2F%2Ftracker.example%2F{FAKE_PASSKEY}%2Fannounce"),
        "infoUrl": format!("https://tracker.example/torrent/{hash}?passkey={FAKE_PASSKEY}"),
        "categories": [{ "id": 5040, "name": "TV/HD" }],
    })
}

fn fxhash(s: &str) -> u128 {
    s.bytes().fold(0xcbf29ce484222325u128, |h, b| {
        (h ^ u128::from(b)).wrapping_mul(0x100000001b3)
    })
}

async fn prowlarr_search(
    State(m): State<Mock>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<Vec<(String, String)>>,
) -> Response {
    let (mode, releases) = {
        let mut s = m.lock().unwrap();
        s.log.push(uri.query().unwrap_or("").to_string());
        s.header_keys.push(
            headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        );
        let query = q
            .iter()
            .find(|(k, _)| k == "query")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        if s.failing_queries.contains(&query) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let delay = s
            .slow_queries
            .iter()
            .find(|(q, _)| *q == query)
            .map(|(_, d)| *d);
        (
            match delay {
                Some(d) => Mode::Delay(d),
                None => s.mode.clone(),
            },
            s.releases.get(&query).cloned().unwrap_or_default(),
        )
    };
    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(PROWLARR_KEY) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let offset: usize = q
        .iter()
        .find(|(k, _)| k == "offset")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let limit: usize = q
        .iter()
        .find(|(k, _)| k == "limit")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(100);
    match mode {
        Mode::Status(code) => {
            return (
                StatusCode::from_u16(code).unwrap(),
                format!("error with key {PROWLARR_KEY}"),
            )
                .into_response();
        }
        Mode::Delay(d) => tokio::time::sleep(d).await,
        Mode::Malformed => {
            return (
                StatusCode::OK,
                [("content-type", "application/json")],
                format!("[{{\"title\": \"{FAKE_PASSKEY}\", \"size\": \"x\""),
            )
                .into_response();
        }
        Mode::Huge => {
            return (
                StatusCode::OK,
                "[".to_string() + &"{\"title\":\"x\"},".repeat(200_000) + "{}]",
            )
                .into_response();
        }
        Mode::FailAfterFirstPage(code) if offset > 0 => {
            return StatusCode::from_u16(code).unwrap().into_response();
        }
        _ => {}
    }
    let page: Vec<Value> = releases.into_iter().skip(offset).take(limit).collect();
    axum::Json(page).into_response()
}

fn tvmaze_show(id: u32, name: &str, premiered: &str, tvdb: Option<u32>) -> Value {
    json!({ "id": id, "name": name, "type": "Scripted", "language": "English", "status": "Running", "runtime": 60,
            "premiered": premiered, "externals": { "tvrage": null, "thetvdb": tvdb, "imdb": null },
            "network": { "name": "Apple TV+" }, "genres": ["Drama", "Thriller"],
            "summary": format!("<p>About <b>{name}</b> &amp; its people.</p>") })
}

fn shows() -> Vec<Value> {
    vec![
        tvmaze_show(9001, "Slow Horses", "2022-04-01", Some(372264)),
        tvmaze_show(9002, "Fargo", "2014-04-15", Some(269613)),
        tvmaze_show(9003, "WAR", "2026-01-05", Some(999001)),
        tvmaze_show(9004, "War", "2019-03-01", None),
        tvmaze_show(9005, "Parity Partial", "2025-01-10", Some(999005)),
        tvmaze_show(9006, "Coming Soon Show", "2099-01-10", Some(999006)),
        tvmaze_show(9007, "Parity Show", "2024-05-01", Some(999002)),
        tvmaze_show(9100, "Backlog Show", "2010-01-01", Some(999100)),
        tvmaze_show(9200, "Scan Show", "2025-01-01", Some(999200)),
        tvmaze_show(9467, "WAR (2026)", "2025-12-30", Some(467092)),
    ]
}

/// Parity Partial (TVmaze 9005, TVDB 999005): S1E1-E2 aired, S1E3 in 2099; S2E1-E2 aired.
fn parity_partial_episodes() -> Vec<Value> {
    let ep = |s: u32, n: u32, at: &str| json!({ "season": s, "number": n, "name": format!("Ep {n}"), "type": "regular", "airstamp": at, "runtime": 1 });
    vec![
        ep(1, 1, "2025-01-10T02:00:00+00:00"),
        ep(1, 2, "2025-01-17T02:00:00+00:00"),
        ep(1, 3, "2099-01-24T02:00:00+00:00"),
        ep(2, 1, "2025-06-01T02:00:00+00:00"),
        ep(2, 2, "2025-06-08T02:00:00+00:00"),
    ]
}

async fn tvmaze_lookup(Query(q): Query<HashMap<String, String>>) -> Response {
    let tvdb: Option<u32> = q.get("thetvdb").and_then(|v| v.parse().ok());
    match shows()
        .into_iter()
        .find(|s| s["externals"]["thetvdb"].as_u64().map(|v| v as u32) == tvdb)
    {
        Some(s) => (
            StatusCode::MOVED_PERMANENTLY,
            [("location", format!("/tvmaze/shows/{}", s["id"]))],
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn tvmaze_show_by_id(
    State(m): State<Mock>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let delay = m.lock().unwrap().tvmaze_show_delay;
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    match shows()
        .into_iter()
        .find(|s| s["id"].as_u64().map(|n| n.to_string()).as_deref() == Some(id.as_str()))
    {
        Some(mut s) => {
            let n = s["id"].as_u64().unwrap_or(0) as u32;
            let host = headers["host"].to_str().unwrap_or_default().to_string();
            s["image"] = m
                .lock()
                .unwrap()
                .tvmaze_images
                .get(&n)
                .cloned()
                .unwrap_or(json!({ "medium": format!("http://{host}/uploads/{n}.jpg") }));
            // Like TVmaze: the cast only comes with `embed=cast`. Slow Horses has eight billed.
            if q.get("embed").map(String::as_str) == Some("cast") {
                let names = [
                    "Gary Oldman",
                    "Jack Lowden",
                    "Kristin Scott Thomas",
                    "Saskia Reeves",
                    "Christopher Chung",
                    "Rosalind Eleazar",
                    "Sope Dirisu",
                    "Dustin Demri-Burns",
                ];
                let cast: Vec<Value> = if n == 9001 {
                    names.iter().enumerate().map(|(i, p)| json!({ "person": { "name": p }, "character": { "name": format!("Role {}", i + 1) } })).collect()
                } else {
                    vec![]
                };
                s["_embedded"] = json!({ "cast": cast });
            }
            axum::Json(s).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn tvmaze_episodes(
    State(m): State<Mock>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let extra = m
        .lock()
        .unwrap()
        .tvmaze_extra
        .get(&id)
        .cloned()
        .unwrap_or_default();
    if id == "9006" {
        return axum::Json(vec![json!({ "season": 1, "number": 1, "name": "Pilot", "type": "regular", "airstamp": "2099-01-10T02:00:00+00:00", "runtime": 30 })]).into_response();
    }
    if id == "9007" {
        let eps: Vec<Value> = (1..=3)
            .map(|n| json!({ "season": 1, "number": n, "name": format!("Ep {n}"), "type": "regular", "airstamp": format!("2024-05-0{n}T02:00:00+00:00"), "runtime": 50 }))
            .collect();
        return axum::Json(eps).into_response();
    }
    if id == "9005" {
        let mut eps = parity_partial_episodes();
        eps.extend(extra);
        return axum::Json(eps).into_response();
    }
    let s2 = m.lock().unwrap().slow_horses_s2;
    let seasons: &[(u32, u32)] = match id.as_str() {
        "9002" => &[(4, 11), (5, 10)],
        "9003" => &[(1, 8)],
        "9001" if s2 => &[(1, 6), (2, 6)],
        "9001" => &[(1, 6)],
        "9200" => &[(1, 12)],
        // WAR (2026): its episodes come from `tvmaze_extra`.
        "9467" => &[],
        // Backlog Show: its episodes come from `tvmaze_extra`.
        "9100" => &[],
        // War (2019), which has no TVDB id: its episodes come from `tvmaze_extra`.
        "9004" => &[],
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut eps: Vec<Value> = vec![];
    for (season, count) in seasons {
        eps.extend((1..=*count).map(|n| json!({ "season": season, "number": n, "name": format!("Ep {n}"), "type": "regular", "airstamp": format!("2025-02-{:02}T02:00:00+00:00", n), "runtime": 60 })));
        eps.push(json!({ "season": season, "number": null, "name": "Special", "type": "significant_special", "airstamp": "2025-03-01T02:00:00+00:00" }));
    }
    eps.extend(extra);
    axum::Json(eps).into_response()
}

async fn tvmaze_schedule(
    State(m): State<Mock>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let mut m = m.lock().unwrap();
    m.schedule_dates
        .push(q.get("date").cloned().unwrap_or_default());
    if m.schedule_fail {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    axum::Json(m.schedule.clone()).into_response()
}

async fn tvmaze_search(Query(q): Query<HashMap<String, String>>) -> Response {
    let needle = q.get("q").cloned().unwrap_or_default().to_lowercase();
    let hits: Vec<Value> = shows()
        .into_iter()
        .filter(|s| {
            s["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains(&needle)
        })
        .map(|s| json!({ "score": 1.0, "show": s }))
        .collect();
    axum::Json(hits).into_response()
}

// ------------------------------------------------------------------ fake ESPN

/// The day the recorded answers were taken on; they are served as if that day were today.
const ESPN_ANCHOR: time::Date = time::macros::date!(2026 - 11 - 12);

/// The recorded fixtures (answers from the real feed, trimmed, scores and winners included).
fn espn_fixtures() -> (HashMap<String, Vec<Value>>, HashMap<String, Value>) {
    let boards: [(&str, &str, Option<&str>); 5] = [
        (
            "soccer/eng.1",
            include_str!("../fixtures/espn/soccer_eng1.json"),
            Some(include_str!("../fixtures/espn/soccer_eng1_teams.json")),
        ),
        (
            "basketball/nba",
            include_str!("../fixtures/espn/basketball_nba.json"),
            Some(include_str!("../fixtures/espn/basketball_nba_teams.json")),
        ),
        (
            "rugby/270559",
            include_str!("../fixtures/espn/rugby_top14.json"),
            Some(include_str!("../fixtures/espn/rugby_top14_teams.json")),
        ),
        (
            "mma/ufc",
            include_str!("../fixtures/espn/mma_ufc.json"),
            None,
        ),
        (
            "golf/eur",
            include_str!("../fixtures/espn/golf_eur.json"),
            None,
        ),
    ];
    let (mut events, mut teams) = (HashMap::new(), HashMap::new());
    for (path, board, team_list) in boards {
        let board: Value = serde_json::from_str(board).unwrap();
        events.insert(
            path.to_string(),
            board["events"].as_array().unwrap().clone(),
        );
        if let Some(t) = team_list {
            teams.insert(path.to_string(), serde_json::from_str(t).unwrap());
        }
    }
    (events, teams)
}

fn espn_short(t: time::OffsetDateTime) -> String {
    t.format(&time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]Z"
    ))
    .unwrap()
}

/// Moves every date of a recorded event by the days between the recording day and today, so
/// the same fixtures are about as far from now whenever the tests run.
fn espn_shift(v: &mut Value, days: i64) {
    match v {
        Value::Object(map) => {
            for (k, x) in map.iter_mut() {
                match (k.as_str(), &*x) {
                    ("date" | "endDate" | "startDate", Value::String(s)) => {
                        if let Ok(t) = time::PrimitiveDateTime::parse(
                            s,
                            &time::macros::format_description!(
                                "[year]-[month]-[day]T[hour]:[minute]Z"
                            ),
                        ) {
                            *x = Value::String(espn_short(
                                t.assume_utc() + time::Duration::days(days),
                            ));
                        }
                    }
                    _ => espn_shift(x, days),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| espn_shift(x, days)),
        _ => {}
    }
}

fn espn_days_from_recording() -> i64 {
    (time::OffsetDateTime::now_utc().date() - ESPN_ANCHOR).whole_days()
}

/// An event's start as the fake serves it now (the recording's date moved to the present).
pub fn espn_start(mock: &Mock, path: &str, id: &str) -> time::OffsetDateTime {
    let m = mock.lock().unwrap();
    let e = m.espn_events[path]
        .iter()
        .find(|e| e["id"] == id)
        .unwrap_or_else(|| panic!("no recorded event {id} in {path}"));
    let mut e = e.clone();
    espn_shift(&mut e, espn_days_from_recording());
    time::PrimitiveDateTime::parse(
        e["date"].as_str().unwrap(),
        &time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]Z"),
    )
    .unwrap()
    .assume_utc()
}

/// Sets what an event's status says (`STATUS_POSTPONED`, `STATUS_CANCELED`, `STATUS_FINAL`,
/// `STATUS_SCHEDULED`), at the event and its first competition.
pub fn espn_set_status(mock: &Mock, path: &str, id: &str, name: &str, state: &str) {
    let mut m = mock.lock().unwrap();
    let e = m
        .espn_events
        .get_mut(path)
        .unwrap()
        .iter_mut()
        .find(|e| e["id"] == id)
        .unwrap();
    if e["status"].is_object() {
        e["status"]["type"]["name"] = json!(name);
        e["status"]["type"]["state"] = json!(state);
    }
    if e["competitions"][0]["status"].is_object() {
        e["competitions"][0]["status"]["type"]["name"] = json!(name);
        e["competitions"][0]["status"]["type"]["state"] = json!(state);
    }
}

/// Removes an event from what the fake serves (it vanished from the schedule).
pub fn espn_remove(mock: &Mock, path: &str, id: &str) {
    let mut m = mock.lock().unwrap();
    m.espn_events
        .get_mut(path)
        .unwrap()
        .retain(|e| e["id"] != id);
}

/// Replaces the events the fake serves for a league and serves them exactly as given
/// (no moving of dates), so a test can pin them to dates of its own.
pub fn espn_use_absolute(mock: &Mock, path: &str, events: Vec<Value>) {
    let mut m = mock.lock().unwrap();
    m.espn_shift = false;
    m.espn_events.insert(path.to_string(), events);
}

/// A copy of the first recorded event of a league with another id, date and name (and no
/// teams, so that the title is what the test gave).
pub fn espn_event_like(mock: &Mock, path: &str, id: &str, date: &str, name: &str) -> Value {
    let m = mock.lock().unwrap();
    let mut e = m.espn_events[path][0].clone();
    e["id"] = json!(id);
    e["date"] = json!(date);
    e["name"] = json!(name);
    e["status"]["type"] = json!({ "name": "STATUS_SCHEDULED", "state": "pre" });
    e["competitions"][0]["status"]["type"] = json!({ "name": "STATUS_SCHEDULED", "state": "pre" });
    e["competitions"][0]["date"] = json!(date);
    // No teams: the name stays the title given here.
    e["competitions"][0]["competitors"] = json!([]);
    e
}

/// Sets one field of a served event (`date`, `name`, ...).
pub fn espn_set_field(mock: &Mock, path: &str, id: &str, field: &str, value: Value) {
    let mut m = mock.lock().unwrap();
    let e = m
        .espn_events
        .get_mut(path)
        .unwrap()
        .iter_mut()
        .find(|e| e["id"] == id)
        .unwrap();
    e[field] = value;
}

/// Gives an event's first competition a single note with this headline.
pub fn espn_set_note(mock: &Mock, path: &str, id: &str, headline: &str) {
    let mut m = mock.lock().unwrap();
    let e = m
        .espn_events
        .get_mut(path)
        .unwrap()
        .iter_mut()
        .find(|e| e["id"] == id)
        .unwrap();
    e["competitions"][0]["notes"] = json!([{ "type": "event", "headline": headline }]);
}

/// How many requests the fake ESPN has received so far.
pub fn espn_requests(mock: &Mock) -> usize {
    mock.lock().unwrap().espn_log.len()
}

async fn espn_scoreboard(
    State(m): State<Mock>,
    axum::extract::Path((sport, league)): axum::extract::Path<(String, String)>,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (delay, fail, garbage) = {
        let mut m = m.lock().unwrap();
        m.espn_log.push(format!(
            "{sport}/{league}/scoreboard{}",
            uri.query().map(|q| format!("?{q}")).unwrap_or_default()
        ));
        (
            m.espn_delay,
            m.espn_fail,
            m.espn_garbage
                .contains(&"scoreboard".to_string())
                .then(|| m.espn_garbage_body.clone()),
        )
    };
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    if let Some(code) = fail {
        return StatusCode::from_u16(code).unwrap().into_response();
    }
    if let Some(body) = garbage {
        return body.into_response();
    }
    // Like the real feed, a range of days is refused for team sports.
    let dates = q.get("dates").cloned().unwrap_or_default();
    if dates.contains('-') {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let days = if m.lock().unwrap().espn_shift {
        espn_days_from_recording()
    } else {
        0
    };
    let mut events: Vec<Value> = m
        .lock()
        .unwrap()
        .espn_events
        .get(&format!("{sport}/{league}"))
        .cloned()
        .unwrap_or_default();
    events.iter_mut().for_each(|e| espn_shift(e, days));
    let in_month = |t: Option<&str>| t.is_some_and(|t| t.replace('-', "").starts_with(&dates));
    events.retain(|e| {
        dates.is_empty() || in_month(e["date"].as_str()) || in_month(e["endDate"].as_str())
    });
    axum::Json(json!({
        "leagues": [{ "id": "1", "name": format!("{sport} {league}") }],
        "events": events,
    }))
    .into_response()
}

async fn espn_teams(
    State(m): State<Mock>,
    axum::extract::Path((sport, league)): axum::extract::Path<(String, String)>,
    uri: Uri,
) -> Response {
    let (delay, fail, doc, garbage) = {
        let mut m = m.lock().unwrap();
        m.espn_log.push(format!(
            "{sport}/{league}/teams{}",
            uri.query().map(|q| format!("?{q}")).unwrap_or_default()
        ));
        (
            m.espn_delay,
            m.espn_fail,
            m.espn_teams.get(&format!("{sport}/{league}")).cloned(),
            m.espn_garbage
                .contains(&"teams".to_string())
                .then(|| m.espn_garbage_body.clone()),
        )
    };
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    if let Some(code) = fail {
        return StatusCode::from_u16(code).unwrap().into_response();
    }
    if let Some(body) = garbage {
        return body.into_response();
    }
    axum::Json(doc.unwrap_or(json!({ "sports": [{ "leagues": [{ "teams": [] }] }] })))
        .into_response()
}

fn tmdb_authorized(headers: &HeaderMap, q: &HashMap<String, String>) -> bool {
    let bearer = headers.get("authorization").and_then(|v| v.to_str().ok())
        == Some(&format!("Bearer {TMDB_V4_TOKEN}"));
    bearer || q.get("api_key").map(String::as_str) == Some(TMDB_V3_KEY)
}

fn tmdb_movie() -> Value {
    json!({ "id": 900001, "title": "Leviticus", "original_title": "Leviticus", "original_language": "en",
            "poster_path": "/leviticus.jpg",
            "release_date": "2025-06-01", "runtime": 86, "imdb_id": "tt9000001", "status": "Released",
            "alternative_titles": { "titles": [{ "iso_3166_1": "US", "title": "Leviticus (Synthetic)" }] },
            "release_dates": { "results": [{ "iso_3166_1": "US", "release_dates": [
                { "type": 3, "release_date": "2025-06-01T00:00:00.000Z" }, { "type": 4, "release_date": "2025-08-15T00:00:00.000Z" } ] }] } })
}

/// A TMDB movie with the given digital release date (YYYY-MM-DD).
pub fn tmdb_movie_with(id: u32, title: &str, year: u16, digital: &str) -> Value {
    json!({ "id": id, "title": title, "original_title": title, "original_language": "en",
            "release_date": format!("{year}-01-01"), "runtime": 1, "status": "Post Production",
            "alternative_titles": { "titles": [] },
            "release_dates": { "results": [{ "iso_3166_1": "US", "release_dates": [ { "type": 4, "release_date": format!("{digital}T00:00:00.000Z") } ] }] } })
}

async fn tmdb_search(headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if !tmdb_authorized(&headers, &q) {
        return (StatusCode::UNAUTHORIZED, "{\"status_code\":7}").into_response();
    }
    let hits: Vec<Value> = if q
        .get("query")
        .is_some_and(|v| v.eq_ignore_ascii_case("leviticus"))
    {
        vec![tmdb_movie()]
    } else {
        vec![]
    };
    axum::Json(json!({ "page": 1, "results": hits, "total_pages": 1, "total_results": hits.len() }))
        .into_response()
}

async fn tmdb_details(
    State(m): State<Mock>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !tmdb_authorized(&headers, &q) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let held = m.lock().unwrap().tmdb_held.clone();
    if let Some((asked, answer)) = held {
        asked.notify_one();
        answer.notified().await;
    }
    if m.lock().unwrap().tmdb_failing.contains(&id) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let found = m.lock().unwrap().tmdb_movies.get(&id).cloned();
    if let Some(v) = found {
        return axum::Json(v).into_response();
    }
    if id == "900001" {
        axum::Json(tmdb_movie()).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

// ------------------------------------------------------------------ Plex metadata service

/// A Plex movie: `(key, tmdb id, title, original title, year, premiere, country, offers)`.
/// Released with offers; unreleased with none; foreign with an original title; no TMDB guid.
pub const PLEX_RELEASED: u32 = 910001;
pub const PLEX_UNRELEASED: u32 = 910002;
pub const PLEX_FOREIGN: u32 = 910003;

fn plex_fixtures() -> Vec<Value> {
    let movie = |key: &str,
                 imdb: &str,
                 tmdb: Option<u32>,
                 title: &str,
                 original: Option<&str>,
                 date: &str,
                 country: &str| {
        let mut guids = vec![json!({ "id": format!("imdb://{imdb}") })];
        if let Some(t) = tmdb {
            guids.push(json!({ "id": format!("tmdb://{t}") }));
        }
        let mut v = json!({
            "ratingKey": key, "guid": format!("plex://movie/{key}"), "type": "movie", "title": title,
            "year": date[..4].parse::<u16>().unwrap(), "originallyAvailableAt": date, "duration": 6_000_000,
            "Guid": guids, "Country": [{ "tag": country }], "summary": format!("About {title}."),
            "Genre": [{ "tag": "Drama" }, { "tag": "Thriller" }],
            "Role": (1..=8).map(|i| json!({ "tag": format!("Actor {i}"), "role": format!("Character {i}") })).collect::<Vec<_>>(),
            // The host is the mock's (127.0.0.1), except the foreign movie's: not Plex's image host.
            "thumb": if key == "for0001" { format!("https://elsewhere.example/uploads/{key}.jpg") } else { format!("http://127.0.0.1/uploads/{key}.jpg") },
        });
        if let Some(o) = original {
            v["originalTitle"] = json!(o);
        }
        // Review scores: all sources on the released movie, a junk shape on the foreign one,
        // none on the others.
        match key {
            "rel0001" => {
                v["Rating"] = json!([
                    { "image": "imdb://image.rating", "type": "audience", "value": 7.8 },
                    { "image": "rottentomatoes://image.rating.ripe", "type": "critic", "value": 9.6 },
                    { "image": "rottentomatoes://image.rating.upright", "type": "audience", "value": 8.7 },
                    { "image": "themoviedb://image.rating", "type": "audience", "value": 7.379 }
                ])
            }
            "for0001" => v["Rating"] = json!("not a list"),
            _ => {}
        }
        v
    };
    vec![
        movie(
            "rel0001",
            "tt9100001",
            Some(PLEX_RELEASED),
            "Plex Released Movie",
            None,
            "2024-05-01",
            "United States of America",
        ),
        movie(
            "fut0001",
            "tt9100002",
            Some(PLEX_UNRELEASED),
            "Plex Future Movie",
            None,
            "2099-01-01",
            "United Kingdom",
        ),
        movie(
            "for0001",
            "tt9100003",
            Some(PLEX_FOREIGN),
            "Plex Foreign Movie",
            Some("Le Film Etranger"),
            "2001-04-25",
            "France",
        ),
        movie(
            "nog0001",
            "tt9100004",
            None,
            "Plex Unmatched Movie",
            None,
            "2020-02-02",
            "Canada",
        ),
    ]
    .into_iter()
    // Eight more, found only by the query "crowd" (the slow-lookup tests).
    .chain((1..=8).map(|n| {
        movie(
            &format!("crw000{n}"),
            &format!("tt930000{n}"),
            Some(920_000 + n),
            &format!("Crowd Film {n}"),
            None,
            "2024-06-01",
            "Canada",
        )
    }))
    .collect()
}

/// Plex shows (matched by `type=2` and a `tvdb://` guid): Slow Horses (the library's) with every
/// score, show 5001 with only the Rotten Tomatoes pair, both low, and an IMDb-only show.
fn plex_show_fixtures() -> Vec<Value> {
    vec![
        json!({
            "ratingKey": "shw0001", "type": "show", "title": "Slow Horses",
            "Guid": [{ "id": "tvdb://372264" }],
            "Rating": [
                { "image": "imdb://image.rating", "type": "audience", "value": 8.1 },
                { "image": "rottentomatoes://image.rating.ripe", "type": "critic", "value": 9.6 },
                { "image": "rottentomatoes://image.rating.upright", "type": "audience", "value": 8.7 }
            ],
        }),
        json!({
            "ratingKey": "shw0003", "type": "show", "title": "Imdb Only Show",
            "Guid": [{ "id": "imdb://tt9200001" }],
            "Rating": [{ "image": "imdb://image.rating", "type": "audience", "value": 6.4 }],
        }),
        json!({
            "ratingKey": "shw0002", "type": "show", "title": "Low Weight",
            "Guid": [{ "id": "tvdb://5001" }],
            "Rating": [
                { "image": "rottentomatoes://image.rating.rotten", "type": "critic", "value": 3.1 },
                { "image": "rottentomatoes://image.rating.spilled", "type": "audience", "value": 4.0 }
            ],
        }),
    ]
}

/// Records the request; false when Arr's Plex headers are missing or wrong.
fn plex_meta_seen(m: &Mock, headers: &HeaderMap, uri: &Uri) -> bool {
    let header = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    let good = header("x-plex-token") == Some(PLEX_TOKEN)
        && header("x-plex-product") == Some("Arr")
        && header("x-plex-client-identifier").is_some_and(|c| !c.is_empty())
        && header("accept") == Some("application/json");
    let mut s = m.lock().unwrap();
    s.plex_meta_log.push((uri.to_string(), good));
    good && !s.plex_meta_fail
}

fn plex_denied(m: &Mock) -> Response {
    if m.lock().unwrap().plex_meta_fail {
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

async fn plex_search(
    State(m): State<Mock>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !plex_meta_seen(&m, &headers, &uri) {
        return plex_denied(&m);
    }
    let query = q.get("query").map(|s| s.to_lowercase()).unwrap_or_default();
    if q.get("searchTypes").map(String::as_str) == Some("people") {
        let hits: Vec<Value> = plex_people()
            .into_iter()
            .filter(|(_, name, _, _)| name.to_lowercase().contains(&query))
            .map(|(id, name, known_for, score)| {
                json!({ "score": score, "Directory": { "type": "person", "title": name, "key": format!("/library/people/{id}"),
                                                      "thumb": format!("http://127.0.0.1/uploads/{id}.jpg"), "knownFor": known_for } })
            })
            .collect();
        return axum::Json(json!({ "MediaContainer": { "SearchResults": [{ "id": "people", "SearchResult": hits }] } }))
            .into_response();
    }
    let hits: Vec<Value> = plex_fixtures()
        .into_iter()
        .filter(|f| {
            f["title"]
                .as_str()
                .is_some_and(|t| t.to_lowercase().contains(&query))
        })
        .map(|f| {
            // Search hits carry no external ids.
            let mut hit = f.clone();
            hit.as_object_mut().unwrap().remove("Guid");
            json!({ "Metadata": hit })
        })
        .collect();
    axum::Json(json!({ "MediaContainer": { "SearchResults": [{ "SearchResult": hits }] } }))
        .into_response()
}

/// People Plex knows: id, name, what they are known for, and the search score.
fn plex_people() -> Vec<(&'static str, &'static str, &'static str, f64)> {
    vec![
        ("dir0001", "Dana Director", "Directing", 0.92),
        ("act0001", "Dana Performer", "Acting", 0.2),
    ]
}

async fn plex_person(
    State(m): State<Mock>,
    headers: HeaderMap,
    uri: Uri,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !plex_meta_seen(&m, &headers, &uri) {
        return plex_denied(&m);
    }
    match plex_people().into_iter().find(|p| p.0 == id) {
        Some((id, name, known_for, _)) => axum::Json(json!({ "MediaContainer": { "Metadata": [
            { "type": "person", "title": name, "key": format!("/library/people/{id}"), "knownFor": known_for, "thumb": format!("http://127.0.0.1/uploads/{id}.jpg") }] } }))
        .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Dana Director's credits, listed the way Plex does (acting first, newest first): a movie
/// twice (kept in the group they are known for), a show Arr has, a movie Plex has no TMDB id
/// for, one Plex cannot find, an unreleased movie, and appearances that are skipped.
async fn plex_credits(
    State(m): State<Mock>,
    headers: HeaderMap,
    uri: Uri,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !plex_meta_seen(&m, &headers, &uri) {
        return plex_denied(&m);
    }
    let credit = |kind: &str, key: &str, title: &str, role: Option<&str>| {
        let mut c = json!({ "order": 1, "Metadata": { "type": kind, "title": title, "year": 2024, "ratingKey": key,
                                                      "key": format!("/library/metadata/{key}"), "originallyAvailableAt": if key == "fut0001" { "2099-01-01" } else { "2024-05-01" } } });
        if let Some(r) = role {
            c["role"] = json!(r);
        }
        c
    };
    let groups = match id.as_str() {
        "dir0001" => json!([
            { "title": "Actor", "type": "actor", "Credit": [
                credit("movie", "fut0001", "Plex Future Movie", Some("Mayor")),
                credit("movie", "rel0001", "Plex Released Movie", Some("Clerk"))] },
            { "title": "Director", "type": "director", "Credit": [
                credit("movie", "rel0001", "Plex Released Movie", None),
                credit("show", "shw0001", "Slow Horses", None),
                credit("movie", "nog0001", "Plex Unmatched Movie", None)] },
            { "title": "Writer", "type": "writer", "Credit": [credit("movie", "zzz9999", "Lost Movie", None)] },
            { "title": "Appearances", "type": "appeared", "Credit": [credit("movie", "for0001", "Plex Foreign Movie", Some("Self"))] },
            { "title": "Additional Credits", "type": "other", "Credit": [credit("movie", "for0001", "Plex Foreign Movie", None)] },
        ]),
        _ => json!([]),
    };
    axum::Json(json!({ "MediaContainer": { "CreditGroup": groups } })).into_response()
}

async fn tvmaze_people_search(Query(q): Query<HashMap<String, String>>) -> Response {
    let needle = q.get("q").cloned().unwrap_or_default().to_lowercase();
    let hits: Vec<Value> = [(7001, "Fargo Fan", 0.9), (7002, "Fargo Other", 0.3)]
        .into_iter()
        .filter(|p| p.1.to_lowercase().contains(&needle))
        .map(|(id, name, score)| json!({ "score": score, "person": { "id": id, "name": name, "image": { "medium": "http://127.0.0.1/uploads/p.jpg" } } }))
        .collect();
    axum::Json(hits).into_response()
}

async fn tvmaze_person(axum::extract::Path(id): axum::extract::Path<u32>) -> Response {
    match id {
        7001 => axum::Json(json!({ "id": 7001, "name": "Fargo Fan", "image": { "medium": "http://127.0.0.1/uploads/p.jpg" } })).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn tvmaze_credits(id: u32, ids: &[u32], job: Option<&str>) -> Response {
    if id != 7001 {
        return StatusCode::NOT_FOUND.into_response();
    }
    let hits: Vec<Value> = ids
        .iter()
        .filter_map(|sid| shows().into_iter().find(|s| s["id"] == *sid))
        .map(|show| {
            let mut c = json!({ "_embedded": { "show": show } });
            if let Some(j) = job {
                c["type"] = json!(j);
            }
            c
        })
        .collect();
    axum::Json(hits).into_response()
}

async fn tvmaze_cast_credits(axum::extract::Path(id): axum::extract::Path<u32>) -> Response {
    tvmaze_credits(id, &[9002, 9001], None)
}

async fn tvmaze_crew_credits(axum::extract::Path(id): axum::extract::Path<u32>) -> Response {
    tvmaze_credits(id, &[9001, 9006], Some("Creator"))
}

async fn plex_matches(
    State(m): State<Mock>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !plex_meta_seen(&m, &headers, &uri) {
        return plex_denied(&m);
    }
    let guid = q.get("guid").cloned().unwrap_or_default();
    let found: Vec<Value> = if q.get("type").map(String::as_str) == Some("2") {
        plex_show_fixtures()
    } else {
        plex_fixtures()
    }
    .into_iter()
    .filter(|f| {
        f["Guid"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["id"] == guid.as_str())
    })
    .collect();
    axum::Json(json!({ "MediaContainer": { "Metadata": found } })).into_response()
}

async fn plex_details(
    State(m): State<Mock>,
    headers: HeaderMap,
    uri: Uri,
    axum::extract::Path(key): axum::extract::Path<String>,
) -> Response {
    if !plex_meta_seen(&m, &headers, &uri) {
        return plex_denied(&m);
    }
    let slow = m
        .lock()
        .unwrap()
        .plex_slow_keys
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, d)| *d);
    if let Some(d) = slow {
        tokio::time::sleep(d).await;
    }
    match plex_fixtures()
        .into_iter()
        .chain(plex_show_fixtures())
        .find(|f| f["ratingKey"] == key.as_str())
    {
        Some(f) => axum::Json(json!({ "MediaContainer": { "Metadata": [f] } })).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn plex_offers(
    State(m): State<Mock>,
    headers: HeaderMap,
    uri: Uri,
    axum::extract::Path(key): axum::extract::Path<String>,
) -> Response {
    if !plex_meta_seen(&m, &headers, &uri) {
        return plex_denied(&m);
    }
    let offers = match key.as_str() {
        "rel0001" => vec![
            json!({ "platform": "netflix", "offerType": "subscription" }),
            json!({ "platform": "apple", "offerType": "buy" }),
        ],
        "for0001" => vec![json!({ "platform": "apple", "offerType": "rent" })],
        _ if m.lock().unwrap().plex_extra_offers.contains(&key) => {
            vec![json!({ "platform": "apple", "offerType": "buy" })]
        }
        _ => vec![],
    };
    axum::Json(json!({ "MediaContainer": { "Availability": offers } })).into_response()
}

/// A tiny JPEG (the header bytes are all the app checks).
const TINY_JPEG: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0, 16, b'J', b'F', b'I', b'F', 0, 1, 0xff, 0xd9,
];

async fn plex_transcode(
    State(m): State<Mock>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let enabled = m.lock().unwrap().plex_transcode;
    if !enabled {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let token_ok = headers
        .get("x-plex-token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t == PLEX_TOKEN);
    m.lock()
        .unwrap()
        .plex_transcode_log
        .push((uri.query().unwrap_or("").to_string(), token_ok));
    (
        [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
        TINY_JPEG,
    )
        .into_response()
}

async fn image_host(State(m): State<Mock>, uri: Uri) -> Response {
    m.lock().unwrap().image_log.push(uri.path().to_string());
    ([("content-type", "image/jpeg")], TINY_JPEG).into_response()
}

async fn prowlarr_download(
    State(m): State<Mock>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(PROWLARR_KEY) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let link = q.get("link").cloned().unwrap_or_default();
    let gate = {
        let mut s = m.lock().unwrap();
        s.downloads.push(link.clone());
        s.download_gate.clone()
    };
    if let Some(gate) = gate {
        gate.notified().await;
    }
    let s = m.lock().unwrap();
    if let Some(location) = s.redirects.get(&link) {
        return (StatusCode::FOUND, [("location", location.clone())]).into_response();
    }
    match s.torrents.get(&link) {
        Some(b) => ([("content-type", "application/x-bittorrent")], b.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn prowlarr_feed(
    State(m): State<Mock>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let mut s = m.lock().unwrap();
    let key_ok = headers.get("x-api-key").and_then(|v| v.to_str().ok()) == Some(PROWLARR_KEY)
        && q.get("apikey").map(String::as_str) == Some(PROWLARR_KEY);
    s.feed_log.push(format!(
        "{id} t={} cat={} limit={}",
        q.get("t").cloned().unwrap_or_default(),
        q.get("cat").cloned().unwrap_or_default(),
        q.get("limit").cloned().unwrap_or_default()
    ));
    if !key_ok {
        return (
            StatusCode::OK,
            "<?xml version=\"1.0\"?><error code=\"100\" description=\"Invalid API Key\"/>",
        )
            .into_response();
    }
    if let Some(code) = s.feed_status {
        return StatusCode::from_u16(code).unwrap().into_response();
    }
    match s.feeds.get(&id) {
        Some(x) => ([("content-type", "application/rss+xml")], x.clone()).into_response(),
        None => ([("content-type", "application/rss+xml")], feed_xml(&[])).into_response(),
    }
}

// ------------------------------------------------------------------ native Torznab endpoint

pub const TZ_KEY: &str = "FAKE-TEST-TORZNAB-KEY-0001";

const TZ_CAPS: &str = r#"<?xml version="1.0" encoding="UTF-8"?><caps><server title="Mock"/><limits max="100" default="50"/><searching><search available="yes" supportedParams="q"/><tv-search available="yes" supportedParams="q,season,ep"/><movie-search available="yes" supportedParams="q"/></searching><categories><category id="2000" name="Movies"/><category id="5000" name="TV"><subcat id="5040" name="TV/HD"/></category></categories></caps>"#;

/// A Prowlarr-style release as a Torznab `<item>` of this endpoint: the download link is the
/// endpoint's own `/tz/dl/<link>` (what Prowlarr's `link` parameter named), the magnet and
/// the other attributes as given.
fn torznab_item(r: &Value, host: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('"', "&quot;")
    };
    let link = r["downloadUrl"].as_str().and_then(|u| {
        reqwest::Url::parse(u).ok().and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "link")
                .map(|(_, v)| format!("http://{host}/tz/dl/{v}"))
        })
    });
    let date = r["publishDate"]
        .as_str()
        .and_then(|d| {
            time::OffsetDateTime::parse(d, &time::format_description::well_known::Rfc3339).ok()
        })
        .and_then(|d| {
            d.format(&time::format_description::well_known::Rfc2822)
                .ok()
        })
        .unwrap_or_else(|| "Mon, 26 Oct 2026 08:00:00 +0000".into());
    let size = r["size"].as_i64().unwrap_or(0);
    let seeders_known = r["seeders"].as_i64();
    let seeders = seeders_known.unwrap_or(0);
    let leechers = r["leechers"].as_i64().unwrap_or(0);
    let cats: String = r["categories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_i64())
        .map(|c| format!("<torznab:attr name=\"category\" value=\"{c}\" />"))
        .collect();
    format!(
        "<item><title>{}</title><guid isPermaLink=\"false\">{}</guid><prowlarrindexer id=\"{}\">{}</prowlarrindexer>{}<pubDate>{date}</pubDate><size>{size}</size>{}{cats}{}{}{}{}{}</item>\n",
        esc(r["title"].as_str().unwrap_or("")),
        esc(r["guid"].as_str().unwrap_or("")),
        r["indexerId"].as_i64().unwrap_or(1),
        esc(r["indexer"].as_str().unwrap_or("The Pirate Bay")),
        link.as_ref()
            .map(|l| format!("<link>{}</link>", esc(l)))
            .unwrap_or_default(),
        link.as_ref()
            .map(|l| format!(
                "<enclosure url=\"{}\" length=\"{size}\" type=\"application/x-bittorrent\" />",
                esc(l)
            ))
            .unwrap_or_default(),
        seeders_known
            .map(|n| format!("<torznab:attr name=\"seeders\" value=\"{n}\" />"))
            .unwrap_or_default(),
        seeders_known
            .map(|_| format!(
                "<torznab:attr name=\"peers\" value=\"{}\" />",
                seeders + leechers
            ))
            .unwrap_or_default(),
        r["minimumRatio"]
            .as_f64()
            .map(|n| format!("<torznab:attr name=\"minimumratio\" value=\"{n}\" />"))
            .unwrap_or_default(),
        r["infoHash"]
            .as_str()
            .map(|h| format!("<torznab:attr name=\"infohash\" value=\"{h}\" />"))
            .unwrap_or_default(),
        r["magnetUrl"]
            .as_str()
            .map(|m| format!("<torznab:attr name=\"magneturl\" value=\"{}\" />", esc(m)))
            .unwrap_or_default(),
    )
}

fn torznab_rss(items: &str) -> Response {
    (
        [("content-type", "application/rss+xml")],
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rss version=\"2.0\" xmlns:atom=\"http://www.w3.org/2005/Atom\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\n<channel><title>Mock</title>\n{items}</channel></rss>"
        ),
    )
        .into_response()
}

/// The native Torznab endpoint (`/tz/api`): `t=caps`, `t=search&q=` answered from
/// `releases[q]` (the same data the Prowlarr mock serves), and `t=search` without a query
/// (RSS) answered from `feeds["1"]`. The modes and faults of the Prowlarr mock apply.
async fn tz_api(
    State(m): State<Mock>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if q.get("apikey").map(String::as_str) != Some(TZ_KEY) {
        return (
            [("content-type", "application/rss+xml")],
            "<?xml version=\"1.0\"?><error code=\"100\" description=\"Incorrect user credentials\"/>",
        )
            .into_response();
    }
    if q.get("t").map(String::as_str) == Some("caps") {
        return ([("content-type", "application/rss+xml")], TZ_CAPS).into_response();
    }
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let query = q.get("q").cloned().unwrap_or_default();
    let offset: usize = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit: usize = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(100);
    if query.is_empty() {
        // RSS.
        let mut s = m.lock().unwrap();
        s.feed_log.push(format!(
            "1 t=search cat={} limit={}",
            q.get("cat").cloned().unwrap_or_default(),
            q.get("limit").cloned().unwrap_or_default()
        ));
        if let Some(code) = s.feed_status {
            return StatusCode::from_u16(code).unwrap().into_response();
        }
        return match s.feeds.get("1") {
            Some(x) => ([("content-type", "application/rss+xml")], x.clone()).into_response(),
            None => ([("content-type", "application/rss+xml")], feed_xml(&[])).into_response(),
        };
    }
    let (mode, releases) = {
        let mut s = m.lock().unwrap();
        s.log.push(uri.query().unwrap_or("").to_string());
        if s.failing_queries.contains(&query) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let delay = s
            .slow_queries
            .iter()
            .find(|(q, _)| *q == query)
            .map(|(_, d)| *d);
        (
            match delay {
                Some(d) => Mode::Delay(d),
                None => s.mode.clone(),
            },
            s.releases.get(&query).cloned().unwrap_or_default(),
        )
    };
    let held = m
        .lock()
        .unwrap()
        .held_queries
        .iter()
        .find(|(q, _)| *q == query)
        .map(|(_, n)| n.clone());
    if let Some(n) = held {
        n.notified().await;
    }
    match mode {
        Mode::Status(code) => return StatusCode::from_u16(code).unwrap().into_response(),
        Mode::Delay(d) => tokio::time::sleep(d).await,
        Mode::Malformed => {
            return (
                StatusCode::OK,
                [("content-type", "application/rss+xml")],
                "<rss><channel><item><title>",
            )
                .into_response();
        }
        Mode::Huge => {
            return torznab_rss(&"<item><title>x</title></item>".repeat(300_000));
        }
        Mode::FailAfterFirstPage(code) if offset > 0 => {
            return StatusCode::from_u16(code).unwrap().into_response();
        }
        _ => {}
    }
    let items: String = releases
        .iter()
        .skip(offset)
        .take(limit)
        .map(|r| torznab_item(r, &host))
        .collect();
    torznab_rss(&items)
}

async fn tz_download(
    State(m): State<Mock>,
    axum::extract::Path(link): axum::extract::Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if q.get("apikey").map(String::as_str) != Some(TZ_KEY) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let gate = {
        let mut s = m.lock().unwrap();
        s.downloads.push(link.clone());
        s.download_gate.clone()
    };
    if let Some(gate) = gate {
        gate.notified().await;
    }
    let s = m.lock().unwrap();
    if let Some(location) = s.redirects.get(&link) {
        return (StatusCode::FOUND, [("location", location.clone())]).into_response();
    }
    match s.torrents.get(&link) {
        Some(b) => ([("content-type", "application/x-bittorrent")], b.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn plex_sections_list(State(m): State<Mock>, headers: HeaderMap) -> Response {
    let ok = headers.get("x-plex-token").and_then(|v| v.to_str().ok()) == Some(PLEX_TOKEN);
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let dirs = m.lock().unwrap().plex_sections.clone();
    Json(json!({ "MediaContainer": { "Directory": dirs } })).into_response()
}

/// `POST library/sections?name=..&type=..&agent=..&scanner=..&language=..&location=..`: the
/// query is logged and the section appears in the list with the location it was given.
async fn plex_create(
    State(m): State<Mock>,
    headers: HeaderMap,
    axum::extract::RawQuery(q): axum::extract::RawQuery,
) -> Response {
    let ok = headers.get("x-plex-token").and_then(|v| v.to_str().ok()) == Some(PLEX_TOKEN);
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let q = q.unwrap_or_default();
    let mut g = m.lock().unwrap();
    g.plex_created.push(q.clone());
    if g.plex_create_fail {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let pairs: HashMap<String, String> = url::form_urlencoded::parse(q.as_bytes())
        .into_owned()
        .collect();
    let key = 10 + g.plex_sections.len();
    g.plex_sections.push(json!({
        "key": key.to_string(), "title": pairs.get("name"), "type": pairs.get("type"),
        "agent": pairs.get("agent"),
        "Location": [{ "path": pairs.get("location") }]
    }));
    StatusCode::OK.into_response()
}

async fn plex_identity(State(m): State<Mock>) -> Response {
    let id = m.lock().unwrap().plex_machine.clone();
    Json(json!({ "MediaContainer": { "machineIdentifier": id } })).into_response()
}

/// `GET services/browse/<base64 path>?includeFiles=1`: lists the local folder the path stands
/// for, folders under `Path` and files under `File`; a folder Plex cannot see is a 404.
async fn plex_browse(
    State(m): State<Mock>,
    headers: HeaderMap,
    axum::extract::Path(b64): axum::extract::Path<String>,
    axum::extract::RawQuery(q): axum::extract::RawQuery,
) -> Response {
    use base64::Engine;
    if headers.get("x-plex-token").and_then(|v| v.to_str().ok()) != Some(PLEX_TOKEN) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let path = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    let mut g = m.lock().unwrap();
    g.plex_browsed.push((path.clone(), q.unwrap_or_default()));
    if let Some(v) = g.plex_browse_fixed.clone() {
        return Json(v).into_response();
    }
    let Some((plex_dir, local)) = g
        .plex_visible
        .iter()
        .find(|(p, _)| path == *p || path.starts_with(&format!("{p}/")))
        .cloned()
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let local = local.join(
        path.strip_prefix(&plex_dir)
            .unwrap_or("")
            .trim_start_matches('/'),
    );
    let (mut dirs, mut files) = (vec![], vec![]);
    for e in std::fs::read_dir(&local).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let p = format!("{}/{name}", path.trim_end_matches('/'));
        let entry = json!({ "path": p, "title": name });
        if e.path().is_dir() {
            dirs.push(entry);
        } else {
            files.push(entry);
        }
    }
    Json(json!({ "MediaContainer": { "Path": dirs, "File": files } })).into_response()
}

async fn plex_refresh(
    State(m): State<Mock>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::RawQuery(q): axum::extract::RawQuery,
) -> Response {
    let ok = headers.get("x-plex-token").and_then(|v| v.to_str().ok()) == Some(PLEX_TOKEN);
    m.lock()
        .unwrap()
        .plex_scans
        .push(format!("{id}?{}", q.unwrap_or_default()));
    m.lock().unwrap().plex.push((id, ok));
    if ok {
        StatusCode::OK.into_response()
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

/// A Torznab RSS document with `(title, download url, size, seeders, infohash, categories, pubDate)` items.
pub fn feed_xml(items: &[FeedItem]) -> String {
    let mut x = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rss version=\"2.0\" xmlns:atom=\"http://www.w3.org/2005/Atom\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\n<channel><atom:link rel=\"self\" type=\"application/rss+xml\" href=\"http://example/\" /><title>Mock</title>\n",
    );
    for i in items {
        let esc = |s: &str| {
            s.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('"', "&quot;")
        };
        x.push_str(&format!(
            "<item><title>{}</title><guid isPermaLink=\"false\">{}</guid><prowlarrindexer id=\"1\">The Pirate Bay</prowlarrindexer><description>&lt;img src=\"http://evil.example/x.png\"&gt;</description><link>{}</link><comments>https://tracker.example/details/1</comments><pubDate>{}</pubDate><size>{}</size>{}<enclosure url=\"{}\" length=\"{}\" type=\"application/x-bittorrent\" /><torznab:attr name=\"seeders\" value=\"{}\" /><torznab:attr name=\"peers\" value=\"{}\" />{}{}</item>\n",
            esc(&i.title), esc(&i.guid), esc(&i.url), i.pub_date, i.size,
            i.categories.iter().map(|c| format!("<category>{c}</category>")).collect::<String>(),
            esc(&i.url), i.size, i.seeders, i.seeders + 2,
            i.categories.iter().map(|c| format!("<torznab:attr name=\"category\" value=\"{c}\" />")).collect::<String>(),
            i.info_hash.as_ref().map(|h| format!("<torznab:attr name=\"infohash\" value=\"{h}\" />")).unwrap_or_default(),
        ));
    }
    x.push_str("</channel></rss>");
    x
}

#[derive(Clone, Debug)]
pub struct FeedItem {
    pub title: String,
    pub guid: String,
    pub url: String,
    pub size: i64,
    pub seeders: i64,
    pub info_hash: Option<String>,
    pub categories: Vec<u32>,
    pub pub_date: String,
}

pub const PLEX_TOKEN: &str = "FAKE-TEST-PLEX-TOKEN-0001";

pub async fn start_mock() -> (SocketAddr, Mock) {
    let (boards, team_lists) = espn_fixtures();
    let state: Mock = Arc::new(Mutex::new(MockState {
        mode: Mode::Normal,
        releases: HashMap::new(),
        log: vec![],
        header_keys: vec![],
        failing_queries: vec![],
        slow_queries: vec![],
        held_queries: vec![],
        torrents: HashMap::new(),
        redirects: HashMap::new(),
        downloads: vec![],
        feeds: HashMap::new(),
        feed_status: None,
        feed_log: vec![],
        plex: vec![],
        plex_sections: vec![],
        plex_created: vec![],
        plex_scans: vec![],
        plex_create_fail: false,
        plex_machine: "machine-A".into(),
        plex_visible: vec![],
        plex_browsed: vec![],
        plex_browse_fixed: None,
        tvmaze_extra: HashMap::new(),
        tmdb_movies: HashMap::new(),
        tmdb_failing: vec![],
        tmdb_held: None,
        schedule: vec![],
        schedule_dates: vec![],
        schedule_fail: false,
        download_gate: None,
        image_log: vec![],
        plex_transcode: false,
        plex_transcode_log: vec![],
        tvmaze_images: HashMap::new(),
        plex_meta_fail: false,
        plex_meta_log: vec![],
        plex_slow_keys: vec![],
        tvmaze_show_delay: None,
        plex_extra_offers: vec![],
        slow_horses_s2: false,
        espn_events: boards,
        espn_teams: team_lists,
        espn_log: vec![],
        espn_fail: None,
        espn_delay: None,
        espn_shift: true,
        espn_garbage: vec![],
        espn_garbage_body: "this is not json".into(),
    }));
    let app = Router::new()
        .route("/prowlarr/api/v1/search", get(prowlarr_search))
        .route("/tvmaze/lookup/shows", get(tvmaze_lookup))
        .route("/tvmaze/shows/{id}", get(tvmaze_show_by_id))
        .route("/tvmaze/shows/{id}/episodes", get(tvmaze_episodes))
        .route("/tvmaze/search/shows", get(tvmaze_search))
        .route("/tvmaze/schedule/web", get(tvmaze_schedule))
        .route("/tmdb/3/search/movie", get(tmdb_search))
        .route("/tmdb/3/movie/{id}", get(tmdb_details))
        .route("/plexmeta/library/search", get(plex_search))
        .route("/plexmeta/library/people/{id}", get(plex_person))
        .route("/plexmeta/library/people/{id}/credits", get(plex_credits))
        .route("/tvmaze/search/people", get(tvmaze_people_search))
        .route("/tvmaze/people/{id}", get(tvmaze_person))
        .route("/tvmaze/people/{id}/castcredits", get(tvmaze_cast_credits))
        .route("/tvmaze/people/{id}/crewcredits", get(tvmaze_crew_credits))
        .route("/plexmeta/library/metadata/matches", get(plex_matches))
        .route("/plexmeta/library/metadata/{key}", get(plex_details))
        .route(
            "/plexmeta/library/metadata/{key}/availabilities",
            get(plex_offers),
        )
        .route("/t/p/w342/{file}", get(image_host))
        .route("/uploads/{file}", get(image_host))
        .route("/prowlarr/{id}/download", get(prowlarr_download))
        .route("/prowlarr/{id}/api", get(prowlarr_feed))
        .route("/espn/{sport}/{league}/scoreboard", get(espn_scoreboard))
        .route("/espn/{sport}/{league}/teams", get(espn_teams))
        .route("/tz/api", get(tz_api))
        .route("/tz/dl/{link}", get(tz_download))
        .route(
            "/plex/library/sections/{id}/refresh",
            axum::routing::post(plex_refresh),
        )
        .route(
            "/plex/library/sections",
            get(plex_sections_list).post(plex_create),
        )
        .route("/plex/identity", get(plex_identity))
        .route("/plex/services/browse/{b64}", get(plex_browse))
        .without_v07_checks()
        .route("/plex/photo/:/transcode", get(plex_transcode))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, state)
}

/// Config, secrets and managed settings (written offline, as `arr setup` does) for a server
/// with `[prowlarr]` search against the mock, then `extra_config` (whole sections, including
/// the download client). For the real-client sandbox, which starts its own server.
pub fn write_prowlarr_state(
    dir: &Path,
    extra_config: &str,
    mock: SocketAddr,
    categories: (&'static str, &'static str),
) {
    fsutil::ensure_private_dir(dir).unwrap();
    fsutil::ensure_private_dir(&dir.join("secrets")).unwrap();
    for (name, value) in [("api_token", TOKEN), ("prowlarr_api_key", PROWLARR_KEY)] {
        let p = dir.join("secrets").join(name);
        if !p.exists() {
            fsutil::write_new_private_file(&p, value.as_bytes()).unwrap();
        }
    }
    // Sport is off unless a test asks for it: a config without `[sports]` means the real source.
    let sports_off = if extra_config.contains("[sports]") {
        ""
    } else {
        "[sports]\nenabled = false\n"
    };
    let cfg = format!(
        "[server]\napi_token_file = \"secrets/api_token\"\nrequest_timeout_secs = 30\nmax_body_bytes = 4096\n\
         [prowlarr]\nbase_url = \"http://{mock}/prowlarr\"\napi_key_file = \"secrets/prowlarr_api_key\"\ntimeout_secs = 2\npage_size = 100\nmax_pages = 2\nmax_response_bytes = 1048576\n\
         [migration]\nmode = \"coexistence\"\n{sports_off}{extra_config}"
    );
    let cfg_path = dir.join("config.toml");
    let _ = std::fs::remove_file(&cfg_path);
    fsutil::write_new_private_file(&cfg_path, cfg.as_bytes()).unwrap();
    let rt = load_local(&cfg_path);
    let doc: arr::setup::SetupDoc = serde_json::from_value(setup_document(&ExecOptions {
        stack: Stack::Legacy,
        categories: Some(categories),
        ..Default::default()
    }))
    .unwrap();
    let prepared =
        arr::setup::prepare(&doc, &rt, time::OffsetDateTime::now_utc()).expect("managed setup");
    arr::import::write_and_activate(
        dir,
        arr::setup::SOURCE_FILE,
        &prepared.source,
        &prepared.normalized,
    )
    .unwrap();
}

/// Fails loudly if a test's config would let the worker or a sport route reach a real sport source:
/// sport is either off or pointed at a loopback fake. Every harness that builds an `AppState` (or
/// starts `arr serve`) from a config it wrote calls this, so a config without a `[sports]` section
/// (which means ESPN's real address) can never run unnoticed.
pub fn assert_sport_is_local(cfg: &config::RuntimeConfig) {
    if let Some(s) = &cfg.sports {
        let host = s.base_url.host_str().unwrap_or("");
        assert!(
            matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1"),
            "this test's config would contact the real sport source ({}): add `[sports] enabled = false` or point base_url at the fake",
            s.base_url
        );
    }
}

/// `config::load` for a test's own config, checked with `assert_sport_is_local`.
pub fn load_local(path: &Path) -> config::RuntimeConfig {
    let cfg = config::load(path).unwrap();
    assert_sport_is_local(&cfg);
    cfg
}

fn build_client(redirects: reqwest::redirect::Policy) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(redirects)
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
}

/// The HTTP client of a test program's requests to the servers it starts: one for all its
/// tests, as building one reads every CA certificate (15 ms of CPU). It keeps no connection:
/// each test has its own runtime, and a restarted server listens on the same port.
pub fn http_client() -> reqwest::Client {
    static SHARED: OnceLock<reqwest::Client> = OnceLock::new();
    SHARED
        .get_or_init(|| build_client(reqwest::redirect::Policy::default()))
        .clone()
}

/// As `http_client`, but gives a redirect back instead of following it.
pub fn http_client_no_redirects() -> reqwest::Client {
    static SHARED: OnceLock<reqwest::Client> = OnceLock::new();
    SHARED
        .get_or_init(|| build_client(reqwest::redirect::Policy::none()))
        .clone()
}

/// Starts the API in-process on a loopback port against `dir` (already populated).
pub async fn serve_dir(dir: &Path) -> String {
    let cfg = load_local(&dir.join("config.toml"));
    let state = Arc::new(api::AppState::new(cfg).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });
    format!("http://{addr}")
}

pub fn assert_no_leaks(body: &str) {
    for secret in [
        FAKE_APIKEY,
        FAKE_PASSWORD,
        FAKE_USER,
        FAKE_COOKIE,
        FAKE_PASSKEY,
        PROWLARR_KEY,
        "magnet:",
        "downloadUrl",
        "infoHash",
        "btih",
        "/download?",
    ] {
        assert!(
            !body.contains(secret),
            "response leaked {secret:?}: {}",
            &body[..body.len().min(400)]
        );
    }
}

// ------------------------------------------------------------------ execution harness

pub const QB_API_4_3_9: &str = "2.8.2";
pub const QB_API_5_0: &str = "2.11.2";

/// Real playable media of `seconds` (ffmpeg testsrc, MPEG-4 in Matroska).
pub fn mkv(seconds: u32) -> Vec<u8> {
    mkv_sized(seconds, 1920, 1080)
}

/// Real playable media of a given size (1 fps).
pub fn mkv_sized(seconds: u32, width: u32, height: u32) -> Vec<u8> {
    let args = arr::fixture::video_args(seconds, width, height);
    clip(args, |ffmpeg, out| {
        arr::fixture::generate_video(ffmpeg, out, seconds, width, height)
            .expect("these tests need /usr/bin/ffmpeg and /usr/bin/ffprobe (Debian package ffmpeg)")
    })
}

/// What `make` has ffmpeg write with `args`: made once, then kept in memory and, for the other
/// test programs and later runs, in `target/tmp/clips`.
fn clip(args: Vec<String>, make: impl FnOnce(&Path, &Path) -> Vec<u8>) -> Vec<u8> {
    type Clips = HashMap<Vec<String>, Arc<OnceLock<Vec<u8>>>>;
    static CLIPS: OnceLock<Mutex<Clips>> = OnceLock::new();
    let clips = CLIPS.get_or_init(Default::default);
    let clip = clips
        .lock()
        .unwrap()
        .entry(args.clone())
        .or_default()
        .clone();
    clip.get_or_init(|| {
        let ffmpeg = ff("ffmpeg");
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("clips");
        kept_clip(&dir, &clip_name(&ffmpeg, &args), || {
            let tmp = tempfile::tempdir().unwrap();
            make(&ffmpeg, &tmp.path().join("clip"))
        })
    })
    .clone()
}

/// A name for what this ffmpeg makes with `args`. Its size and time stand for its version:
/// asking it would be another start.
pub fn clip_name(ffmpeg: &Path, args: &[String]) -> String {
    let m = std::fs::metadata(ffmpeg).ok();
    let build = m.map(|m| (m.len(), m.modified().ok()));
    hex::encode(Sha256::digest(format!("{ffmpeg:?} {build:?} {args:?}")))
}

/// The clip `name` of the folder `dir`, made and put there if it is missing or broken. A file
/// starts with the SHA-256 of the clip after it. The folder only saves work: when it can't be
/// used, the clip is made.
pub fn kept_clip(dir: &Path, name: &str, make: impl FnOnce() -> Vec<u8>) -> Vec<u8> {
    let file = dir.join(name);
    let kept = || {
        let bytes = std::fs::read(&file).ok()?;
        let (sum, clip) = bytes.split_at_checked(32)?;
        (Sha256::digest(clip)[..] == *sum).then(|| clip.to_vec())
    };
    if let Some(clip) = kept() {
        return clip;
    }
    let _ = std::fs::create_dir_all(dir);
    // Held until this returns, so programs that run at the same time make a clip once.
    let lock = std::fs::File::create(dir.join(format!("{name}.lock")));
    let _ = lock.as_ref().map(std::fs::File::lock);
    if let Some(clip) = kept() {
        return clip;
    }
    let clip = make();
    if let Ok(mut new) = tempfile::NamedTempFile::new_in(dir)
        && new.write_all(&Sha256::digest(&clip)).is_ok()
        && new.write_all(&clip).is_ok()
    {
        let _ = new.persist(&file);
    }
    clip
}

/// ffmpeg or ffprobe: Debian's on Unix; on Windows, the first on the PATH (CI puts FFmpeg's
/// real bin folder there).
pub fn ff(tool: &str) -> PathBuf {
    if cfg!(unix) {
        return PathBuf::from(format!("/usr/bin/{tool}"));
    }
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join(format!("{tool}.exe")))
                .find(|f| f.is_file())
        })
        .unwrap_or_else(|| PathBuf::from(format!("{tool}.exe")))
}

/// An audio-only Matroska file (no video stream).
pub fn audio_only() -> Vec<u8> {
    let args = "-v error -y -f lavfi -i sine=duration=2 -c:a pcm_s16le -f matroska";
    let args: Vec<String> = args.split(' ').map(String::from).collect();
    clip(args.clone(), |ffmpeg, out| {
        let status = std::process::Command::new(ffmpeg)
            .args(&args)
            .arg(out)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::read(out).unwrap()
    })
}

/// Which stack `start_exec` builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stack {
    /// The real default stack: managed setup (an empty catalog plus the titles the test adds),
    /// a native Torznab indexer, the in-memory download client standing in for the embedded
    /// engine, `[migration] mode = "coexistence"`, and the Plex/TVmaze/TMDB mocks.
    Managed,
    /// LEGACY ONLY. The managed setup and library of `Managed`, but with `[prowlarr]` search
    /// (indexer id 1) and the qBittorrent mock as the download client (categories `radarr` /
    /// `tv-sonarr`). Kept for the suites that test those two integrations (links, execution,
    /// sandbox) until they are deleted; nothing new belongs here.
    Legacy,
}

pub struct ExecOptions {
    pub stack: Stack,
    pub sample_detection: bool,
    /// Extra keys for the `[plex]` section (`sport_path = ..`).
    pub plex_extra: String,
    /// Extra keys for the `[library]` section (`ffprobe = ..`).
    pub library_extra: String,
    pub cleanup: bool,
    pub tvmaze: bool,
    /// Configure `[sports]` against the fake ESPN (false: `enabled = false`).
    pub sports: bool,
    /// `[sports] backoff_secs` (0 by default, so a failure never pauses later requests).
    pub sports_backoff_secs: u64,
    /// `[sports] cache_secs` (0 by default, so every read asks the fake again).
    pub sports_cache_secs: u64,
    /// Extra TOML appended (whole sections only).
    pub extra: String,
    /// Configure [tmdb] against the mock (v3 key).
    pub tmdb: bool,
    /// Download categories of the setup's `[download]` (default `um-movies` / `um-tv`; the
    /// legacy stack's are `radarr` / `tv-sonarr`).
    pub categories: Option<(&'static str, &'static str)>,
    /// `[automation] stall_timeout_minutes` (default: the configuration's default).
    pub stall_timeout_minutes: Option<u64>,
    /// `[automation] request_retry_minutes` (default: the configuration's default).
    pub request_retry_minutes: Option<u64>,
    /// Managed: add the standard titles (see `seed_library`) before the test starts.
    pub library: bool,
    /// Managed: configure `[plex]` against the mock (the default stack has it).
    pub plex: bool,
    /// Managed: execution enabled (the embedded engine's stand-in, the worker's writes).
    /// False is the shadow-mode stack: planning only, no download client.
    pub execution: bool,
    /// Managed: configure the native Torznab indexer (false: no search backend at all).
    pub indexer: bool,
    /// Managed: where the Torznab indexer is (default: the mock), its result cache (seconds)
    /// and page size.
    pub indexer_addr: Option<SocketAddr>,
    pub indexer_cache_secs: u64,
    /// Managed: how long the indexer may take to answer (seconds), for tests that hold it.
    pub indexer_timeout_secs: u64,
    /// Managed: how many calls the indexer may get at once.
    pub indexer_concurrency: usize,
    pub page_size: u32,
    /// Managed: run the managed setup (false: a server with nothing set up yet).
    pub setup: bool,
    /// Managed: extra keys for the `[server]` section.
    pub server_extra: String,
    /// Managed: `[[profiles]]` entries for the setup document (replacing the default one).
    pub profiles: String,
    /// Managed: extra keys for the setup document's `[download]`, `[tv]` and `[movies]` tables.
    pub download_extra: String,
    pub tv_extra: String,
    pub movies_extra: String,
    /// LEGACY: qBittorrent WebAPI version of the mock.
    pub api: &'static str,
}

impl Default for ExecOptions {
    fn default() -> Self {
        ExecOptions {
            stack: Stack::Managed,
            sample_detection: false,
            plex_extra: String::new(),
            library_extra: String::new(),
            cleanup: true,
            tvmaze: true,
            sports: true,
            sports_backoff_secs: 0,
            sports_cache_secs: 0,
            extra: String::new(),
            tmdb: false,
            categories: None,
            stall_timeout_minutes: None,
            request_retry_minutes: None,
            library: true,
            plex: true,
            execution: true,
            indexer: true,
            indexer_addr: None,
            indexer_cache_secs: 0,
            indexer_timeout_secs: 2,
            indexer_concurrency: 1,
            page_size: 100,
            setup: true,
            server_extra: String::new(),
            profiles: String::new(),
            download_extra: String::new(),
            tv_extra: String::new(),
            movies_extra: String::new(),
            api: QB_API_4_3_9,
        }
    }
}

impl ExecOptions {
    /// The managed stack in shadow mode: execution off, so plans are never executed.
    pub fn shadow() -> Self {
        ExecOptions {
            execution: false,
            ..Default::default()
        }
    }

    /// The managed stack with no movies or shows added, for tests that read none: each start
    /// saves their five additions.
    pub fn no_library() -> Self {
        ExecOptions {
            library: false,
            ..Default::default()
        }
    }

    /// The legacy stack (Prowlarr search, qBittorrent mock).
    pub fn legacy() -> Self {
        ExecOptions {
            stack: Stack::Legacy,
            ..Default::default()
        }
    }
}

pub struct Exec {
    pub base: String,
    pub client: reqwest::Client,
    pub state: Arc<api::AppState>,
    pub dir: PathBuf,
    pub downloads: PathBuf,
    pub movies: PathBuf,
    pub tv: PathBuf,
    /// LEGACY stack: the qBittorrent mock (an empty, unused state on the managed stack).
    pub qb: qb::Qb,
    pub qb_addr: SocketAddr,
    /// Managed stack: the in-memory download client the application uses (the same state, kept
    /// across `restart`).
    pub fake: arr::client::fake::Handle,
    pub stack: Stack,
    pub mock: Mock,
    pub mock_addr: SocketAddr,
    pub _tmp: tempfile::TempDir,
}

pub const QB_USER_FILE: &str = "secrets/qb_user";

impl Exec {
    pub fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}{path}", self.base))
            .bearer_auth(TOKEN)
    }

    pub fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.base))
            .bearer_auth(TOKEN)
    }

    pub fn patch(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .patch(format!("{}{path}", self.base))
            .bearer_auth(TOKEN)
    }

    pub fn delete(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .delete(format!("{}{path}", self.base))
            .bearer_auth(TOKEN)
    }

    pub async fn json(&self, rb: reqwest::RequestBuilder) -> (u16, Value, String) {
        let r = rb.send().await.unwrap();
        let status = r.status().as_u16();
        let text = r.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::Null),
            text,
        )
    }

    /// One worker pass at `now`.
    pub async fn tick_at(&self, now: time::OffsetDateTime) -> arr::worker::TickReport {
        let report = arr::worker::tick(&self.state, now).await.unwrap();
        // What the worker's queries rely on: a grab stops being active only as it ends.
        let lost: i64 = self
            .state
            .store
            .blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM grabs WHERE active = 0 AND state NOT IN ('imported', 'failed', 'cancelled', 'released')",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(lost, 0, "unfinished grabs that are not active");
        report
    }

    pub async fn tick(&self) -> arr::worker::TickReport {
        self.tick_at(time::OffsetDateTime::now_utc()).await
    }

    /// Simulates a process restart: a new AppState (and server) over the same state dir,
    /// with startup recovery.
    pub async fn restart(&mut self) -> Value {
        let cfg = load_local(&self.dir.join("config.toml"));
        let state = Arc::new(api::AppState::new(cfg).unwrap());
        let recovery = arr::worker::recover(&state, time::OffsetDateTime::now_utc()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let s2 = state.clone();
        tokio::spawn(async move { axum::serve(listener, api::router(s2)).await.unwrap() });
        self.base = format!("http://{addr}");
        self.state = state;
        recovery
    }

    /// Builds a torrent over `files`, registers its data with the qBittorrent mock (written
    /// when the download "completes") and its `.torrent` with the Prowlarr mock. Returns the
    /// info-hash and a search-result JSON pointing at the mock download proxy.
    pub fn publish(
        &self,
        title: &str,
        name: &str,
        files: Vec<(String, Vec<u8>)>,
        claimed_gib: f64,
        magnet: bool,
    ) -> (String, Value) {
        let t = arr::fixture::build_torrent(name, &files);
        match self.stack {
            Stack::Managed => {
                self.fake
                    .lock()
                    .unwrap()
                    .fixtures
                    .insert(t.info_hash.clone(), (t.name.clone(), files));
            }
            Stack::Legacy => {
                self.qb
                    .lock()
                    .unwrap()
                    .fixtures
                    .insert(t.info_hash.clone(), (t.name.clone(), files));
            }
        }
        self.mock
            .lock()
            .unwrap()
            .torrents
            .insert(t.info_hash.clone(), t.torrent.clone());
        let mut r = release(title, claimed_gib, 50);
        r["guid"] = json!(format!("fixture-{}", t.info_hash));
        r["infoHash"] = json!(t.info_hash);
        r["downloadUrl"] = json!(format!(
            "http://{}/prowlarr/1/download?apikey={PROWLARR_KEY}&link={}",
            self.mock_addr, t.info_hash
        ));
        r["magnetUrl"] = if magnet { json!(t.magnet) } else { Value::Null };
        (t.info_hash, r)
    }

    pub fn search_results(&self, query: &str, releases: Vec<Value>) {
        self.mock
            .lock()
            .unwrap()
            .releases
            .insert(query.into(), releases);
    }

    pub fn grab_row(&self, id: &str) -> arr::downloads::Grab {
        let id = id.to_string();
        self.state
            .store
            .blocking(|c| arr::downloads::get(c, &id))
            .unwrap()
            .unwrap()
    }
}

pub async fn start_exec(o: ExecOptions) -> Exec {
    start_managed(o).await
}

// ------------------------------------------------------------------ managed stack

/// The managed setup document of the harness: the default HD profiles, the download
/// categories, and size limits that bound a release's size per minute of runtime the way the
/// legacy snapshot's quality definitions did (so claimed sizes in the suites stay valid).
fn setup_document(o: &ExecOptions) -> Value {
    let (movies, tv) = o.categories.unwrap_or(match o.stack {
        Stack::Managed => ("um-movies", "um-tv"),
        Stack::Legacy => ("radarr", "tv-sonarr"),
    });
    let mut doc = format!(
        "[download]\nmovie_category = \"{movies}\"\ntv_category = \"{tv}\"\n{}\
         [tv]\n{}[movies]\n{}",
        o.download_extra, o.tv_extra, o.movies_extra
    );
    if o.profiles.is_empty() {
        // The legacy snapshot's "HD - 720p/1080p" profiles: no Bluray-1080p; movies want
        // English, unmarked releases are taken as the original language.
        let tiers = "tiers = [[\"hdtv_720p\"], [\"webdl_720p\", \"webrip_720p\"], [\"bluray_720p\"], [\"hdtv_1080p\"], [\"webdl_1080p\", \"webrip_1080p\"]]\n";
        doc.push_str(&format!(
            "[[profiles]]\nid = \"movies-hd\"\nmedia = \"movie\"\n{tiers}language = [\"english\"]\nunmarked = \"assume_original\"\n[[profiles]]\nid = \"tv-hd\"\nmedia = \"series\"\n{tiers}"
        ));
    }
    doc.push_str(&o.profiles);
    if o.indexer {
        doc.push_str("[[indexers]]\nid = 1\nseed_ratio = 2.0\nseed_time_minutes = -1\n");
    }
    for q in [
        "hdtv_720p",
        "webdl_720p",
        "webrip_720p",
        "bluray_720p",
        "hdtv_1080p",
        "webdl_1080p",
        "webrip_1080p",
    ] {
        doc.push_str(&format!(
            "[[size_limits]]\nmedia = \"movie\"\nquality = \"{q}\"\nmin_mib_per_minute = 0.0\nmax_mib_per_minute = 100.0\n"
        ));
    }
    doc.push_str(
        "[[size_limits]]\nmedia = \"movie\"\nquality = \"bluray_1080p\"\nmin_mib_per_minute = 0.0\n",
    );
    for (q, min, max) in [
        ("hdtv_720p", 3.0, 125.0),
        ("webdl_720p", 3.0, 130.0),
        ("webrip_720p", 3.0, 130.0),
        ("bluray_720p", 4.0, 130.0),
        ("hdtv_1080p", 4.0, 125.0),
        ("webdl_1080p", 4.0, 130.0),
        ("webrip_1080p", 4.0, 130.0),
        ("bluray_1080p", 4.0, 155.0),
    ] {
        doc.push_str(&format!(
            "[[size_limits]]\nmedia = \"series\"\nquality = \"{q}\"\nmin_mib_per_minute = {min:?}\nmax_mib_per_minute = {max:?}\n"
        ));
    }
    let table: toml::Table = toml::from_str(&doc).unwrap();
    serde_json::to_value(table).unwrap()
}

/// The harness config for the managed stack (the real default layout: native Torznab
/// indexer, embedded download engine replaced by the in-memory client, coexistence).
#[allow(clippy::too_many_arguments)]
fn managed_config(
    o: &ExecOptions,
    mock: SocketAddr,
    qb_addr: SocketAddr,
    fake_id: &str,
    downloads: &Path,
    movies: &Path,
    tv: &Path,
) -> String {
    let legacy = o.stack == Stack::Legacy;
    let tmdb = if o.tmdb {
        format!(
            "[tmdb]\nenabled = true\nbase_url = \"http://{mock}/tmdb\"\nimage_base_url = \"http://{mock}\"\ncredential_file = \"secrets/tmdb\"\n"
        )
    } else {
        String::new()
    };
    let tvmaze = if o.tvmaze {
        format!(
            "[tvmaze]\nenabled = true\nbase_url = \"http://{mock}/tvmaze\"\nimage_base_url = \"http://{mock}\"\ntimeout_secs = 2\n"
        )
    } else {
        String::new()
    };
    let sports = if o.sports {
        format!(
            "[sports]\nbase_url = \"http://{mock}/espn\"\ntimeout_secs = 2\nmin_interval_ms = 0\nbackoff_secs = {}\ncache_secs = {}\n",
            o.sports_backoff_secs, o.sports_cache_secs
        )
    } else {
        "[sports]\nenabled = false\n".to_string()
    };
    let plex = if o.plex {
        format!(
            "[plex]\nbase_url = \"http://{mock}/plex\"\ntoken_file = \"secrets/plex_token\"\nmovie_section = 1\ntv_section = 2\n{}\
             discover_url = \"http://{mock}/plexmeta\"\nmetadata_url = \"http://{mock}/plexmeta\"\nimage_base_url = \"http://{mock}\"\n",
            o.plex_extra
        )
    } else {
        String::new()
    };
    let indexer = if o.indexer && legacy {
        format!(
            "[prowlarr]\nbase_url = \"http://{mock}/prowlarr\"\napi_key_file = \"secrets/prowlarr_api_key\"\ntimeout_secs = 2\npage_size = 100\nmax_pages = 2\nmax_response_bytes = 1048576\n"
        )
    } else if o.indexer {
        format!(
            "[[indexer]]\nid = 1\nname = \"The Pirate Bay\"\nkind = \"torznab\"\nbase_url = \"http://{}/tz/\"\napi_key_file = \"secrets/tz_key\"\nmin_interval_ms = 0\ncache_ttl_secs = {}\ntimeout_secs = {}\nmax_concurrent = {}\npage_size = {}\nmax_pages = 2\n",
            o.indexer_addr.unwrap_or(mock),
            o.indexer_cache_secs,
            o.indexer_timeout_secs,
            o.indexer_concurrency,
            o.page_size
        )
    } else {
        String::new()
    };
    let execution = if o.execution && legacy {
        format!(
            "[execution]\nenabled = true\ndownload_cleanup = {cleanup}\n\
             [qbittorrent]\nbase_url = \"http://{qb_addr}/\"\nusername_file = '{QB_USER_FILE}'\npassword_file = \"secrets/qb_pass\"\nsave_path = \"/downloads\"\nlocal_path = '{dl}'\ntimeout_secs = 5\n",
            cleanup = o.cleanup,
            dl = downloads.display(),
        )
    } else if o.execution {
        format!(
            "[execution]\nenabled = true\ndownload_cleanup = {cleanup}\n\
             [embedded]\ndownload_dir = '{dl}'\nlisten = \"127.0.0.1:0\"\ntrackers = false\ndht = true\nlocal_discovery = false\n\
             [test_client]\nid = '{fake_id}'\n",
            cleanup = o.cleanup,
            dl = downloads.display(),
        )
    } else {
        String::new()
    };
    format!(
        "[server]\napi_token_file = \"secrets/api_token\"\n{timeout}{server}\
         {indexer}{tvmaze}{tmdb}{sports}{execution}\
         [migration]\nmode = \"coexistence\"\n\
         [library]\nmovies = '{movies}'\ntv = '{tv}'\nsample_detection = {sample}\nprobe_timeout_secs = 30\n{library_extra}\
         [automation]\npoll_seconds = 3600\n{stall}{request_retry}\
         {plex}{extra}",
        timeout = if o.server_extra.contains("request_timeout_secs") {
            ""
        } else {
            "request_timeout_secs = 30\n"
        },
        server = o.server_extra,
        movies = movies.display(),
        tv = tv.display(),
        sample = o.sample_detection,
        library_extra = o.library_extra,
        extra = o.extra,
        stall = o
            .stall_timeout_minutes
            .map(|m| format!("stall_timeout_minutes = {m}\n"))
            .unwrap_or_default(),
        request_retry = o
            .request_retry_minutes
            .map(|m| format!("request_retry_minutes = {m}\n"))
            .unwrap_or_default(),
    )
}

async fn start_managed(o: ExecOptions) -> Exec {
    let (mock_addr, mock) = start_mock().await;
    mock.lock().unwrap().slow_horses_s2 = true;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let dir = root.join("state");
    let downloads = root.join("downloads");
    let movies = root.join("library/movies");
    let tv = root.join("library/tv");
    for d in [&downloads, &movies, &tv] {
        std::fs::create_dir_all(d).unwrap();
    }
    fsutil::ensure_private_dir(&dir).unwrap();
    fsutil::ensure_private_dir(&dir.join("secrets")).unwrap();
    for (name, value) in [
        ("api_token", TOKEN),
        ("tz_key", TZ_KEY),
        ("plex_token", PLEX_TOKEN),
        ("tmdb", TMDB_V3_KEY),
    ] {
        fsutil::write_new_private_file(&dir.join("secrets").join(name), value.as_bytes()).unwrap();
    }
    let fake_id = format!("exec-{}", root.display());
    let (qb_addr, qb) = if o.stack == Stack::Legacy {
        qb::start(o.api, downloads.clone()).await
    } else {
        (
            SocketAddr::from(([127, 0, 0, 1], 0)),
            Arc::new(Mutex::new(qb::QbState::default())),
        )
    };
    for (name, value) in [
        (QB_USER_FILE.trim_start_matches("secrets/"), FAKE_USER),
        ("qb_pass", FAKE_PASSWORD),
        ("prowlarr_api_key", PROWLARR_KEY),
    ] {
        fsutil::write_new_private_file(&dir.join("secrets").join(name), value.as_bytes()).unwrap();
    }
    let cfg_text = managed_config(&o, mock_addr, qb_addr, &fake_id, &downloads, &movies, &tv);
    fsutil::write_new_private_file(&dir.join("config.toml"), cfg_text.as_bytes()).unwrap();
    let cfg = load_local(&dir.join("config.toml"));
    let state = Arc::new(api::AppState::new(cfg).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let s2 = state.clone();
    tokio::spawn(async move { axum::serve(listener, api::router(s2)).await.unwrap() });
    let e = Exec {
        base: format!("http://{addr}"),
        client: http_client(),
        state,
        dir,
        downloads,
        movies,
        tv,
        qb,
        qb_addr,
        fake: arr::client::fake::handle(&fake_id),
        stack: o.stack,
        mock,
        mock_addr,
        _tmp: tmp,
    };
    if !o.setup {
        return e;
    }
    let (s, v, text) = e
        .json(
            e.post("/api/v1/setup")
                .json(&json!({ "document": setup_document(&o) })),
        )
        .await;
    assert_eq!(s, 201, "managed setup: {text}");
    assert_eq!(v["status"], "created", "{v}");
    arr::worker::recover(&e.state, time::OffsetDateTime::now_utc()).unwrap();
    if o.library {
        e.seed_library(o.tvmaze).await;
    }
    e
}

/// A file written under `root` (parents created).
pub fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

impl Exec {
    /// Managed: the in-memory client completes the download of `hash` (writes its data).
    pub fn complete(&self, hash: &str) {
        self.fake.lock().unwrap().complete(hash);
    }

    /// Managed: the client reports a share ratio and seeding time, optionally stopped.
    pub fn seeded(&self, hash: &str, ratio: f64, seeding_secs: i64, stopped: bool) {
        self.fake
            .lock()
            .unwrap()
            .seeded(hash, ratio, seeding_secs, stopped);
    }

    /// Managed: sets the client's download speed (bytes per second) for `hash`.
    pub fn set_speed(&self, hash: &str, bytes_per_sec: i64) {
        self.fake.lock().unwrap().set_speed(hash, bytes_per_sec);
    }

    /// Managed: forces the client's state and progress for `hash`.
    pub fn set_state(&self, hash: &str, state: &str, progress: f64) {
        self.fake.lock().unwrap().set_state(hash, state, progress);
    }

    /// Adds `media_id` through the API without searching (monitored, as a user would).
    pub async fn add(&self, media_id: &str) -> Value {
        add_title(&self.base, &self.client, media_id).await
    }

    /// Adds a movie from operator-supplied metadata (released long ago, no TMDB needed).
    pub async fn add_movie(
        &self,
        tmdb: u32,
        title: &str,
        year: u16,
        runtime: u32,
        language: &str,
        alternates: &[&str],
    ) {
        add_movie_to(
            &self.base,
            &self.client,
            tmdb,
            title,
            year,
            runtime,
            language,
            alternates,
        )
        .await
    }

    /// The managed counterpart of the legacy `snapshot()` (see `seed_standard_library`).
    pub async fn seed_library(&self, tvmaze: bool) {
        seed_standard_library(&self.base, &self.client, &self.movies, &self.tv, tvmaze).await;
        // Nothing the seeding asked is a test's business.
        let mut m = self.mock.lock().unwrap();
        m.log.clear();
        m.plex_meta_log.clear();
        m.schedule_dates.clear();
        m.image_log.clear();
    }
}

async fn post_ok(base: &str, client: &reqwest::Client, path: &str, body: Value) -> Value {
    let r = client
        .post(format!("{base}{path}"))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    assert!(
        status == 200 || status == 201,
        "POST {path}: {status} {text}"
    );
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

/// Adds `media_id` (no search) to the server at `base`.
pub async fn add_title(base: &str, client: &reqwest::Client, media_id: &str) -> Value {
    post_ok(
        base,
        client,
        "/api/v1/library",
        json!({ "media_id": media_id, "search": false }),
    )
    .await
}

/// Adds a movie from operator-supplied metadata (no search).
#[allow(clippy::too_many_arguments)]
pub async fn add_movie_to(
    base: &str,
    client: &reqwest::Client,
    tmdb: u32,
    title: &str,
    year: u16,
    runtime: u32,
    language: &str,
    alternates: &[&str],
) {
    post_ok(
        base,
        client,
        "/api/v1/library",
        json!({
            "media_id": format!("movie:tmdb:{tmdb}"), "search": false,
            "metadata": { "title": title, "year": year, "runtime_minutes": runtime,
                "original_language": language.to_lowercase(), "alternate_titles": alternates,
                "digital_release": format!("{year}-06-01") },
        }),
    )
    .await;
}

/// The managed setup of the harness (`POST /api/v1/setup`), for tests that start their own
/// server over `write_managed_config`.
pub async fn setup_managed(base: &str, client: &reqwest::Client) {
    let v = post_ok(
        base,
        client,
        "/api/v1/setup",
        json!({ "document": setup_document(&ExecOptions::default()) }),
    )
    .await;
    assert_eq!(v["status"], "created", "{v}");
}

/// The managed counterpart of the legacy `snapshot()`: The Matrix (603, missing), The Matrix
/// Reloaded (604, on disk), Amélie (194, French, missing), Slow Horses (TVDB 372264: S01E01
/// and S01E03 on disk) and Fargo (TVDB 269613: S04E01-E03 on disk), all added and monitored.
pub async fn seed_standard_library(
    base: &str,
    client: &reqwest::Client,
    movies: &Path,
    tv: &Path,
    tvmaze: bool,
) {
    put(
        movies,
        "The Matrix Reloaded (2003)/The.Matrix.Reloaded.2003.1080p.WEB-DL.x264-OLD.mkv",
        &mkv(1),
    );
    add_movie_to(base, client, 603, "The Matrix", 1999, 136, "English", &[]).await;
    add_movie_to(
        base,
        client,
        604,
        "The Matrix Reloaded",
        2003,
        138,
        "English",
        &[],
    )
    .await;
    add_movie_to(
        base,
        client,
        194,
        "Amélie",
        2001,
        122,
        "French",
        &[
            "Amelie from Montmartre",
            "Le Fabuleux Destin d'Amélie Poulain",
        ],
    )
    .await;
    if tvmaze {
        for n in [1, 3] {
            put(
                tv,
                &format!("Slow Horses/Season 1/Slow.Horses.S01E0{n}.1080p.WEB-DL.x264-OLD.mkv"),
                &mkv(1),
            );
        }
        for n in 1..=3 {
            put(
                tv,
                &format!("Fargo/Season 4/Fargo.S04E0{n}.1080p.WEB-DL.x264-OLD.mkv"),
                &mkv(1),
            );
        }
        add_title(base, client, "series:tvdb:372264").await;
        add_title(base, client, "series:tvdb:269613").await;
    }
}

/// The settings the managed setup of the harness produces (profiles, size limits, download and
/// indexer policy), for tests that evaluate decisions without a server.
pub fn managed_settings(o: &ExecOptions) -> arr::settings::Settings {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("state");
    let (movies, tv) = (tmp.path().join("movies"), tmp.path().join("tv"));
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::create_dir_all(&tv).unwrap();
    write_managed_config(
        &dir,
        SocketAddr::from(([127, 0, 0, 1], 9)),
        false,
        &format!(
            "[library]\nmovies = '{}'\ntv = '{}'\n[migration]\nmode = \"coexistence\"\n",
            movies.display(),
            tv.display()
        ),
    );
    let cfg = load_local(&dir.join("config.toml"));
    let doc: arr::setup::SetupDoc = serde_json::from_value(setup_document(o)).unwrap();
    arr::setup::normalize(&doc, &cfg).unwrap().0
}

/// Config and secrets of the managed stack for tests that run their own server or engine:
/// `[server]`, the native Torznab `[[indexer]]` (id 1) on the mock, `[tvmaze]` when asked,
/// then `extra` (whole sections). The state is not set up (`setup_managed` does that).
pub fn write_managed_config(dir: &Path, mock: SocketAddr, tvmaze: bool, extra: &str) {
    fsutil::ensure_private_dir(dir).unwrap();
    fsutil::ensure_private_dir(&dir.join("secrets")).unwrap();
    for (name, value) in [("api_token", TOKEN), ("tz_key", TZ_KEY)] {
        let p = dir.join("secrets").join(name);
        if !p.exists() {
            fsutil::write_new_private_file(&p, value.as_bytes()).unwrap();
        }
    }
    let mut cfg = format!(
        "[server]\napi_token_file = \"secrets/api_token\"\nrequest_timeout_secs = 30\n\
         [[indexer]]\nid = 1\nname = \"The Pirate Bay\"\nkind = \"torznab\"\nbase_url = \"http://{mock}/tz/\"\napi_key_file = \"secrets/tz_key\"\nmin_interval_ms = 0\ncache_ttl_secs = 0\ntimeout_secs = 2\npage_size = 100\nmax_pages = 2\n"
    );
    if tvmaze {
        cfg.push_str(&format!(
            "[tvmaze]\nenabled = true\nbase_url = \"http://{mock}/tvmaze\"\nimage_base_url = \"http://{mock}\"\ntimeout_secs = 2\n"
        ));
    }
    // Sport is off unless a test asks for it: a config without `[sports]` means the real source.
    if !extra.contains("[sports]") {
        cfg.push_str("[sports]\nenabled = false\n");
    }
    cfg.push_str(extra);
    let cfg_path = dir.join("config.toml");
    let _ = std::fs::remove_file(&cfg_path);
    fsutil::write_new_private_file(&cfg_path, cfg.as_bytes()).unwrap();
}

/// ffprobe accepts the file (the library copy is real, readable media).
pub async fn playable(path: &Path) -> bool {
    let root = path.parent().unwrap();
    let canonical = arr::probe::validate(path, &[root]).unwrap();
    arr::probe::run(&ff("ffprobe"), &canonical, Duration::from_secs(30))
        .await
        .is_ok()
}

pub fn ino(path: &Path) -> u64 {
    arr::fsutil::file_id(path).unwrap().1
}
