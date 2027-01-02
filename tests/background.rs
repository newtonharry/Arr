//! Background work that goes on by itself: metadata refreshes, retries of searches and requests
//! through an outage, the scheduled scan's guard, and what a season's own flag decides. Time is
//! passed in, so nothing here waits for a clock.

mod common;

use common::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::sync::Notify;

const MINUTE: u64 = 60;
const HOUR: u64 = 3600;

fn after(t: OffsetDateTime, secs: u64) -> OffsetDateTime {
    t + Duration::from_secs(secs)
}

fn set_mode(e: &Exec, mode: Mode) {
    e.mock.lock().unwrap().mode = mode;
}

/// The search texts the indexer was asked for, oldest first.
fn queries(e: &Exec) -> Vec<String> {
    e.mock
        .lock()
        .unwrap()
        .log
        .iter()
        .filter_map(|q| q.split('&').find_map(|p| p.strip_prefix("q=")))
        .map(|q| q.replace('+', " "))
        .collect()
}

fn asked(e: &Exec, query: &str) -> usize {
    queries(e).iter().filter(|q| *q == query).count()
}

async fn command(e: &Exec, name: &str, media_id: Option<&str>) -> String {
    let (s, v, text) = e
        .json(
            e.post("/api/v1/commands")
                .json(&json!({ "name": name, "media_id": media_id })),
        )
        .await;
    assert!(s == 202 || s == 200, "{text}");
    v["id"].as_str().unwrap().to_string()
}

async fn command_state(e: &Exec, id: &str) -> Value {
    let (_, v, _) = e.json(e.get(&format!("/api/v1/commands/{id}"))).await;
    v["command"].clone()
}

// ------------------------------------------------------------------ metadata refresh

async fn with_tmdb() -> Exec {
    start_exec(ExecOptions {
        tmdb: true,
        plex: false,
        library: false,
        ..Default::default()
    })
    .await
}

fn known_movie(e: &Exec, tmdb: u32) {
    e.mock.lock().unwrap().tmdb_movies.insert(
        tmdb.to_string(),
        tmdb_movie_with(tmdb, "Known Movie", 2001, "2001-03-01"),
    );
}

