//! Adding titles: a Get that its caller gives up on, plans cancelled while they run, what
//! other people can do during a search, and what an add changes (or must not).
#![recursion_limit = "256"]

mod common;

use arr::api;
use axum::body::Body;
use common::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::sync::Notify;
use tower::ServiceExt;

const MATRIX: &str = "The.Matrix.1999.1080p.WEB-DL.x264-UM";
const MATRIX_SEARCH: &str = "The Matrix 1999";
const RELOADED: &str =
    "The Matrix Reloaded (2003)/The.Matrix.Reloaded.2003.1080p.WEB-DL.x264-OLD.mkv";

/// A server whose indexer and requests may be held for as long as a test needs.
async fn patient() -> Exec {
    start_exec(ExecOptions {
        tmdb: true,
        indexer_timeout_secs: 120,
        server_extra: "request_timeout_secs = 120\n".into(),
        ..Default::default()
    })
    .await
}

/// The same, whose indexer answers a second search while one is held.
async fn patient_for_two() -> Exec {
    start_exec(ExecOptions {
        tmdb: true,
        indexer_concurrency: 2,
        indexer_timeout_secs: 120,
        server_extra: "request_timeout_secs = 120\n".into(),
        ..Default::default()
    })
    .await
}

fn publish(e: &Exec, title: &str, gib: f64) -> (String, Value) {
    e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(2))],
        gib,
        false,
    )
}

/// The Matrix can be found and fetched.
fn matrix(e: &Exec) -> String {
    let (hash, rel) = publish(e, MATRIX, 0.05);
    e.search_results(MATRIX_SEARCH, vec![rel]);
    hash
}

/// The best copy of The Matrix holds another movie; the next one is right.
fn wrong_matrix_first(e: &Exec) {
    let claimed = "The.Matrix.1999.1080p.WEB-DL.x264-FAKE";
    let inside = "Wrong.Movie.2001.1080p.WEB-DL.x264-FAKE";
    let files = vec![(format!("{inside}.mkv"), mkv(2))];
    let (_, mut fake) = e.publish(claimed, inside, files, 0.05, false);
    fake["seeders"] = json!(900);
    let (_, good) = publish(e, MATRIX, 0.05);
    e.search_results(MATRIX_SEARCH, vec![fake, good]);
}

/// The first two episodes of Parity Partial S02 as separate copies, the show being here.
fn two_episodes(e: &Exec) -> [String; 2] {
    [1, 2].map(|n| {
        let t = format!("Parity.Partial.S02E0{n}.1080p.WEB-DL.x264-UM");
        let (hash, rel) = publish(e, &t, 0.05);
        e.search_results(&format!("Parity Partial S02E0{n}"), vec![rel]);
        hash
    })
}

