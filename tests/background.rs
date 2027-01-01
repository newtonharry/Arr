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