#[tokio::test]
async fn a_refresh_keeps_a_quality_profile_changed_while_it_was_asking() {
    let e = with_tmdb().await;
    e.add_movie(700001, "Known Movie", 2001, 100, "English", &[])
        .await;
    known_movie(&e, 700001);
    let (reached, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    e.mock.lock().unwrap().tmdb_held = Some((reached.clone(), answer.clone()));
    let id: arr::ids::MediaId = "movie:tmdb:700001".parse().unwrap();
    let (st, now) = (e.state.clone(), OffsetDateTime::now_utc());
    let refresh =
        tokio::spawn(async move { arr::worker::refresh_metadata(&st, Some(id), now).await });
    tokio::time::timeout(Duration::from_secs(30), reached.notified())
        .await
        .expect("the refresh asks its provider");
    e.state
        .store
        .with(move |c| arr::library::set_quality_profile(c, id, "picked meanwhile", now))
        .await
        .unwrap();
    answer.notify_one();
    let report = refresh.await.unwrap().unwrap();
    assert!(report["movies"][0].get("error").is_none(), "{report}");
    let index = e.state.index();
    let m = index.movie(700001).unwrap();
    assert_eq!(m.quality_profile.as_deref(), Some("picked meanwhile"));
    assert_eq!(m.digital_release.as_deref(), Some("2001-03-01"));
    assert_eq!(m.runtime_minutes, Some(1), "the refresh itself was stored");
}

/// The titles a refresh report lists as done.
fn refreshed(report: &Value, kind: &str, key: &str) -> Vec<String> {
    report[kind]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r.get("error").is_none())
        .map(|r| r[key].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn titles_without_metadata_do_not_keep_others_from_being_refreshed() {
    let e = with_tmdb().await;
    let now = OffsetDateTime::now_utc();
    // More than one run's worth of titles that no provider knows, all before the known ones.
    e.state
        .store
        .with(move |c| {
            for n in 1..=30u32 {
                let m = arr::library::new_movie(
                    700100 + n,
                    format!("Unknown Movie {n}"),
                    Some(2001),
                    None,
                    None,
                    vec![],
                    None,
                    None,
                    None,
                    None,
                    Default::default(),
                    "test",
                    now,
                );
                arr::library::add_movie(c, &m, true, now)?;
                let s = arr::library::new_series(
                    arr::ids::SeriesKey::Tvdb(300100 + n),
                    format!("Unknown Show {n}"),
                    Some(2001),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    "test",
                    now,
                );
                let none = arr::library::MonitorMode::None;
                arr::library::add_series(c, &s, &[], none, false, now)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    known_movie(&e, 700900);
    e.add_movie(700900, "Known Movie", 2001, 100, "English", &[])
        .await;
    e.add("series:tvdb:372264").await;
    let first = arr::worker::refresh_metadata(&e.state, None, now)
        .await
        .unwrap();
    assert!(refreshed(&first, "movies", "movie").is_empty(), "{first}");
    let second = arr::worker::refresh_metadata(&e.state, None, after(now, 12 * HOUR))
        .await
        .unwrap();
    assert_eq!(
        refreshed(&second, "movies", "movie"),
        ["movie:tmdb:700900"],
        "{second}"
    );
    assert_eq!(
        refreshed(&second, "series", "series"),
        ["series:tvdb:372264"],
        "{second}"
    );
}

#[tokio::test]
async fn a_title_its_provider_always_fails_on_does_not_end_every_refresh() {
    let e = with_tmdb().await;
    for (id, title) in [(700001, "Failing Movie"), (700900, "Known Movie")] {
        e.add_movie(id, title, 2001, 100, "English", &[]).await;
    }
    known_movie(&e, 700900);
    e.mock.lock().unwrap().tmdb_failing = vec!["700001".into()];
    let now = OffsetDateTime::now_utc();
    // A failing provider still ends the run: it is asked once, not once per title.
    let first = arr::worker::refresh_metadata(&e.state, None, now)
        .await
        .unwrap();
    assert_eq!(first["movies"].as_array().unwrap().len(), 1, "{first}");
    let second = arr::worker::refresh_metadata(&e.state, None, after(now, 12 * HOUR))
        .await
        .unwrap();
    assert_eq!(
        refreshed(&second, "movies", "movie"),
        ["movie:tmdb:700900"],
        "{second}"
    );
}

// ------------------------------------------------------------------ explicit requests

async fn request(e: &Exec) -> Value {
    let (_, v, _) = e.json(e.get("/api/v1/requests")).await;
    v["items"][0].clone()
}

fn instant(v: &Value) -> OffsetDateTime {
    OffsetDateTime::parse(
        v.as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap()
}

async fn unfound_request(e: &Exec) {
    let (s, _, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "episode:tvdb:372264:1:6", "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    assert_eq!(request(e).await["attempts"], 1);
}

/// Runs every due retry over `days`, a minute after it is due. Returns the waits in minutes.
async fn waits(e: &Exec, days: u64) -> Vec<i64> {
    let end = after(OffsetDateTime::now_utc(), days * 24 * HOUR);
    let mut out = vec![];
    loop {
        let at = after(instant(&request(e).await["next_attempt_at"]), MINUTE);
        if at > end {
            return out;
        }
        e.tick_at(at).await;
        let next = instant(&request(e).await["next_attempt_at"]);
        assert!(next > at, "still due right after a failed try");
        out.push((next - at).whole_minutes());
    }
}

#[tokio::test]
async fn a_request_whose_search_keeps_failing_waits_longer_each_time() {
    let e = start_exec(ExecOptions::default()).await;
    unfound_request(&e).await;
    // The indexer refuses the key: an error, not an outage.
    set_mode(&e, Mode::Status(401));
    let w = waits(&e, 6).await;
    assert_eq!(w[..4], [120, 240, 480, 960], "{w:?}");
    assert!(w[4..].iter().all(|m| *m == 24 * 60), "at most a day: {w:?}");
    let r = request(&e).await;
    assert_eq!(r["state"], "active", "{r}");
    assert_eq!(r["attempts"].as_i64(), Some(1 + w.len() as i64), "{r}");
    assert!(r["last_result"].as_str().unwrap().contains("401"), "{r}");
}

#[tokio::test]
async fn a_request_waits_longer_the_longer_an_outage_lasts() {
    let e = start_exec(ExecOptions::default()).await;
    unfound_request(&e).await;
    set_mode(&e, Mode::Status(503));
    let w = waits(&e, 3).await;
    assert!(w.windows(2).all(|p| p[0] <= p[1]), "{w:?}");
    assert!((60..=62).contains(&w[0]), "{w:?}");
    assert_eq!(w.last(), Some(&(6 * 60)), "at most six hours: {w:?}");
    // No attempt was counted.
    assert_eq!(request(&e).await["attempts"], 1);
}

#[tokio::test]
async fn a_short_first_retry_still_grows_to_a_day() {
    let e = start_exec(ExecOptions {
        request_retry_minutes: Some(5),
        ..Default::default()
    })
    .await;
    unfound_request(&e).await;
    set_mode(&e, Mode::Status(401));
    let w = waits(&e, 6).await;
    assert_eq!(
        w[..10],
        [10, 20, 40, 80, 160, 320, 640, 1280, 1440, 1440],
        "{w:?}"
    );
}

#[tokio::test]
async fn a_long_first_retry_does_not_outlast_the_longest_wait_for_an_outage() {
    let e = start_exec(ExecOptions {
        request_retry_minutes: Some(24 * 60),
        ..Default::default()
    })
    .await;
    unfound_request(&e).await;
    set_mode(&e, Mode::Status(503));
    let w = waits(&e, 3).await;
    assert!(!w.is_empty() && w.iter().all(|m| *m == 6 * 60), "{w:?}");
}

#[tokio::test]
async fn a_request_stopped_during_its_failing_search_stays_stopped() {
    let e = start_exec(ExecOptions::default()).await;
    unfound_request(&e).await;
    let id: arr::ids::MediaId = "episode:tvdb:372264:1:6".parse().unwrap();
    let now = OffsetDateTime::now_utc();
    e.state
        .store
        .with(move |c| {
            arr::worker::settle_request(c, id, "cancelled", "stopped by a person", now)?;
            arr::worker::request_failed(c, id, "late error", now, Duration::from_secs(HOUR))
        })
        .await
        .unwrap();
    let r = request(&e).await;
    assert_eq!(
        (r["state"].as_str(), r["last_result"].as_str()),
        (Some("cancelled"), Some("stopped by a person"))
    );
}

// ------------------------------------------------------------------ search commands

fn season_two_pack(e: &Exec) {
    let name = "Slow.Horses.S02.1080p.WEB-DL.x264-PACK";
    let files = (1..=6)
        .map(|n| {
            (
                format!("Slow.Horses.S02E{n:02}.1080p.WEB-DL.x264-PACK.mkv"),
                mkv(1),
            )
        })
        .collect();
    let (_, r) = e.publish(name, name, files, 9.0, false);
    e.search_results("Slow Horses S02", vec![r]);
}

#[tokio::test]
async fn a_search_outlives_an_outage_with_growing_waits() {
    let e = start_exec(ExecOptions::default()).await;
    season_two_pack(&e);
    set_mode(&e, Mode::Status(503));
    let t0 = OffsetDateTime::now_utc();
    let id = command(&e, "search", Some("season:tvdb:372264:2")).await;
    // A pass every minute for five hours.
    let mut tries = vec![];
    let mut before = 0;
    for m in 0..300 {
        e.tick_at(after(t0, m * MINUTE)).await;
        let n = asked(&e, "Slow Horses S02");
        if n > before {
            tries.push(m);
        }
        before = n;
    }
    assert_eq!(tries, [0, 1, 3, 7, 15, 31, 63, 123, 183, 243]);
    let c = command_state(&e, &id).await;
    assert_eq!(c["state"], "queued", "{c}");
    assert_eq!(c["result"]["retrying"], true, "{c}");
    assert!(c["result"]["error"].is_string() && c["result"]["next_attempt_at"].is_string());
    // The indexer is back: the next try finds the season.
    set_mode(&e, Mode::Normal);
    e.tick_at(after(t0, 304 * MINUTE)).await;
    let c = command_state(&e, &id).await;
    assert_eq!(c["state"], "completed", "{c}");
    assert_eq!(c["result"]["results"][0]["state"], "download_queued", "{c}");
}

#[tokio::test]
async fn asking_again_runs_a_waiting_search_at_once() {
    let e = start_exec(ExecOptions::default()).await;
    set_mode(&e, Mode::Status(503));
    let t0 = OffsetDateTime::now_utc();
    let id = command(&e, "search", Some("season:tvdb:372264:2")).await;
    for m in [0, 1, 3, 7] {
        e.tick_at(after(t0, m * MINUTE)).await;
    }
    set_mode(&e, Mode::Normal);
    e.tick_at(after(t0, 8 * MINUTE)).await;
    assert_eq!(command_state(&e, &id).await["state"], "queued");
    assert_eq!(
        command(&e, "search", Some("season:tvdb:372264:2")).await,
        id
    );
    e.tick_at(after(t0, 9 * MINUTE)).await;
    assert_eq!(command_state(&e, &id).await["state"], "completed");
}

#[tokio::test]
async fn a_search_gives_up_once_requests_would_too() {
    let e = start_exec(ExecOptions::default()).await;
    set_mode(&e, Mode::Status(503));
    let t0 = OffsetDateTime::now_utc();
    let id = command(&e, "search", Some("season:tvdb:372264:2")).await;
    e.tick_at(after(t0, 13 * 24 * HOUR)).await;
    assert_eq!(command_state(&e, &id).await["state"], "queued");
    e.tick_at(after(t0, 15 * 24 * HOUR)).await;
    let c = command_state(&e, &id).await;
    assert_eq!(c["state"], "failed", "{c}");
    assert!(c["result"]["error"].is_string(), "{c}");
}

/// A series search that found season 2 and could not search season 1. Returns its id.
async fn half_searched_series(e: &Exec, t0: OffsetDateTime) -> String {
    season_two_pack(e);
    e.mock.lock().unwrap().failing_queries = vec!["Slow Horses S01".into()];
    let id = command(e, "search", Some("series:tvdb:372264")).await;
    // Season 1 meets the outage first; the next try takes season 2 before it.
    for m in [0, 1] {
        e.tick_at(after(t0, m * MINUTE)).await;
    }
    let c = command_state(e, &id).await;
    assert_eq!(c["state"], "queued", "{c}");
    assert_eq!(c["result"]["results"][0]["state"], "download_queued", "{c}");
    id
}

/// An expired search says what went wrong and what it had found, and nothing about a next try.
fn assert_expired_with_its_results(c: &Value) {
    assert_eq!(c["state"], "failed", "{c}");
    let r = &c["result"];
    assert!(r["error"].is_string(), "{c}");
    assert_eq!(r["results"][0]["target"], "season:tvdb:372264:2", "{c}");
    assert!(r["results"][0]["plan_id"].is_string(), "{c}");
    assert_eq!(r["results"][0]["grabs"].as_array().unwrap().len(), 1, "{c}");
    for k in ["retrying", "next_attempt_at", "put_off"] {
        assert!(r.get(k).is_none(), "{k}: {c}");
    }
}

#[tokio::test]
async fn a_waiting_search_past_its_time_is_not_tried_again() {
    let e = start_exec(ExecOptions::default()).await;
    let t0 = OffsetDateTime::now_utc();
    let id = half_searched_series(&e, t0).await;
    // The indexer is back, but the worker looks only after the search's time is over.
    e.mock.lock().unwrap().failing_queries.clear();
    let before = asked(&e, "Slow Horses S01");
    e.tick_at(after(t0, 15 * 24 * HOUR)).await;
    assert_eq!(asked(&e, "Slow Horses S01"), before, "{:?}", queries(&e));
    assert_expired_with_its_results(&command_state(&e, &id).await);
}

#[tokio::test]
async fn a_search_that_runs_out_of_time_in_an_outage_keeps_what_it_found() {
    let e = start_exec(ExecOptions::default()).await;
    let t0 = OffsetDateTime::now_utc();
    let id = half_searched_series(&e, t0).await;
    // Asked for again, so it is tried once more whatever its age.
    command(&e, "search", Some("series:tvdb:372264")).await;
    let before = asked(&e, "Slow Horses S01");
    e.tick_at(after(t0, 15 * 24 * HOUR)).await;
    assert!(asked(&e, "Slow Horses S01") > before, "{:?}", queries(&e));
    assert_expired_with_its_results(&command_state(&e, &id).await);
}

const HELD: &str = "episode:tvdb:372264:2:3";

/// Releases a search can find: all of season 2, and its episodes 3 and 4 by themselves.
fn season_two_releases(e: &Exec) {
    season_two_pack(e);
    for n in [3, 4] {
        let name = format!("Slow.Horses.S02E{n:02}.1080p.WEB-DL.x264-FOUND");
        let files = vec![(format!("{name}.mkv"), mkv(1))];
        let (_, r) = e.publish(&name, &name, files, 1.5, false);
        e.search_results(&format!("Slow Horses S02E{n:02}"), vec![r]);
    }
}

/// What the active downloads are for.
fn downloading(e: &Exec) -> Vec<String> {
    let ids: Vec<String> = e
        .state
        .store
        .blocking(|c| {
            Ok(c.prepare("SELECT id FROM grabs WHERE active = 1")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    ids.iter()
        .flat_map(|id| e.grab_row(id).targets)
        .map(|t| t.target.to_string())
        .collect()
}

/// RSS brings season 2's episode 3. Returns the download.
async fn episode_from_rss(e: &Exec) -> String {
    let grab = from_rss(e, 3).await;
    assert_eq!(downloading(e), [HELD]);
    grab
}

/// RSS brings episode `n` of season 2, the only download then. Returns it.
async fn from_rss(e: &Exec, n: u16) -> String {
    let item = offer(e, &format!("Slow.Horses.S02E{n:02}.1080p.WEB-DL.x264-RSS"));
    let r = sync(e, &[item]).await;
    assert_eq!(r["grabbed"], 1, "{r}");
    e.state
        .store
        .blocking(|c| Ok(c.query_row("SELECT id FROM grabs WHERE active = 1", [], |r| r.get(0))?))
        .unwrap()
}

async fn cancel(e: &Exec, grab: &str, research: bool) {
    let (s, _, text) = e
        .json(
            e.post(&format!("/api/v1/queue/{grab}/cancel"))
                .json(&json!({ "research": research })),
        )
        .await;
    assert_eq!(s, 200, "{text}");
}

async fn a_waiting_search_leaves_alone_what_was_cancelled_meanwhile(scope: &str) {
    let e = start_exec(ExecOptions::default()).await;
    season_two_releases(&e);
    set_mode(&e, Mode::Status(503));
    let t0 = OffsetDateTime::now_utc();
    let id = command(&e, "search", Some(scope)).await;
    e.tick_at(t0).await;
    set_mode(&e, Mode::Normal);
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    e.tick_at(after(t0, 2 * MINUTE)).await;
    let c = command_state(&e, &id).await;
    assert_eq!(c["state"], "completed", "{scope}: {c}");
    assert_eq!(c["result"]["held"][0]["target"], HELD, "{scope}: {c}");
    // The rest of the season is still searched, one episode at a time.
    let rest: &[&str] = if scope == HELD {
        &[]
    } else {
        &["episode:tvdb:372264:2:4"]
    };
    assert_eq!(downloading(&e), rest, "{scope}: {c}");
}

#[tokio::test]
async fn a_waiting_episode_search_leaves_it_alone_once_cancelled() {
    a_waiting_search_leaves_alone_what_was_cancelled_meanwhile(HELD).await;
}

#[tokio::test]
async fn a_waiting_season_search_leaves_out_a_cancelled_episode() {
    a_waiting_search_leaves_alone_what_was_cancelled_meanwhile("season:tvdb:372264:2").await;
}

#[tokio::test]
async fn a_waiting_series_search_leaves_out_a_cancelled_episode() {
    a_waiting_search_leaves_alone_what_was_cancelled_meanwhile("series:tvdb:372264").await;
}

#[tokio::test]
async fn asking_again_searches_for_a_cancelled_download_through_an_outage() {
    for scope in [HELD, "season:tvdb:372264:2"] {
        let e = start_exec(ExecOptions::default()).await;
        season_two_releases(&e);
        let t0 = OffsetDateTime::now_utc();
        let grab = episode_from_rss(&e).await;
        cancel(&e, &grab, false).await;
        set_mode(&e, Mode::Status(503));
        command(&e, "search", Some(scope)).await;
        e.tick_at(t0).await;
        set_mode(&e, Mode::Normal);
        e.tick_at(after(t0, 2 * MINUTE)).await;
        assert!(downloading(&e).contains(&HELD.to_string()), "{scope}");
    }
}

#[tokio::test]
async fn a_search_after_a_failed_download_leaves_out_a_cancelled_episode() {
    let e = start_exec(ExecOptions::default()).await;
    season_two_releases(&e);
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    // As a failed download of the season does.
    let t0 = OffsetDateTime::now_utc();
    let season = "season:tvdb:372264:2".parse().unwrap();
    e.state
        .store
        .blocking(move |c| {
            let now = arr::import::rfc3339(t0);
            arr::worker::queue_command(c, "search", Some(season), &now)
        })
        .unwrap();
    e.tick_at(t0).await;
    assert_eq!(downloading(&e), ["episode:tvdb:372264:2:4"]);
}

#[tokio::test]
async fn asking_by_another_id_of_the_show_ends_a_hold_too() {
    let e = start_exec(ExecOptions::default()).await;
    season_two_releases(&e);
    let t0 = OffsetDateTime::now_utc();
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    let index = e.state.index();
    let maze = index
        .series(arr::ids::SeriesKey::Tvdb(372264))
        .and_then(|s| s.tvmaze_id)
        .unwrap();
    command(&e, "search", Some(&format!("episode:tvmaze:{maze}:2:3"))).await;
    e.tick_at(t0).await;
    assert_eq!(downloading(&e), [HELD]);
}

#[tokio::test]
async fn trying_a_failed_episode_again_leaves_out_a_cancelled_one() {
    let e = start_exec(ExecOptions::default()).await;
    season_two_releases(&e);
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    let other = from_rss(&e, 4).await;
    e.state
        .store
        .blocking(|c| {
            Ok(c.execute(
                "UPDATE grabs SET state = 'failed', active = 0 WHERE active = 1",
                [],
            )?)
        })
        .unwrap();
    e.state.reload_index().await.unwrap();
    let (s, v, text) = e
        .json(e.post(&format!("/api/v1/queue/{other}/retry")))
        .await;
    assert_eq!((s, &v["action"]), (200, &json!("search")), "{text}");
    e.tick().await;
    assert_eq!(downloading(&e), ["episode:tvdb:372264:2:4"]);
}

#[tokio::test]
async fn choosing_a_copy_of_a_cancelled_download_ends_its_hold() {
    let e = start_exec(ExecOptions::default()).await;
    season_two_releases(&e);
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    let held = || {
        let sql = "SELECT COUNT(*) FROM episodes WHERE next_search_at IS NOT NULL";
        e.state
            .store
            .blocking(|c| Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?))
            .unwrap()
    };
    assert_eq!(held(), 1);
    let (_, v, text) = e
        .json(e.get(&format!("/api/v1/media/{HELD}/releases")))
        .await;
    let copy = v["releases"]
        .as_array()
        .and_then(|l| l.iter().find(|r| r["decision"]["approved"] == true))
        .unwrap_or_else(|| panic!("{text}"));
    let (s, _, text) = e
        .json(
            e.post("/api/v1/grabs")
                .json(&json!({ "media_id": HELD, "release_ref": copy["release_ref"] })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    assert_eq!(held(), 0);
}

#[tokio::test]
async fn a_hold_set_during_a_missing_search_outlasts_it() {
    let e = start_exec(ExecOptions::default()).await;
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    // The search of its season, under way since before the cancel, is recorded.
    let now = OffsetDateTime::now_utc();
    let season: Vec<arr::ids::MediaId> = [HELD, "episode:tvdb:372264:2:4"]
        .iter()
        .map(|t| t.parse().unwrap())
        .collect();
    e.state
        .store
        .blocking(move |c| arr::library::record_search(c, &season, now, None, false))
        .unwrap();
    let (_, v, _) = e
        .json(e.get(&format!("/api/v1/wanted?media_id={HELD}")))
        .await;
    let w = &v["items"][0];
    assert!(w["last_search_at"].is_string(), "{v}");
    assert!(w["next_search_at"].is_string(), "{v}");
}

/// Asks for `scope` now, as a person does.
async fn plan(e: &Exec, scope: &str) {
    let (s, _, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": scope, "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
}

async fn a_request_waits_while_something_of_it_was_cancelled(scope: &str) {
    let e = start_exec(ExecOptions::default()).await;
    let t0 = OffsetDateTime::now_utc();
    plan(&e, scope).await;
    season_two_releases(&e);
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    e.tick_at(after(t0, 62 * MINUTE)).await;
    assert!(downloading(&e).is_empty(), "{scope}: {:?}", downloading(&e));
    let r = request(&e).await;
    assert_eq!(
        (&r["target"], &r["state"], &r["attempts"]),
        (&json!(scope), &json!("active"), &json!(1)),
        "{r}"
    );
    let (_, v, _) = e
        .json(e.get(&format!("/api/v1/wanted?media_id={HELD}")))
        .await;
    assert_eq!(r["next_attempt_at"], v["items"][0]["next_search_at"], "{r}");
    // Once the day is over, the request goes on.
    e.tick_at(after(instant(&r["next_attempt_at"]), MINUTE))
        .await;
    assert!(downloading(&e).contains(&HELD.to_string()), "{scope}");
}

#[tokio::test]
async fn an_episode_request_waits_once_its_download_was_cancelled() {
    a_request_waits_while_something_of_it_was_cancelled(HELD).await;
}

#[tokio::test]
async fn a_season_request_waits_once_an_episode_of_it_was_cancelled() {
    a_request_waits_while_something_of_it_was_cancelled("season:tvdb:372264:2").await;
}

#[tokio::test]
async fn a_request_made_after_a_cancel_is_retried_as_usual() {
    let e = start_exec(ExecOptions::default()).await;
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    let t0 = OffsetDateTime::now_utc();
    plan(&e, HELD).await;
    season_two_releases(&e);
    e.tick_at(after(t0, 62 * MINUTE)).await;
    assert_eq!(downloading(&e), [HELD]);
}

#[tokio::test]
async fn asking_for_a_cancelled_episode_lets_the_request_for_its_season_go_on() {
    let e = start_exec(ExecOptions::default()).await;
    let t0 = OffsetDateTime::now_utc();
    plan(&e, "season:tvdb:372264:2").await;
    season_two_releases(&e);
    let grab = episode_from_rss(&e).await;
    cancel(&e, &grab, false).await;
    e.tick_at(after(t0, 62 * MINUTE)).await;
    assert!(downloading(&e).is_empty());
    plan(&e, HELD).await;
    assert_eq!(downloading(&e), [HELD]);
    e.tick_at(after(t0, 63 * MINUTE)).await;
    assert!(downloading(&e).contains(&"episode:tvdb:372264:2:4".to_string()));
}

/// Both ways to ask for another release search the season here: a download from RSS is for its
/// season, and more of the season is missing.
async fn looking_for_another_release_runs_a_waiting_search_at_once(retry: bool) {
    let e = start_exec(ExecOptions::default()).await;
    set_mode(&e, Mode::Status(503));
    let t0 = OffsetDateTime::now_utc();
    let id = command(&e, "search", Some("season:tvdb:372264:2")).await;
    for m in [0, 1, 3] {
        e.tick_at(after(t0, m * MINUTE)).await;
    }
    set_mode(&e, Mode::Normal);
    let grab = episode_from_rss(&e).await;
    if retry {
        e.state
            .store
            .blocking(|c| Ok(c.execute("UPDATE grabs SET state = 'failed', active = 0", [])?))
            .unwrap();
        e.state.reload_index().await.unwrap();
        let (s, v, text) = e.json(e.post(&format!("/api/v1/queue/{grab}/retry"))).await;
        assert_eq!((s, &v["action"]), (200, &json!("search")), "{text}");
    } else {
        cancel(&e, &grab, true).await;
    }
    e.tick_at(after(t0, 4 * MINUTE)).await;
    let c = command_state(&e, &id).await;
    assert_eq!(c["state"], "completed", "{c}");
}

#[tokio::test]
async fn cancelling_to_find_another_release_runs_a_waiting_search_at_once() {
    looking_for_another_release_runs_a_waiting_search_at_once(false).await;
}

#[tokio::test]
async fn retrying_a_failed_download_runs_a_waiting_search_at_once() {
    looking_for_another_release_runs_a_waiting_search_at_once(true).await;
}

#[tokio::test]
async fn a_series_search_repeats_only_what_the_outage_cut_off() {
    let e = start_exec(ExecOptions::default()).await;
    // Season 1 cannot be searched; season 2 can.
    e.mock.lock().unwrap().failing_queries = vec!["Slow Horses S01".into()];
    let t0 = OffsetDateTime::now_utc();
    let id = command(&e, "search", Some("series:tvdb:372264")).await;
    for m in 0..40 {
        e.tick_at(after(t0, m * MINUTE)).await;
    }
    assert_eq!(asked(&e, "Slow Horses S02"), 1, "{:?}", queries(&e));
    e.mock.lock().unwrap().failing_queries.clear();
    // (asked for again, so it does not wait until season 2's own retry is due as well)
    command(&e, "search", Some("series:tvdb:372264")).await;
    e.tick_at(after(t0, 41 * MINUTE)).await;
    let c = command_state(&e, &id).await;
    assert_eq!(c["state"], "completed", "{c}");
    assert_eq!(c["result"]["results"].as_array().unwrap().len(), 2, "{c}");
    assert_eq!(asked(&e, "Slow Horses S02"), 1);
}

#[tokio::test]
async fn one_title_that_cannot_be_searched_does_not_end_a_missing_search() {
    let e = start_exec(ExecOptions::default()).await;
    e.mock.lock().unwrap().failing_queries = vec!["Slow Horses S01".into()];
    let t0 = OffsetDateTime::now_utc();
    let id = command(&e, "search_missing", None).await;
    for m in 0..60 {
        e.tick_at(after(t0, m * MINUTE)).await;
    }
    for q in ["Slow Horses S02", "Fargo S04", "Fargo S05"] {
        assert!(asked(&e, q) > 0, "{q}: {:?}", queries(&e));
    }
    assert!(asked(&e, "Slow Horses S01") < 10, "{:?}", queries(&e));
    assert_eq!(command_state(&e, &id).await["state"], "queued");
    e.mock.lock().unwrap().failing_queries.clear();
    e.tick_at(after(t0, 2 * HOUR)).await;
    let c = command_state(&e, &id).await;
    assert_eq!(c["state"], "completed", "{c}");
}

#[tokio::test]
async fn short_outages_between_titles_do_not_add_up_in_a_missing_search() {
    let e = start_exec(ExecOptions::default()).await;
    // Thirty seasons, five searched per pass.
    let eps = (1..=30)
        .map(|s| json!({ "season": s, "number": 1, "name": "Ep 1", "type": "regular", "airstamp": "2012-01-01T02:00:00+00:00", "runtime": 45 }))
        .collect();
    e.mock
        .lock()
        .unwrap()
        .tvmaze_extra
        .insert("9100".into(), eps);
    e.add("series:tvdb:999100").await;
    let t0 = OffsetDateTime::now_utc();
    let id = command(&e, "search_missing", Some("series:tvdb:999100")).await;
    for round in 0..5 {
        set_mode(&e, Mode::Status(503));
        e.tick_at(after(t0, (10 * round + 1) * MINUTE)).await;
        set_mode(&e, Mode::Normal);
        e.tick_at(after(t0, (10 * round + 5) * MINUTE)).await;
        let c = command_state(&e, &id).await;
        assert_eq!(c["state"], "queued", "round {round}: {c}");
        assert_eq!(c["result"]["remaining_units"], 25 - 5 * round, "{c}");
    }
    e.tick_at(after(t0, HOUR)).await;
    assert_eq!(command_state(&e, &id).await["state"], "completed");
}

// ------------------------------------------------------------------ the scheduled scan's guard

#[tokio::test]
async fn a_changed_file_counts_once_toward_the_mass_missing_guard() {
    let e = start_exec(ExecOptions::default()).await;
    let file = |n: u32| {
        e.tv.join(format!(
            "Scan Show/Season 1/Scan.Show.S01E{n:02}.720p.HDTV.x264-GRP.mkv"
        ))
    };
    for n in 1..=12 {
        put(
            &e.tv,
            &format!("Scan Show/Season 1/Scan.Show.S01E{n:02}.720p.HDTV.x264-GRP.mkv"),
            &mkv(1),
        );
    }
    // With the five episodes of the standard library: 17 recorded files.
    e.add("series:tvdb:999200").await;
    let change = |n: u32| {
        let mut bytes = std::fs::read(file(n)).unwrap();
        bytes.extend([0; 64]);
        std::fs::write(file(n), bytes).unwrap();
    };
    (1..=6).for_each(change);
    let now = OffsetDateTime::now_utc();
    let report = arr::scan::scan(&e.state, now, false).await.unwrap();
    assert_eq!(
        (report[1].status, report[1].added, report[1].retired),
        ("ok", 6, 6),
        "{:?}",
        report[1]
    );
    // The guard is as strict as before: four changed and six gone of 17 is too much.
    (1..=4).for_each(change);
    for n in 7..=12 {
        std::fs::remove_file(file(n)).unwrap();
    }
    let report = arr::scan::scan(&e.state, now, false).await.unwrap();
    assert_eq!(report[1].status, "suspect_mass_missing", "{:?}", report[1]);
    let detail = report[1].detail.as_deref().unwrap();
    assert!(detail.contains("retire 10 of 17"), "{detail}");
}

// ------------------------------------------------------------------ a season's own flag

fn offer(e: &Exec, title: &str) -> FeedItem {
    let (hash, _) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(2))],
        1.5,
        false,
    );
    FeedItem {
        title: title.into(),
        guid: format!("guid-{hash}"),
        url: format!("http://{}/tz/dl/{hash}", e.mock_addr),
        size: 1_610_612_736,
        seeders: 20,
        info_hash: Some(hash),
        categories: vec![5040],
        pub_date: "Mon, 26 Oct 2026 08:00:00 +0000".into(),
    }
}

async fn sync(e: &Exec, items: &[FeedItem]) -> Value {
    e.mock
        .lock()
        .unwrap()
        .feeds
        .insert("1".into(), feed_xml(items));
    let id = command(e, "rss_sync", None).await;
    e.tick().await;
    command_state(e, &id).await["result"].clone()
}

async fn season_flags(e: &Exec, id: &str) -> Vec<(u64, Value)> {
    let (_, v, text) = e.json(e.get(&format!("/api/v1/status/{id}"))).await;
    v["seasons"]
        .as_array()
        .unwrap_or_else(|| panic!("{text}"))
        .iter()
        .map(|s| (s["number"].as_u64().unwrap(), s["monitored"].clone()))
        .collect()
}

#[tokio::test]
async fn a_season_pack_is_taken_from_rss_only_for_a_monitored_season() {
    let e = start_exec(ExecOptions::default()).await;
    // Season 2 has one listed episode so far.
    let eps = [(1, 1), (2, 1)]
        .map(|(s, n)| json!({ "season": s, "number": n, "name": format!("Ep {n}"), "type": "regular", "airstamp": "2012-01-01T02:00:00+00:00", "runtime": 45 }));
    e.mock
        .lock()
        .unwrap()
        .tvmaze_extra
        .insert("9100".into(), eps.to_vec());
    // All of season 1, and one episode of season 2.
    e.add("season:tvdb:999100:1").await;
    e.add("episode:tvdb:999100:2:1").await;
    let pack = offer(&e, "Backlog.Show.S02.1080p.WEB-DL.x264-RSS");
    let r = sync(&e, std::slice::from_ref(&pack)).await;
    assert_eq!(
        (&r["grabbed"], &r["ignored"]),
        (&json!(0), &json!(1)),
        "{r}"
    );
    assert_eq!(
        season_flags(&e, "series:tvdb:999100").await,
        [(1, json!(true)), (2, json!(false))]
    );
    // The episode itself, and a pack of the season that is monitored, are still taken.
    let wanted = [
        pack,
        offer(&e, "Backlog.Show.S02E01.1080p.WEB-DL.x264-RSS"),
        offer(&e, "Backlog.Show.S01.1080p.WEB-DL.x264-RSS"),
    ];
    let r = sync(&e, &wanted).await;
    assert_eq!(
        (&r["grabbed"], &r["ignored"]),
        (&json!(2), &json!(1)),
        "{r}"
    );
}

/// A show followed (again) once its season is over: the season's own flag
/// stays off, but every episode of it is wanted, so a pack of it is still taken.
#[tokio::test]
async fn a_followed_show_still_gets_a_pack_of_a_season_it_wants_all_of() {
    let e = start_exec(ExecOptions::default()).await;
    e.mock.lock().unwrap().tvmaze_extra.insert(
        "9100".into(),
        vec![json!({ "season": 1, "number": 1, "name": "Ep 1", "type": "regular", "airstamp": "2012-01-01T02:00:00+00:00", "runtime": 45 })],
    );
    e.add("episode:tvdb:999100:1:1").await;
    let id: arr::ids::MediaId = "series:tvdb:999100".parse().unwrap();
    let now = OffsetDateTime::now_utc();
    e.state
        .store
        .with(move |c| arr::library::set_following(c, id, true, now))
        .await
        .unwrap();
    e.state.reload_index().await.unwrap();
    assert_eq!(
        season_flags(&e, "series:tvdb:999100").await,
        [(1, json!(true))]
    );
    let r = sync(&e, &[offer(&e, "Backlog.Show.S01.1080p.WEB-DL.x264-RSS")]).await;
    assert_eq!(r["grabbed"], 1, "{r}");
}

/// The same for a show whose stored record names its seasons (one that came from Plex or
/// Sonarr). Their statistics stay, and a season switched off on purpose stays off.
#[tokio::test]
async fn a_season_in_the_stored_record_follows_its_episodes_too() {
    let e = start_exec(ExecOptions::default()).await;
    let eps = [1, 2].map(|s| json!({ "season": s, "number": 1, "name": "Ep 1", "type": "regular", "airstamp": "2012-01-01T02:00:00+00:00", "runtime": 45 }));
    e.mock
        .lock()
        .unwrap()
        .tvmaze_extra
        .insert("9100".into(), eps.to_vec());
    e.add("episode:tvdb:999100:1:1").await;
    e.add("episode:tvdb:999100:2:1").await;
    let id: arr::ids::MediaId = "series:tvdb:999100".parse().unwrap();
    let now = OffsetDateTime::now_utc();
    let seasons = [1, 2].map(|n| json!({ "number": n, "monitored": false, "episode_file_count": 0, "episode_count": 1, "total_episode_count": 8 }));
    e.state
        .store
        .with(move |c| {
            c.execute(
                "UPDATE media SET data = json_set(data, '$.seasons', json(?2)) WHERE id = ?1",
                [id.to_string(), json!(seasons).to_string()],
            )?;
            arr::library::set_following(c, id, true, now)
        })
        .await
        .unwrap();
    let (s, _, text) = e
        .json(
            e.patch("/api/v1/library/season:tvdb:999100:2")
                .json(&json!({ "monitored": false })),
        )
        .await;
    assert_eq!(s, 200, "{text}");
    let index = e.state.index();
    let s = index.series(arr::ids::SeriesKey::Tvdb(999100)).unwrap();
    let listed: Vec<_> = s
        .seasons
        .iter()
        .map(|x| {
            (
                x.number,
                x.monitored,
                x.episode_count,
                x.total_episode_count,
            )
        })
        .collect();
    assert_eq!(
        listed,
        [(1, true, Some(1), Some(8)), (2, false, Some(1), Some(8))]
    );
    let packs =
        ["S01", "S02"].map(|s| offer(&e, &format!("Backlog.Show.{s}.1080p.WEB-DL.x264-RSS")));
    let r = sync(&e, &packs).await;
    assert_eq!(
        (&r["grabbed"], &r["ignored"]),
        (&json!(1), &json!(1)),
        "{r}"
    );
}

/// A season row without any listed episode says nothing about what is owned: such a season is
/// still planned from the provider's list, as it was.
#[tokio::test]
async fn a_season_without_listed_episodes_is_planned_as_before() {
    let e = start_exec(ExecOptions::default()).await;
    let (s, _, text) = e
        .json(
            e.patch("/api/v1/library/season:tvdb:372264:3")
                .json(&json!({ "monitored": true })),
        )
        .await;
    assert_eq!(s, 200, "{text}");
    let index = e.state.index();
    let s = index.series(arr::ids::SeriesKey::Tvdb(372264)).unwrap();
    let listed: Vec<(u16, bool)> = s.seasons.iter().map(|x| (x.number, x.monitored)).collect();
    assert_eq!(listed, [(1, true), (2, true)]);
}

// ------------------------------------------------------------------ removed shows

#[tokio::test]
async fn monitoring_part_of_a_removed_show_changes_nothing() {
    let e = start_exec(ExecOptions::default()).await;
    let (s, _, text) = e.json(e.delete("/api/v1/library/series:tvdb:372264")).await;
    assert_eq!(s, 200, "{text}");
    let flags = || {
        e.state
            .store
            .blocking(|c| {
                let all = |sql: &str| -> anyhow::Result<Vec<bool>> {
                    Ok(c.prepare(sql)?
                        .query_map([], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?)
                };
                Ok((
                    all("SELECT monitored FROM media WHERE id = 'series:tvdb:372264'")?,
                    all("SELECT monitored FROM seasons WHERE series_id = 'series:tvdb:372264' ORDER BY season")?,
                    all("SELECT monitored FROM episodes WHERE series_id = 'series:tvdb:372264' ORDER BY season, number")?,
                ))
            })
            .unwrap()
    };
    let before = flags();
    for id in ["season:tvdb:372264:2", "episode:tvdb:372264:1:2"] {
        for monitored in [false, true] {
            let (s, v, text) = e
                .json(
                    e.patch(&format!("/api/v1/library/{id}"))
                        .json(&json!({ "monitored": monitored })),
                )
                .await;
            assert_eq!(s, 404, "{id}: {text}");
            assert_eq!(v["error"]["code"], "not_managed", "{text}");
            assert_eq!(flags(), before, "{id} to {monitored}");
        }
    }
}