async fn wait_for(what: &str, ready: impl Fn() -> bool) {
    for _ in 0..6000 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

fn hold_query(e: &Exec, query: &str) -> Arc<Notify> {
    let gate = Arc::new(Notify::new());
    e.mock
        .lock()
        .unwrap()
        .held_queries
        .push((query.into(), gate.clone()));
    gate
}

fn hold_downloads(e: &Exec) -> Arc<Notify> {
    let gate = Arc::new(Notify::new());
    e.mock.lock().unwrap().download_gate = Some(gate.clone());
    gate
}

fn searches(e: &Exec, query: &str) -> usize {
    let q = format!("q={}", query.replace(' ', "+"));
    let log = e.mock.lock().unwrap().log.clone();
    let asked = |l: &&String| l.split('&').any(|p| p == q);
    log.iter().filter(asked).count()
}

fn searched(e: &Exec, query: &str) -> bool {
    searches(e, query) > 0
}

fn fetched(e: &Exec) -> usize {
    e.mock.lock().unwrap().downloads.len()
}

/// Sends a request in-process and drops it once `until` holds, as a server does whose caller
/// has gone or whose deadline passed.
async fn give_up(e: &Exec, path: &str, body: Value, until: impl Fn() -> bool) {
    give_up_on(e, "POST", path, body, until).await;
}

async fn give_up_on(e: &Exec, method: &str, path: &str, body: Value, until: impl Fn() -> bool) {
    let req = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    tokio::select! {
        r = api::router(e.state.clone()).oneshot(req) => panic!("answered: {}", r.unwrap().status()),
        () = wait_for("the point to give up at", until) => {}
    }
}

/// `f` holds within a minute.
async fn eventually<F: Future<Output = bool>>(what: &str, f: impl Fn() -> F) {
    for _ in 0..600 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never happened: {what}");
}

async fn get(e: &Exec, path: &str) -> Value {
    let (s, v, text) = e.json(e.get(path)).await;
    assert_eq!(s, 200, "{path}: {text}");
    v
}

async fn post(e: &Exec, path: &str, body: Value) -> (u16, Value) {
    let (s, v, _) = e.json(e.post(path).json(&body)).await;
    (s, v)
}

async fn queued(e: &Exec) -> usize {
    get(e, "/api/v1/queue?all=true").await["items"]
        .as_array()
        .unwrap()
        .len()
}

async fn active_requests(e: &Exec) -> Vec<String> {
    get(e, "/api/v1/requests").await["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["state"] == "active")
        .map(|r| r["target"].as_str().unwrap().to_string())
        .collect()
}

/// A stored shadow plan for `media_id`; its id.
async fn shadow_plan(e: &Exec, media_id: &str) -> String {
    let (s, v) = post(e, "/api/v1/plans", json!({ "media_id": media_id })).await;
    assert_eq!(s, 201, "{v}");
    assert!(
        v["plan"]["state"].as_str().unwrap().starts_with("shadow_"),
        "{v}"
    );
    v["plan"]["id"].as_str().unwrap().to_string()
}

// ------------------------------------------------------------------ a caller that gives up

#[tokio::test]
async fn a_get_dropped_during_its_search_still_gets_the_movie() {
    let e = patient().await;
    matrix(&e);
    let gate = hold_query(&e, MATRIX_SEARCH);
    give_up(
        &e,
        "/api/v1/quick-add",
        json!({ "media_id": "movie:tmdb:603" }),
        || searched(&e, MATRIX_SEARCH),
    )
    .await;
    gate.notify_one();
    eventually("the download is queued", || async { queued(&e).await == 1 }).await;
}

#[tokio::test]
async fn an_execution_dropped_between_two_downloads_finishes_both() {
    let e = patient().await;
    two_episodes(&e);
    e.add("season:tvdb:999005:2").await;
    let gate = hold_downloads(&e);
    gate.notify_one();
    let plan = json!({ "media_id": "season:tvdb:999005:2", "execute": true });
    give_up(&e, "/api/v1/plans", plan, || fetched(&e) == 2).await;
    gate.notify_one();
    eventually("the plan says both are queued", || async {
        let v = get(&e, "/api/v1/plans?target=season:tvdb:999005:2").await;
        let p = &v["items"][0];
        p["state"] == "download_queued" && p["execution"]["grabs"].as_array().unwrap().len() == 2
    })
    .await;
    assert_eq!(queued(&e).await, 2);
}

#[tokio::test]
async fn a_restore_dropped_after_the_files_moved_still_records_them() {
    let e = patient().await;
    let original = e.movies.join(RELOADED);
    let scope = json!({ "media_id": "movie:tmdb:604" });
    let (_, p) = post(&e, "/api/v1/delete/preview", scope).await;
    let (s, v) = post(
        &e,
        "/api/v1/delete",
        json!({ "media_id": "movie:tmdb:604", "token": p["token"] }),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert!(!original.exists());
    let id = v["delete_id"].as_str().unwrap();
    let point = (e.movies.clone(), "hold_after_restore");
    arr::trash::TEST_AT.lock().unwrap().push(point.clone());
    give_up(
        &e,
        &format!("/api/v1/bin/{id}/restore"),
        Value::Null,
        || original.exists(),
    )
    .await;
    arr::trash::TEST_AT.lock().unwrap().retain(|p| *p != point);
    eventually("the bin is empty and the movie owned", || async {
        let bin = get(&e, "/api/v1/bin").await;
        let lib = get(&e, "/api/v1/library/movies?q=reloaded").await;
        bin["entries"] == json!([]) && lib["items"][0]["has_file"] == true
    })
    .await;
}

#[tokio::test]
async fn a_stop_or_a_remove_dropped_halfway_still_cancels_the_download() {
    for path in ["/api/v1/stop", "/api/v1/remove"] {
        let e = patient().await;
        matrix(&e);
        let movie = json!({ "media_id": "movie:tmdb:603" });
        let (s, v) = post(&e, "/api/v1/quick-add", movie.clone()).await;
        assert_eq!(s, 200, "{v}");
        assert_eq!(queued(&e).await, 1);
        // It waits to cancel the download when its caller goes.
        let held = e.state.worker.grabs.lock().await;
        give_up(&e, path, movie, || e.state.running.receiver_count() > 0).await;
        drop(held);
        e.state.running.closed().await;
        let queue = get(&e, "/api/v1/queue?all=true").await;
        assert_eq!(queue["items"][0]["state"], "cancelled", "{path}: {queue}");
        let index = e.state.index();
        assert!(index.movie(603).is_none_or(|m| !m.monitored), "{path}");
    }
}

/// A server that stops waits for a delete, a restore and an emptying whose caller has gone.
#[tokio::test]
async fn stopping_waits_for_file_work_whose_caller_has_gone() {
    let e = patient().await;
    let original = e.movies.join(RELOADED);
    let running = &e.state.running;
    let bin = async || get(&e, "/api/v1/bin").await["entries"].clone();
    let preview = async || {
        let scope = json!({ "media_id": "movie:tmdb:604" });
        let (_, p) = post(&e, "/api/v1/delete/preview", scope).await;
        json!({ "media_id": "movie:tmdb:604", "token": p["token"] })
    };
    // The work waits for the bin's lock when its caller goes, and then the server stops.
    let stopped_during = async |method: &str, path: &str, body: Value| {
        let held = arr::trash::LOCK.lock().await;
        give_up_on(&e, method, path, body, || running.receiver_count() > 0).await;
        // (a timeout of zero looks once, without waiting)
        let stopping = tokio::time::timeout(Duration::ZERO, running.closed()).await;
        assert!(stopping.is_err(), "{method} {path} was not waited for");
        drop(held);
        running.closed().await;
    };
    stopped_during("POST", "/api/v1/delete", preview().await).await;
    assert!(!original.exists());
    let entry = bin().await[0]["delete_id"].as_str().unwrap().to_string();
    let path = format!("/api/v1/bin/{entry}/restore");
    stopped_during("POST", &path, Value::Null).await;
    assert!(original.exists());
    assert_eq!(bin().await, json!([]));
    let (s, v) = post(&e, "/api/v1/delete", preview().await).await;
    assert_eq!(s, 200, "{v}");
    let path = format!("/api/v1/bin/{}", v["delete_id"].as_str().unwrap());
    stopped_during("DELETE", &path, Value::Null).await;
    assert_eq!(bin().await, json!([]));
}

// ------------------------------------------------------------------ plans cancelled while they run

#[tokio::test]
async fn a_plan_cancelled_while_it_fetches_queues_nothing() {
    let e = patient().await;
    matrix(&e);
    let id = shadow_plan(&e, "movie:tmdb:603").await;
    let gate = hold_downloads(&e);
    let run = tokio::spawn(e.post(&format!("/api/v1/plans/{id}/execute")).send());
    wait_for("the fetch", || fetched(&e) == 1).await;
    let (s, v) = post(&e, &format!("/api/v1/plans/{id}/cancel"), Value::Null).await;
    assert_eq!((s, v["plan"]["state"].as_str()), (200, Some("cancelled")));
    gate.notify_one();
    let v: Value = run.await.unwrap().unwrap().json().await.unwrap();
    assert_eq!(v["plan"]["state"], "cancelled", "{v}");
    assert_eq!(
        v["plan"]["execution"]["refused"][0]["code"], "plan_not_active",
        "{v}"
    );
    let v = get(&e, &format!("/api/v1/plans/{id}")).await;
    assert_eq!(v["plan"]["state"], "cancelled", "{v}");
    assert_eq!(queued(&e).await, 0);
    assert_eq!(active_requests(&e).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_plan_with_a_download_already_queued_cannot_be_cancelled() {
    let e = patient().await;
    two_episodes(&e);
    e.add("season:tvdb:999005:2").await;
    let id = shadow_plan(&e, "season:tvdb:999005:2").await;
    let gate = hold_downloads(&e);
    gate.notify_one();
    let run = tokio::spawn(e.post(&format!("/api/v1/plans/{id}/execute")).send());
    wait_for("the second fetch", || fetched(&e) == 2).await;
    let (s, v) = post(&e, &format!("/api/v1/plans/{id}/cancel"), Value::Null).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("plan_not_active")),
        "{v}"
    );
    gate.notify_one();
    let v: Value = run.await.unwrap().unwrap().json().await.unwrap();
    assert_eq!(v["plan"]["state"], "download_queued", "{v}");
    assert_eq!(queued(&e).await, 2);
}

#[tokio::test]
async fn a_plan_replaced_while_it_fetches_leaves_the_new_plan_in_charge() {
    for wrong in [false, true] {
        let e = patient_for_two().await;
        if wrong {
            wrong_matrix_first(&e);
        } else {
            matrix(&e);
        }
        let old = shadow_plan(&e, "movie:tmdb:603").await;
        let gate = hold_downloads(&e);
        let run = tokio::spawn(e.post(&format!("/api/v1/plans/{old}/execute")).send());
        wait_for("the fetch", || fetched(&e) == 1).await;
        let again = json!({ "media_id": "movie:tmdb:603", "replan": true });
        let (s, v) = post(&e, "/api/v1/plans", again).await;
        assert_eq!(s, 201, "{v}");
        let new = v["plan"]["id"].as_str().unwrap().to_string();
        gate.notify_one();
        let r = run.await.unwrap().unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v = get(&e, &format!("/api/v1/plans/{old}")).await;
        assert_eq!(
            (
                v["plan"]["state"].as_str(),
                v["plan"]["superseded_by"].as_str()
            ),
            (Some("superseded"), Some(new.as_str())),
            "{v}"
        );
        let v = get(&e, &format!("/api/v1/plans/{new}")).await;
        assert_eq!(v["plan"]["state"], "shadow_planned", "{v}");
        assert_eq!(queued(&e).await, 0);
        // (a retry would replace the new plan and download by itself)
        assert_eq!(active_requests(&e).await, Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_plan_replaced_between_two_downloads_is_not_retried() {
    let e = patient_for_two().await;
    two_episodes(&e);
    e.add("season:tvdb:999005:2").await;
    let old = shadow_plan(&e, "season:tvdb:999005:2").await;
    let gate = hold_downloads(&e);
    gate.notify_one();
    let run = tokio::spawn(e.post(&format!("/api/v1/plans/{old}/execute")).send());
    wait_for("the second fetch", || fetched(&e) == 2).await;
    let again = json!({ "media_id": "season:tvdb:999005:2", "replan": true });
    let (s, v) = post(&e, "/api/v1/plans", again).await;
    assert_eq!(s, 201, "{v}");
    gate.notify_one();
    let v: Value = run.await.unwrap().unwrap().json().await.unwrap();
    assert_eq!(v["plan"]["state"], "download_queued", "{v}");
    assert_eq!(queued(&e).await, 1);
    assert_eq!(active_requests(&e).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_get_that_replaces_an_older_plan_is_still_retried() {
    let e = patient().await;
    let hash = matrix(&e);
    let old = shadow_plan(&e, "movie:tmdb:603").await;
    e.mock.lock().unwrap().torrents.remove(&hash);
    let body = json!({ "media_id": "movie:tmdb:603" });
    let (s, v) = post(&e, "/api/v1/quick-add", body).await;
    assert_eq!(s, 200, "{v}");
    let v = get(&e, &format!("/api/v1/plans/{old}")).await;
    assert_eq!(v["plan"]["state"], "superseded", "{v}");
    assert_eq!(active_requests(&e).await, ["movie:tmdb:603"]);
}

/// A download was not what it claimed, and during the search for another one the person
/// cancels the plan, or makes a new one: nothing else is downloaded.
#[tokio::test]
async fn a_plan_ended_during_the_search_for_a_replacement_is_not_replaced() {
    for (by_id, cancel) in [(true, true), (false, true), (true, false), (false, false)] {
        let e = patient_for_two().await;
        wrong_matrix_first(&e);
        let (path, body) = if by_id {
            let id = shadow_plan(&e, "movie:tmdb:603").await;
            (format!("/api/v1/plans/{id}/execute"), Value::Null)
        } else {
            let body = json!({ "media_id": "movie:tmdb:603" });
            ("/api/v1/quick-add".into(), body)
        };
        let gate = hold_query(&e, MATRIX_SEARCH);
        if !by_id {
            gate.notify_one(); // (its first search)
        }
        let run = tokio::spawn(e.post(&path).json(&body).send());
        wait_for("the second search", || searches(&e, MATRIX_SEARCH) == 2).await;
        let plans = "/api/v1/plans?target=movie:tmdb:603";
        let v = get(&e, plans).await;
        assert_eq!(v["total"], 1, "{v}");
        let old = v["items"][0]["id"].as_str().unwrap().to_string();
        let (state, new) = if cancel {
            let (s, v) = post(&e, &format!("/api/v1/plans/{old}/cancel"), Value::Null).await;
            assert_eq!(s, 200, "{v}");
            ("cancelled", None)
        } else {
            e.mock.lock().unwrap().held_queries.clear();
            let again = json!({ "media_id": "movie:tmdb:603", "replan": true });
            let (s, v) = post(&e, "/api/v1/plans", again).await;
            assert_eq!(s, 201, "{v}");
            ("superseded", v["plan"]["id"].as_str().map(str::to_string))
        };
        gate.notify_one();
        let r = run.await.unwrap().unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let answer: Value = r.json().await.unwrap();
        if by_id {
            assert_eq!(answer["plan"]["id"], old.as_str(), "{answer}");
            assert_eq!(answer["plan"]["state"], state, "{answer}");
        }
        let v = get(&e, plans).await;
        assert_eq!(v["total"], 1 + usize::from(new.is_some()), "{v}");
        if let Some(new) = new {
            let v = get(&e, &format!("/api/v1/plans/{new}")).await;
            assert_eq!(v["plan"]["state"], "shadow_planned", "{v}");
        }
        assert_eq!(queued(&e).await, 0);
        assert_eq!(active_requests(&e).await, Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_download_queued_while_its_title_is_removed_goes_too() {
    let e = patient().await;
    matrix(&e);
    e.add("movie:tmdb:603").await;
    let id = shadow_plan(&e, "movie:tmdb:603").await;
    // The remove has found nothing to cancel, and waits to take the title out of the library.
    let held = e.state.library_lock().lock().await;
    let movie = json!({ "media_id": "movie:tmdb:603" });
    let run = tokio::spawn(e.post("/api/v1/remove").json(&movie).send());
    wait_for("the remove", || e.state.running.receiver_count() > 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (s, v) = post(&e, &format!("/api/v1/plans/{id}/execute"), Value::Null).await;
    assert_eq!(s, 200, "{v}");
    drop(held);
    let r = run.await.unwrap().unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let queue = get(&e, "/api/v1/queue?all=true").await;
    assert_eq!(queue["items"][0]["state"], "cancelled", "{queue}");
    assert!(e.state.index().movie(603).is_none_or(|m| !m.monitored));
}

#[tokio::test]
async fn a_plan_whose_first_download_is_over_already_cannot_be_cancelled_while_it_runs() {
    let e = patient_for_two().await;
    two_episodes(&e);
    e.add("season:tvdb:999005:2").await;
    let id = shadow_plan(&e, "season:tvdb:999005:2").await;
    let gate = hold_downloads(&e);
    gate.notify_one();
    let run = tokio::spawn(e.post(&format!("/api/v1/plans/{id}/execute")).send());
    wait_for("the second fetch", || fetched(&e) == 2).await;
    let over = "UPDATE grabs SET state = 'imported', active = 0";
    let n = e.state.store.blocking(|c| Ok(c.execute(over, [])?));
    assert_eq!(n.unwrap(), 1);
    let (s, v) = post(&e, &format!("/api/v1/plans/{id}/cancel"), Value::Null).await;
    assert_eq!(s, 409, "{v}");
    gate.notify_one();
    let v: Value = run.await.unwrap().unwrap().json().await.unwrap();
    assert_ne!(v["plan"]["state"], "cancelled", "{v}");
}

#[tokio::test]
async fn a_wrong_download_is_asked_for_again_when_the_search_for_another_fails() {
    let e = patient().await;
    wrong_matrix_first(&e);
    let id = shadow_plan(&e, "movie:tmdb:603").await;
    let gate = hold_downloads(&e);
    let run = tokio::spawn(e.post(&format!("/api/v1/plans/{id}/execute")).send());
    wait_for("the fetch", || fetched(&e) == 1).await;
    let query = MATRIX_SEARCH.to_string();
    e.mock.lock().unwrap().failing_queries.push(query);
    gate.notify_one();
    run.await.unwrap().unwrap();
    assert!(searches(&e, MATRIX_SEARCH) > 1, "it looked for another");
    assert_eq!(queued(&e).await, 0);
    assert_eq!(active_requests(&e).await, ["movie:tmdb:603"]);
}

#[tokio::test]
async fn what_is_cancelled_while_its_season_is_fetched_is_not_fetched_again() {
    const SEASON: &str = "season:tvdb:999005:2";
    for by_id in [false, true] {
        let e = patient().await;
        two_episodes(&e);
        let claimed = "Parity.Partial.S02E02.1080p.WEB-DL.x264-FAKE";
        let inside = "Wrong.Show.S05E07.1080p.WEB-DL.x264-FAKE";
        let files = vec![(format!("{inside}.mkv"), mkv(2))];
        let (_, mut fake) = e.publish(claimed, inside, files, 0.05, false);
        fake["seeders"] = json!(20); // (fetched last)
        e.search_results("Parity Partial S02E02", vec![fake]);
        e.add(SEASON).await;
        let id = shadow_plan(&e, SEASON).await;
        // The first episode is queued; the fetch of the second, which is wrong, is held.
        let gate = hold_downloads(&e);
        gate.notify_one();
        let run = if by_id {
            e.post(&format!("/api/v1/plans/{id}/execute"))
        } else {
            let body = json!({ "media_id": SEASON, "execute": true });
            e.post("/api/v1/plans").json(&body)
        };
        let run = tokio::spawn(run.send());
        wait_for("the second fetch", || fetched(&e) == 2).await;
        let q = get(&e, "/api/v1/queue").await;
        let first = q["items"][0]["id"].as_str().unwrap().to_string();
        let (s, v) = post(&e, &format!("/api/v1/queue/{first}/cancel"), json!({})).await;
        assert_eq!(s, 200, "{v}");
        e.mock.lock().unwrap().download_gate = None;
        gate.notify_one();
        let v: Value = run.await.unwrap().unwrap().json().await.unwrap();
        assert_eq!(v["plan"]["id"], id.as_str(), "{v}");
        assert_eq!(fetched(&e), 2, "{v}");
        let w = get(&e, "/api/v1/wanted?media_id=episode:tvdb:999005:2:1").await;
        assert!(w["items"][0]["next_search_at"].is_string(), "{w}");
        assert_eq!(active_requests(&e).await, [SEASON]);
    }
}

#[tokio::test]
async fn a_plan_that_is_refused_leaves_what_was_cancelled_on_hold() {
    let e = patient().await;
    two_episodes(&e);
    e.add("season:tvdb:999005:2").await;
    let id = shadow_plan(&e, "season:tvdb:999005:2").await;
    // The first episode's download was cancelled, then the second one was stopped.
    let change = "UPDATE episodes SET
         next_search_at = CASE number WHEN 1 THEN '2100-01-01T00:00:00Z' END,
         monitored = (number <> 2)
         WHERE series_id = 'series:tvdb:999005' AND season = 2";
    let n = e.state.store.blocking(|c| Ok(c.execute(change, [])?));
    assert!(n.unwrap() >= 2);
    e.state.reload_index().await.unwrap();
    let (s, v) = post(&e, &format!("/api/v1/plans/{id}/execute"), Value::Null).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("not_adopted")),
        "{v}"
    );
    let w = get(&e, "/api/v1/wanted?media_id=episode:tvdb:999005:2:1").await;
    assert!(w["items"][0]["next_search_at"].is_string(), "{w}");
}

// ------------------------------------------------------------------ during someone's search

#[tokio::test]
async fn a_search_does_not_hold_up_what_others_do() {
    let e = patient().await;
    matrix(&e);
    let gate = hold_query(&e, MATRIX_SEARCH);
    let adding = tokio::spawn(
        e.post("/api/v1/quick-add")
            .json(&json!({ "media_id": "movie:tmdb:603" }))
            .send(),
    );
    wait_for("the search", || searched(&e, MATRIX_SEARCH)).await;
    for (path, body) in [
        (
            "/api/v1/library",
            json!({ "media_id": "series:tvdb:999002", "search": false }),
        ),
        (
            "/api/v1/follow",
            json!({ "media_id": "series:tvdb:269613", "on": true }),
        ),
        (
            "/api/v1/stop",
            json!({ "media_id": "season:tvdb:372264:1" }),
        ),
        ("/api/v1/remove", json!({ "media_id": "movie:tmdb:194" })),
    ] {
        let (s, v) = tokio::time::timeout(Duration::from_secs(60), post(&e, path, body))
            .await
            .unwrap_or_else(|_| panic!("{path} waited for the search"));
        assert!(s == 200 || s == 201, "{path}: {s} {v}");
    }
    gate.notify_one();
    let r = adding.await.unwrap().unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["outcome"], "on_its_way", "{v}");
    assert_eq!(queued(&e).await, 1);
}

/// A title stopped while it is being searched for stays stopped, whether the search finds a
/// copy or not.
#[tokio::test]
async fn a_title_stopped_during_its_search_is_not_downloaded_or_asked_for_again() {
    for found in [true, false] {
        let e = patient().await;
        if found {
            matrix(&e);
        }
        let gate = hold_query(&e, MATRIX_SEARCH);
        let adding = tokio::spawn(
            e.post("/api/v1/quick-add")
                .json(&json!({ "media_id": "movie:tmdb:603" }))
                .send(),
        );
        wait_for("the search", || searched(&e, MATRIX_SEARCH)).await;
        let stop = post(&e, "/api/v1/stop", json!({ "media_id": "movie:tmdb:603" }));
        let (s, v) = tokio::time::timeout(Duration::from_secs(60), stop)
            .await
            .expect("stop waited for the search");
        assert_eq!(s, 200, "{v}");
        gate.notify_one();
        let r = adding.await.unwrap().unwrap();
        let (s, v) = (r.status().as_u16(), r.json::<Value>().await.unwrap());
        if found {
            assert_eq!(
                (s, v["error"]["code"].as_str()),
                (409, Some("not_adopted")),
                "{v}"
            );
        }
        assert_eq!(queued(&e).await, 0);
        assert_eq!(active_requests(&e).await, Vec::<String>::new(), "{found}");
        let lib = get(&e, "/api/v1/library/movies?q=matrix").await;
        let monitored = lib["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["tmdb_id"] == 603 && m["monitored"] == true);
        assert!(!monitored, "{lib}");
    }
}

/// The same for a season whose episodes are not listed here.
#[tokio::test]
async fn an_unlisted_season_stopped_during_its_search_is_not_downloaded_or_asked_for_again() {
    for found in [true, false] {
        let e = patient().await;
        if found {
            two_episodes(&e);
        }
        let season = "season:tvdb:999005:2";
        e.add(season).await;
        e.state
            .store
            .blocking(|c| {
                c.execute(
                    "DELETE FROM episodes WHERE season = 2 AND series_id = 'series:tvdb:999005'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        e.state.reload_index().await.unwrap();
        let gate = hold_query(&e, "Parity Partial S02");
        let plan = json!({ "media_id": season, "execute": true });
        let run = tokio::spawn(e.post("/api/v1/plans").json(&plan).send());
        wait_for("the search", || searched(&e, "Parity Partial S02")).await;
        let (s, v) = post(&e, "/api/v1/stop", json!({ "media_id": season })).await;
        assert_eq!(s, 200, "{v}");
        gate.notify_one();
        let r = run.await.unwrap().unwrap();
        assert_eq!(r.status().as_u16(), 201);
        let v: Value = r.json().await.unwrap();
        let refused = &v["plan"]["execution"]["refused"];
        let codes: Vec<&str> = refused
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["code"].as_str().unwrap())
            .collect();
        let want: &[&str] = if found {
            &["not_adopted", "not_adopted"]
        } else {
            &[]
        };
        assert_eq!(codes, want, "{v}");
        assert_eq!(queued(&e).await, 0);
        assert_eq!(active_requests(&e).await, Vec::<String>::new(), "{found}");
    }
}

// ------------------------------------------------------------------ executing a stored plan

#[tokio::test]
async fn executing_a_stored_plan_registers_what_it_could_not_get() {
    let e = patient().await;
    let hash = matrix(&e);
    e.mock.lock().unwrap().torrents.remove(&hash);
    shadow_plan(&e, "movie:tmdb:603").await;
    let (s, v) = post(
        &e,
        "/api/v1/plans",
        json!({ "media_id": "movie:tmdb:603", "execute": true }),
    )
    .await;
    assert_eq!((s, v["created"].as_bool()), (200, Some(false)), "{v}");
    assert_eq!(v["plan"]["execution"]["outcome"], "nothing_queued", "{v}");
    assert_eq!(active_requests(&e).await, ["movie:tmdb:603"]);
}

#[tokio::test]
async fn executing_a_stored_plan_replaces_a_wrong_download() {
    for by_id in [false, true] {
        let e = patient().await;
        wrong_matrix_first(&e);
        let id = shadow_plan(&e, "movie:tmdb:603").await;
        let (s, v) = if by_id {
            post(&e, &format!("/api/v1/plans/{id}/execute"), Value::Null).await
        } else {
            let body = json!({ "media_id": "movie:tmdb:603", "execute": true });
            post(&e, "/api/v1/plans", body).await
        };
        assert!(s == 200 || s == 201, "{v}");
        assert_eq!(v["plan"]["state"], "download_queued", "{v}");
        assert_ne!(v["plan"]["id"], id.as_str());
        assert_eq!(v["plan"]["candidates"][0]["title"], MATRIX, "{v}");
        assert_eq!(queued(&e).await, 1);
    }
}

// ------------------------------------------------------------------ what an add changes

#[tokio::test]
async fn getting_a_whole_show_after_a_part_of_it_follows_new_seasons() {
    for path in ["/api/v1/quick-add", "/api/v1/library"] {
        let e = patient().await;
        e.add("season:tvdb:999005:2").await;
        let show = "/api/v1/show/series:tvdb:999005";
        assert_eq!(get(&e, show).await["following"], false);
        let (s, v) = post(&e, path, json!({ "media_id": "series:tvdb:999005" })).await;
        assert!(s == 200 || s == 201, "{v}");
        assert_eq!(get(&e, show).await["following"], true, "{path}");
    }
}

#[tokio::test]
async fn a_rejected_season_or_episode_changes_nothing() {
    let e = patient().await;
    // A show that is not here: TVmaze lists one season of three episodes.
    for scope in ["season:tvdb:999002:9", "episode:tvdb:999002:1:9"] {
        for path in ["/api/v1/library", "/api/v1/quick-add"] {
            let (s, v) = post(&e, path, json!({ "media_id": scope })).await;
            assert_eq!(s, 404, "{path} {scope}: {v}");
            let lib = get(&e, "/api/v1/library/series?q=parity").await;
            assert_eq!(lib["total"], 0, "{path} {scope}: {lib}");
        }
    }
    // A show that is here keeps its quality level.
    let (s, v) = post(
        &e,
        "/api/v1/quick-add",
        json!({ "media_id": "season:tvdb:372264:9", "level": "best" }),
    )
    .await;
    assert_eq!(s, 404, "{v}");
    let page = "/api/v1/show/series:tvdb:372264";
    assert_eq!(get(&e, page).await["level"], "standard");
    // A season it has is got at the level that was picked.
    let (s, v) = post(
        &e,
        "/api/v1/quick-add",
        json!({ "media_id": "season:tvdb:372264:2", "level": "best" }),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(get(&e, page).await["level"], "best");
}

// ------------------------------------------------------------------ wanted, by scope

#[tokio::test]
async fn wanted_and_the_backlog_search_keep_to_a_season_or_an_episode() {
    let e = patient().await;
    e.add("series:tvdb:999005").await;
    for (scope, n) in [
        ("series:tvdb:999005", 4),
        ("season:tvdb:999005:2", 2),
        ("season:tvmaze:9005:2", 2),
        ("episode:tvdb:999005:2:1", 1),
        ("season:tvdb:999005:3", 0),
    ] {
        let v = get(&e, &format!("/api/v1/wanted?media_id={scope}")).await;
        assert_eq!(v["total"], n, "{scope}: {v}");
    }
    let search = async |scope: &str| {
        e.mock.lock().unwrap().log.clear();
        let body = json!({ "name": "search_missing", "media_id": scope });
        let (s, v) = post(&e, "/api/v1/commands", body).await;
        assert_eq!(s, 202, "{v}");
        e.tick().await;
    };
    search("episode:tvdb:999005:2:1").await;
    assert!(searched(&e, "Parity Partial S02E01"));
    assert!(!searched(&e, "Parity Partial S02"), "only the episode");
    assert!(!searched(&e, "Parity Partial S02E02"), "only the episode");
    search("season:tvdb:999005:2").await;
    assert!(searched(&e, "Parity Partial S02"));
    assert!(!searched(&e, "Parity Partial S01"), "only the season");
}

// ------------------------------------------------------------------ shows without a TVDB id

#[tokio::test]
async fn a_show_without_a_tvdb_id_does_not_stand_for_every_other_one() {
    let e = patient().await;
    e.add("series:tvmaze:9004").await;
    let show = |id: u32, name: &str, tvdb: Value| {
        json!({ "id": id, "_embedded": { "show": {
            "id": id, "name": name, "type": "Scripted", "premiered": "2022-04-01",
            "weight": 50, "externals": { "thetvdb": tvdb, "imdb": null },
        } } })
    };
    e.mock.lock().unwrap().schedule = vec![
        show(9004, "War", Value::Null),
        show(77, "Another Show", Value::Null),
        show(78, "Zero Show", json!(0)),
    ];
    let v = get(&e, "/api/v1/ideas").await;
    let owned: std::collections::BTreeMap<&str, bool> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["media_id"].as_str().unwrap(), i["owned"] == true))
        .collect();
    assert_eq!(
        owned,
        [
            ("series:tvmaze:77", false),
            ("series:tvmaze:78", false),
            ("series:tvmaze:9004", true)
        ]
        .into(),
        "{v}"
    );
}

// ------------------------------------------------------------------ dates at the edge

#[tokio::test]
async fn dates_at_the_end_of_time_are_answered() {
    let e = patient().await;
    let range = "start=9999-12-31T00:00:00Z&end=9999-12-31T23:59:59-23:59";
    let (s, v, _) = e.json(e.get(&format!("/api/v1/calendar?{range}"))).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_query")),
        "{v}"
    );
    let (s, v) = post(
        &e,
        "/api/v1/library",
        json!({ "media_id": "movie:tmdb:42", "metadata": {
            "title": "Some Day", "year": 2100, "runtime_minutes": 90,
            "original_language": "english", "in_cinemas": "9999-12-31" } }),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(
        v["acquisition_blockers"][0]["code"], "not_released_yet",
        "{v}"
    );
    get(&e, "/api/v1/wanted").await;
}

// ------------------------------------------------------------------ ending requests

#[tokio::test]
async fn stopping_or_removing_ends_a_request_behind_hundreds_of_others() {
    let e = patient().await;
    let now = OffsetDateTime::now_utc();
    let day = Duration::from_secs(86_400);
    e.state
        .store
        .blocking(|c| {
            let tx = c.transaction()?;
            let remember = |id: u32, wait| {
                let m = format!("movie:tmdb:{id}").parse().unwrap();
                arr::worker::remember_request(&tx, m, m, "nothing found", now, wait, 9 * day)
            };
            for other in 100_000..100_600 {
                remember(other, day / 24)?;
            }
            remember(603, day)?;
            remember(194, day)?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    for (path, id) in [("stop", "movie:tmdb:603"), ("remove", "movie:tmdb:194")] {
        let (s, v) = post(&e, &format!("/api/v1/{path}"), json!({ "media_id": id })).await;
        assert_eq!(s, 200, "{v}");
        let state: String = e
            .state
            .store
            .blocking(|c| {
                Ok(
                    c.query_row("SELECT state FROM requests WHERE target = ?1", [id], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(state, "cancelled", "{path}");
    }
}
